// SPDX-License-Identifier: AGPL-3.0-or-later
//! JSON between the `launcher` and `edge-http` (M2 spec sections 5 and 6). This API is ours, not
//! the game client's, so its keys use snake_case.

use serde::{Deserialize, Serialize};

use crate::aws_mirror::AwsMirror;

/// `GET` server name, login mode and launch arguments.
pub const INFO_PATH: &str = "/launcher/info";
/// `POST` password sign-up.
pub const REGISTER_PATH: &str = "/launcher/register";
/// `POST` password login.
pub const LOGIN_PATH: &str = "/launcher/login";
/// Undying: `POST` sign-up with the authenticator step ([`LoginStep`] reply).
pub const V2_REGISTER_PATH: &str = "/launcher/v2/register";
/// Undying: `POST` password login with the authenticator step ([`LoginStep`] reply).
pub const V2_LOGIN_PATH: &str = "/launcher/v2/login";
/// Undying: `POST` the authenticator or recovery code ([`SecondFactorRequest`]).
pub const SECOND_FACTOR_PATH: &str = "/launcher/v2/second-factor";
/// Undying: `POST` the email of an account that has none ([`EmailRequest`]).
pub const EMAIL_PATH: &str = "/launcher/v2/email";
/// `POST` new game session key.
pub const PLAY_PATH: &str = "/launcher/play";
/// `POST` end the launcher session.
pub const LOGOUT_PATH: &str = "/launcher/logout";
/// `GET` where the launcher reads the server's news ([`NewsSource`]). Old servers answer `404`:
/// then there is no news.
pub const NEWS_SOURCE_PATH: &str = "/launcher/news-source";
/// Undying: `GET` the signed client interface bundle (`crates/nw-client-patch`). No bundle:
/// `404`.
pub const CLIENT_PATCH_PATH: &str = "/launcher/client-patch";
/// Undying: largest client interface bundle served and read.
pub const MAX_CLIENT_PATCH_BYTES: usize = 8 << 20;
/// `POST` start a Discord login.
pub const DISCORD_START_PATH: &str = "/launcher/discord/start";
/// `POST` ask whether a Discord login finished.
pub const DISCORD_POLL_PATH: &str = "/launcher/discord/poll";

/// Discord login page. The server builds its login links on it; the launcher opens only links
/// to this page.
pub const DISCORD_AUTHORIZE_URL: &str = "https://discord.com/oauth2/authorize";

/// Placeholder in [`LauncherInfo::launch_arguments`] that the launcher replaces with the game
/// session key.
pub const SESSION_PLACEHOLDER: &str = "{session}";

/// Domains that a community server, and the launcher, must never use (M2 spec section 3.4). A
/// host equal to one of these or ending in `.<domain>` is refused.
pub const FORBIDDEN_DOMAINS: [&str; 5] = [
    "amazon.com",
    "amazonaws.com",
    "amazongames.com",
    "cloudfront.net",
    "a2z.com",
];

/// True when `host` is a forbidden domain or a sub-domain of one.
pub fn is_forbidden_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    FORBIDDEN_DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

/// How players log in on a server. One mode per server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// Username and password, made in the launcher.
    Password,
    /// Discord login in the browser.
    Discord,
}

/// Reply of `GET /launcher/info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LauncherInfo {
    /// Name shown in the launcher.
    pub server_name: String,
    /// Login mode of this server.
    pub auth_mode: AuthMode,
    /// Whether password sign-up is open.
    pub allow_registration: bool,
    /// Game launch arguments; [`SESSION_PLACEHOLDER`] stands for the game session key.
    pub launch_arguments: Vec<String>,
    /// The Amazon names this server answers for the game process, with its certificate.
    pub aws_mirror: AwsMirror,
}

/// Body of `POST /launcher/login`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordCredentials {
    /// Username as typed; the server stores it in lower case.
    pub username: String,
    /// Password.
    pub password: String,
}

/// Undying: body of `POST /launcher/register`. Errors: `invalid_username`, `invalid_password`
/// (length), `weak_password`, `invalid_email`, `username_taken`, `email_taken`, `banned`,
/// `rate_limited`, `registration_closed`, `bad_request`, `unavailable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRequest {
    /// Username as typed; the server stores it in lower case.
    pub username: String,
    /// Password.
    pub password: String,
    /// Email address; the server stores it encrypted and unverified.
    pub email: String,
}

/// Reply of a successful login: a launcher session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LauncherSession {
    /// Bearer token for later launcher calls.
    pub launcher_token: String,
    /// Expiry, Unix seconds.
    pub expires_at: i64,
}

/// Undying: reply of the `v2` sign-in paths, tagged by `step`. Unknown keys may be added later.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum LoginStep {
    /// Signed in.
    Session {
        /// Bearer token for later launcher calls.
        launcher_token: String,
        /// Expiry, Unix seconds.
        expires_at: i64,
    },
    /// Set up the authenticator: show the QR code of `otpauth_uri`, then send its first code.
    Enrol {
        /// Token for [`SECOND_FACTOR_PATH`].
        pending_token: String,
        /// Its expiry, Unix seconds.
        pending_expires_at: i64,
        /// The secret, base32, for typing it in by hand.
        secret: String,
        /// `otpauth://totp/...` for the QR code.
        otpauth_uri: String,
        /// Issuer shown in the app.
        issuer: String,
        /// Account name shown in the app.
        account_name: String,
        /// Code digits.
        digits: u32,
        /// Seconds per code.
        period: i64,
    },
    /// Send the code from the authenticator app (or a recovery code).
    SecondFactor {
        /// Token for [`SECOND_FACTOR_PATH`].
        pending_token: String,
        /// Its expiry, Unix seconds.
        pending_expires_at: i64,
    },
    /// The account has no email: send one to [`EMAIL_PATH`] with this token.
    EmailRequired {
        /// Token for [`EMAIL_PATH`].
        pending_token: String,
        /// Its expiry, Unix seconds.
        pending_expires_at: i64,
    },
    /// Authenticator set up and signed in; the recovery codes are shown once.
    Enrolled {
        /// Bearer token for later launcher calls.
        launcher_token: String,
        /// Expiry, Unix seconds.
        expires_at: i64,
        /// One-time recovery codes.
        recovery_codes: Vec<String>,
    },
}

impl std::fmt::Debug for LoginStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let step = match self {
            Self::Session { .. } => "Session",
            Self::Enrol { .. } => "Enrol",
            Self::SecondFactor { .. } => "SecondFactor",
            Self::EmailRequired { .. } => "EmailRequired",
            Self::Enrolled { .. } => "Enrolled",
        };
        write!(formatter, "LoginStep::{step}(..)")
    }
}

/// Undying: body of [`SECOND_FACTOR_PATH`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecondFactorRequest {
    /// From the [`LoginStep`] reply.
    pub pending_token: String,
    /// Six digits from the app, or a recovery code.
    pub code: String,
}

impl std::fmt::Debug for SecondFactorRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SecondFactorRequest(..)")
    }
}

/// Undying: body of [`EMAIL_PATH`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmailRequest {
    /// From the `email_required` [`LoginStep`].
    pub pending_token: String,
    /// The email address.
    pub email: String,
}

impl std::fmt::Debug for EmailRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("EmailRequest(..)")
    }
}

/// Reply of `POST /launcher/play`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayReply {
    /// One game session key for one client start.
    pub game_session_key: String,
}

/// Reply of `POST /launcher/discord/start`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordStart {
    /// Discord login page to open in the browser.
    pub authorize_url: String,
    /// Login attempt id for [`DiscordPoll`].
    pub state: String,
}

/// Body of `POST /launcher/discord/poll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordPoll {
    /// Login attempt id from [`DiscordStart`].
    pub state: String,
}

/// Reply of `POST /launcher/discord/poll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiscordPollReply {
    /// The player has not finished the Discord login yet.
    Pending,
    /// Login finished.
    Ready(LauncherSession),
}

/// Reply of `GET /launcher/news-source`: the site feed the launcher reads its news from. It is a
/// path of its own, so [`LauncherInfo`] stays the same for older launchers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewsSource {
    /// The feed (`https://<site>/api/news?target=launcher`); `None` when the server has no site.
    pub news_url: Option<String>,
}

/// Error body of every `edge-http` route that has no client-defined error shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorBody {
    /// Stable snake_case error code.
    pub code: String,
    /// Text for people.
    pub message: String,
}

#[cfg(test)]
mod tests {
    use crate::aws_mirror::CLIENT_PING_PORT;

    use super::*;

    const TOKEN: &str = "launcher-token";
    const EXPIRES_AT: i64 = 1_760_400_000;

    fn keys(value: &serde_json::Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .expect("json object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    fn json<T: Serialize>(value: &T) -> serde_json::Value {
        serde_json::to_value(value).expect("serialize")
    }

    #[test]
    fn forbidden_hosts_are_detected() {
        assert!(is_forbidden_host("cloudfront.net"));
        assert!(is_forbidden_host("d2c74t4zimux3r.CloudFront.net."));
        assert!(is_forbidden_host("client.amazongames.com"));
        assert!(!is_forbidden_host("notcloudfront.net"));
        assert!(!is_forbidden_host("example.org"));
    }

    #[test]
    fn news_source_has_the_documented_keys() {
        let source = NewsSource {
            news_url: Some("https://example.org/api/news?target=launcher".to_owned()),
        };
        assert_eq!(keys(&json(&source)), ["news_url"]);
        let none: NewsSource = serde_json::from_str(r#"{"news_url":null}"#).expect("none");
        assert_eq!(none.news_url, None);
    }

    #[test]
    fn info_has_the_documented_keys() {
        let info = LauncherInfo {
            server_name: "Test".to_owned(),
            auth_mode: AuthMode::Discord,
            allow_registration: false,
            launch_arguments: vec![
                "-LoginChannelOverride".to_owned(),
                SESSION_PLACEHOLDER.to_owned(),
            ],
            aws_mirror: AwsMirror {
                hosts: vec!["ags-javelin-remote-config.s3.amazonaws.com".to_owned()],
                certificate_pem: "-----BEGIN CERTIFICATE-----".to_owned(),
                ping_port: CLIENT_PING_PORT,
            },
        };
        let value = json(&info);
        assert_eq!(
            keys(&value),
            [
                "allow_registration",
                "auth_mode",
                "aws_mirror",
                "launch_arguments",
                "server_name"
            ]
        );
        assert_eq!(
            keys(&value["aws_mirror"]),
            ["certificate_pem", "hosts", "ping_port"]
        );
        assert_eq!(value["auth_mode"], "discord");
        assert_eq!(
            serde_json::from_value::<LauncherInfo>(value).expect("parse"),
            info
        );
    }

    #[test]
    fn poll_reply_is_tagged_by_status() {
        let ready = DiscordPollReply::Ready(LauncherSession {
            launcher_token: TOKEN.to_owned(),
            expires_at: EXPIRES_AT,
        });
        let value = json(&ready);
        assert_eq!(keys(&value), ["expires_at", "launcher_token", "status"]);
        assert_eq!(value["status"], "ready");
        assert_eq!(
            json(&DiscordPollReply::Pending),
            serde_json::json!({"status": "pending"})
        );
        assert_eq!(
            serde_json::from_value::<DiscordPollReply>(value).expect("parse"),
            ready
        );
    }

    #[test]
    fn unknown_keys_are_refused() {
        let text = r#"{"username":"ada","password":"secret-1","extra":1}"#;
        assert!(serde_json::from_str::<PasswordCredentials>(text).is_err());
    }

    #[test]
    fn login_steps_are_tagged() {
        let step = LoginStep::SecondFactor {
            pending_token: "p_x".to_owned(),
            pending_expires_at: 5,
        };
        let value = json(&step);
        assert_eq!(
            keys(&value),
            ["pending_expires_at", "pending_token", "step"]
        );
        assert_eq!(value["step"], "second_factor");
        let enrolled = LoginStep::Enrolled {
            launcher_token: TOKEN.to_owned(),
            expires_at: EXPIRES_AT,
            recovery_codes: vec!["abcde-fghij".to_owned()],
        };
        assert_eq!(json(&enrolled)["step"], "enrolled");
        assert_eq!(format!("{enrolled:?}"), "LoginStep::Enrolled(..)");
        let later = r#"{"step":"session","launcher_token":"t","expires_at":1,"new_key":true}"#;
        assert!(serde_json::from_str::<LoginStep>(later).is_ok(), "lenient");
        let request: SecondFactorRequest =
            serde_json::from_str(r#"{"pending_token":"p_x","code":"123456"}"#).expect("request");
        assert_eq!(format!("{request:?}"), "SecondFactorRequest(..)");
    }

    #[test]
    fn register_needs_an_email() {
        let text = r#"{"username":"ada","password":"secret-1","email":"ada@example.org"}"#;
        let request: RegisterRequest = serde_json::from_str(text).expect("register");
        assert_eq!(request.email, "ada@example.org");
        assert_eq!(keys(&json(&request)), ["email", "password", "username"]);
        let old = r#"{"username":"ada","password":"secret-1"}"#;
        assert!(serde_json::from_str::<RegisterRequest>(old).is_err());
        assert!(serde_json::from_str::<PasswordCredentials>(old).is_ok());
    }

    #[test]
    fn error_body_round_trip() {
        let error = ErrorBody {
            code: "bad_session".to_owned(),
            message: "log in again".to_owned(),
        };
        assert_eq!(keys(&json(&error)), ["code", "message"]);
        assert_eq!(
            serde_json::from_value::<ErrorBody>(json(&error)).expect("parse"),
            error
        );
    }
}
