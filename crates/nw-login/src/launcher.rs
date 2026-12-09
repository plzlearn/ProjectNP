// SPDX-License-Identifier: AGPL-3.0-or-later
//! The launcher API on `login.<domain>` (M2 spec sections 5 and 6).

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use nw_db::Account;
use nw_protocol::aws_mirror::AwsMirror;
use nw_protocol::launcher_api::{
    AuthMode, CLIENT_PATCH_PATH, DISCORD_POLL_PATH, MAX_CLIENT_PATCH_BYTES, DISCORD_START_PATH, DiscordPoll, DiscordPollReply, DiscordStart,
    EMAIL_PATH, EmailRequest, INFO_PATH, LOGIN_PATH, LOGOUT_PATH, LauncherInfo, LauncherSession,
    LoginStep, NEWS_SOURCE_PATH, NewsSource, PLAY_PATH, PasswordCredentials, PlayReply,
    REGISTER_PATH, RegisterRequest, SECOND_FACTOR_PATH, SecondFactorRequest, V2_LOGIN_PATH,
    V2_REGISTER_PATH,
};
use serde::Deserialize;

use crate::config::{AuthConfig, EdgeConfig, SecondFactorMode};
use crate::discord::{DISCORD_CALLBACK_PATH, DiscordApi, authorize_url, login_scope};
use crate::error::{ApiError, parse_json};
use crate::keys::{is_launcher_token, new_game_session_key, new_random_token, token_hash};
use crate::names::{check_password, normalize_username, password_is_strong};
use crate::password::PasswordHasher;
use crate::pii::{PII_KEY_ENV, PiiKey, PiiKind, Sealed, normalize_email};
use crate::store::{
    AccountStore, DiscordAttempt, DiscordStateStore, GameSessionStore, RateLimiter,
};
use crate::totp::{
    CodeInput, DIGITS, ISSUER, PERIOD_SECONDS, new_recovery_codes, new_secret, otpauth_uri,
    read_code, recovery_hash, secret_from_text, secret_text, verify,
};
use nw_common::time::unix_seconds;
use nw_db::{BanKind, PendingPurpose};
use uuid::Uuid;

/// Lifetime of a launcher session: 30 days.
pub const LAUNCHER_SESSION_SECONDS: i64 = 30 * 24 * 60 * 60;
/// Time to use a new game session key.
pub const GAME_SESSION_CLAIM_SECONDS: u64 = 600;
/// Lifetime of a Discord login attempt.
pub const DISCORD_LOGIN_SECONDS: u64 = 300;

const BEARER_PREFIX: &str = "Bearer ";
const LOGIN_IP_LIMIT_PREFIX: &str = "login-ip:";
const LOGIN_USER_LIMIT_PREFIX: &str = "login-user:";
const REGISTER_IP_LIMIT_PREFIX: &str = "register-ip:";
const DISCORD_START_IP_LIMIT_PREFIX: &str = "discord-start-ip:";
const CALLBACK_DONE: &str = "Login finished. Return to the launcher.";
const CALLBACK_EXPIRED: &str = "This login expired. Start again in the launcher.";
const CALLBACK_FAILED: &str = "Discord login failed. Start again in the launcher.";
const CALLBACK_BANNED: &str = "This account is banned.";
const CALLBACK_NOT_MEMBER: &str =
    "Join this server's Discord first, then start again in the launcher.";
const CALLBACK_NOT_ALLOWED: &str =
    "This Discord account may not log in to this server. Ask the server staff to add it.";

/// Everything the launcher routes need.
#[derive(Clone)]
pub struct LauncherState<A, G, R, D, X> {
    /// Server configuration.
    pub config: Arc<EdgeConfig>,
    /// Accounts and launcher sessions.
    pub accounts: A,
    /// Game session keys.
    pub game_sessions: G,
    /// Rate-limit counters.
    pub limits: R,
    /// Discord login attempts.
    pub discord_states: D,
    /// Discord API; `None` in password mode.
    pub discord: Option<X>,
    /// Argon2id worker pool.
    pub hasher: PasswordHasher,
    /// The certificate this server shows for the `[aws_mirror]` hosts, as PEM.
    pub aws_mirror_certificate_pem: Arc<str>,
    /// Undying: key of emails and addresses at rest; `None`: sign-up refused, addresses not
    /// recorded or checked.
    pub pii: Option<PiiKey>,
}

/// The launcher routes.
pub fn launcher_router<A, G, R, D, X>(state: LauncherState<A, G, R, D, X>) -> Router
where
    A: AccountStore,
    G: GameSessionStore,
    R: RateLimiter,
    D: DiscordStateStore,
    X: DiscordApi,
{
    Router::new()
        .route(INFO_PATH, get(info::<A, G, R, D, X>))
        .route(NEWS_SOURCE_PATH, get(news_source::<A, G, R, D, X>))
        .route(CLIENT_PATCH_PATH, get(client_patch::<A, G, R, D, X>))
        .route(REGISTER_PATH, post(register::<A, G, R, D, X>))
        .route(LOGIN_PATH, post(login::<A, G, R, D, X>))
        .route(V2_REGISTER_PATH, post(v2_register::<A, G, R, D, X>))
        .route(V2_LOGIN_PATH, post(v2_login::<A, G, R, D, X>))
        .route(SECOND_FACTOR_PATH, post(v2_second_factor::<A, G, R, D, X>))
        .route(EMAIL_PATH, post(v2_email::<A, G, R, D, X>))
        .route(PLAY_PATH, post(play::<A, G, R, D, X>))
        .route(LOGOUT_PATH, post(logout::<A, G, R, D, X>))
        .route(DISCORD_START_PATH, post(discord_start::<A, G, R, D, X>))
        .route(
            DISCORD_CALLBACK_PATH,
            get(discord_callback::<A, G, R, D, X>),
        )
        .route(DISCORD_POLL_PATH, post(discord_poll::<A, G, R, D, X>))
        .with_state(state)
}

fn require_mode<A, G, R, D, X>(
    state: &LauncherState<A, G, R, D, X>,
    mode: AuthMode,
) -> Result<(), ApiError> {
    if state.config.auth.mode == mode {
        Ok(())
    } else {
        Err(ApiError::WrongMode)
    }
}

fn bearer_token(headers: &HeaderMap) -> Result<&str, ApiError> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix(BEARER_PREFIX))
        .filter(|token| is_launcher_token(token))
        .ok_or(ApiError::NoSession)
}

/// IPv6 segments that name one network block (/64); one home or server usually has a whole block.
const IPV6_NETWORK_SEGMENTS: usize = 4;
/// Prefix length written after an IPv6 block in a limit key.
const IPV6_BLOCK_SUFFIX: &str = "/64";

/// The address a per-IP limit counts: the IPv4 address, or the /64 block of an IPv6 address, so a
/// client cannot get around the limit by changing the low bits of its IPv6 address.
fn limit_address(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let mut segments = v6.segments();
                segments
                    .iter_mut()
                    .skip(IPV6_NETWORK_SEGMENTS)
                    .for_each(|segment| *segment = 0);
                format!("{}{IPV6_BLOCK_SUFFIX}", Ipv6Addr::from(segments))
            }
        },
    }
}

/// Counts one attempt on `key` and refuses it when the count goes above the login limit.
async fn reserve_attempt<R: RateLimiter>(
    limits: &R,
    auth: &AuthConfig,
    key: &str,
) -> Result<(), ApiError> {
    let attempts = limits
        .increment(key, auth.login_fail_window_seconds)
        .await?;
    if attempts > u64::from(auth.login_fail_limit) {
        Err(ApiError::RateLimited)
    } else {
        Ok(())
    }
}

/// Undying: seals the client address and refuses it when it has an active IP ban.
async fn check_ip<A: AccountStore>(
    accounts: &A,
    pii: &PiiKey,
    ip: IpAddr,
) -> Result<Sealed, ApiError> {
    let sealed = pii.seal_ip(ip).map_err(|_| ApiError::Unavailable)?;
    if accounts
        .value_ban(BanKind::Ip, sealed.hash)
        .await?
        .is_some()
    {
        return Err(ApiError::Banned);
    }
    Ok(sealed)
}

/// Undying: stores the address of a sign-up or login; a failure is logged, not shown.
async fn record_ip<A: AccountStore>(accounts: &A, account: Uuid, ip: &Sealed) {
    if let Err(error) = accounts.record_ip(account, ip).await {
        tracing::warn!(error = %error, "login address not recorded");
    }
}

/// Starts a launcher session for an account that may log in.
async fn new_launcher_session<A: AccountStore>(
    accounts: &A,
    account: &Account,
) -> Result<LauncherSession, ApiError> {
    if account.banned {
        return Err(ApiError::Banned);
    }
    let token = new_random_token().map_err(|_| ApiError::Unavailable)?;
    let expires_at = unix_seconds() + LAUNCHER_SESSION_SECONDS;
    accounts
        .create_launcher_session(token_hash(&token), account.id, expires_at)
        .await?;
    Ok(LauncherSession {
        launcher_token: token,
        expires_at,
    })
}

async fn info<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
) -> Json<LauncherInfo> {
    let config = &state.config;
    Json(LauncherInfo {
        server_name: config.server_name.clone(),
        auth_mode: config.auth.mode,
        allow_registration: config.auth.allow_registration,
        launch_arguments: config.launch_arguments(),
        aws_mirror: AwsMirror {
            hosts: config.aws_mirror.hosts.clone(),
            certificate_pem: state.aws_mirror_certificate_pem.to_string(),
            ping_port: config.public_ping_port,
        },
    })
}

/// `GET /launcher/news-source`: the website's launcher feed, or none without `[website]`.
async fn news_source<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
) -> Json<NewsSource> {
    Json(NewsSource {
        news_url: state
            .config
            .website
            .as_ref()
            .map(crate::config::WebsiteConfig::launcher_news_url),
    })
}

/// Undying: `GET /launcher/client-patch`: the signed interface bundle of `[launcher]
/// client_patch`, read on each request so a new bundle needs no restart. None, missing or too
/// large: `404`. The launcher checks the signature, so the file is served as it is.
async fn client_patch<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
) -> axum::response::Response {
    let Some(path) = state.config.launcher.client_patch.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(path).await {
        Ok(bytes) if bytes.len() <= MAX_CLIENT_PATCH_BYTES => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            bytes,
        )
            .into_response(),
        Ok(bytes) => {
            tracing::warn!(bytes = bytes.len(), "client patch bundle too large; not served");
            StatusCode::NOT_FOUND.into_response()
        }
        Err(error) => {
            tracing::warn!(error = %error, "client patch bundle not readable; not served");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

async fn register<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Json<LauncherSession>, ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    refuse_old_path(&state)?;
    let (account, _) = register_account(&state, peer, &body).await?;
    Ok(Json(new_launcher_session(&state.accounts, &account).await?))
}

/// The checks and insert of a password sign-up; records the address.
async fn register_account<A, G, R, D, X>(
    state: &LauncherState<A, G, R, D, X>,
    peer: SocketAddr,
    body: &Bytes,
) -> Result<(Account, Option<Sealed>), ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    require_mode(state, AuthMode::Password)?;
    if !state.config.auth.allow_registration {
        return Err(ApiError::RegistrationClosed);
    }
    reserve_attempt(
        &state.limits,
        &state.config.auth,
        &format!("{REGISTER_IP_LIMIT_PREFIX}{}", limit_address(peer.ip())),
    )
    .await?;
    let request: RegisterRequest = parse_json(body)?;
    let username = normalize_username(&request.username)?;
    let email = normalize_email(&request.email).map_err(|_| ApiError::InvalidEmail)?;
    check_password(&request.password)?;
    if !password_is_strong(&request.password, &username) {
        return Err(ApiError::WeakPassword);
    }
    let Some(pii) = state.pii.as_ref() else {
        tracing::error!("sign-up refused: {PII_KEY_ENV} is not set");
        return Err(ApiError::Unavailable);
    };
    let ip = check_ip(&state.accounts, pii, peer.ip()).await?;
    let email = pii
        .seal(PiiKind::Email, &email)
        .map_err(|_| ApiError::Unavailable)?;
    if state
        .accounts
        .value_ban(BanKind::Email, email.hash)
        .await?
        .is_some()
    {
        return Err(ApiError::Banned);
    }
    let hash = state
        .hasher
        .hash(request.password)
        .await
        .map_err(|_| ApiError::Unavailable)?;
    let account = state
        .accounts
        .create_password_account_with_email(&username, &hash, &email)
        .await?;
    record_ip(&state.accounts, account.id, &ip).await;
    Ok((account, Some(ip)))
}

async fn login<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Json<LauncherSession>, ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    refuse_old_path(&state)?;
    let (account, _) = password_step(&state, peer, &body).await?;
    Ok(Json(new_launcher_session(&state.accounts, &account).await?))
}

/// The password check of a login; records the address of a right password.
async fn password_step<A, G, R, D, X>(
    state: &LauncherState<A, G, R, D, X>,
    peer: SocketAddr,
    body: &Bytes,
) -> Result<(Account, Option<Sealed>), ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    require_mode(state, AuthMode::Password)?;
    let credentials: PasswordCredentials = parse_json(body)?;
    let username = normalize_username(&credentials.username).ok();
    let ip_key = format!("{LOGIN_IP_LIMIT_PREFIX}{}", limit_address(peer.ip()));
    let user_key = username
        .as_ref()
        .map(|name| format!("{LOGIN_USER_LIMIT_PREFIX}{name}"));
    // Every attempt is counted before the hash, so parallel requests cannot pass the limit
    // (review finding 2). A correct password takes its attempt back.
    // Undying (T383): the per-IP limit is the hard gate before the hash. The per-username limit
    // is not: others could use it to lock the owner out. Over it, the password is still
    // verified; a correct one logs in and a wrong one gets the same `rate_limited` as before.
    // An unknown username runs the dummy hash and is counted alike, so neither the answer nor
    // the time shows whether the account exists.
    reserve_attempt(&state.limits, &state.config.auth, &ip_key).await?;
    let ip = match &state.pii {
        Some(pii) => Some(check_ip(&state.accounts, pii, peer.ip()).await?),
        None => None,
    };
    let user_over_limit = match &user_key {
        Some(key) => match reserve_attempt(&state.limits, &state.config.auth, key).await {
            Ok(()) => false,
            Err(ApiError::RateLimited) => true,
            Err(error) => return Err(error),
        },
        None => false,
    };
    let limit_keys: Vec<&String> = std::iter::once(&ip_key).chain(&user_key).collect();
    let stored = match &username {
        Some(name) => state.accounts.password_login(name).await?,
        None => None,
    };
    let (account, hash) = match stored {
        Some((account, hash)) => (Some(account), Some(hash)),
        None => (None, None),
    };
    let matches = state
        .hasher
        .verify(credentials.password, hash)
        .await
        .map_err(|_| ApiError::Unavailable)?;
    match account {
        Some(account) if matches => {
            for key in limit_keys {
                state.limits.release(key).await?;
            }
            if account.banned {
                return Err(ApiError::Banned);
            }
            if let Some(ip) = &ip {
                record_ip(&state.accounts, account.id, ip).await;
            }
            Ok((account, ip))
        }
        _ if user_over_limit => Err(ApiError::RateLimited),
        _ => Err(ApiError::InvalidCredentials),
    }
}

/// Undying: lifetime of a pending sign-in (password done, code not yet).
pub const PENDING_LOGIN_SECONDS: i64 = 300;
const PENDING_PREFIX: &str = "p_";
/// Undying: pending tokens of the email step.
const EMAIL_PENDING_PREFIX: &str = "e_";
const SECOND_FACTOR_IP_LIMIT_PREFIX: &str = "second-factor-ip:";
const SECONDS_PER_MINUTE: i64 = 60;

/// Undying: the old paths stop when the server needs the second step.
fn refuse_old_path<A, G, R, D, X>(state: &LauncherState<A, G, R, D, X>) -> Result<(), ApiError> {
    if state.config.launcher.second_factor == SecondFactorMode::Required {
        Err(ApiError::UpdateLauncher)
    } else {
        Ok(())
    }
}

fn locked(until_unix: i64) -> ApiError {
    let minutes =
        ((until_unix - unix_seconds()).max(1) + SECONDS_PER_MINUTE - 1) / SECONDS_PER_MINUTE;
    ApiError::SecondFactorLocked {
        minutes: u64::try_from(minutes).unwrap_or(1),
    }
}

fn session_step(session: LauncherSession) -> LoginStep {
    LoginStep::Session {
        launcher_token: session.launcher_token,
        expires_at: session.expires_at,
    }
}

/// Undying: what follows a right password: a session (second step off), an enrolment, or the
/// code step.
async fn after_password<A: AccountStore, G, R, D, X>(
    state: &LauncherState<A, G, R, D, X>,
    account: &Account,
    ip: Option<&Sealed>,
) -> Result<LoginStep, ApiError> {
    // Undying: accounts from before sign-up asked for an email give one first.
    if let (Some(_), Some(ip)) = (state.pii.as_ref(), ip)
        && !state.accounts.account_has_email(account.id).await?
    {
        if account.banned {
            return Err(ApiError::Banned);
        }
        let random = new_random_token().map_err(|_| ApiError::Unavailable)?;
        let pending_token = format!("{EMAIL_PENDING_PREFIX}{random}");
        let pending_expires_at = unix_seconds() + PENDING_LOGIN_SECONDS;
        state
            .accounts
            .create_pending_login(
                token_hash(&pending_token),
                account.id,
                ip.hash,
                PendingPurpose::Login,
                pending_expires_at,
            )
            .await?;
        return Ok(LoginStep::EmailRequired {
            pending_token,
            pending_expires_at,
        });
    }
    if state.config.launcher.second_factor == SecondFactorMode::Off {
        return Ok(session_step(
            new_launcher_session(&state.accounts, account).await?,
        ));
    }
    if account.banned {
        return Err(ApiError::Banned);
    }
    let (Some(pii), Some(ip)) = (state.pii.as_ref(), ip) else {
        tracing::error!("second step refused: {PII_KEY_ENV} is not set");
        return Err(ApiError::Unavailable);
    };
    let factor = state
        .accounts
        .second_factor(account.id)
        .await?
        .ok_or(ApiError::Unavailable)?;
    if let Some(until) = factor.locked_until_unix {
        return Err(locked(until));
    }
    let random = new_random_token().map_err(|_| ApiError::Unavailable)?;
    let pending_token = format!("{PENDING_PREFIX}{random}");
    let pending_expires_at = unix_seconds() + PENDING_LOGIN_SECONDS;
    let purpose = if factor.confirmed() {
        PendingPurpose::Login
    } else {
        PendingPurpose::Enrol
    };
    let enrol = if purpose == PendingPurpose::Enrol {
        let secret = new_secret().map_err(|_| ApiError::Unavailable)?;
        let text = secret_text(&secret);
        let sealed = pii
            .seal(PiiKind::TotpSecret, &text)
            .map_err(|_| ApiError::Unavailable)?;
        state
            .accounts
            .set_enrol_secret(account.id, &sealed.enc)
            .await?;
        Some(text)
    } else {
        None
    };
    state
        .accounts
        .create_pending_login(
            token_hash(&pending_token),
            account.id,
            ip.hash,
            purpose,
            pending_expires_at,
        )
        .await?;
    Ok(match enrol {
        Some(secret) => LoginStep::Enrol {
            otpauth_uri: otpauth_uri(&account.display_name, &secret).to_string(),
            secret: secret.to_string(),
            pending_token,
            pending_expires_at,
            issuer: ISSUER.to_owned(),
            account_name: account.display_name.clone(),
            digits: DIGITS,
            period: PERIOD_SECONDS,
        },
        None => LoginStep::SecondFactor {
            pending_token,
            pending_expires_at,
        },
    })
}

/// Undying: `POST /launcher/v2/register`.
async fn v2_register<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Json<LoginStep>, ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    let (account, ip) = register_account(&state, peer, &body).await?;
    Ok(Json(after_password(&state, &account, ip.as_ref()).await?))
}

/// Undying: `POST /launcher/v2/login`.
async fn v2_login<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Json<LoginStep>, ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    let (account, ip) = password_step(&state, peer, &body).await?;
    Ok(Json(after_password(&state, &account, ip.as_ref()).await?))
}

/// Undying: checks the typed code. `Ok(None)`: wrong; `Ok(Some(codes))`: right, with the new
/// recovery codes after an enrolment.
async fn check_code<A: AccountStore>(
    accounts: &A,
    pii: &PiiKey,
    account: Uuid,
    purpose: PendingPurpose,
    factor: &nw_db::SecondFactorRow,
    code: &str,
) -> Result<Option<Option<Vec<String>>>, ApiError> {
    let secret = factor
        .secret_enc
        .as_deref()
        .and_then(|enc| pii.open(PiiKind::TotpSecret, enc).ok())
        .and_then(|text| secret_from_text(&text))
        .ok_or(ApiError::PendingExpired)?;
    let now = unix_seconds();
    match (purpose, read_code(code)) {
        (PendingPurpose::Enrol, Some(CodeInput::Totp(code))) => {
            let Some(step) = verify(&secret, &code, now, None) else {
                return Ok(None);
            };
            let codes = new_recovery_codes().map_err(|_| ApiError::Unavailable)?;
            let hashes: Vec<[u8; 32]> = codes
                .iter()
                .map(|code| recovery_hash(pii, account, &code.replace('-', "")))
                .collect();
            Ok(accounts
                .confirm_totp(account, step, &hashes)
                .await?
                .then(|| codes.iter().map(|code| code.to_string()).collect()))
            .map(|done: Option<Vec<String>>| done.map(Some))
        }
        (PendingPurpose::Login, Some(CodeInput::Totp(code))) if factor.confirmed() => {
            match verify(&secret, &code, now, factor.last_step) {
                Some(step) if accounts.accept_totp_step(account, step).await? => Ok(Some(None)),
                _ => Ok(None),
            }
        }
        (PendingPurpose::Login, Some(CodeInput::Recovery(code))) if factor.confirmed() => {
            if accounts
                .use_recovery_code(account, recovery_hash(pii, account, &code))
                .await?
            {
                accounts
                    .security_event(account, "recovery_code_used", None)
                    .await?;
                Ok(Some(None))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

/// Undying: `POST /launcher/v2/email`: the email of an account that has none, then the next
/// step as after the password.
async fn v2_email<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Json<LoginStep>, ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    require_mode(&state, AuthMode::Password)?;
    reserve_attempt(
        &state.limits,
        &state.config.auth,
        &format!("{REGISTER_IP_LIMIT_PREFIX}{}", limit_address(peer.ip())),
    )
    .await?;
    let request: EmailRequest = parse_json(&body)?;
    let Some(pii) = state.pii.as_ref() else {
        return Err(ApiError::Unavailable);
    };
    if !request.pending_token.starts_with(EMAIL_PENDING_PREFIX) {
        return Err(ApiError::PendingExpired);
    }
    let pending_hash = token_hash(&request.pending_token);
    let pending = state
        .accounts
        .pending_login(pending_hash)
        .await?
        .ok_or(ApiError::PendingExpired)?;
    let ip = check_ip(&state.accounts, pii, peer.ip()).await?;
    if pending.ip_hash != ip.hash {
        return Err(ApiError::PendingExpired);
    }
    let email = normalize_email(&request.email).map_err(|_| ApiError::InvalidEmail)?;
    let email = pii
        .seal(PiiKind::Email, &email)
        .map_err(|_| ApiError::Unavailable)?;
    if state
        .accounts
        .value_ban(BanKind::Email, email.hash)
        .await?
        .is_some()
    {
        return Err(ApiError::Banned);
    }
    let account = state
        .accounts
        .account(pending.account_id)
        .await?
        .ok_or(ApiError::PendingExpired)?;
    if account.banned {
        return Err(ApiError::Banned);
    }
    if !state.accounts.add_account_email(account.id, &email).await? {
        return Err(ApiError::PendingExpired);
    }
    if !state.accounts.take_pending_login(pending_hash).await? {
        return Err(ApiError::PendingExpired);
    }
    record_ip(&state.accounts, account.id, &ip).await;
    state
        .accounts
        .security_event(account.id, "email_added", Some(&ip))
        .await?;
    Ok(Json(after_password(&state, &account, Some(&ip)).await?))
}

/// Undying: `POST /launcher/v2/second-factor`.
async fn v2_second_factor<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Json<LoginStep>, ApiError>
where
    A: AccountStore,
    R: RateLimiter,
{
    require_mode(&state, AuthMode::Password)?;
    let limit_key = format!(
        "{SECOND_FACTOR_IP_LIMIT_PREFIX}{}",
        limit_address(peer.ip())
    );
    reserve_attempt(&state.limits, &state.config.auth, &limit_key).await?;
    let request: SecondFactorRequest = parse_json(&body)?;
    let Some(pii) = state.pii.as_ref() else {
        return Err(ApiError::Unavailable);
    };
    if !request.pending_token.starts_with(PENDING_PREFIX) {
        return Err(ApiError::PendingExpired);
    }
    let pending_hash = token_hash(&request.pending_token);
    let pending = state
        .accounts
        .pending_login(pending_hash)
        .await?
        .ok_or(ApiError::PendingExpired)?;
    let ip = pii.seal_ip(peer.ip()).map_err(|_| ApiError::Unavailable)?;
    if pending.ip_hash != ip.hash {
        return Err(ApiError::PendingExpired);
    }
    let account = state
        .accounts
        .account(pending.account_id)
        .await?
        .ok_or(ApiError::PendingExpired)?;
    if account.banned {
        return Err(ApiError::Banned);
    }
    let factor = state
        .accounts
        .second_factor(account.id)
        .await?
        .ok_or(ApiError::PendingExpired)?;
    if let Some(until) = factor.locked_until_unix {
        return Err(locked(until));
    }
    let checked = check_code(
        &state.accounts,
        pii,
        account.id,
        pending.purpose,
        &factor,
        &request.code,
    )
    .await?;
    let Some(recovery_codes) = checked else {
        let launcher = &state.config.launcher;
        if let Some(until) = state
            .accounts
            .second_factor_failure(
                account.id,
                launcher.second_factor_max_failures.max(1),
                launcher.second_factor_lockout_seconds,
            )
            .await?
        {
            state
                .accounts
                .security_event(account.id, "second_factor_lockout", Some(&ip))
                .await?;
            return Err(locked(until));
        }
        return Err(ApiError::InvalidCode);
    };
    if !state.accounts.take_pending_login(pending_hash).await? {
        return Err(ApiError::PendingExpired);
    }
    state.limits.release(&limit_key).await?;
    let session = new_launcher_session(&state.accounts, &account).await?;
    state
        .accounts
        .mark_session_verified(token_hash(&session.launcher_token))
        .await?;
    Ok(Json(match recovery_codes {
        Some(recovery_codes) => LoginStep::Enrolled {
            launcher_token: session.launcher_token,
            expires_at: session.expires_at,
            recovery_codes,
        },
        None => session_step(session),
    }))
}

/// The account of the request's launcher session. Like a ban, a Discord user off the allow list
/// (`discord.allow_list`) is refused here, though its session was made before; its server roles
/// are those of its last login.
async fn session_account<A: AccountStore>(
    accounts: &A,
    config: &EdgeConfig,
    headers: &HeaderMap,
) -> Result<Account, ApiError> {
    let token = bearer_token(headers)?;
    let account = accounts
        .launcher_session_account(token_hash(token))
        .await?
        .ok_or(ApiError::NoSession)?;
    if account.banned {
        return Err(ApiError::Banned);
    }
    // Undying: with the second step on, only sessions made after it count.
    if config.auth.mode == AuthMode::Password
        && config.launcher.second_factor == SecondFactorMode::Required
        && !accounts.session_verified(token_hash(token)).await?
    {
        return Err(ApiError::NoSession);
    }
    if config.auth.mode == AuthMode::Discord && config.discord.allow_list {
        let login = accounts.discord_login(account.id).await?;
        if !login.is_some_and(|login| config.discord.allows(&login.user_id, &login.guild_role_ids))
        {
            return Err(ApiError::NotAllowed);
        }
    }
    Ok(account)
}

async fn play<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Json<PlayReply>, ApiError>
where
    A: AccountStore,
    G: GameSessionStore,
{
    let account = session_account(&state.accounts, &state.config, &headers).await?;
    // Undying: a banned address gets no game session key.
    if let Some(pii) = &state.pii {
        check_ip(&state.accounts, pii, peer.ip()).await?;
    }
    let key = new_game_session_key().map_err(|_| ApiError::Unavailable)?;
    state
        .game_sessions
        .create(&key, account.id, GAME_SESSION_CLAIM_SECONDS)
        .await?;
    Ok(Json(PlayReply {
        game_session_key: key,
    }))
}

async fn logout<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError>
where
    A: AccountStore,
{
    let token = bearer_token(&headers)?;
    state
        .accounts
        .delete_launcher_session(token_hash(token))
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

fn callback_url(config: &EdgeConfig) -> String {
    format!(
        "https://{}{DISCORD_CALLBACK_PATH}",
        config.login_authority()
    )
}

async fn discord_start<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
) -> Result<Json<DiscordStart>, ApiError>
where
    R: RateLimiter,
    D: DiscordStateStore,
{
    require_mode(&state, AuthMode::Discord)?;
    reserve_attempt(
        &state.limits,
        &state.config.auth,
        &format!(
            "{DISCORD_START_IP_LIMIT_PREFIX}{}",
            limit_address(peer.ip())
        ),
    )
    .await?;
    let login_state = new_random_token().map_err(|_| ApiError::Unavailable)?;
    let verifier = new_random_token().map_err(|_| ApiError::Unavailable)?;
    let url = authorize_url(
        &state.config.discord.client_id,
        &callback_url(&state.config),
        &login_state,
        &verifier,
        login_scope(state.config.discord.required_guild_id()),
    )
    .map_err(|_| ApiError::Unavailable)?;
    state
        .discord_states
        .begin(&login_state, &verifier, DISCORD_LOGIN_SECONDS)
        .await?;
    Ok(Json(DiscordStart {
        authorize_url: url,
        state: login_state,
    }))
}

/// Query of the Discord redirect.
#[derive(Debug, Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

async fn discord_callback<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    Query(query): Query<CallbackQuery>,
) -> impl IntoResponse
where
    A: AccountStore,
    D: DiscordStateStore,
    X: DiscordApi,
{
    match finish_discord_login(&state, query).await {
        Ok(()) => (StatusCode::OK, CALLBACK_DONE),
        Err(ApiError::Banned) => (StatusCode::FORBIDDEN, CALLBACK_BANNED),
        Err(ApiError::NotGuildMember) => (StatusCode::FORBIDDEN, CALLBACK_NOT_MEMBER),
        Err(ApiError::NotAllowed) => (StatusCode::FORBIDDEN, CALLBACK_NOT_ALLOWED),
        Err(ApiError::UnknownLogin | ApiError::WrongMode) => {
            (StatusCode::NOT_FOUND, CALLBACK_EXPIRED)
        }
        Err(error) => (error.status(), CALLBACK_FAILED),
    }
}

async fn finish_discord_login<A, G, R, D, X>(
    state: &LauncherState<A, G, R, D, X>,
    query: CallbackQuery,
) -> Result<(), ApiError>
where
    A: AccountStore,
    D: DiscordStateStore,
    X: DiscordApi,
{
    require_mode(state, AuthMode::Discord)?;
    let discord = state.discord.as_ref().ok_or(ApiError::WrongMode)?;
    let (Some(code), Some(login_state)) = (query.code, query.state) else {
        return Err(ApiError::Discord);
    };
    let verifier = state
        .discord_states
        .take_verifier(&login_state)
        .await?
        .ok_or(ApiError::UnknownLogin)?;
    let user = discord
        .user_for_code(
            &code,
            &verifier,
            &callback_url(&state.config),
            state.config.discord.required_guild_id(),
        )
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "Discord login failed");
            ApiError::Discord
        })?;
    if user.guild_member == Some(false) {
        return Err(ApiError::NotGuildMember);
    }
    if !state
        .config
        .discord
        .allows(&user.profile.user_id, &user.profile.guild_role_ids)
    {
        return Err(ApiError::NotAllowed);
    }
    let account = state.accounts.discord_account(&user.profile).await?;
    let session = new_launcher_session(&state.accounts, &account).await?;
    state
        .discord_states
        .complete(&login_state, &session, DISCORD_LOGIN_SECONDS)
        .await?;
    Ok(())
}

async fn discord_poll<A, G, R, D, X>(
    State(state): State<LauncherState<A, G, R, D, X>>,
    body: Bytes,
) -> Result<Json<DiscordPollReply>, ApiError>
where
    D: DiscordStateStore,
{
    require_mode(&state, AuthMode::Discord)?;
    let poll: DiscordPoll = parse_json(&body)?;
    match state.discord_states.poll(&poll.state).await? {
        DiscordAttempt::Unknown => Err(ApiError::UnknownLogin),
        DiscordAttempt::Pending => Ok(Json(DiscordPollReply::Pending)),
        DiscordAttempt::Ready(session) => Ok(Json(DiscordPollReply::Ready(session))),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::HeaderValue;

    use super::*;
    use crate::config::DiscordConfig;
    use crate::config::tests::valid;
    use crate::discord::tests::{
        FAKE_EMAIL, FAKE_GUILD_ID, FAKE_ROLE_ID, FAKE_USER_ID, FAKE_USERNAME, FakeDiscord,
        GOOD_CODE,
    };
    use crate::memory::{
        MemoryAccounts, MemoryDiscordStates, MemoryGameSessions, MemoryRateLimiter,
    };
    use crate::test_http::{self, error_code};
    use crate::test_support::TEST_AWS_MIRROR_CERTIFICATE_PEM;

    const PEER: ([u8; 4], u16) = ([192, 0, 2, 7], 50_000);
    const USERNAME: &str = "Ada";
    const PASSWORD: &str = "password-ok";
    const ONE_HASH_AT_A_TIME: usize = 1;
    /// Wrong-password logins sent at the same time.
    const PARALLEL_LOGINS: usize = 40;
    /// A Discord user id other than [`FAKE_USER_ID`].
    const OTHER_DISCORD_USER_ID: &str = "175928847299117063";

    pub(crate) type TestState = LauncherState<
        MemoryAccounts,
        MemoryGameSessions,
        MemoryRateLimiter,
        MemoryDiscordStates,
        FakeDiscord,
    >;

    pub(crate) fn state(mode: AuthMode) -> TestState {
        let mut config = valid();
        config.auth.mode = mode;
        config.discord.client_id = "123".to_owned();
        LauncherState {
            config: Arc::new(config),
            accounts: MemoryAccounts::default(),
            game_sessions: MemoryGameSessions::default(),
            limits: MemoryRateLimiter::default(),
            discord_states: MemoryDiscordStates::default(),
            discord: (mode == AuthMode::Discord).then_some(FakeDiscord),
            hasher: PasswordHasher::new(ONE_HASH_AT_A_TIME).expect("hasher"),
            aws_mirror_certificate_pem: TEST_AWS_MIRROR_CERTIFICATE_PEM.into(),
            pii: Some(crate::pii::tests::test_key()),
        }
    }

    fn app(state: TestState) -> Router {
        launcher_router(state).layer(MockConnectInfo(SocketAddr::from(PEER)))
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        body: &str,
    ) -> (StatusCode, Bytes) {
        let mut request = test_http::request(method, uri, body);
        if let Some(token) = bearer {
            let value = HeaderValue::from_str(&format!("{BEARER_PREFIX}{token}")).expect("header");
            request.headers_mut().insert(header::AUTHORIZATION, value);
        }
        test_http::send(app, request).await
    }

    fn credentials(username: &str, password: &str) -> String {
        serde_json::to_string(&PasswordCredentials {
            username: username.to_owned(),
            password: password.to_owned(),
        })
        .expect("json")
    }

    fn sign_up(username: &str, password: &str, email: &str) -> String {
        serde_json::to_string(&RegisterRequest {
            username: username.to_owned(),
            password: password.to_owned(),
            email: email.to_owned(),
        })
        .expect("json")
    }

    const EMAIL: &str = "Ada@Example.org";

    async fn register_ok(app: &Router) -> LauncherSession {
        let (status, body) = send(
            app,
            "POST",
            REGISTER_PATH,
            None,
            &sign_up(USERNAME, PASSWORD, EMAIL),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice(&body).expect("session")
    }

    #[test]
    fn ipv6_limits_count_per_network_block() {
        let address = |text: &str| text.parse::<std::net::IpAddr>().expect("address");
        assert_eq!(limit_address(address("192.0.2.7")), "192.0.2.7");
        assert_eq!(limit_address(address("::ffff:192.0.2.7")), "192.0.2.7");
        assert_eq!(
            limit_address(address("2001:db8:1:2:aaaa::1")),
            limit_address(address("2001:db8:1:2:bbbb::2"))
        );
        assert_ne!(
            limit_address(address("2001:db8:1:2::1")),
            limit_address(address("2001:db8:1:3::1"))
        );
    }

    #[tokio::test]
    async fn the_news_source_names_the_website_feed_or_none() {
        let (status, body) = send(
            &app(state(AuthMode::Password)),
            "GET",
            NEWS_SOURCE_PATH,
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let none: NewsSource = serde_json::from_slice(&body).expect("source");
        assert_eq!(none.news_url, None);
        let mut with_site = state(AuthMode::Password);
        let mut config = (*with_site.config).clone();
        config.website = Some(crate::config::WebsiteConfig {
            site_url: "https://example.org".to_owned(),
        });
        with_site.config = Arc::new(config);
        let (_, body) = send(&app(with_site), "GET", NEWS_SOURCE_PATH, None, "").await;
        let source: NewsSource = serde_json::from_slice(&body).expect("source");
        assert_eq!(
            source.news_url.as_deref(),
            Some("https://example.org/api/news?target=launcher")
        );
    }

    #[tokio::test]
    async fn the_client_patch_is_the_configured_file_or_404() {
        let (status, _) = send(
            &app(state(AuthMode::Password)),
            "GET",
            CLIENT_PATCH_PATH,
            None,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "none configured");
        let dir = tempfile::tempdir().expect("dir");
        let file = dir.path().join("bundle.json");
        let with_patch = |path: std::path::PathBuf| {
            let mut patched = state(AuthMode::Password);
            let mut config = (*patched.config).clone();
            config.launcher.client_patch = Some(path);
            patched.config = Arc::new(config);
            app(patched)
        };
        let (status, _) = send(&with_patch(file.clone()), "GET", CLIENT_PATCH_PATH, None, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "configured but missing");
        std::fs::write(&file, b"{\"format\":\"undying-client-patch/1\"}").expect("write");
        let (status, body) =
            send(&with_patch(file.clone()), "GET", CLIENT_PATCH_PATH, None, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), b"{\"format\":\"undying-client-patch/1\"}");
        std::fs::write(&file, vec![b' '; MAX_CLIENT_PATCH_BYTES + 1]).expect("write");
        let (status, _) = send(&with_patch(file), "GET", CLIENT_PATCH_PATH, None, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "too large");
    }

    #[tokio::test]
    async fn info_describes_the_server() {
        let (status, body) =
            send(&app(state(AuthMode::Password)), "GET", INFO_PATH, None, "").await;
        assert_eq!(status, StatusCode::OK);
        let info: LauncherInfo = serde_json::from_slice(&body).expect("info");
        assert_eq!(info.server_name, "Test server");
        assert_eq!(info.auth_mode, AuthMode::Password);
        assert!(info.allow_registration);
        assert_eq!(info.launch_arguments, valid().launch_arguments());
        assert_eq!(info.aws_mirror.hosts, valid().aws_mirror.hosts);
        assert_eq!(
            info.aws_mirror.certificate_pem,
            TEST_AWS_MIRROR_CERTIFICATE_PEM
        );
    }

    #[tokio::test]
    async fn register_login_play_and_logout() {
        let app = app(state(AuthMode::Password));
        let registered = register_ok(&app).await;
        assert!(is_launcher_token(&registered.launcher_token));
        let (status, body) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials("ADA", PASSWORD),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let session: LauncherSession = serde_json::from_slice(&body).expect("session");
        let token = session.launcher_token.as_str();
        let (status, body) = send(&app, "POST", PLAY_PATH, Some(token), "").await;
        assert_eq!(status, StatusCode::OK);
        let play: PlayReply = serde_json::from_slice(&body).expect("play");
        assert!(crate::keys::is_game_session_key(&play.game_session_key));
        let (status, _) = send(&app, "POST", LOGOUT_PATH, Some(token), "").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, body) = send(&app, "POST", PLAY_PATH, Some(token), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(error_code(&body), "no_session");
    }

    #[tokio::test]
    async fn bad_sign_ups_are_refused() {
        let app = app(state(AuthMode::Password));
        register_ok(&app).await;
        let cases = [
            (
                sign_up(USERNAME, PASSWORD, "other@example.org"),
                StatusCode::CONFLICT,
                "username_taken",
            ),
            (
                sign_up("bob", PASSWORD, "ADA@example.org "),
                StatusCode::CONFLICT,
                "email_taken",
            ),
            (
                sign_up("a b", PASSWORD, "bob@example.org"),
                StatusCode::BAD_REQUEST,
                "invalid_username",
            ),
            (
                sign_up("bob", "short", "bob@example.org"),
                StatusCode::BAD_REQUEST,
                "invalid_password",
            ),
            (
                sign_up("bob", "password123", "bob@example.org"),
                StatusCode::BAD_REQUEST,
                "weak_password",
            ),
            (
                sign_up("bob", PASSWORD, "bob@example"),
                StatusCode::BAD_REQUEST,
                "invalid_email",
            ),
            (
                credentials("bob", PASSWORD),
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
            (
                "not json".to_owned(),
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
        ];
        for (body, status, code) in cases {
            let (found, reply) = send(&app, "POST", REGISTER_PATH, None, &body).await;
            assert_eq!((found, error_code(&reply).as_str()), (status, code));
        }
    }

    fn peer_hash(kind: PiiKind, value: &str) -> [u8; 32] {
        crate::pii::tests::test_key().lookup_hash(kind, value)
    }

    #[tokio::test]
    async fn sign_up_and_login_record_the_address_and_seal_the_email() {
        let state = state(AuthMode::Password);
        let accounts = state.accounts.clone();
        let app = app(state);
        register_ok(&app).await;
        let email_hash = peer_hash(PiiKind::Email, "ada@example.org");
        let account = accounts
            .email_account(email_hash)
            .expect("email stored by hash");
        let ip_hash = peer_hash(PiiKind::Ip, "192.0.2.7");
        assert_eq!(accounts.ip_count(account, ip_hash), 1);
        let (status, _) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(accounts.ip_count(account, ip_hash), 2);
        let (status, _) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, "wrong-pass"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            accounts.ip_count(account, ip_hash),
            2,
            "failed logins are not recorded"
        );
    }

    #[tokio::test]
    async fn banned_addresses_and_emails_are_refused() {
        let state = state(AuthMode::Password);
        let accounts = state.accounts.clone();
        let app = app(state);
        let session = register_ok(&app).await;
        accounts.ban_value(
            BanKind::Email,
            peer_hash(PiiKind::Email, "eve@example.org"),
            "fraud",
        );
        let (status, body) = send(
            &app,
            "POST",
            REGISTER_PATH,
            None,
            &sign_up("eve", PASSWORD, "EVE@example.org"),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "banned")
        );
        accounts.ban_value(BanKind::Ip, peer_hash(PiiKind::Ip, "192.0.2.7"), "spam");
        let (status, body) = send(
            &app,
            "POST",
            REGISTER_PATH,
            None,
            &sign_up("bob", PASSWORD, "bob@example.org"),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "banned")
        );
        let (status, body) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "banned")
        );
        let (status, body) = send(&app, "POST", PLAY_PATH, Some(&session.launcher_token), "").await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "banned")
        );
    }

    #[tokio::test]
    async fn without_the_key_sign_up_is_refused_and_login_still_works() {
        let keyed = state(AuthMode::Password);
        let accounts = keyed.accounts.clone();
        register_ok(&app(keyed)).await;
        let mut keyless = state(AuthMode::Password);
        keyless.accounts = accounts;
        keyless.pii = None;
        let app = app(keyless);
        let (status, body) = send(
            &app,
            "POST",
            REGISTER_PATH,
            None,
            &sign_up("bob", PASSWORD, "bob@example.org"),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
        );
        let (status, _) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn closed_registration_and_wrong_mode_are_refused() {
        let mut closed = state(AuthMode::Password);
        let mut config = (*closed.config).clone();
        config.auth.allow_registration = false;
        closed.config = Arc::new(config);
        let (status, body) = send(
            &app(closed),
            "POST",
            REGISTER_PATH,
            None,
            &sign_up(USERNAME, PASSWORD, EMAIL),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "registration_closed")
        );
        let discord = app(state(AuthMode::Discord));
        let (status, body) = send(
            &discord,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::NOT_FOUND, "wrong_mode")
        );
        let password = app(state(AuthMode::Password));
        let (status, _) = send(&password, "POST", DISCORD_START_PATH, None, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn failed_logins_are_rate_limited() {
        let app = app(state(AuthMode::Password));
        register_ok(&app).await;
        let limit = valid().auth.login_fail_limit;
        for _ in 0..limit {
            let (status, body) = send(
                &app,
                "POST",
                LOGIN_PATH,
                None,
                &credentials(USERNAME, "wrong-password"),
            )
            .await;
            assert_eq!(
                (status, error_code(&body).as_str()),
                (StatusCode::UNAUTHORIZED, "invalid_credentials")
            );
        }
        let (status, body) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
        );
    }

    #[tokio::test]
    async fn parallel_failed_logins_are_rate_limited() {
        let app = app(state(AuthMode::Password));
        register_ok(&app).await;
        let mut logins = tokio::task::JoinSet::new();
        for _ in 0..PARALLEL_LOGINS {
            let app = app.clone();
            logins.spawn(async move {
                let wrong = credentials(USERNAME, "wrong-password");
                send(&app, "POST", LOGIN_PATH, None, &wrong).await.0
            });
        }
        let statuses = logins.join_all().await;
        let checked = statuses
            .iter()
            .filter(|status| **status == StatusCode::UNAUTHORIZED)
            .count();
        let limit = usize::try_from(valid().auth.login_fail_limit).expect("small");
        assert_eq!(checked, limit);
    }

    #[tokio::test]
    async fn the_owner_logs_in_when_other_addresses_used_up_the_username_limit() {
        let shared = state(AuthMode::Password);
        let home = app(shared.clone());
        register_ok(&home).await;
        let limit = valid().auth.login_fail_limit;
        // One address for each attempt, so no address reaches its own limit.
        let from = |attempt: u32| {
            let last = u8::try_from(attempt).expect("small limit");
            launcher_router(shared.clone()).layer(MockConnectInfo(SocketAddr::from((
                [198, 51, 100, last],
                40_000,
            ))))
        };
        let login = |app: Router, username: &'static str, password: &'static str| async move {
            let (status, body) = send(
                &app,
                "POST",
                LOGIN_PATH,
                None,
                &credentials(username, password),
            )
            .await;
            (status, error_code(&body))
        };
        let invalid = (StatusCode::UNAUTHORIZED, "invalid_credentials".to_owned());
        let limited = (StatusCode::TOO_MANY_REQUESTS, "rate_limited".to_owned());
        for attempt in 0..limit {
            assert_eq!(
                login(from(attempt), USERNAME, "wrong-password").await,
                invalid
            );
            assert_eq!(
                login(from(attempt), "Nobody", "wrong-password").await,
                invalid
            );
        }
        // Over the username limit: a wrong password, and any password of an unknown name, get
        // the same answer as before.
        assert_eq!(
            login(from(limit), USERNAME, "wrong-password").await,
            limited
        );
        assert_eq!(
            login(from(limit), "Nobody", "wrong-password").await,
            limited
        );
        assert_eq!(login(from(limit), "Nobody", PASSWORD).await, limited);
        assert_eq!(
            login(home.clone(), USERNAME, "wrong-password").await,
            limited
        );
        // The owner's correct password still logs in.
        let (status, _) = send(
            &home,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_address_limit_still_refuses_a_correct_password_before_the_hash() {
        let app = app(state(AuthMode::Password));
        register_ok(&app).await;
        // Wrong passwords for many names from one address: only the address limit is reached.
        for attempt in 0..valid().auth.login_fail_limit {
            let (status, _) = send(
                &app,
                "POST",
                LOGIN_PATH,
                None,
                &credentials(&format!("guess{attempt}"), "wrong-password"),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let (status, body) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
        );
    }

    #[tokio::test]
    async fn successful_logins_do_not_use_up_the_limit() {
        let app = app(state(AuthMode::Password));
        register_ok(&app).await;
        for _ in 0..=valid().auth.login_fail_limit {
            let (status, _) = send(
                &app,
                "POST",
                LOGIN_PATH,
                None,
                &credentials(USERNAME, PASSWORD),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn discord_starts_are_rate_limited() {
        let app = app(state(AuthMode::Discord));
        for _ in 0..valid().auth.login_fail_limit {
            let (status, _) = send(&app, "POST", DISCORD_START_PATH, None, "").await;
            assert_eq!(status, StatusCode::OK);
        }
        let (status, body) = send(&app, "POST", DISCORD_START_PATH, None, "").await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
        );
    }

    #[tokio::test]
    async fn unknown_user_and_banned_account_cannot_log_in() {
        let state = state(AuthMode::Password);
        let accounts = state.accounts.clone();
        let app = app(state);
        let (status, _) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials("nobody", PASSWORD),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let session = register_ok(&app).await;
        let (account, _) = accounts
            .password_login("ada")
            .await
            .expect("store")
            .expect("account");
        accounts.set_banned(account.id, true);
        let (status, body) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "banned")
        );
        let (status, _) = send(&app, "POST", PLAY_PATH, Some(&session.launcher_token), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn play_needs_a_well_formed_token() {
        let app = app(state(AuthMode::Password));
        let (status, _) = send(&app, "POST", PLAY_PATH, None, "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send(&app, "POST", PLAY_PATH, Some("not-a-token"), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn discord_login_finishes_through_the_callback() {
        let state = state(AuthMode::Discord);
        let accounts = state.accounts.clone();
        let app = app(state);
        let (status, body) = send(&app, "POST", DISCORD_START_PATH, None, "").await;
        assert_eq!(status, StatusCode::OK);
        let start: DiscordStart = serde_json::from_slice(&body).expect("start");
        assert!(
            start
                .authorize_url
                .contains(&format!("state={}", start.state))
        );
        let poll = serde_json::to_string(&DiscordPoll {
            state: start.state.clone(),
        })
        .expect("poll");
        let (_, body) = send(&app, "POST", DISCORD_POLL_PATH, None, &poll).await;
        assert_eq!(
            serde_json::from_slice::<DiscordPollReply>(&body).expect("pending"),
            DiscordPollReply::Pending
        );
        let callback = format!(
            "{DISCORD_CALLBACK_PATH}?code={GOOD_CODE}&state={}",
            start.state
        );
        let (status, body) = send(&app, "GET", &callback, None, "").await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::OK, CALLBACK_DONE.as_bytes())
        );
        let (status, body) = send(&app, "GET", &callback, None, "").await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::NOT_FOUND, CALLBACK_EXPIRED.as_bytes()),
            "a second callback with the same state is refused"
        );
        let (status, body) = send(&app, "POST", DISCORD_POLL_PATH, None, &poll).await;
        assert_eq!(status, StatusCode::OK);
        let DiscordPollReply::Ready(session) = serde_json::from_slice(&body).expect("ready") else {
            panic!("expected a finished login");
        };
        let (status, _) = send(&app, "POST", PLAY_PATH, Some(&session.launcher_token), "").await;
        assert_eq!(status, StatusCode::OK);
        let stored = accounts
            .discord_profile(FAKE_USER_ID)
            .expect("stored profile");
        assert_eq!(
            (
                stored.username.as_str(),
                stored.email.as_deref(),
                stored.email_verified
            ),
            (FAKE_USERNAME, Some(FAKE_EMAIL), true)
        );
        let (status, body) = send(&app, "POST", DISCORD_POLL_PATH, None, &poll).await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::NOT_FOUND, "unknown_login")
        );
    }

    #[tokio::test]
    async fn discord_callback_refuses_bad_codes_and_unknown_states() {
        let state = state(AuthMode::Discord);
        let accounts = state.accounts.clone();
        let app = app(state);
        let (_, body) = send(&app, "POST", DISCORD_START_PATH, None, "").await;
        let start: DiscordStart = serde_json::from_slice(&body).expect("start");
        let bad = format!("{DISCORD_CALLBACK_PATH}?code=bad&state={}", start.state);
        let (status, _) = send(&app, "GET", &bad, None, "").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let retry = format!(
            "{DISCORD_CALLBACK_PATH}?code={GOOD_CODE}&state={}",
            start.state
        );
        let (status, _) = send(&app, "GET", &retry, None, "").await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a failed callback uses up its state"
        );
        let unknown = format!("{DISCORD_CALLBACK_PATH}?code={GOOD_CODE}&state=unknown");
        let (status, body) = send(&app, "GET", &unknown, None, "").await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::NOT_FOUND, CALLBACK_EXPIRED.as_bytes())
        );
        let account = accounts
            .discord_account(&nw_db::DiscordProfile {
                user_id: FAKE_USER_ID.to_owned(),
                username: FAKE_USERNAME.to_owned(),
                display_name: "Nelly".to_owned(),
                email: None,
                email_verified: false,
                guild_role_ids: Vec::new(),
            })
            .await
            .expect("account");
        accounts.set_banned(account.id, true);
        // The failed callback above used up its state, so the banned login starts again.
        let (_, body) = send(&app, "POST", DISCORD_START_PATH, None, "").await;
        let again: DiscordStart = serde_json::from_slice(&body).expect("start again");
        let banned = format!(
            "{DISCORD_CALLBACK_PATH}?code={GOOD_CODE}&state={}",
            again.state
        );
        let (status, _) = send(&app, "GET", &banned, None, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// A Discord mode state whose `[discord]` is changed by `change`.
    fn discord_state(change: impl FnOnce(&mut DiscordConfig)) -> TestState {
        let mut state = state(AuthMode::Discord);
        let mut config = (*state.config).clone();
        change(&mut config.discord);
        state.config = Arc::new(config);
        state
    }

    /// Starts a Discord login and calls back with the good code; returns the start, the
    /// callback status and the callback page.
    async fn callback_login(app: &Router) -> (DiscordStart, StatusCode, Vec<u8>) {
        let (_, body) = send(app, "POST", DISCORD_START_PATH, None, "").await;
        let start: DiscordStart = serde_json::from_slice(&body).expect("start");
        let callback = format!(
            "{DISCORD_CALLBACK_PATH}?code={GOOD_CODE}&state={}",
            start.state
        );
        let (status, body) = send(app, "GET", &callback, None, "").await;
        (start, status, body.to_vec())
    }

    /// Logs in through the callback with a server that `guild_id` names; returns the callback
    /// status and page.
    async fn guild_login(guild_id: &str) -> (StatusCode, Vec<u8>, MemoryAccounts) {
        let state = discord_state(|discord| discord.guild_id = guild_id.to_owned());
        let accounts = state.accounts.clone();
        let (start, status, body) = callback_login(&app(state)).await;
        assert!(start.authorize_url.contains("guilds.members.read"));
        (status, body, accounts)
    }

    #[tokio::test]
    async fn a_required_discord_server_refuses_users_outside_it() {
        let (status, body, accounts) = guild_login("999").await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::FORBIDDEN, CALLBACK_NOT_MEMBER.as_bytes())
        );
        assert_eq!(
            accounts.discord_profile(FAKE_USER_ID),
            None,
            "no account for a user outside the server"
        );
        let (status, body, accounts) = guild_login(FAKE_GUILD_ID).await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::OK, CALLBACK_DONE.as_bytes())
        );
        assert!(accounts.discord_profile(FAKE_USER_ID).is_some());
    }

    #[tokio::test]
    async fn an_allow_list_refuses_other_discord_users_at_login_and_at_play() {
        let allow_only = |user_id: &str| {
            let user_id = user_id.to_owned();
            move |discord: &mut DiscordConfig| {
                discord.allow_list = true;
                discord.allowed_user_ids = vec![user_id];
            }
        };
        let listed = discord_state(allow_only(FAKE_USER_ID));
        let accounts = listed.accounts.clone();
        let unlisted = TestState {
            config: discord_state(allow_only(OTHER_DISCORD_USER_ID)).config,
            ..listed.clone()
        };
        let unlisted_app = app(unlisted);
        let (_, status, body) = callback_login(&unlisted_app).await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::FORBIDDEN, CALLBACK_NOT_ALLOWED.as_bytes())
        );
        assert_eq!(
            accounts.discord_profile(FAKE_USER_ID),
            None,
            "no account for a user off the list"
        );
        let listed_app = app(listed);
        let (start, status, body) = callback_login(&listed_app).await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::OK, CALLBACK_DONE.as_bytes())
        );
        let poll = serde_json::to_string(&DiscordPoll { state: start.state }).expect("poll");
        let (_, body) = send(&listed_app, "POST", DISCORD_POLL_PATH, None, &poll).await;
        let DiscordPollReply::Ready(session) = serde_json::from_slice(&body).expect("ready") else {
            panic!("expected a finished login");
        };
        let token = session.launcher_token.as_str();
        let (status, _) = send(&listed_app, "POST", PLAY_PATH, Some(token), "").await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = send(&unlisted_app, "POST", PLAY_PATH, Some(token), "").await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "not_allowed"),
            "a user taken off the list cannot play on its older session"
        );
    }

    #[tokio::test]
    async fn an_allowed_server_role_lets_its_holder_log_in_and_play() {
        /// A role [`FAKE_USER_ID`] does not hold.
        const OTHER_ROLE_ID: &str = "1000000000000000004";
        let allow_role = |role_id: &str| {
            let role_id = role_id.to_owned();
            move |discord: &mut DiscordConfig| {
                discord.guild_id = FAKE_GUILD_ID.to_owned();
                discord.allow_list = true;
                discord.allowed_user_ids = vec![OTHER_DISCORD_USER_ID.to_owned()];
                discord.allowed_role_ids = vec![role_id];
            }
        };
        let by_role = discord_state(allow_role(FAKE_ROLE_ID));
        let accounts = by_role.accounts.clone();
        let other_role = TestState {
            config: discord_state(allow_role(OTHER_ROLE_ID)).config,
            ..by_role.clone()
        };
        let other_role_app = app(other_role);
        let (_, status, body) = callback_login(&other_role_app).await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::FORBIDDEN, CALLBACK_NOT_ALLOWED.as_bytes()),
            "neither the user nor its role is allowed"
        );
        let by_role_app = app(by_role);
        let (start, status, body) = callback_login(&by_role_app).await;
        assert_eq!(
            (status, &body[..]),
            (StatusCode::OK, CALLBACK_DONE.as_bytes())
        );
        assert_eq!(
            accounts
                .discord_profile(FAKE_USER_ID)
                .map(|profile| profile.guild_role_ids),
            Some(vec![FAKE_ROLE_ID.to_owned()]),
            "the login stores the server roles"
        );
        let poll = serde_json::to_string(&DiscordPoll { state: start.state }).expect("poll");
        let (_, body) = send(&by_role_app, "POST", DISCORD_POLL_PATH, None, &poll).await;
        let DiscordPollReply::Ready(session) = serde_json::from_slice(&body).expect("ready") else {
            panic!("expected a finished login");
        };
        let token = session.launcher_token.as_str();
        let (status, _) = send(&by_role_app, "POST", PLAY_PATH, Some(token), "").await;
        assert_eq!(status, StatusCode::OK, "the stored role lets it play");
        let (status, body) = send(&other_role_app, "POST", PLAY_PATH, Some(token), "").await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::FORBIDDEN, "not_allowed"),
            "a role taken off the list cannot play on the older session"
        );
    }

    // Undying: the authenticator second step.
    use std::collections::HashSet;
    use zeroize::Zeroizing;

    fn required(mut base: TestState) -> TestState {
        let mut config = (*base.config).clone();
        config.launcher.second_factor = SecondFactorMode::Required;
        base.config = Arc::new(config);
        base
    }

    /// The reply step, or the error code.
    async fn step(app: &Router, path: &str, body: &str) -> Result<LoginStep, (StatusCode, String)> {
        let (status, reply) = send(app, "POST", path, None, body).await;
        if status == StatusCode::OK {
            Ok(serde_json::from_slice(&reply).expect("step"))
        } else {
            Err((status, error_code(&reply)))
        }
    }

    fn code_body(pending: &str, code: &str) -> String {
        serde_json::to_string(&SecondFactorRequest {
            pending_token: pending.to_owned(),
            code: code.to_owned(),
        })
        .expect("json")
    }

    fn now_step() -> i64 {
        crate::totp::step_at(unix_seconds())
    }

    fn code(secret: &[u8], step: i64) -> String {
        crate::totp::code_at_step(secret, step)
    }

    /// A code that matches none of the steps around now.
    fn wrong_code(secret: &[u8]) -> String {
        let near: Vec<String> = (-2..=2).map(|d| code(secret, now_step() + d)).collect();
        (0..)
            .map(|n: u32| format!("{:06}", n * 7919 % 1_000_000))
            .find(|candidate| !near.contains(candidate))
            .expect("free code")
    }

    fn pending_of(step: &LoginStep) -> String {
        match step {
            LoginStep::Enrol { pending_token, .. }
            | LoginStep::SecondFactor { pending_token, .. } => pending_token.clone(),
            other => panic!("no pending token in {other:?}"),
        }
    }

    fn token_of(step: &LoginStep) -> String {
        match step {
            LoginStep::Session { launcher_token, .. }
            | LoginStep::Enrolled { launcher_token, .. } => launcher_token.clone(),
            other => panic!("no session in {other:?}"),
        }
    }

    /// Signs up with the second step on and confirms the authenticator; the secret, the
    /// confirmed step and the recovery codes.
    async fn enrolled(app: &Router) -> (Zeroizing<Vec<u8>>, i64, Vec<String>) {
        let reply = step(app, V2_REGISTER_PATH, &sign_up(USERNAME, PASSWORD, EMAIL))
            .await
            .expect("enrol");
        let LoginStep::Enrol {
            pending_token,
            secret,
            otpauth_uri,
            issuer,
            account_name,
            digits,
            period,
            ..
        } = reply
        else {
            panic!("expected enrol, got {reply:?}");
        };
        assert!(pending_token.starts_with(PENDING_PREFIX));
        assert_eq!((issuer.as_str(), digits, period), (ISSUER, 6, 30));
        assert_eq!(account_name, "ada");
        assert!(otpauth_uri.starts_with("otpauth://totp/Project%20Undying:ada?secret="));
        assert!(otpauth_uri.contains(&secret));
        let secret = secret_from_text(&secret).expect("base32 secret");
        let step_now = now_step();
        let refused = step(
            app,
            SECOND_FACTOR_PATH,
            &code_body(&pending_token, &wrong_code(&secret)),
        )
        .await;
        assert_eq!(
            refused.err(),
            Some((StatusCode::UNAUTHORIZED, "invalid_code".to_owned()))
        );
        let done = step(
            app,
            SECOND_FACTOR_PATH,
            &code_body(&pending_token, &code(&secret, step_now)),
        )
        .await
        .expect("enrolled");
        let LoginStep::Enrolled { recovery_codes, .. } = &done else {
            panic!("expected enrolled, got {done:?}");
        };
        let unique: HashSet<&String> = recovery_codes.iter().collect();
        assert_eq!((recovery_codes.len(), unique.len()), (10, 10));
        let token = token_of(&done);
        let (status, _) = send(app, "POST", PLAY_PATH, Some(&token), "").await;
        assert_eq!(status, StatusCode::OK);
        (secret, step_now, recovery_codes.clone())
    }

    async fn login_pending(app: &Router) -> String {
        let reply = step(app, V2_LOGIN_PATH, &credentials(USERNAME, PASSWORD))
            .await
            .expect("password step");
        assert!(matches!(reply, LoginStep::SecondFactor { .. }), "{reply:?}");
        pending_of(&reply)
    }

    async fn account_id(state: &TestState) -> Uuid {
        state
            .accounts
            .password_login("ada")
            .await
            .expect("store")
            .expect("account")
            .0
            .id
    }

    #[tokio::test]
    async fn codes_allow_one_step_of_skew_refuse_replays_and_recovery_codes_burn() {
        let shared = required(state(AuthMode::Password));
        let app = app(shared.clone());
        let (secret, enrolled_step, recovery) = enrolled(&app).await;
        let pending = login_pending(&app).await;
        let replay = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending, &code(&secret, enrolled_step)),
        )
        .await;
        assert_eq!(
            replay.err(),
            Some((StatusCode::UNAUTHORIZED, "invalid_code".to_owned()))
        );
        let next = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending, &code(&secret, enrolled_step + 1)),
        )
        .await
        .expect("next step accepted");
        assert!(matches!(next, LoginStep::Session { .. }));
        let (status, _) = send(&app, "POST", PLAY_PATH, Some(&token_of(&next)), "").await;
        assert_eq!(status, StatusCode::OK);
        // An older step than the last used one is a replay too.
        let pending = login_pending(&app).await;
        let older = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending, &code(&secret, enrolled_step)),
        )
        .await;
        assert_eq!(
            older.err(),
            Some((StatusCode::UNAUTHORIZED, "invalid_code".to_owned()))
        );
        let spare = recovery[3].to_uppercase().replace('-', " ");
        let used = step(&app, SECOND_FACTOR_PATH, &code_body(&pending, &spare))
            .await
            .expect("recovery code");
        assert!(matches!(used, LoginStep::Session { .. }));
        let pending = login_pending(&app).await;
        let again = step(&app, SECOND_FACTOR_PATH, &code_body(&pending, &recovery[3])).await;
        assert_eq!(
            again.err(),
            Some((StatusCode::UNAUTHORIZED, "invalid_code".to_owned()))
        );
        let id = account_id(&shared).await;
        assert_eq!(
            shared.accounts.events(id),
            vec!["recovery_code_used".to_owned()]
        );
    }

    #[tokio::test]
    async fn enrolment_takes_only_an_app_code() {
        let app = app(required(state(AuthMode::Password)));
        let reply = step(&app, V2_REGISTER_PATH, &sign_up(USERNAME, PASSWORD, EMAIL))
            .await
            .expect("enrol");
        let refused = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending_of(&reply), "abcde-fghij"),
        )
        .await;
        assert_eq!(
            refused.err(),
            Some((StatusCode::UNAUTHORIZED, "invalid_code".to_owned()))
        );
        // Play needs the second step: no session came out of the password.
        let again = step(&app, V2_LOGIN_PATH, &credentials(USERNAME, PASSWORD))
            .await
            .expect("enrol");
        assert!(matches!(again, LoginStep::Enrol { .. }), "{again:?}");
    }

    #[tokio::test]
    async fn wrong_codes_lock_the_account_with_an_audit_row() {
        let shared = required(state(AuthMode::Password));
        let app = app(shared.clone());
        let (secret, _, _) = enrolled(&app).await;
        let max = valid().launcher.second_factor_max_failures;
        let pending = login_pending(&app).await;
        for _ in 1..max {
            let reply = step(
                &app,
                SECOND_FACTOR_PATH,
                &code_body(&pending, &wrong_code(&secret)),
            )
            .await;
            assert_eq!(
                reply.err(),
                Some((StatusCode::UNAUTHORIZED, "invalid_code".to_owned()))
            );
        }
        let locked = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending, &wrong_code(&secret)),
        )
        .await;
        assert_eq!(
            locked.err(),
            Some((
                StatusCode::TOO_MANY_REQUESTS,
                "second_factor_locked".to_owned()
            ))
        );
        // Locked: not even the right code or a new password step gets through.
        let right = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending, &code(&secret, now_step() + 1)),
        )
        .await;
        assert!(right.is_err());
        let password = step(&app, V2_LOGIN_PATH, &credentials(USERNAME, PASSWORD)).await;
        assert_eq!(
            password.err(),
            Some((
                StatusCode::TOO_MANY_REQUESTS,
                "second_factor_locked".to_owned()
            ))
        );
        let id = account_id(&shared).await;
        assert_eq!(
            shared.accounts.events(id),
            vec!["second_factor_lockout".to_owned()]
        );
    }

    #[tokio::test]
    async fn pending_tokens_expire_are_single_use_and_bound_to_the_address() {
        let shared = required(state(AuthMode::Password));
        let app = app(shared.clone());
        let (secret, enrolled_step, _) = enrolled(&app).await;
        let expired = |reply: Result<LoginStep, (StatusCode, String)>| {
            assert_eq!(
                reply.err(),
                Some((StatusCode::UNAUTHORIZED, "pending_expired".to_owned()))
            );
        };
        let pending = login_pending(&app).await;
        let elsewhere = launcher_router(shared.clone()).layer(MockConnectInfo(SocketAddr::from((
            [198, 51, 100, 9],
            40_000,
        ))));
        let next = code(&secret, enrolled_step + 1);
        expired(step(&elsewhere, SECOND_FACTOR_PATH, &code_body(&pending, &next)).await);
        expired(
            step(
                &app,
                SECOND_FACTOR_PATH,
                &code_body("not-a-pending-token", &next),
            )
            .await,
        );
        expired(
            step(
                &app,
                SECOND_FACTOR_PATH,
                &code_body(&format!("{pending}x"), &next),
            )
            .await,
        );
        step(&app, SECOND_FACTOR_PATH, &code_body(&pending, &next))
            .await
            .expect("same address");
        let after = code(&secret, enrolled_step + 2);
        expired(step(&app, SECOND_FACTOR_PATH, &code_body(&pending, &after)).await);
        let pending = login_pending(&app).await;
        shared.accounts.expire_pending_logins();
        expired(step(&app, SECOND_FACTOR_PATH, &code_body(&pending, &after)).await);
    }

    #[tokio::test]
    async fn old_launchers_get_a_clear_update_error_when_the_second_step_is_on() {
        let shared = required(state(AuthMode::Password));
        let app = app(shared.clone());
        enrolled(&app).await;
        for (path, body) in [
            (LOGIN_PATH, credentials(USERNAME, PASSWORD)),
            (REGISTER_PATH, sign_up("bob", PASSWORD, "bob@example.org")),
        ] {
            let (status, reply) = send(&app, "POST", path, None, &body).await;
            assert_eq!(
                (status, error_code(&reply).as_str()),
                (StatusCode::UPGRADE_REQUIRED, "update_launcher")
            );
        }
        // A session made without the second step does not play.
        let id = account_id(&shared).await;
        let token = new_random_token().expect("token");
        shared
            .accounts
            .create_launcher_session(token_hash(&token), id, unix_seconds() + 600)
            .await
            .expect("session");
        let (status, body) = send(&app, "POST", PLAY_PATH, Some(&token), "").await;
        assert_eq!(
            (status, error_code(&body).as_str()),
            (StatusCode::UNAUTHORIZED, "no_session")
        );
    }

    #[tokio::test]
    async fn an_owner_reset_asks_for_a_new_enrolment() {
        let shared = required(state(AuthMode::Password));
        let app = app(shared.clone());
        let (_, _, recovery) = enrolled(&app).await;
        let pending = login_pending(&app).await;
        let session = step(&app, SECOND_FACTOR_PATH, &code_body(&pending, &recovery[0]))
            .await
            .expect("recovery");
        shared
            .accounts
            .reset_second_factor(account_id(&shared).await);
        let (status, _) = send(&app, "POST", PLAY_PATH, Some(&token_of(&session)), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let reply = step(&app, V2_LOGIN_PATH, &credentials(USERNAME, PASSWORD))
            .await
            .expect("enrol");
        assert!(matches!(reply, LoginStep::Enrol { .. }), "{reply:?}");
        let old = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending_of(&reply), &recovery[1]),
        )
        .await;
        assert_eq!(
            old.err(),
            Some((StatusCode::UNAUTHORIZED, "invalid_code".to_owned()))
        );
    }

    #[tokio::test]
    async fn with_the_second_step_off_v2_and_old_paths_give_sessions() {
        let app = app(state(AuthMode::Password));
        let registered = step(&app, V2_REGISTER_PATH, &sign_up(USERNAME, PASSWORD, EMAIL))
            .await
            .expect("session");
        assert!(
            matches!(registered, LoginStep::Session { .. }),
            "{registered:?}"
        );
        let login = step(&app, V2_LOGIN_PATH, &credentials(USERNAME, PASSWORD))
            .await
            .expect("session");
        let (status, _) = send(&app, "POST", PLAY_PATH, Some(&token_of(&login)), "").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let wrong = step(&app, V2_LOGIN_PATH, &credentials(USERNAME, "password-no")).await;
        assert_eq!(
            wrong.err().map(|(status, _)| status),
            Some(StatusCode::UNAUTHORIZED)
        );
    }

    // Undying: email for accounts from before sign-up asked for one.

    fn email_body(pending: &str, email: &str) -> String {
        serde_json::to_string(&EmailRequest {
            pending_token: pending.to_owned(),
            email: email.to_owned(),
        })
        .expect("json")
    }

    /// An account made before emails: login name ada, no email.
    async fn old_account(state: &TestState) -> Uuid {
        let hash = state.hasher.hash(PASSWORD.to_owned()).await.expect("hash");
        state
            .accounts
            .create_password_account("ada", &hash)
            .await
            .expect("account")
            .id
    }

    async fn email_pending(app: &Router) -> String {
        let reply = step(app, V2_LOGIN_PATH, &credentials(USERNAME, PASSWORD))
            .await
            .expect("password step");
        let LoginStep::EmailRequired { pending_token, .. } = reply else {
            panic!("expected email_required, got {reply:?}");
        };
        assert!(pending_token.starts_with(EMAIL_PENDING_PREFIX));
        pending_token
    }

    #[tokio::test]
    async fn an_old_account_adds_its_email_with_the_second_step_off() {
        let shared = state(AuthMode::Password);
        let app = app(shared.clone());
        let id = old_account(&shared).await;
        step(
            &app,
            V2_REGISTER_PATH,
            &sign_up("bob", PASSWORD, "bob@example.org"),
        )
        .await
        .expect("bob");
        let pending = email_pending(&app).await;
        // Old launchers keep logging in without an email.
        let (status, _) = send(
            &app,
            "POST",
            LOGIN_PATH,
            None,
            &credentials(USERNAME, PASSWORD),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let refused = |reply: Result<LoginStep, (StatusCode, String)>, status, code: &str| {
            assert_eq!(reply.err(), Some((status, code.to_owned())));
        };
        refused(
            step(&app, EMAIL_PATH, &email_body(&pending, "not-an-email")).await,
            StatusCode::BAD_REQUEST,
            "invalid_email",
        );
        refused(
            step(&app, EMAIL_PATH, &email_body(&pending, " BOB@example.org")).await,
            StatusCode::CONFLICT,
            "email_taken",
        );
        let elsewhere = launcher_router(shared.clone()).layer(MockConnectInfo(SocketAddr::from((
            [198, 51, 100, 9],
            40_000,
        ))));
        refused(
            step(&elsewhere, EMAIL_PATH, &email_body(&pending, EMAIL)).await,
            StatusCode::UNAUTHORIZED,
            "pending_expired",
        );
        refused(
            step(&app, SECOND_FACTOR_PATH, &code_body(&pending, "123456")).await,
            StatusCode::UNAUTHORIZED,
            "pending_expired",
        );
        let done = step(&app, EMAIL_PATH, &email_body(&pending, EMAIL))
            .await
            .expect("email added");
        let (status, _) = send(&app, "POST", PLAY_PATH, Some(&token_of(&done)), "").await;
        assert_eq!(status, StatusCode::OK);
        refused(
            step(&app, EMAIL_PATH, &email_body(&pending, "ada2@example.org")).await,
            StatusCode::UNAUTHORIZED,
            "pending_expired",
        );
        assert_eq!(
            shared
                .accounts
                .email_account(peer_hash(PiiKind::Email, "ada@example.org")),
            Some(id)
        );
        assert_eq!(shared.accounts.events(id), vec!["email_added".to_owned()]);
        let again = step(&app, V2_LOGIN_PATH, &credentials(USERNAME, PASSWORD))
            .await
            .expect("session");
        assert!(matches!(again, LoginStep::Session { .. }), "{again:?}");
    }

    #[tokio::test]
    async fn an_old_account_gives_its_email_before_the_qr_code() {
        let shared = required(state(AuthMode::Password));
        let app = app(shared.clone());
        old_account(&shared).await;
        let pending = email_pending(&app).await;
        let enrol = step(&app, EMAIL_PATH, &email_body(&pending, EMAIL))
            .await
            .expect("enrol");
        let LoginStep::Enrol {
            pending_token,
            secret,
            ..
        } = enrol
        else {
            panic!("expected enrol, got {enrol:?}");
        };
        let secret = secret_from_text(&secret).expect("secret");
        refused_email_token(&app, &pending_token).await;
        let done = step(
            &app,
            SECOND_FACTOR_PATH,
            &code_body(&pending_token, &code(&secret, now_step())),
        )
        .await
        .expect("enrolled");
        assert!(matches!(done, LoginStep::Enrolled { .. }), "{done:?}");
    }

    /// A `p_` token does not work on the email path.
    async fn refused_email_token(app: &Router, pending: &str) {
        let reply = step(app, EMAIL_PATH, &email_body(pending, "other@example.org")).await;
        assert_eq!(
            reply.err(),
            Some((StatusCode::UNAUTHORIZED, "pending_expired".to_owned()))
        );
    }

    #[tokio::test]
    async fn a_banned_email_is_refused_for_an_old_account() {
        let shared = state(AuthMode::Password);
        let app = app(shared.clone());
        old_account(&shared).await;
        shared.accounts.ban_value(
            BanKind::Email,
            peer_hash(PiiKind::Email, "ada@example.org"),
            "spam",
        );
        let pending = email_pending(&app).await;
        let reply = step(&app, EMAIL_PATH, &email_body(&pending, EMAIL)).await;
        assert_eq!(
            reply.err(),
            Some((StatusCode::FORBIDDEN, "banned".to_owned()))
        );
    }
}
