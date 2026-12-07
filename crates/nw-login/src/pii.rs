// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: personal data at rest. Emails and IP addresses are sealed with XChaCha20-Poly1305
//! (random 24-byte nonce, the kind as associated data) and looked up by HMAC-SHA256 of the
//! normalised value. Both keys come from one 32-byte master key, `NW_SECRET_PII_KEY`, by
//! HKDF-Expand (RFC 5869, SHA-256); the master key is never stored in the database.

use std::net::IpAddr;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

/// The master key variable (64 hex characters).
pub const PII_KEY_ENV: &str = "NW_SECRET_PII_KEY";
/// Master key length in bytes.
pub const PII_KEY_BYTES: usize = 32;
/// Format byte in front of every sealed value.
const SEAL_VERSION: u8 = 1;
const NONCE_BYTES: usize = 24;
const TAG_BYTES: usize = 16;
const INFO_SEAL: &[u8] = b"undying-pii-v1 seal";
const INFO_LOOKUP: &[u8] = b"undying-pii-v1 lookup";
/// Longest email address (RFC 5321 path limit).
pub const EMAIL_MAX_LEN: usize = 254;
const EMAIL_LOCAL_MAX_LEN: usize = 64;

/// What a sealed value is; part of the associated data and of the lookup hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiiKind {
    /// An email address.
    Email,
    /// An IP address.
    Ip,
    /// Undying: an authenticator secret (base32 text).
    TotpSecret,
    /// Undying: a recovery code (lookup hash only).
    RecoveryCode,
}

impl PiiKind {
    const fn label(self) -> &'static [u8] {
        match self {
            Self::Email => b"email",
            Self::Ip => b"ip",
            Self::TotpSecret => b"totp",
            Self::RecoveryCode => b"recovery",
        }
    }
}

/// Errors of the key and of sealed values. They never hold the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PiiError {
    /// The key is not 64 hex characters.
    #[error(
        "{PII_KEY_ENV} must be {PII_KEY_BYTES} bytes as hex; make one with `openssl rand -hex 32`"
    )]
    BadKey,
    /// The key is a placeholder (all bytes equal).
    #[error("{PII_KEY_ENV} is a placeholder; make one with `openssl rand -hex 32`")]
    PlaceholderKey,
    /// No random bytes.
    #[error("no random bytes")]
    Random,
    /// The stored value is damaged or sealed with another key.
    #[error("sealed value cannot be opened (wrong key or damaged)")]
    Open,
}

/// A value ready for the database: the lookup hash and the sealed value.
#[derive(Clone, PartialEq, Eq)]
pub struct Sealed {
    /// HMAC-SHA256 of the normalised value.
    pub hash: [u8; 32],
    /// Version, nonce, ciphertext and tag.
    pub enc: Vec<u8>,
}

impl std::fmt::Debug for Sealed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Sealed(..)")
    }
}

/// The two working keys.
#[derive(Clone)]
pub struct PiiKey {
    cipher: XChaCha20Poly1305,
    lookup_key: Zeroizing<[u8; 32]>,
}

impl std::fmt::Debug for PiiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PiiKey(..)")
    }
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes any key");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// HKDF-Expand with one output block: HMAC(prk, info || 0x01). The master key is uniformly
/// random, so it is used as the PRK (RFC 5869 section 3.3).
fn expand(master: &[u8], info: &[u8]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(hmac_sha256(master, &[info, &[1]]))
}

impl PiiKey {
    /// Parses the hex master key (exactly 32 bytes, not all equal).
    pub fn from_hex(text: &str) -> Result<Self, PiiError> {
        let bytes = Zeroizing::new(hex::decode(text.trim()).map_err(|_| PiiError::BadKey)?);
        if bytes.len() != PII_KEY_BYTES {
            return Err(PiiError::BadKey);
        }
        if bytes.windows(2).all(|pair| pair[0] == pair[1]) {
            return Err(PiiError::PlaceholderKey);
        }
        let seal_key = expand(&bytes, INFO_SEAL);
        let cipher =
            XChaCha20Poly1305::new_from_slice(seal_key.as_slice()).map_err(|_| PiiError::BadKey)?;
        Ok(Self {
            cipher,
            lookup_key: expand(&bytes, INFO_LOOKUP),
        })
    }

    /// Reads [`PII_KEY_ENV`] through `lookup`; `Ok(None)` when it is not set.
    pub fn from_env(lookup: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, PiiError> {
        match lookup(PII_KEY_ENV).map(Zeroizing::new) {
            Some(text) if !text.trim().is_empty() => Self::from_hex(&text).map(Some),
            _ => Ok(None),
        }
    }

    fn aad(kind: PiiKind) -> Vec<u8> {
        [b"undying-pii-v1:".as_slice(), kind.label()].concat()
    }

    /// Lookup hash of an already normalised value.
    pub fn lookup_hash(&self, kind: PiiKind, normalised: &str) -> [u8; 32] {
        hmac_sha256(
            self.lookup_key.as_slice(),
            &[kind.label(), &[0], normalised.as_bytes()],
        )
    }

    /// Seals `normalised` with a fresh random nonce.
    pub fn seal(&self, kind: PiiKind, normalised: &str) -> Result<Sealed, PiiError> {
        let mut nonce = [0_u8; NONCE_BYTES];
        getrandom::fill(&mut nonce).map_err(|_| PiiError::Random)?;
        let aad = Self::aad(kind);
        let sealed = self
            .cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: normalised.as_bytes(),
                    aad: &aad,
                },
            )
            .map_err(|_| PiiError::Random)?;
        let mut enc = Vec::with_capacity(1 + NONCE_BYTES + sealed.len());
        enc.push(SEAL_VERSION);
        enc.extend_from_slice(&nonce);
        enc.extend_from_slice(&sealed);
        Ok(Sealed {
            hash: self.lookup_hash(kind, normalised),
            enc,
        })
    }

    /// Opens a value sealed by [`Self::seal`] with the same key and kind.
    pub fn open(&self, kind: PiiKind, enc: &[u8]) -> Result<String, PiiError> {
        if enc.len() < 1 + NONCE_BYTES + TAG_BYTES || enc[0] != SEAL_VERSION {
            return Err(PiiError::Open);
        }
        let nonce: [u8; NONCE_BYTES] = enc[1..=NONCE_BYTES]
            .try_into()
            .map_err(|_| PiiError::Open)?;
        let aad = Self::aad(kind);
        let plain = self
            .cipher
            .decrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &enc[1 + NONCE_BYTES..],
                    aad: &aad,
                },
            )
            .map_err(|_| PiiError::Open)?;
        String::from_utf8(plain).map_err(|_| PiiError::Open)
    }

    /// Normalises and seals an IP address.
    pub fn seal_ip(&self, ip: IpAddr) -> Result<Sealed, PiiError> {
        self.seal(PiiKind::Ip, &normalize_ip(ip))
    }
}

/// An email that breaks the rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("enter a valid email address")]
pub struct InvalidEmail;

const EMAIL_FORBIDDEN: &str = "<>()[],;:\\\"";

/// The stored form of an email: trimmed, lower case, checked (one `@`, a dotted domain, no
/// spaces or control characters, at most [`EMAIL_MAX_LEN`] bytes). Dots and `+tags` are kept.
pub fn normalize_email(input: &str) -> Result<String, InvalidEmail> {
    let email = input.trim().to_lowercase();
    if email.is_empty() || email.len() > EMAIL_MAX_LEN {
        return Err(InvalidEmail);
    }
    if email
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || EMAIL_FORBIDDEN.contains(c))
    {
        return Err(InvalidEmail);
    }
    let Some((local, domain)) = email.split_once('@') else {
        return Err(InvalidEmail);
    };
    let labels_ok = domain
        .split('.')
        .all(|label| !label.is_empty() && !label.starts_with('-') && !label.ends_with('-'));
    let valid = !local.is_empty()
        && local.len() <= EMAIL_LOCAL_MAX_LEN
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && !domain.contains('@')
        && domain.contains('.')
        && labels_ok;
    if valid { Ok(email) } else { Err(InvalidEmail) }
}

/// The stored form of an IP address: an IPv4-mapped IPv6 address as IPv4, else the canonical
/// text.
pub fn normalize_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or_else(|| v6.to_string(), |v4| v4.to_string()),
        IpAddr::V4(v4) => v4.to_string(),
    }
}

/// Parses an address the owner typed into its stored form.
pub fn parse_ip(text: &str) -> Option<String> {
    text.trim().parse::<IpAddr>().ok().map(normalize_ip)
}

#[cfg(any(test, feature = "test-util"))]
/// A throwaway test key; never used outside tests.
pub const TEST_KEY_HEX: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn test_key() -> PiiKey {
        PiiKey::from_hex(TEST_KEY_HEX).expect("test key")
    }

    #[test]
    fn sealed_values_open_and_differ_each_time() {
        let key = test_key();
        let one = key.seal(PiiKind::Email, "ada@example.org").expect("seal");
        let two = key.seal(PiiKind::Email, "ada@example.org").expect("seal");
        assert_ne!(one.enc, two.enc, "random nonce");
        assert_eq!(one.hash, two.hash, "same lookup hash");
        assert!(!one.enc.windows(3).any(|w| w == b"ada"), "no plain text");
        assert_eq!(
            key.open(PiiKind::Email, &one.enc).as_deref(),
            Ok("ada@example.org")
        );
    }

    #[test]
    fn a_wrong_key_kind_or_damage_is_refused() {
        let key = test_key();
        let sealed = key.seal(PiiKind::Ip, "192.0.2.7").expect("seal");
        let other = PiiKey::from_hex(&TEST_KEY_HEX.replace("1f", "ff")).expect("other");
        assert_eq!(other.open(PiiKind::Ip, &sealed.enc), Err(PiiError::Open));
        assert_eq!(key.open(PiiKind::Email, &sealed.enc), Err(PiiError::Open));
        let mut damaged = sealed.enc.clone();
        *damaged.last_mut().expect("byte") ^= 1;
        assert_eq!(key.open(PiiKind::Ip, &damaged), Err(PiiError::Open));
        assert_eq!(key.open(PiiKind::Ip, &[1, 2]), Err(PiiError::Open));
        assert_ne!(other.lookup_hash(PiiKind::Ip, "192.0.2.7"), sealed.hash);
        assert_ne!(key.lookup_hash(PiiKind::Email, "192.0.2.7"), sealed.hash);
    }

    #[test]
    fn bad_keys_are_refused_and_never_printed() {
        assert_eq!(PiiKey::from_hex("abcd").err(), Some(PiiError::BadKey));
        assert_eq!(PiiKey::from_hex("zz").err(), Some(PiiError::BadKey));
        assert_eq!(
            PiiKey::from_hex(&"00".repeat(32)).err(),
            Some(PiiError::PlaceholderKey)
        );
        assert_eq!(format!("{:?}", test_key()), "PiiKey(..)");
        let sealed = test_key().seal(PiiKind::Email, "a@b.co").expect("seal");
        assert_eq!(format!("{sealed:?}"), "Sealed(..)");
        assert!(PiiKey::from_env(|_| None).expect("unset").is_none());
        assert!(
            PiiKey::from_env(|_| Some(TEST_KEY_HEX.to_owned()))
                .expect("set")
                .is_some()
        );
    }

    #[test]
    fn emails_are_normalised_and_checked() {
        assert_eq!(
            normalize_email(" Ada@Example.ORG ").as_deref(),
            Ok("ada@example.org")
        );
        assert_eq!(
            normalize_email("a.b+tag@mail.example.org").as_deref(),
            Ok("a.b+tag@mail.example.org")
        );
        for bad in [
            "",
            "ada",
            "ada@",
            "@example.org",
            "ada@example",
            "a b@example.org",
            "ada@@example.org",
            "ada@exa..mple.org",
            ".ada@example.org",
            "ada@-x.org",
            "a<b@example.org",
        ] {
            assert_eq!(normalize_email(bad), Err(InvalidEmail), "{bad}");
        }
        let long = format!("{}@example.org", "a".repeat(EMAIL_LOCAL_MAX_LEN + 1));
        assert_eq!(normalize_email(&long), Err(InvalidEmail));
    }

    #[test]
    fn ips_are_normalised() {
        assert_eq!(
            normalize_ip("::ffff:192.0.2.7".parse().expect("ip")),
            "192.0.2.7"
        );
        assert_eq!(parse_ip(" 2001:DB8::1 ").as_deref(), Some("2001:db8::1"));
        assert_eq!(parse_ip("nope"), None);
    }
}
