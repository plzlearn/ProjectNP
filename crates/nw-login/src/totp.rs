// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: authenticator codes. HOTP (RFC 4226) and TOTP (RFC 6238) on RustCrypto
//! HMAC-SHA1: 6 digits, 30-second steps, 160-bit secrets, so Google Authenticator and the
//! other apps read the `otpauth://` URI. Recovery codes are 50 random bits each.

use data_encoding::BASE32_NOPAD;
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::pii::{PiiKey, PiiKind};

/// Digits of a code.
pub const DIGITS: u32 = 6;
/// Seconds per step.
pub const PERIOD_SECONDS: i64 = 30;
/// Secret length in bytes (RFC 4226 recommends 160 bits).
pub const SECRET_BYTES: usize = 20;
/// Steps accepted before and after the current one (clock skew).
pub const SKEW_STEPS: i64 = 1;
/// Issuer shown in the app.
pub const ISSUER: &str = "Project Undying";
/// Recovery codes made at enrolment.
pub const RECOVERY_CODES: usize = 10;
/// Characters of a recovery code (without the dash).
pub const RECOVERY_CODE_CHARS: usize = 10;
const RECOVERY_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// HOTP value of `counter` with `digits` digits (RFC 4226 section 5.3).
pub fn hotp(secret: &[u8], counter: u64, digits: u32) -> u32 {
    let mut mac = <Hmac<Sha1> as KeyInit>::new_from_slice(secret).expect("HMAC takes any key");
    mac.update(&counter.to_be_bytes());
    let hash = mac.finalize().into_bytes();
    let offset = usize::from(hash[hash.len() - 1] & 0x0f);
    let binary = u32::from_be_bytes([
        hash[offset],
        hash[offset + 1],
        hash[offset + 2],
        hash[offset + 3],
    ]) & 0x7fff_ffff;
    binary % 10_u32.pow(digits)
}

/// The TOTP step of a Unix second.
pub const fn step_at(unix_seconds: i64) -> i64 {
    unix_seconds.div_euclid(PERIOD_SECONDS)
}

/// The 6-digit code of `step`, as text with leading zeros.
pub fn code_at_step(secret: &[u8], step: i64) -> String {
    let counter = u64::try_from(step).unwrap_or(0);
    format!(
        "{:0width$}",
        hotp(secret, counter, DIGITS),
        width = DIGITS as usize
    )
}

/// The step `code` matches within [`SKEW_STEPS`] of `now`, if it is newer than `last_step`.
pub fn verify(secret: &[u8], code: &str, now_unix: i64, last_step: Option<i64>) -> Option<i64> {
    let now = step_at(now_unix);
    (now - SKEW_STEPS..=now + SKEW_STEPS)
        .filter(|step| last_step.is_none_or(|last| *step > last))
        .find(|step| constant_eq(code_at_step(secret, *step).as_bytes(), code.as_bytes()))
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A new random secret.
pub fn new_secret() -> Result<Zeroizing<Vec<u8>>, getrandom::Error> {
    let mut secret = Zeroizing::new(vec![0_u8; SECRET_BYTES]);
    getrandom::fill(&mut secret)?;
    Ok(secret)
}

/// The secret as the apps show it (base32, no padding).
pub fn secret_text(secret: &[u8]) -> Zeroizing<String> {
    Zeroizing::new(BASE32_NOPAD.encode(secret))
}

/// The secret from its text.
pub fn secret_from_text(text: &str) -> Option<Zeroizing<Vec<u8>>> {
    BASE32_NOPAD
        .decode(text.as_bytes())
        .ok()
        .map(Zeroizing::new)
}

fn uri_escape(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// The `otpauth://` URI the launcher turns into a QR code.
pub fn otpauth_uri(account_name: &str, secret_base32: &str) -> Zeroizing<String> {
    Zeroizing::new(format!(
        "otpauth://totp/{issuer}:{name}?secret={secret_base32}&issuer={issuer}\
         &algorithm=SHA1&digits={DIGITS}&period={PERIOD_SECONDS}",
        issuer = uri_escape(ISSUER),
        name = uri_escape(account_name),
    ))
}

/// What the player typed in the code field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeInput {
    /// Six digits from the app.
    Totp(String),
    /// A recovery code, normalised (lower case, no dash).
    Recovery(String),
}

/// Reads the code field: spaces and dashes are ignored, letters lower-cased.
pub fn read_code(input: &str) -> Option<CodeInput> {
    let text: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    if text.len() == DIGITS as usize && text.bytes().all(|b| b.is_ascii_digit()) {
        Some(CodeInput::Totp(text))
    } else if text.len() == RECOVERY_CODE_CHARS
        && text.bytes().all(|b| RECOVERY_ALPHABET.contains(&b))
    {
        Some(CodeInput::Recovery(text))
    } else {
        None
    }
}

/// New recovery codes as shown (`xxxxx-xxxxx`).
pub fn new_recovery_codes() -> Result<Vec<Zeroizing<String>>, getrandom::Error> {
    (0..RECOVERY_CODES)
        .map(|_| {
            let mut bytes = Zeroizing::new([0_u8; RECOVERY_CODE_CHARS]);
            getrandom::fill(bytes.as_mut_slice())?;
            let chars: String = bytes
                .iter()
                .map(|byte| char::from(RECOVERY_ALPHABET[usize::from(byte & 0x1f)]))
                .collect();
            Ok(Zeroizing::new(format!("{}-{}", &chars[..5], &chars[5..])))
        })
        .collect()
}

/// The stored hash of a recovery code of `account` (keyed, bound to the account).
pub fn recovery_hash(key: &PiiKey, account: Uuid, normalised: &str) -> [u8; 32] {
    key.lookup_hash(PiiKind::RecoveryCode, &format!("{account}:{normalised}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 appendix B, SHA-1 secret.
    const RFC_SECRET: &[u8] = b"12345678901234567890";

    #[test]
    fn rfc_6238_sha1_vectors() {
        for (time, code) in [
            (59_i64, 94_287_082_u32),
            (1_111_111_109, 7_081_804),
            (1_111_111_111, 14_050_471),
            (1_234_567_890, 89_005_924),
            (2_000_000_000, 69_279_037),
            (20_000_000_000, 65_353_130),
        ] {
            let step = u64::try_from(step_at(time)).expect("step");
            assert_eq!(hotp(RFC_SECRET, step, 8), code, "{time}");
        }
        assert_eq!(code_at_step(RFC_SECRET, step_at(59)), "287082");
    }

    #[test]
    fn rfc_4226_hotp_vectors() {
        let expected = [755_224, 287_082, 359_152, 969_429, 338_314];
        for (counter, code) in (0_u64..).zip(expected) {
            assert_eq!(hotp(RFC_SECRET, counter, 6), code);
        }
    }

    #[test]
    fn one_step_of_skew_is_accepted_and_a_used_step_is_not() {
        let now = 1_765_000_000;
        let step = step_at(now);
        for offset in [-1, 0, 1] {
            let code = code_at_step(RFC_SECRET, step + offset);
            assert_eq!(verify(RFC_SECRET, &code, now, None), Some(step + offset));
        }
        for offset in [-2, 2] {
            let code = code_at_step(RFC_SECRET, step + offset);
            assert_eq!(verify(RFC_SECRET, &code, now, None), None);
        }
        let code = code_at_step(RFC_SECRET, step);
        assert_eq!(verify(RFC_SECRET, &code, now, Some(step)), None, "replay");
        assert_eq!(verify(RFC_SECRET, "000000x", now, None), None);
    }

    #[test]
    fn secrets_and_uris_are_what_the_apps_read() {
        let secret = new_secret().expect("secret");
        assert_eq!(secret.len(), SECRET_BYTES);
        let text = secret_text(&secret);
        assert_eq!(text.len(), 32);
        assert_eq!(
            secret_from_text(&text).as_deref().map(Vec::as_slice),
            Some(secret.as_slice())
        );
        let uri = otpauth_uri("ada", "JBSWY3DPEHPK3PXP");
        assert_eq!(
            uri.as_str(),
            "otpauth://totp/Project%20Undying:ada?secret=JBSWY3DPEHPK3PXP&issuer=Project%20Undying\
             &algorithm=SHA1&digits=6&period=30"
        );
    }

    #[test]
    fn codes_are_read_and_recovery_codes_are_random() {
        assert_eq!(
            read_code(" 123 456 "),
            Some(CodeInput::Totp("123456".to_owned()))
        );
        assert_eq!(
            read_code("ABCDE-fgh23"),
            Some(CodeInput::Recovery("abcdefgh23".to_owned()))
        );
        assert_eq!(read_code("12345"), None);
        assert_eq!(read_code("abcde-fgh18"), None, "1 and 8 are not base32");
        let codes = new_recovery_codes().expect("codes");
        assert_eq!(codes.len(), RECOVERY_CODES);
        let mut unique: Vec<&str> = codes.iter().map(|code| code.as_str()).collect();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), RECOVERY_CODES);
        for code in &codes {
            assert!(
                matches!(read_code(code), Some(CodeInput::Recovery(_))),
                "{}",
                code.as_str()
            );
        }
        let key = crate::pii::tests::test_key();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        assert_ne!(
            recovery_hash(&key, a, "abcdefgh23"),
            recovery_hash(&key, b, "abcdefgh23")
        );
    }
}
