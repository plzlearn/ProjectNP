// SPDX-License-Identifier: GPL-3.0-or-later
//! The authenticator (TOTP) step of a password login (server contract:
//! `~/undying/reports/totp-contract.md`). The secret, the pending token and the recovery codes
//! live only in memory here and in the page; nothing of them is written to disk or logged.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use qrcode::{Color, EcLevel, QrCode};
use serde::Serialize;

/// Error codes of the `v2` paths that end the pending sign-in: back to the password screen.
pub const BACK_TO_LOGIN_CODES: [&str; 3] = ["pending_expired", "second_factor_locked", "banned"];
/// Error code of a wrong, old or reused code: ask again with the same pending token.
pub const INVALID_CODE: &str = "invalid_code";
/// Error codes of the email call that keep the pending token: ask again.
pub const EMAIL_REFUSED_CODES: [&str; 2] = ["invalid_email", "email_taken"];
/// Quiet border around the QR code, in modules (the QR standard asks for 4).
const QR_QUIET_ZONE: usize = 4;
/// Start of the picture address the page shows.
const SVG_DATA_PREFIX: &str = "data:image/svg+xml;base64,";

/// Where a password login stands after the password.
#[derive(Clone, PartialEq, Eq)]
pub enum AuthStep {
    /// An older account without an email: asking for one.
    Email {
        /// Token for the email call.
        pending_token: String,
    },
    /// Waiting for the 6-digit code (or a recovery code).
    Code {
        /// Token for the second-factor call.
        pending_token: String,
    },
    /// Setting up the authenticator app, then its first code.
    Enrol {
        /// Token for the second-factor call.
        pending_token: String,
        /// The secret, base32, for typing it in by hand.
        secret: String,
        /// The QR code of the `otpauth://` link, as a picture address.
        qr: String,
        /// The account name the app shows.
        account_name: String,
        /// The issuer the app shows.
        issuer: String,
    },
    /// Set up and logged in: the recovery codes, shown once.
    Recovery {
        /// One-time recovery codes.
        codes: Vec<String>,
    },
}

impl std::fmt::Debug for AuthStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Email { .. } => "AuthStep::Email(..)",
            Self::Code { .. } => "AuthStep::Code(..)",
            Self::Enrol { .. } => "AuthStep::Enrol(..)",
            Self::Recovery { .. } => "AuthStep::Recovery(..)",
        })
    }
}

impl AuthStep {
    /// The pending token, while a code is awaited.
    pub fn pending_token(&self) -> Option<&str> {
        match self {
            Self::Code { pending_token } | Self::Enrol { pending_token, .. } => Some(pending_token),
            Self::Email { .. } | Self::Recovery { .. } => None,
        }
    }

    /// What the page shows.
    pub fn view(&self) -> AuthStepView {
        match self {
            Self::Email { .. } => AuthStepView::Email,
            Self::Code { .. } => AuthStepView::Code,
            Self::Enrol {
                secret,
                qr,
                account_name,
                issuer,
                ..
            } => AuthStepView::Enrol {
                secret: grouped(secret),
                qr: qr.clone(),
                account_name: account_name.clone(),
                issuer: issuer.clone(),
            },
            Self::Recovery { codes } => AuthStepView::Recovery {
                codes: codes.clone(),
            },
        }
    }
}

/// The step as the page shows it.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum AuthStepView {
    /// The add-email screen.
    Email,
    /// The code screen.
    Code,
    /// The set-up screen.
    Enrol {
        /// The secret in groups of four.
        secret: String,
        /// QR code picture address.
        qr: String,
        /// Account name in the app.
        account_name: String,
        /// Issuer in the app.
        issuer: String,
    },
    /// The recovery codes screen.
    Recovery {
        /// The codes.
        codes: Vec<String>,
    },
}

impl std::fmt::Debug for AuthStepView {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AuthStepView(..)")
    }
}

/// `secret` in groups of four letters, easier to type into an app.
pub fn grouped(secret: &str) -> String {
    secret
        .as_bytes()
        .chunks(4)
        .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A code as typed: spaces, dashes and case do not matter to the server, so only spaces are
/// dropped here.
pub fn cleaned_code(code: &str) -> String {
    code.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Whether `code` can be sent: 6 digits, or (outside enrolment) a recovery code of 10 letters
/// and digits with optional dashes.
pub fn code_looks_valid(code: &str, enrolling: bool) -> bool {
    let six_digits = code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit());
    if six_digits || enrolling {
        return six_digits;
    }
    let letters: Vec<u8> = code.bytes().filter(|byte| *byte != b'-').collect();
    letters.len() == 10 && letters.iter().all(u8::is_ascii_alphanumeric)
}

/// The text of the recovery codes file the player may save.
pub fn recovery_file_text(codes: &[String]) -> String {
    let mut text = String::from(
        "Project Undying recovery codes\r\n\
         Each code works once in place of the authenticator code.\r\n\r\n",
    );
    for code in codes {
        text.push_str(code);
        text.push_str("\r\n");
    }
    text
}

/// The QR code of `text` as an SVG picture address, drawn here (no outside service).
pub fn qr_data_url(text: &str) -> Option<String> {
    let code = QrCode::with_error_correction_level(text.as_bytes(), EcLevel::M).ok()?;
    let width = code.width();
    let size = width + 2 * QR_QUIET_ZONE;
    let mut path = String::new();
    for (index, color) in code.to_colors().iter().enumerate() {
        if *color == Color::Dark {
            let x = index % width + QR_QUIET_ZONE;
            let y = index / width + QR_QUIET_ZONE;
            path.push_str(&format!("M{x} {y}h1v1h-1z"));
        }
    }
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" \
         shape-rendering=\"crispEdges\"><rect width=\"{size}\" height=\"{size}\" fill=\"#fff\"/>\
         <path d=\"{path}\" fill=\"#000\"/></svg>"
    );
    Some(format!("{SVG_DATA_PREFIX}{}", STANDARD.encode(svg)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "otpauth://totp/Project%20Undying:ada?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Project%20Undying&algorithm=SHA1&digits=6&period=30";

    #[test]
    fn the_qr_code_is_a_local_svg_that_encodes_the_uri() {
        let url = qr_data_url(URI).expect("qr");
        let svg = STANDARD
            .decode(url.strip_prefix(SVG_DATA_PREFIX).expect("prefix"))
            .expect("base64");
        let svg = String::from_utf8(svg).expect("utf8");
        assert!(svg.starts_with("<svg") && svg.contains("<path d=\"M"));
        // The same matrix as a fresh encode: the picture is of this link only.
        let code = QrCode::with_error_correction_level(URI.as_bytes(), EcLevel::M).expect("qr");
        let dark = code
            .to_colors()
            .iter()
            .filter(|c| **c == Color::Dark)
            .count();
        assert_eq!(svg.matches("h1v1h-1z").count(), dark);
    }

    #[test]
    fn codes_are_checked_before_sending() {
        assert!(code_looks_valid("123456", true));
        assert!(code_looks_valid("123456", false));
        assert!(!code_looks_valid("12345", false));
        assert!(
            !code_looks_valid("abcde-fghij", true),
            "no recovery code at enrolment"
        );
        assert!(code_looks_valid("abcde-fghij", false));
        assert!(code_looks_valid("ABCDEFGHIJ", false));
        assert!(!code_looks_valid("abcde-fghi", false));
        assert_eq!(cleaned_code(" 123 456 "), "123456");
    }

    #[test]
    fn nothing_secret_shows_in_debug() {
        let step = AuthStep::Enrol {
            pending_token: "p_secret".to_owned(),
            secret: "JBSWY3DP".to_owned(),
            qr: String::new(),
            account_name: "ada".to_owned(),
            issuer: "Project Undying".to_owned(),
        };
        let text = format!("{step:?} {:?}", step.view());
        assert!(
            !text.contains("p_secret") && !text.contains("JBSWY3DP"),
            "{text}"
        );
        assert_eq!(grouped("JBSWY3DPEH"), "JBSW Y3DP EH");
    }

    #[test]
    fn the_view_is_tagged_for_the_page() {
        let value = serde_json::to_value(
            AuthStep::Recovery {
                codes: vec!["abcde-fghij".to_owned()],
            }
            .view(),
        )
        .expect("json");
        assert_eq!(value["kind"], "recovery");
        assert_eq!(value["codes"][0], "abcde-fghij");
        let enrol = AuthStepView::Enrol {
            secret: String::new(),
            qr: String::new(),
            account_name: "ada".to_owned(),
            issuer: String::new(),
        };
        assert_eq!(
            serde_json::to_value(enrol).expect("json")["accountName"],
            "ada"
        );
        assert!(recovery_file_text(&["a".to_owned()]).ends_with("a\r\n"));
    }
}
