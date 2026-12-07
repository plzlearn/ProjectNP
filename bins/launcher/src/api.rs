// SPDX-License-Identifier: GPL-3.0-or-later
//! Client of the server's launcher API (M2 spec section 5). Calls block; the window runs them
//! on a worker thread.

use std::io::Read;
use std::time::Duration;

use nw_protocol::launcher_api::{
    DISCORD_AUTHORIZE_URL, DISCORD_POLL_PATH, DISCORD_START_PATH, DiscordPoll, DiscordPollReply,
    DiscordStart, ErrorBody, INFO_PATH, LOGIN_PATH, LOGOUT_PATH, LauncherInfo, LauncherSession,
    NEWS_SOURCE_PATH, NewsSource, PLAY_PATH, PasswordCredentials, PlayReply, REGISTER_PATH,
};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::{StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::server::{api_host, api_host_name, api_port};

/// Time limit of one call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(15);

/// `POST` sign-up with the authenticator step ([`LoginStep`] reply). Mirrors `nw-protocol` on the
/// server's `totp1` branch; see `~/undying/reports/totp-contract.md`.
pub const V2_REGISTER_PATH: &str = "/launcher/v2/register";
/// `POST` password login with the authenticator step ([`LoginStep`] reply).
pub const V2_LOGIN_PATH: &str = "/launcher/v2/login";
/// `POST` the authenticator or recovery code ([`SecondFactorRequest`]).
pub const SECOND_FACTOR_PATH: &str = "/launcher/v2/second-factor";
/// `POST` the email of an older account without one ([`EmailRequest`]).
pub const EMAIL_PATH: &str = "/launcher/v2/email";
/// `GET` the signed client interface patch bundle; `404` when there is none.
pub const CLIENT_PATCH_PATH: &str = "/launcher/client-patch";
/// Largest client patch bundle the launcher reads.
pub const MAX_CLIENT_PATCH_BYTES: usize = 1 << 20;

/// Reply of the `v2` sign-in paths, tagged by `step`. Unknown keys are ignored (the server may
/// add some). Its `Debug` never shows tokens, the secret or recovery codes.
#[derive(Clone, PartialEq, Eq, Deserialize)]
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
        #[serde(default)]
        issuer: String,
        /// Account name shown in the app.
        #[serde(default)]
        account_name: String,
    },
    /// Send the code from the authenticator app (or a recovery code).
    SecondFactor {
        /// Token for [`SECOND_FACTOR_PATH`].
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
    /// The account has no email yet: ask for one first.
    EmailRequired {
        /// Token for [`EMAIL_PATH`].
        pending_token: String,
        /// Its expiry, Unix seconds.
        pending_expires_at: i64,
    },
}

impl std::fmt::Debug for LoginStep {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let step = match self {
            Self::EmailRequired { .. } => "EmailRequired",
            Self::Session { .. } => "Session",
            Self::Enrol { .. } => "Enrol",
            Self::SecondFactor { .. } => "SecondFactor",
            Self::Enrolled { .. } => "Enrolled",
        };
        write!(formatter, "LoginStep::{step}(..)")
    }
}

/// Body of [`SECOND_FACTOR_PATH`].
#[derive(Clone, PartialEq, Eq, Serialize)]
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

/// Body of [`EMAIL_PATH`].
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct EmailRequest {
    /// From the `email_required` step.
    pub pending_token: String,
    /// The player's email address.
    pub email: String,
}

impl std::fmt::Debug for EmailRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("EmailRequest(..)")
    }
}

/// Body of `POST /launcher/register` and `/launcher/v2/register`: the login fields plus the
/// email address. Its `Debug` never shows the password.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct RegisterRequest {
    /// Username as typed.
    pub username: String,
    /// Password; sent once, never stored.
    pub password: String,
    /// Email address as typed.
    pub email: String,
}

impl std::fmt::Debug for RegisterRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RegisterRequest(..)")
    }
}

/// A failed call.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The server could not be reached.
    #[error("server unreachable: {0}")]
    Unreachable(#[source] reqwest::Error),
    /// The server refused the call.
    #[error("{message}")]
    Server {
        /// HTTP status.
        status: u16,
        /// Error code from the body.
        code: String,
        /// Error text from the body.
        message: String,
    },
    /// The reply is not the expected JSON.
    #[error("server reply is not valid: {0}")]
    BadReply(#[source] reqwest::Error),
    /// A client patch bundle is too large or could not be read whole.
    #[error("the interface update is too large")]
    TooLarge,
    /// The server sent a login link that is not Discord's login page.
    #[error("the server sent a login link that is not Discord's login page: {0}")]
    NotDiscord(String),
}

/// The Discord login page from a server reply. Only `https://discord.com/oauth2/authorize` with a
/// query is accepted, so a server cannot make the launcher open another program or page (review
/// finding 1).
pub fn discord_login_page(authorize_url: &str) -> Result<Url, ApiError> {
    let not_discord = || ApiError::NotDiscord(authorize_url.to_owned());
    let page = Url::parse(authorize_url).map_err(|_| not_discord())?;
    let mut without_query = page.clone();
    without_query.set_query(None);
    if page.fragment().is_none() && without_query.as_str() == DISCORD_AUTHORIZE_URL {
        Ok(page)
    } else {
        Err(not_discord())
    }
}

/// The launcher API of one server.
#[derive(Debug, Clone)]
pub struct LauncherApi {
    base: String,
    client: Client,
}

impl LauncherApi {
    /// A client for the API at `base` (for example `https://login.example.org`). Needs the
    /// process crypto provider ([`crate::install_crypto_provider`]).
    pub fn new(base: String) -> Result<Self, ApiError> {
        // A redirect could send the launcher, and its token, to another host (review finding 10).
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(CALL_TIMEOUT)
            .build()
            .map_err(ApiError::Unreachable)?;
        Ok(Self { base, client })
    }

    /// The API host and port as typed, for example `login.example.org` or
    /// `login.example.org:8443`.
    pub fn host(&self) -> &str {
        api_host(&self.base)
    }

    /// The API host name without the port, for example `login.example.org`.
    pub fn host_name(&self) -> &str {
        api_host_name(&self.base)
    }

    /// The API's HTTPS port. The server answers its Amazon names on it too.
    pub fn port(&self) -> u16 {
        api_port(&self.base)
    }

    /// Server name, login mode and launch arguments.
    pub fn info(&self) -> Result<LauncherInfo, ApiError> {
        self.call(self.client.get(self.url(INFO_PATH)))
    }

    /// The server's news feed address, asked within `time_limit`. `None` when the server has no
    /// news: it names no feed, or it is an older server without the news path (`404`).
    pub fn news_source(&self, time_limit: Duration) -> Result<Option<String>, ApiError> {
        let response = self
            .client
            .get(self.url(NEWS_SOURCE_PATH))
            .timeout(time_limit)
            .send()
            .map_err(ApiError::Unreachable)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let source: NewsSource = check_status(response)?.json().map_err(ApiError::BadReply)?;
        Ok(source.news_url)
    }

    /// Makes a password account and logs in.
    pub fn register(&self, credentials: &RegisterRequest) -> Result<LauncherSession, ApiError> {
        self.call(self.client.post(self.url(REGISTER_PATH)).json(credentials))
    }

    /// Logs in with a password.
    pub fn login(&self, credentials: &PasswordCredentials) -> Result<LauncherSession, ApiError> {
        self.call(self.client.post(self.url(LOGIN_PATH)).json(credentials))
    }

    /// Sign-up with the authenticator step. `None`: an older server without the `v2` paths.
    pub fn register_v2(&self, request: &RegisterRequest) -> Result<Option<LoginStep>, ApiError> {
        self.call_v2(self.client.post(self.url(V2_REGISTER_PATH)).json(request))
    }

    /// Password login with the authenticator step. `None`: an older server without `v2`.
    pub fn login_v2(
        &self,
        credentials: &PasswordCredentials,
    ) -> Result<Option<LoginStep>, ApiError> {
        self.call_v2(self.client.post(self.url(V2_LOGIN_PATH)).json(credentials))
    }

    /// Sends the email of an older account; the reply is the next sign-in step.
    pub fn add_email(&self, request: &EmailRequest) -> Result<LoginStep, ApiError> {
        self.call(self.client.post(self.url(EMAIL_PATH)).json(request))
    }

    /// Sends the authenticator or recovery code of a pending sign-in.
    pub fn second_factor(&self, request: &SecondFactorRequest) -> Result<LoginStep, ApiError> {
        self.call(self.client.post(self.url(SECOND_FACTOR_PATH)).json(request))
    }

    /// The signed client patch bundle, asked within `time_limit`. `None` when the server has
    /// none (`404`). A bundle above [`MAX_CLIENT_PATCH_BYTES`] is refused.
    pub fn client_patch(&self, time_limit: Duration) -> Result<Option<Vec<u8>>, ApiError> {
        let response = self
            .client
            .get(self.url(CLIENT_PATCH_PATH))
            .timeout(time_limit)
            .send()
            .map_err(ApiError::Unreachable)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let mut bytes = Vec::new();
        check_status(response)?
            .take(MAX_CLIENT_PATCH_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| ApiError::TooLarge)?;
        if bytes.len() > MAX_CLIENT_PATCH_BYTES {
            return Err(ApiError::TooLarge);
        }
        Ok(Some(bytes))
    }

    /// A game session key for one client start.
    pub fn play(&self, launcher_token: &str) -> Result<PlayReply, ApiError> {
        self.call(
            self.client
                .post(self.url(PLAY_PATH))
                .bearer_auth(launcher_token),
        )
    }

    /// Ends the launcher session.
    pub fn logout(&self, launcher_token: &str) -> Result<(), ApiError> {
        let response = self
            .client
            .post(self.url(LOGOUT_PATH))
            .bearer_auth(launcher_token)
            .send()
            .map_err(ApiError::Unreachable)?;
        check_status(response).map(drop)
    }

    /// Starts a Discord login.
    pub fn discord_start(&self) -> Result<DiscordStart, ApiError> {
        self.call(self.client.post(self.url(DISCORD_START_PATH)))
    }

    /// Asks whether a Discord login finished.
    pub fn discord_poll(&self, state: &str) -> Result<DiscordPollReply, ApiError> {
        let body = DiscordPoll {
            state: state.to_owned(),
        };
        self.call(self.client.post(self.url(DISCORD_POLL_PATH)).json(&body))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn call<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T, ApiError> {
        let response = request.send().map_err(ApiError::Unreachable)?;
        check_status(response)?.json().map_err(ApiError::BadReply)
    }

    /// Like [`Self::call`], but a `404` (a server from before the `v2` paths) gives `None`.
    fn call_v2<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<Option<T>, ApiError> {
        let response = request.send().map_err(ApiError::Unreachable)?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        check_status(response)?
            .json()
            .map(Some)
            .map_err(ApiError::BadReply)
    }
}

fn check_status(
    response: reqwest::blocking::Response,
) -> Result<reqwest::blocking::Response, ApiError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    // A proxy in front of the server may answer with a page instead of the JSON error body.
    let text = response.text().unwrap_or_default();
    let body = serde_json::from_str::<ErrorBody>(&text).unwrap_or_else(|_| ErrorBody {
        code: format!("http_{}", status.as_u16()),
        message: format!("The server answered {status}."),
    });
    Err(ApiError::Server {
        status: status.as_u16(),
        code: body.code,
        message: body.message,
    })
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::Redirect;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use nw_protocol::aws_mirror::{AwsMirror, CLIENT_PING_PORT};
    use nw_protocol::launcher_api::{AuthMode, DISCORD_AUTHORIZE_URL};

    use super::*;
    use crate::test_server::serve;

    const TOKEN: &str = "launcher-token";
    const KEY: &str = "game-session-key";
    const EXPIRES_AT: i64 = 1_760_400_000;
    /// Route that the redirect test sends the launcher to.
    const ELSEWHERE_PATH: &str = "/launcher/elsewhere";

    fn session() -> LauncherSession {
        LauncherSession {
            launcher_token: TOKEN.to_owned(),
            expires_at: EXPIRES_AT,
        }
    }

    fn fake_info() -> Json<LauncherInfo> {
        Json(LauncherInfo {
            server_name: "Fake".to_owned(),
            auth_mode: AuthMode::Password,
            allow_registration: true,
            launch_arguments: Vec::new(),
            aws_mirror: AwsMirror {
                hosts: Vec::new(),
                certificate_pem: String::new(),
                ping_port: CLIENT_PING_PORT,
            },
        })
    }

    /// A fake launcher API; returns its base URL.
    fn fake_server() -> String {
        serve(
            Router::new()
                .route(INFO_PATH, get(|| async { fake_info() }))
                .route(LOGIN_PATH, post(|| async { Json(session()) }))
                .route(
                    PLAY_PATH,
                    post(|headers: HeaderMap| async move {
                        let bearer = format!("Bearer {TOKEN}");
                        if headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            == Some(bearer.as_str())
                        {
                            Ok(Json(PlayReply {
                                game_session_key: KEY.to_owned(),
                            }))
                        } else {
                            Err((
                                StatusCode::UNAUTHORIZED,
                                Json(ErrorBody {
                                    code: "no_session".to_owned(),
                                    message: "log in again".to_owned(),
                                }),
                            ))
                        }
                    }),
                ),
        )
    }

    #[test]
    fn calls_parse_replies_and_errors() {
        crate::install_crypto_provider();
        let api = LauncherApi::new(fake_server()).expect("client");
        assert_eq!(api.info().expect("info").server_name, "Fake");
        let credentials = PasswordCredentials {
            username: "ada".to_owned(),
            password: "password-ok".to_owned(),
        };
        assert_eq!(api.login(&credentials).expect("login"), session());
        assert_eq!(api.play(TOKEN).expect("play").game_session_key, KEY);
        match api.play("other") {
            Err(ApiError::Server { status, code, .. }) => {
                assert_eq!((status, code.as_str()), (401, "no_session"));
            }
            other => panic!("expected a server error, got {other:?}"),
        }
    }

    #[test]
    fn register_sends_the_email_address() {
        crate::install_crypto_provider();
        let base = serve(Router::new().route(
            REGISTER_PATH,
            post(|Json(body): Json<serde_json::Value>| async move {
                if body["email"] == "ada@example.org" && body["username"] == "ada" {
                    Ok(Json(session()))
                } else {
                    Err((
                        StatusCode::BAD_REQUEST,
                        Json(ErrorBody {
                            code: "invalid_email".to_owned(),
                            message: "bad".to_owned(),
                        }),
                    ))
                }
            }),
        ));
        let api = LauncherApi::new(base).expect("client");
        let mut request = RegisterRequest {
            username: "ada".to_owned(),
            password: "password-ok".to_owned(),
            email: "ada@example.org".to_owned(),
        };
        assert_eq!(api.register(&request).expect("register"), session());
        request.email = "nope".to_owned();
        match api.register(&request) {
            Err(ApiError::Server { code, .. }) => assert_eq!(code, "invalid_email"),
            other => panic!("expected invalid_email, got {other:?}"),
        }
    }

    #[test]
    fn the_news_source_is_read_and_an_older_server_has_none() {
        crate::install_crypto_provider();
        const FEED: &str = "https://example.org/api/news?target=launcher";
        let with_feed = serve(Router::new().route(
            NEWS_SOURCE_PATH,
            get(|| async {
                Json(NewsSource {
                    news_url: Some(FEED.to_owned()),
                })
            }),
        ));
        let api = LauncherApi::new(with_feed).expect("client");
        assert_eq!(
            api.news_source(CALL_TIMEOUT).expect("source").as_deref(),
            Some(FEED)
        );
        let without_feed = serve(Router::new().route(
            NEWS_SOURCE_PATH,
            get(|| async { Json(NewsSource { news_url: None }) }),
        ));
        let api = LauncherApi::new(without_feed).expect("client");
        assert_eq!(api.news_source(CALL_TIMEOUT).expect("source"), None);
        let older = LauncherApi::new(fake_server()).expect("client");
        assert_eq!(older.news_source(CALL_TIMEOUT).expect("source"), None);
    }

    #[test]
    fn redirects_are_not_followed() {
        crate::install_crypto_provider();
        let base = serve(
            Router::new()
                .route(
                    INFO_PATH,
                    get(|| async { Redirect::temporary(ELSEWHERE_PATH) }),
                )
                .route(ELSEWHERE_PATH, get(|| async { fake_info() })),
        );
        let api = LauncherApi::new(base).expect("client");
        assert!(api.info().is_err());
    }

    #[test]
    fn only_discord_login_pages_are_opened() {
        let good = format!("{DISCORD_AUTHORIZE_URL}?response_type=code&state=abc");
        assert_eq!(discord_login_page(&good).expect("discord").as_str(), good);
        for bad in [
            r"\\host\share\x.exe",
            "file:///C:/Windows/System32/calc.exe",
            "http://discord.com/oauth2/authorize?state=abc",
            "https://discord.com.example.org/oauth2/authorize",
            "https://user@discord.com/oauth2/authorize",
            "https://discord.com:8443/oauth2/authorize",
            "https://discord.com/oauth2/authorize/../../evil",
            "https://discord.com/oauth2/authorize#fragment",
        ] {
            assert!(
                matches!(discord_login_page(bad), Err(ApiError::NotDiscord(_))),
                "{bad}"
            );
        }
    }

    /// The `LoginStep` examples of `totp-contract.md`, word for word.
    const CONTRACT_STEPS: [&str; 4] = [
        r#"{"step":"session","launcher_token":"...","expires_at":1760400000}"#,
        r#"{"step":"enrol","pending_token":"p_...","pending_expires_at":1760400300,
 "secret":"JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP",
 "otpauth_uri":"otpauth://totp/Project%20Undying:ada?secret=...&issuer=Project%20Undying&algorithm=SHA1&digits=6&period=30",
 "issuer":"Project Undying","account_name":"ada","digits":6,"period":30}"#,
        r#"{"step":"second_factor","pending_token":"p_...","pending_expires_at":1760400300}"#,
        r#"{"step":"enrolled","launcher_token":"...","expires_at":1760400000,
 "recovery_codes":["abcde-fghij", "... 10 in all"]}"#,
    ];

    #[test]
    fn the_contract_steps_parse_and_debug_shows_no_secret() {
        let steps: Vec<LoginStep> = CONTRACT_STEPS
            .iter()
            .map(|text| serde_json::from_str(text).expect(text))
            .collect();
        assert!(matches!(
            steps[0],
            LoginStep::Session {
                expires_at: 1_760_400_000,
                ..
            }
        ));
        match &steps[1] {
            LoginStep::Enrol {
                secret,
                account_name,
                ..
            } => assert_eq!((secret.len(), account_name.as_str()), (32, "ada")),
            other => panic!("{other:?}"),
        }
        assert!(matches!(steps[2], LoginStep::SecondFactor { .. }));
        assert!(
            matches!(&steps[3], LoginStep::Enrolled { recovery_codes, .. } if recovery_codes.len() == 2)
        );
        assert_eq!(format!("{:?}", steps[1]), "LoginStep::Enrol(..)");
        let later = r#"{"step":"session","launcher_token":"t","expires_at":1,"new_key":true}"#;
        assert!(serde_json::from_str::<LoginStep>(later).is_ok(), "lenient");
        let email_step =
            r#"{"step":"email_required","pending_token":"e_...","pending_expires_at":1760400300}"#;
        assert!(matches!(
            serde_json::from_str::<LoginStep>(email_step).expect("email_required"),
            LoginStep::EmailRequired { ref pending_token, pending_expires_at: 1_760_400_300 } if pending_token == "e_..."
        ));
        let email = EmailRequest {
            pending_token: "e_...".to_owned(),
            email: "ada@example.org".to_owned(),
        };
        assert_eq!(
            serde_json::to_string(&email).expect("json"),
            r#"{"pending_token":"e_...","email":"ada@example.org"}"#
        );
        assert_eq!(format!("{email:?}"), "EmailRequest(..)");
        let request = SecondFactorRequest {
            pending_token: "p_x".to_owned(),
            code: "123456".to_owned(),
        };
        assert_eq!(
            serde_json::to_string(&request).expect("json"),
            r#"{"pending_token":"p_x","code":"123456"}"#
        );
        assert_eq!(format!("{request:?}"), "SecondFactorRequest(..)");
        let register = RegisterRequest {
            username: "ada".to_owned(),
            password: "hunter22".to_owned(),
            email: "a@b.org".to_owned(),
        };
        assert!(!format!("{register:?}").contains("hunter22"));
    }

    #[test]
    fn v2_paths_of_an_older_server_give_none_and_odd_errors_keep_the_status() {
        crate::install_crypto_provider();
        let base = serve(Router::new().route(
            V2_REGISTER_PATH,
            post(|| async { (StatusCode::BAD_GATEWAY, "<html>proxy</html>") }),
        ));
        let api = LauncherApi::new(base).expect("client");
        let credentials = PasswordCredentials {
            username: "ada".to_owned(),
            password: "password-ok".to_owned(),
        };
        assert_eq!(api.login_v2(&credentials).expect("404 is none"), None);
        let request = RegisterRequest {
            username: "ada".to_owned(),
            password: "password-ok".to_owned(),
            email: "ada@example.org".to_owned(),
        };
        match api.register_v2(&request) {
            Err(ApiError::Server { status, code, .. }) => {
                assert_eq!((status, code.as_str()), (502, "http_502"));
            }
            other => panic!("expected a server error, got {other:?}"),
        }
    }

    #[test]
    fn the_client_patch_is_read_with_a_size_limit() {
        crate::install_crypto_provider();
        let none = LauncherApi::new(serve(Router::new())).expect("client");
        assert_eq!(none.client_patch(CALL_TIMEOUT).expect("404"), None);
        let small = LauncherApi::new(serve(Router::new().route(
            CLIENT_PATCH_PATH,
            get(|| async { "{\"format\":\"undying-client-patch/1\"}" }),
        )))
        .expect("client");
        assert!(small.client_patch(CALL_TIMEOUT).expect("ok").is_some());
        let big = LauncherApi::new(serve(Router::new().route(
            CLIENT_PATCH_PATH,
            get(|| async { vec![b'x'; MAX_CLIENT_PATCH_BYTES + 1] }),
        )))
        .expect("client");
        assert!(matches!(
            big.client_patch(CALL_TIMEOUT),
            Err(ApiError::TooLarge)
        ));
    }

    #[test]
    fn unreachable_server_is_reported() {
        crate::install_crypto_provider();
        let api = LauncherApi::new("http://127.0.0.1:9".to_owned()).expect("client");
        assert!(matches!(api.info(), Err(ApiError::Unreachable(_))));
    }
}
