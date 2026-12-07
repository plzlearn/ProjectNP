// SPDX-License-Identifier: GPL-3.0-or-later
//! The launcher state apart from any window (M2 spec section 6): the saved servers, the
//! connection, the login, the game start and the status line. A call that waits on the network
//! comes back as a [`Job`]: the caller runs it off the window thread and gives its [`Event`] to
//! [`Session::apply`]. [`Session::view`] is everything the page shows.

use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use nw_protocol::launcher_api::{AuthMode, DiscordPollReply, LauncherInfo, PasswordCredentials};
use serde::Serialize;

use crate::api::{
    ApiError, EmailRequest, LauncherApi, LoginStep, RegisterRequest, SecondFactorRequest,
    discord_login_page,
};
use crate::aws_proxy::AwsProxy;
use crate::game::{
    PATCHED_EXE_NAME, append_override_config, game_arguments, is_patched_exe, is_retail_prefix,
    open_outside,
};
#[cfg(not(windows))]
use crate::game::{checked_direct_launch, start_game};
#[cfg(any(windows, test))]
use crate::game::{checked_windows_launch, start_game_windows};
#[cfg(not(windows))]
use crate::mirror::{NETWORK_DIR, write_network_files};
use crate::options::{DEFAULT_PREFIX_DIR, LaunchOptions, ProtonSwitch};
use crate::patch_client::apply_shadow_patch;
use crate::second_factor::{
    AuthStep, AuthStepView, BACK_TO_LOGIN_CODES, EMAIL_REFUSED_CODES, INVALID_CODE, cleaned_code,
    code_looks_valid, qr_data_url, recovery_file_text,
};
use crate::server::launcher_base_url;
use crate::settings::{Settings, ThemeChoice, same_server};
use crate::steam::{self, Found};
use crate::updates::GAME_RUNNING_REFUSAL;

/// Time between Discord login polls.
pub const DISCORD_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Longest wait for a Discord login.
pub const DISCORD_POLL_LIMIT: Duration = Duration::from_secs(300);
/// Error code of an expired launcher session.
const NO_SESSION_CODE: &str = "no_session";
/// Whether the Proton options apply: the game runs under Proton on every system but Windows.
const USES_PROTON: bool = cfg!(not(windows));
/// The launcher version, shown at the bottom of the page.
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The status detail when a job ended without a result.
const CALL_STOPPED: &str = "The call stopped.";
/// Why an update cannot start while a call runs (a running Play call is about to start the game).
pub const BUSY_REFUSAL: &str = "Wait until the launcher has finished the running call";
/// Whether the launcher can make the patched game copy itself ([`crate::prepare`]): the patch
/// script needs Windows PowerShell.
const CAN_PREPARE: bool = cfg!(windows);
/// The official game executable. The patched copy is written next to it.
const OFFICIAL_EXE_NAME: &str = "NewWorld.exe";
/// Why the game copy cannot be prepared while the game runs.
pub const PREPARE_GAME_RUNNING_REFUSAL: &str = "Close the game to prepare it again";
/// Why a second preparation does not start.
pub const PREPARE_RUNNING_REFUSAL: &str = "The game is already being prepared";

/// Kind of a state, which picks its colour on the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    /// Nothing runs and nothing is connected.
    Idle,
    /// A call runs.
    Busy,
    /// Connected, logged in, or the game started.
    Ready,
    /// The last call failed.
    Fault,
}

/// The status line: a state word and a detail line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    /// Colour of the dot.
    pub tone: Tone,
    /// The state word, lower case; the page starts it with a capital.
    pub word: &'static str,
    /// What happened, in one sentence.
    pub detail: String,
}

impl Status {
    fn new(tone: Tone, word: &'static str, detail: impl Into<String>) -> Self {
        Self {
            tone,
            word,
            detail: detail.into(),
        }
    }

    fn not_connected() -> Self {
        Self::new(
            Tone::Idle,
            "not connected",
            "Not connected to the server yet.",
        )
    }

    fn error(detail: impl Into<String>) -> Self {
        Self::new(Tone::Fault, "error", detail)
    }
}

/// What a path option must point at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathCheck {
    /// A file needed to play.
    RequiredFile,
    /// A folder needed to play.
    RequiredFolder,
    /// A file that may stay empty.
    OptionalFile,
    /// The Proton prefix: empty gives the default, a new folder is made by Proton, and Steam's
    /// retail prefix is refused.
    Prefix,
}

/// The state shown after a path field: its tone and word.
pub fn path_state(value: &str, check: PathCheck) -> (Tone, &'static str) {
    let path = Path::new(value);
    match check {
        PathCheck::Prefix if value.is_empty() => (Tone::Idle, "default"),
        PathCheck::Prefix if is_retail_prefix(path) => (Tone::Fault, "retail"),
        PathCheck::Prefix if path.is_dir() => (Tone::Ready, "found"),
        PathCheck::Prefix => (Tone::Idle, "new"),
        PathCheck::OptionalFile if value.is_empty() => (Tone::Idle, "not set"),
        _ if value.is_empty() => (Tone::Fault, "not set"),
        PathCheck::RequiredFolder if path.is_dir() => (Tone::Ready, "found"),
        PathCheck::RequiredFile | PathCheck::OptionalFile if path.is_file() => {
            (Tone::Ready, "found")
        }
        _ => (Tone::Fault, "missing"),
    }
}

/// The name of a login mode.
pub fn auth_mode_name(mode: AuthMode) -> &'static str {
    match mode {
        AuthMode::Password => "Username and password",
        AuthMode::Discord => "Discord",
    }
}

/// Result of a [`Job`].
pub enum Event {
    /// Connected to the server typed as the string.
    Connected(String, LauncherApi, LauncherInfo),
    /// Logged in with this launcher token.
    LoggedIn(String),
    /// A `v2` sign-in answered with this step.
    Step(LoginStep),
    /// The authenticator code was refused; ask again (the text to show).
    CodeRefused(String),
    /// The pending sign-in ended; back to the password (the text to show).
    BackToLogin(String),
    /// The game process started.
    GameStarted(Child),
    /// The session ended.
    LoggedOut,
    /// The server no longer knows the launcher token.
    SessionExpired,
    /// The call failed, with the text to show.
    Failed(String),
}

/// A call that waits on the network; run it off the window thread.
pub type Job = Box<dyn FnOnce() -> Event + Send + 'static>;

/// Runs `job`. A job that panics gives a failure, so the launcher is not left busy.
pub fn run_guarded(job: Job) -> Event {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
        .unwrap_or_else(|_| Event::Failed(CALL_STOPPED.to_owned()))
}

fn failure(error: &ApiError) -> Event {
    match error {
        ApiError::Server { code, .. } if code == NO_SESSION_CODE => Event::SessionExpired,
        other => Event::Failed(friendly(other)),
    }
}

/// Shortest password the server takes, in bytes (`nw-login` `PASSWORD_MIN_BYTES`).
pub const PASSWORD_MIN_LEN: usize = 8;
/// Longest password the server takes, in bytes.
pub const PASSWORD_MAX_LEN: usize = 128;

/// The text a player sees for a failed call. It never names the server address.
pub fn friendly(error: &ApiError) -> String {
    let text = match error {
        ApiError::Unreachable(_) => {
            "The server cannot be reached. Check your internet connection, then try again."
        }
        ApiError::BadReply(_) => "The server sent a reply the launcher does not understand.",
        ApiError::NotDiscord(_) => "The server sent a login link that is not Discord's.",
        ApiError::TooLarge => "The server sent more than the launcher reads.",
        ApiError::Server { code, message, .. } => match code.as_str() {
            "invalid_email" => "That email address does not look right.",
            "email_taken" => "An account with that email address already exists.",
            "username_taken" => "That user name is taken. Pick another one.",
            "weak_password" => "That password is too weak. Use a longer one.",
            "rate_limited" => "Too many tries. Wait a minute, then try again.",
            "invalid_credentials" | "unknown_login" => "Wrong user name or password.",
            "invalid_username" => {
                "User names are 3 to 32 characters: letters, digits and underscore."
            }
            "invalid_password" => "Passwords are 8 to 128 characters.",
            "registration_closed" => "This server is not taking new accounts right now.",
            "banned" => "This account is banned.",
            "wrong_mode" => "This server uses a different way to log in.",
            "invalid_code" => "That code is not right. Check the app and try again.",
            "pending_expired" => "The sign-in took too long. Log in again.",
            "second_factor_locked" if !message.is_empty() => {
                return format!("Too many wrong codes. {message}");
            }
            "second_factor_locked" => "Too many wrong codes. Wait a while, then log in again.",
            "update_launcher" => {
                "This server needs a newer launcher. Download the latest Project Undying launcher."
            }
            "unavailable" => "The login service is not available right now. Try again soon.",
            "bad_request" => "The server did not accept that request.",
            _ => return message.clone(),
        },
    };
    text.to_owned()
}

/// Whether `email` looks like an email address: one `@`, a dot in the domain, no spaces.
pub fn email_looks_valid(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && !email.chars().any(char::is_whitespace)
        && domain.split_once('.').is_some_and(|(head, tail)| {
            !head.is_empty() && !tail.is_empty() && !tail.ends_with('.')
        })
}

/// The job that gets a game session key and starts the patched game directly on Windows (the
/// loopback proxy is started first, by [`Session::play`]). Compiled on Linux too, so tests
/// type-check it, but used only on Windows.
#[cfg(any(windows, test))]
fn windows_play_job(
    api: LauncherApi,
    info: LauncherInfo,
    token: String,
    options: LaunchOptions,
) -> impl FnOnce() -> Event + Send + 'static {
    move || {
        let launch = match checked_windows_launch(options.windows_launch()) {
            Ok(launch) => launch,
            Err(error) => return Event::Failed(error.to_string()),
        };
        if let Err(error) = apply_shadow_patch(&launch.exe) {
            return Event::Failed(error.to_string());
        }
        let environment = match options.environment(false) {
            Ok(environment) => environment,
            Err(error) => return Event::Failed(error.to_string()),
        };
        let key = match api.play(&token) {
            Ok(reply) => reply.game_session_key,
            Err(error) => return failure(&error),
        };
        match game_arguments(&info.launch_arguments, &key).and_then(|arguments| {
            start_game_windows(
                &launch,
                &append_override_config(arguments, options.override_config()),
                &environment,
            )
        }) {
            Ok(child) => Event::GameStarted(child),
            Err(error) => Event::Failed(error.to_string()),
        }
    }
}

/// The job that writes the private network files into `network_dir`, gets a game session key
/// and starts the game under Proton inside `bwrap` (the loopback proxy is started first, by
/// [`Session::play`]). `settings_dir` holds the default prefix.
#[cfg(not(windows))]
fn linux_play_job(
    api: LauncherApi,
    info: LauncherInfo,
    token: String,
    options: LaunchOptions,
    network_dir: PathBuf,
    settings_dir: PathBuf,
) -> impl FnOnce() -> Event + Send + 'static {
    move || {
        let launch = match checked_direct_launch(options.direct_launch(&settings_dir)) {
            Ok(launch) => launch,
            Err(error) => return Event::Failed(error.to_string()),
        };
        if let Err(error) = apply_shadow_patch(&launch.exe) {
            return Event::Failed(error.to_string());
        }
        let environment = match options.environment(true) {
            Ok(environment) => environment,
            Err(error) => return Event::Failed(error.to_string()),
        };
        let files = match write_network_files(&network_dir, &info.aws_mirror, api.host_name()) {
            Ok(files) => files,
            Err(error) => return Event::Failed(error.to_string()),
        };
        let key = match api.play(&token) {
            Ok(reply) => reply.game_session_key,
            Err(error) => return failure(&error),
        };
        match game_arguments(&info.launch_arguments, &key).and_then(|arguments| {
            start_game(
                &launch,
                &files,
                &append_override_config(arguments, options.override_config()),
                &environment,
            )
        }) {
            Ok(child) => Event::GameStarted(child),
            Err(error) => Event::Failed(error.to_string()),
        }
    }
}

fn wait_for_discord(api: &LauncherApi, state: &str) -> Event {
    let started = Instant::now();
    while started.elapsed() < DISCORD_POLL_LIMIT {
        match api.discord_poll(state) {
            Ok(DiscordPollReply::Ready(session)) => return Event::LoggedIn(session.launcher_token),
            Ok(DiscordPollReply::Pending) => std::thread::sleep(DISCORD_POLL_INTERVAL),
            Err(error) => return failure(&error),
        }
    }
    Event::Failed("Discord login timed out".to_owned())
}

fn folder_of(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

/// One saved server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerView {
    /// The address as typed.
    pub server: String,
    /// The name the player sees.
    pub name: String,
    /// Whether it is the selected server.
    pub selected: bool,
}

/// The facts of the connected server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FactsView {
    /// The login mode, in words.
    pub login: &'static str,
    /// "Open" or "Closed" for a password server; none for a Discord server.
    pub sign_up: Option<&'static str>,
}

/// One path option with its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathView {
    /// The [`LaunchOptions`] field it edits.
    pub field: &'static str,
    /// The label before the field.
    pub label: &'static str,
    /// The hint in an empty field.
    pub hint: String,
    /// The state colour and word ([`path_state`]).
    pub tone: Tone,
    /// The state word.
    pub word: &'static str,
}

/// One Proton build found on this PC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtonView {
    /// The build folder name.
    pub name: String,
    /// The `proton` program.
    pub program: String,
}

/// One Proton switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchView {
    /// The value in [`LaunchOptions::proton_switches`].
    pub key: ProtonSwitch,
    /// The text next to the check box.
    pub label: &'static str,
    /// Whether it is on.
    pub on: bool,
}

/// Everything the page shows, apart from the news and the update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    /// The status line.
    pub status: Status,
    /// Whether a call runs; the page then turns its buttons off.
    pub busy: bool,
    /// The saved servers.
    pub servers: Vec<ServerView>,
    /// The address of the server in use, as typed.
    pub server_input: String,
    /// The connected server's own name.
    pub server_name: Option<String>,
    /// The saved name of the connected, selected server ("Saved as").
    pub saved_name: Option<String>,
    /// The connected server's facts.
    pub facts: Option<FactsView>,
    /// The connected server's login mode.
    pub auth_mode: Option<AuthMode>,
    /// Whether the connected server lets a player make an account.
    pub allow_registration: bool,
    /// Whether the selected server has a launcher token.
    pub logged_in: bool,
    /// The authenticator step in progress (code, set-up or recovery codes), if any.
    pub auth_step: Option<AuthStepView>,
    /// The launch options.
    pub options: LaunchOptions,
    /// The path options in page order, with their states.
    pub paths: Vec<PathView>,
    /// The Proton builds found on this PC.
    pub proton_builds: Vec<ProtonView>,
    /// The Proton switches.
    pub proton_switches: Vec<SwitchView>,
    /// Whether the Proton options apply (not on Windows).
    pub uses_proton: bool,
    /// The page theme.
    pub theme: ThemeChoice,
    /// Where the settings are saved.
    pub settings_file: String,
    /// Whether the game the launcher started still runs.
    pub game_running: bool,
    /// Whether a launcher update downloads and installs; Play is off meanwhile.
    pub updating: bool,
    /// Whether the patched game copy of the Game option exists; Play is off until it does.
    pub game_ready: bool,
    /// Whether the game copy is being prepared; Play is off meanwhile.
    pub preparing: bool,
    /// Whether this launcher can prepare the game copy itself (on Windows).
    pub can_prepare: bool,
    /// The launcher version.
    pub version: &'static str,
}

/// The launcher state.
pub struct Session {
    settings_path: PathBuf,
    settings: Settings,
    /// The address of the server in use, as typed.
    server_input: String,
    connection: Option<(LauncherApi, LauncherInfo)>,
    status: Status,
    busy: bool,
    /// What the last scan of this PC found, for the Proton pick list.
    found: Found,
    /// The loopback proxy that carries the game's AWS calls to the server. It must outlive the
    /// game, so the session keeps it; dropping it stops the proxy.
    proxy: Option<AwsProxy>,
    game_running: bool,
    /// A launcher update downloads and installs; the launcher restarts after it.
    updating: bool,
    /// The patch script writes the patched game copy ([`crate::prepare`]).
    preparing: bool,
    /// The authenticator step of a password login in progress. Held in memory only.
    auth_step: Option<AuthStep>,
}

impl Session {
    /// The state from saved settings.
    pub fn new(settings_path: PathBuf, settings: Settings, found: Found) -> Self {
        let server_input = settings
            .selected_profile()
            .map(|profile| profile.server.clone())
            .unwrap_or_default();
        Self {
            settings_path,
            settings,
            server_input,
            connection: None,
            status: Status::not_connected(),
            busy: false,
            found,
            proxy: None,
            game_running: false,
            updating: false,
            preparing: false,
            auth_step: None,
        }
    }

    /// Uses `server` (the built-in server or a developer override, [`crate::server`]) whatever
    /// server the settings had selected.
    #[must_use]
    pub fn with_server(mut self, server: String) -> Self {
        self.server_input = server;
        self
    }

    /// The first job: a connection to the selected saved server, when there is one.
    pub fn start_job(&mut self) -> Option<Job> {
        let server = self.server_input.clone();
        (!server.is_empty())
            .then(|| self.connect(&server))
            .flatten()
    }

    /// The status line now.
    pub fn status(&self) -> &Status {
        &self.status
    }

    /// The folder of the settings file, which also holds the default prefix and the news cache.
    pub fn settings_dir(&self) -> PathBuf {
        folder_of(&self.settings_path)
    }

    /// The API of the connected server.
    pub fn api(&self) -> Option<&LauncherApi> {
        self.connection.as_ref().map(|(api, _)| api)
    }

    fn save(&mut self) {
        if let Err(error) = self.settings.save(&self.settings_path) {
            self.status = Status::error(error.to_string());
        }
    }

    /// Marks a call as running with `status`, and boxes its job.
    fn begin(&mut self, status: Status, job: impl FnOnce() -> Event + Send + 'static) -> Job {
        self.status = status;
        self.busy = true;
        Box::new(job)
    }

    /// The connection and the token of the selected server, when both are there.
    fn logged_in_connection(&self) -> Option<(LauncherApi, LauncherInfo, String)> {
        let (api, info) = self.connection.clone()?;
        let token = self.settings.token()?.to_owned();
        Some((api, info, token))
    }

    /// Connects to the server typed as `input`. A bad address is an error and starts no call.
    pub fn connect(&mut self, input: &str) -> Option<Job> {
        if self.busy {
            return None;
        }
        self.server_input = input.trim().to_owned();
        let base = match launcher_base_url(&self.server_input) {
            Ok(base) => base,
            Err(error) => {
                self.status = Status::error(error.to_string());
                return None;
            }
        };
        self.connection = None;
        let server = self.server_input.clone();
        let status = Status::new(Tone::Busy, "connecting", "Connecting to the server.");
        Some(self.begin(status, move || {
            match LauncherApi::new(base).and_then(|api| api.info().map(|info| (api, info))) {
                Ok((api, info)) => Event::Connected(server, api, info),
                Err(error) => Event::Failed(friendly(&error)),
            }
        }))
    }

    /// Connects again to the server in use (after a failed connection).
    pub fn reconnect(&mut self) -> Option<Job> {
        let server = self.server_input.clone();
        self.connect(&server)
    }

    /// Logs in with a user name and password.
    pub fn log_in(&mut self, username: String, password: String) -> Option<Job> {
        if self.busy {
            return None;
        }
        let (api, _) = self.connection.clone()?;
        let credentials = PasswordCredentials { username, password };
        let status = Status::new(
            Tone::Busy,
            "logging in",
            "Checking the user name and password.",
        );
        self.auth_step = None;
        Some(
            self.begin(status, move || match api.login_v2(&credentials) {
                Ok(Some(step)) => Event::Step(step),
                // A server from before the authenticator step.
                Ok(None) => match api.login(&credentials) {
                    Ok(session) => Event::LoggedIn(session.launcher_token),
                    Err(error) => failure(&error),
                },
                Err(error) => failure(&error),
            }),
        )
    }

    /// Makes a password account, then logs in. A bad email address or a short password is an
    /// error and starts no call.
    pub fn sign_up(&mut self, email: String, username: String, password: String) -> Option<Job> {
        if self.busy {
            return None;
        }
        let (api, _) = self.connection.clone()?;
        let email = email.trim().to_owned();
        if !email_looks_valid(&email) {
            self.status = Status::error("That email address does not look right.");
            return None;
        }
        if !(PASSWORD_MIN_LEN..=PASSWORD_MAX_LEN).contains(&password.len()) {
            self.status = Status::error("Passwords are 8 to 128 characters.");
            return None;
        }
        let request = RegisterRequest {
            username,
            password,
            email,
        };
        let status = Status::new(Tone::Busy, "signing up", "Making the account.");
        self.auth_step = None;
        Some(self.begin(status, move || match api.register_v2(&request) {
            Ok(Some(step)) => Event::Step(step),
            Ok(None) => match api.register(&request) {
                Ok(session) => Event::LoggedIn(session.launcher_token),
                Err(error) => failure(&error),
            },
            Err(error) => failure(&error),
        }))
    }

    /// Sends the authenticator code (or, at login, a recovery code) of the pending sign-in. A
    /// code that cannot be right is an error and starts no call.
    pub fn submit_code(&mut self, code: &str) -> Option<Job> {
        if self.busy {
            return None;
        }
        let (api, _) = self.connection.clone()?;
        let step = self.auth_step.as_ref()?;
        let pending_token = step.pending_token()?.to_owned();
        let enrolling = matches!(step, AuthStep::Enrol { .. });
        let code = cleaned_code(code);
        if !code_looks_valid(&code, enrolling) {
            self.status = Status::error(if enrolling {
                "Enter the 6 digits the app shows."
            } else {
                "Enter the 6 digits the app shows, or a recovery code."
            });
            return None;
        }
        let request = SecondFactorRequest {
            pending_token,
            code,
        };
        let status = Status::new(Tone::Busy, "checking", "Checking the code.");
        Some(
            self.begin(status, move || match api.second_factor(&request) {
                Ok(step) => Event::Step(step),
                Err(error) => match &error {
                    ApiError::Server { code, .. } if code == INVALID_CODE => {
                        Event::CodeRefused(friendly(&error))
                    }
                    ApiError::Server { code, .. }
                        if BACK_TO_LOGIN_CODES.contains(&code.as_str()) =>
                    {
                        Event::BackToLogin(friendly(&error))
                    }
                    _ => failure(&error),
                },
            }),
        )
    }

    /// Sends the email asked for an older account. A bad address is an error and starts no call.
    pub fn submit_email(&mut self, email: &str) -> Option<Job> {
        if self.busy {
            return None;
        }
        let (api, _) = self.connection.clone()?;
        let Some(AuthStep::Email { pending_token }) = &self.auth_step else {
            return None;
        };
        let email = email.trim().to_owned();
        if !email_looks_valid(&email) {
            self.status = Status::error("That email address does not look right.");
            return None;
        }
        let request = EmailRequest {
            pending_token: pending_token.clone(),
            email,
        };
        let status = Status::new(Tone::Busy, "saving", "Saving the email address.");
        Some(self.begin(status, move || match api.add_email(&request) {
            Ok(step) => Event::Step(step),
            Err(error) => match &error {
                // Same token: ask again.
                ApiError::Server { code, .. } if EMAIL_REFUSED_CODES.contains(&code.as_str()) => {
                    Event::CodeRefused(friendly(&error))
                }
                ApiError::Server { code, .. } if BACK_TO_LOGIN_CODES.contains(&code.as_str()) => {
                    Event::BackToLogin(friendly(&error))
                }
                _ => failure(&error),
            },
        }))
    }

    /// Leaves the code or set-up screen for the password screen.
    pub fn cancel_second_factor(&mut self) {
        if self.busy || matches!(self.auth_step, Some(AuthStep::Recovery { .. })) {
            return;
        }
        self.auth_step = None;
        self.status = Status::new(Tone::Idle, "logged out", "Log in to play.");
    }

    /// The player saved the recovery codes; they are dropped from memory.
    pub fn recovery_saved(&mut self) {
        if matches!(self.auth_step, Some(AuthStep::Recovery { .. })) {
            self.auth_step = None;
            self.status = Status::new(Tone::Ready, "logged in", "Press Play to start the game.");
        }
    }

    /// The recovery codes as file text, while they are shown.
    pub fn recovery_codes_text(&self) -> Option<String> {
        match &self.auth_step {
            Some(AuthStep::Recovery { codes }) => Some(recovery_file_text(codes)),
            _ => None,
        }
    }

    /// The server and game data folder for an interface update pass: logged in, no game running,
    /// and the Game option inside a game install.
    pub fn patch_target(&self) -> Option<(LauncherApi, PathBuf)> {
        if self.game_running || self.auth_step.is_some() || self.settings.token().is_none() {
            return None;
        }
        let (api, _) = self.connection.clone()?;
        let assets = crate::client_patch::assets_dir(Path::new(&self.settings.options.game_exe))?;
        Some((api, assets))
    }

    /// The game data folder of the Game option, when it exists (for removing the update).
    pub fn assets_dir(&self) -> Option<PathBuf> {
        crate::client_patch::assets_dir(Path::new(&self.settings.options.game_exe))
    }

    /// Whether the game the launcher started still runs.
    pub fn game_running(&self) -> bool {
        self.game_running
    }

    /// Takes a `v2` sign-in step.
    fn take_step(&mut self, step: LoginStep) {
        match step {
            LoginStep::EmailRequired { pending_token, .. } => {
                self.auth_step = Some(AuthStep::Email { pending_token });
                self.status = Status::new(
                    Tone::Busy,
                    "email needed",
                    "Add an email address to your account to go on.",
                );
            }
            LoginStep::Session { launcher_token, .. } => self.logged_in(launcher_token),
            LoginStep::SecondFactor { pending_token, .. } => {
                self.auth_step = Some(AuthStep::Code { pending_token });
                self.status = Status::new(
                    Tone::Busy,
                    "code needed",
                    "Enter the 6-digit code from your authenticator app.",
                );
            }
            LoginStep::Enrol {
                pending_token,
                secret,
                otpauth_uri,
                issuer,
                account_name,
                ..
            } => {
                let Some(qr) = qr_data_url(&otpauth_uri) else {
                    self.auth_step = None;
                    self.status = Status::error("The set-up code from the server is not valid.");
                    return;
                };
                // Each password step gives a new secret: this replaces any older QR code.
                self.auth_step = Some(AuthStep::Enrol {
                    pending_token,
                    secret,
                    qr,
                    account_name,
                    issuer,
                });
                self.status = Status::new(
                    Tone::Busy,
                    "set up",
                    "Set up your authenticator app to finish signing in.",
                );
            }
            LoginStep::Enrolled {
                launcher_token,
                recovery_codes,
                ..
            } => {
                self.logged_in(launcher_token);
                self.auth_step = Some(AuthStep::Recovery {
                    codes: recovery_codes,
                });
                self.status = Status::new(
                    Tone::Ready,
                    "set up",
                    "Your authenticator is set up. Save your recovery codes.",
                );
            }
        }
    }

    /// Keeps `token` as the selected server's login.
    fn logged_in(&mut self, token: String) {
        self.auth_step = None;
        self.status = Status::new(Tone::Ready, "logged in", "Press Play to start the game.");
        self.settings.set_token(Some(token));
        self.save();
    }

    /// Opens Discord's login page in the browser and waits for the login.
    pub fn discord_log_in(&mut self) -> Option<Job> {
        if self.busy {
            return None;
        }
        let (api, _) = self.connection.clone()?;
        let status = Status::new(
            Tone::Busy,
            "logging in",
            "Finish the login in your browser.",
        );
        Some(self.begin(status, move || {
            let start = match api.discord_start() {
                Ok(start) => start,
                Err(error) => return failure(&error),
            };
            let page = match discord_login_page(&start.authorize_url) {
                Ok(page) => page,
                Err(error) => return failure(&error),
            };
            if let Err(error) = open_outside(page.as_str()) {
                return Event::Failed(format!("cannot open the browser: {error}"));
            }
            wait_for_discord(&api, &start.state)
        }))
    }

    /// Starts the loopback proxy, then returns the job that checks the launch, gets a game
    /// session key and starts the game. Nothing starts while the game runs.
    pub fn play(&mut self) -> Option<Job> {
        if self.busy || self.game_running || self.updating || self.preparing {
            return None;
        }
        if self.auth_step.is_some() {
            return None;
        }
        let (api, info, token) = self.logged_in_connection()?;
        // Start the loopback proxy before the game and keep it for the session, so the game's
        // AWS calls reach the server for its whole run. A new play replaces it.
        self.proxy = None;
        match AwsProxy::start(&info.aws_mirror, api.host_name(), api.port()) {
            Ok(proxy) => self.proxy = Some(proxy),
            // Undying: a second launcher on this PC uses the first one's proxy (same port,
            // no account in it). Keep the first launcher open while the second game runs.
            Err(crate::aws_proxy::ProxyError::Bind(error))
                if error.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(error) => {
                self.status = Status::error(error.to_string());
                return None;
            }
        }
        let options = self.settings.options.clone();
        let status = Status::new(
            Tone::Busy,
            "starting",
            "Getting a game session and starting the game.",
        );
        #[cfg(not(windows))]
        let job = linux_play_job(
            api,
            info,
            token,
            options,
            self.settings_path.with_file_name(NETWORK_DIR),
            self.settings_dir(),
        );
        #[cfg(windows)]
        let job = windows_play_job(api, info, token, options);
        Some(self.begin(status, job))
    }

    /// Ends the launcher session on the server.
    pub fn log_out(&mut self) -> Option<Job> {
        if self.busy {
            return None;
        }
        let (api, _, token) = self.logged_in_connection()?;
        let status = Status::new(Tone::Busy, "logging out", "Ending the session.");
        Some(self.begin(status, move || match api.logout(&token) {
            Ok(()) => Event::LoggedOut,
            Err(error) => failure(&error),
        }))
    }

    /// Saves `name` as the selected server's name; an empty name keeps the old one.
    pub fn rename(&mut self, name: &str) {
        let Some(server) = self.settings.selected.clone() else {
            return;
        };
        self.settings.rename(&server, name);
        self.save();
    }

    /// Forgets the selected server and its login, and leaves it.
    pub fn remove(&mut self) {
        if self.busy {
            return;
        }
        let Some(server) = self.settings.selected.clone() else {
            return;
        };
        self.settings.remove(&server);
        self.connection = None;
        self.server_input.clear();
        self.status = Status::not_connected();
        self.save();
    }

    /// Saves new launch options.
    pub fn set_options(&mut self, options: LaunchOptions) {
        self.settings.options = options;
        self.save();
    }

    /// Scans this PC again and fills the empty game and Steam paths.
    pub fn find_paths(&mut self) {
        self.found = steam::scan(|name| std::env::var(name).ok());
        self.settings.options.fill_from_scan(&self.found);
        self.save();
    }

    /// Saves the page theme.
    pub fn set_theme(&mut self, theme: ThemeChoice) {
        if self.settings.theme != theme {
            self.settings.theme = theme;
            self.save();
        }
    }

    /// Takes the result of a job. Returns the game process when the game started, for the
    /// caller to watch ([`Self::game_ended`]).
    pub fn apply(&mut self, event: Event) -> Option<Child> {
        self.busy = false;
        match event {
            Event::Connected(server, api, info) => {
                self.status = Status::new(
                    Tone::Ready,
                    "connected",
                    format!("Connected to {}.", info.server_name),
                );
                self.settings.connected(&server, &info.server_name);
                self.connection = Some((api, info));
                self.save();
                None
            }
            Event::LoggedIn(token) => {
                self.logged_in(token);
                None
            }
            Event::Step(step) => {
                self.take_step(step);
                None
            }
            Event::CodeRefused(message) => {
                self.status = Status::error(message);
                None
            }
            Event::BackToLogin(message) => {
                self.auth_step = None;
                self.status = Status::error(message);
                None
            }
            Event::GameStarted(child) => {
                self.status = Status::new(Tone::Ready, "game started", "The game process started.");
                self.game_running = true;
                Some(child)
            }
            Event::LoggedOut => {
                self.status = Status::new(Tone::Idle, "logged out", "Log in to play.");
                self.settings.set_token(None);
                self.save();
                None
            }
            Event::SessionExpired => {
                self.status = Status::new(
                    Tone::Fault,
                    "login expired",
                    "Your login expired. Log in again.",
                );
                self.settings.set_token(None);
                self.save();
                None
            }
            Event::Failed(message) => {
                self.status = Status::error(message);
                None
            }
        }
    }

    /// The game process ended. The status of a running call stays.
    pub fn game_ended(&mut self) {
        self.game_running = false;
        if !self.busy {
            self.status = Status::new(
                Tone::Ready,
                "game closed",
                "Press Play to start the game again.",
            );
        }
    }

    /// Marks a launcher update as started, so no game starts until the launcher restarts.
    ///
    /// # Errors
    /// The text to show when the update cannot start now: the game runs, or a call runs.
    pub fn begin_update(&mut self) -> Result<(), &'static str> {
        if self.game_running {
            return Err(GAME_RUNNING_REFUSAL);
        }
        if self.busy {
            return Err(BUSY_REFUSAL);
        }
        self.updating = true;
        Ok(())
    }

    /// The update failed; Play works again.
    pub fn end_update(&mut self) {
        self.updating = false;
    }

    /// Whether the Game option points at a patched game copy that exists.
    pub fn game_ready(&self) -> bool {
        let exe = Path::new(&self.settings.options.game_exe);
        is_patched_exe(exe) && exe.is_file()
    }

    /// Whether the launcher should prepare the game copy by itself: it can, and the patched copy
    /// is missing.
    pub fn needs_prepare(&self) -> bool {
        CAN_PREPARE && !self.game_ready()
    }

    /// The game folder the Game option names, when the official game executable is in it: the
    /// option itself (a player may enter the `Bin64` folder) or the folder of the file it names.
    /// Without one the patch script looks for the game in the Steam libraries itself.
    fn official_game_folder(&self) -> Option<PathBuf> {
        let typed = Path::new(&self.settings.options.game_exe);
        if typed.as_os_str().is_empty() {
            return None;
        }
        [Some(typed), typed.parent()]
            .into_iter()
            .flatten()
            .find(|folder| folder.join(OFFICIAL_EXE_NAME).is_file())
            .map(Path::to_path_buf)
    }

    /// Marks the game preparation as started, so no game starts until it ends
    /// ([`Self::end_prepare`]). Returns the game folder to give to the patch script, when the Game
    /// option names one.
    ///
    /// # Errors
    /// The text to show when the preparation cannot start now: the game runs, a preparation
    /// already runs, or a call or a launcher update runs.
    pub fn begin_prepare(&mut self) -> Result<Option<PathBuf>, &'static str> {
        if self.game_running {
            return Err(PREPARE_GAME_RUNNING_REFUSAL);
        }
        if self.preparing {
            return Err(PREPARE_RUNNING_REFUSAL);
        }
        if self.busy || self.updating {
            return Err(BUSY_REFUSAL);
        }
        self.preparing = true;
        Ok(self.official_game_folder())
    }

    /// The game preparation ended. `exe` is the patched copy it wrote, which becomes the Game
    /// option; `None` (it failed) keeps the option.
    pub fn end_prepare(&mut self, exe: Option<PathBuf>) {
        self.preparing = false;
        if let Some(exe) = exe {
            self.settings.options.game_exe = exe.display().to_string();
            self.save();
        }
    }

    fn path_views(&self) -> Vec<PathView> {
        let options = &self.settings.options;
        let default_prefix = self
            .settings_dir()
            .join(DEFAULT_PREFIX_DIR)
            .display()
            .to_string();
        let mut rows = vec![(
            "game_exe",
            "Game",
            &options.game_exe,
            PATCHED_EXE_NAME.to_owned(),
            PathCheck::RequiredFile,
        )];
        if USES_PROTON {
            rows.push((
                "proton",
                "Proton",
                &options.proton,
                "proton".to_owned(),
                PathCheck::RequiredFile,
            ));
            rows.push((
                "prefix",
                "Prefix",
                &options.prefix,
                default_prefix,
                PathCheck::Prefix,
            ));
            rows.push((
                "steam_install",
                "Steam",
                &options.steam_install,
                "Steam folder".to_owned(),
                PathCheck::RequiredFolder,
            ));
        }
        rows.push((
            "override_config",
            "Override",
            &options.override_config,
            "ClientOverride.json (optional)".to_owned(),
            PathCheck::OptionalFile,
        ));
        rows.into_iter()
            .map(|(field, label, value, hint, check)| {
                let (tone, word) = path_state(value, check);
                PathView {
                    field,
                    label,
                    hint,
                    tone,
                    word,
                }
            })
            .collect()
    }

    /// Everything the page shows now.
    pub fn view(&self) -> View {
        let selected = self.settings.selected.as_deref();
        let servers = self
            .settings
            .profiles
            .iter()
            .map(|profile| ServerView {
                server: profile.server.clone(),
                name: profile.name.clone(),
                selected: selected.is_some_and(|server| same_server(server, &profile.server)),
            })
            .collect();
        let info = self.connection.as_ref().map(|(_, info)| info);
        let facts = self.connection.as_ref().map(|(_, info)| FactsView {
            login: auth_mode_name(info.auth_mode),
            sign_up: (info.auth_mode == AuthMode::Password).then_some(if info.allow_registration {
                "Open"
            } else {
                "Closed"
            }),
        });
        let saved_name = self
            .connection
            .as_ref()
            .and(self.settings.selected_profile())
            .map(|profile| profile.name.clone());
        View {
            status: self.status.clone(),
            busy: self.busy,
            servers,
            server_input: self.server_input.clone(),
            server_name: info.map(|info| info.server_name.clone()),
            saved_name,
            facts,
            auth_mode: info.map(|info| info.auth_mode),
            allow_registration: info.is_some_and(|info| info.allow_registration),
            logged_in: self.settings.token().is_some(),
            auth_step: self.auth_step.as_ref().map(AuthStep::view),
            options: self.settings.options.clone(),
            paths: self.path_views(),
            proton_builds: self
                .found
                .protons
                .iter()
                .map(|build| ProtonView {
                    name: build.name.clone(),
                    program: build.program.display().to_string(),
                })
                .collect(),
            proton_switches: ProtonSwitch::ALL
                .iter()
                .map(|&key| SwitchView {
                    key,
                    label: key.label(),
                    on: self.settings.options.proton_switches.contains(&key),
                })
                .collect(),
            uses_proton: USES_PROTON,
            theme: self.settings.theme,
            settings_file: self.settings_path.display().to_string(),
            game_running: self.game_running,
            updating: self.updating,
            game_ready: self.game_ready(),
            preparing: self.preparing,
            can_prepare: CAN_PREPARE,
            version: VERSION,
        }
    }
}

#[cfg(test)]
mod tests {
    use nw_protocol::aws_mirror::{AwsMirror, CLIENT_PING_PORT};

    use super::*;

    fn session() -> (tempfile::TempDir, Session) {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("settings.json");
        let session = Session::new(path, Settings::default(), Found::default());
        (dir, session)
    }

    fn api() -> LauncherApi {
        LauncherApi::new("https://login.example.org".to_owned()).expect("api")
    }

    fn info() -> LauncherInfo {
        LauncherInfo {
            server_name: "Test world".to_owned(),
            auth_mode: AuthMode::Password,
            allow_registration: true,
            launch_arguments: Vec::new(),
            aws_mirror: AwsMirror {
                hosts: Vec::new(),
                certificate_pem: String::new(),
                ping_port: CLIENT_PING_PORT,
            },
        }
    }

    /// A process that ends at once.
    fn short_process() -> Child {
        #[cfg(windows)]
        let mut command = std::process::Command::new("cmd");
        #[cfg(windows)]
        command.args(["/C", "exit"]);
        #[cfg(not(windows))]
        let mut command = std::process::Command::new("true");
        command.spawn().expect("process")
    }

    #[test]
    fn the_windows_play_job_is_a_sendable_worker() {
        // Building the job (without running it) type-checks the whole Windows start path on Linux;
        // a job must be `Send + 'static`.
        fn assert_send_static<T: Send + 'static>(_: &T) {}
        let job = windows_play_job(api(), info(), "token".to_owned(), LaunchOptions::default());
        assert_send_static(&job);
    }

    #[test]
    fn play_waits_for_the_patched_game_copy() {
        let (dir, mut session) = session();
        assert!(!session.view().game_ready, "no Game option yet");
        assert_eq!(session.needs_prepare(), CAN_PREPARE);
        let folder = dir.path().join("Bin64");
        std::fs::create_dir_all(&folder).expect("folder");
        let retail = folder.join(OFFICIAL_EXE_NAME);
        std::fs::write(&retail, b"retail").expect("retail exe");
        session.set_options(LaunchOptions {
            game_exe: retail.display().to_string(),
            ..LaunchOptions::default()
        });
        assert!(
            !session.view().game_ready,
            "the retail exe is not the patched copy"
        );

        assert_eq!(session.begin_prepare(), Ok(Some(folder.clone())));
        assert!(session.view().preparing);
        assert_eq!(session.begin_prepare(), Err(PREPARE_RUNNING_REFUSAL));
        session.end_prepare(None);
        assert!(!session.view().preparing);
        assert!(
            !session.view().game_ready,
            "a failed preparation changes nothing"
        );

        let patched = folder.join(PATCHED_EXE_NAME);
        std::fs::write(&patched, b"patched").expect("patched exe");
        assert_eq!(session.begin_prepare(), Ok(Some(folder)));
        session.end_prepare(Some(patched.clone()));
        let view = session.view();
        assert!(view.game_ready);
        assert!(!view.preparing);
        assert_eq!(view.options.game_exe, patched.display().to_string());
        assert!(!session.needs_prepare());
    }

    #[test]
    fn a_new_launcher_with_no_server_is_not_connected() {
        let (_dir, mut session) = session();
        assert_eq!(session.status(), &Status::not_connected());
        assert_eq!(session.status().tone, Tone::Idle);
        assert!(session.start_job().is_none());
    }

    #[test]
    fn a_bad_address_is_an_error_and_starts_no_call() {
        let (_dir, mut session) = session();
        assert!(session.connect("localhost").is_none());
        assert_eq!(session.status().tone, Tone::Fault);
        assert!(!session.view().busy);
    }

    #[test]
    fn a_second_call_while_busy_starts_nothing() {
        let (_dir, mut session) = session();
        assert!(session.connect("example.org").is_some());
        assert!(session.view().busy);
        assert_eq!(session.status().word, "connecting");
        assert!(session.connect("example.org").is_none());
        session.apply(Event::Failed("server unreachable".to_owned()));
        assert!(!session.view().busy);
        assert!(session.connect("example.org").is_some());
    }

    #[test]
    fn events_set_the_state_word_and_the_saved_settings() {
        let (_dir, mut session) = session();
        session.apply(Event::Connected("example.org".to_owned(), api(), info()));
        assert_eq!(
            (session.status().tone, session.status().word),
            (Tone::Ready, "connected")
        );
        assert_eq!(session.status().detail, "Connected to Test world.");
        session.apply(Event::LoggedIn("token".to_owned()));
        assert_eq!(session.status().word, "logged in");
        let saved = Settings::load(&session.settings_path).expect("load");
        let profile = saved.selected_profile().expect("the server is saved");
        assert_eq!(
            (profile.name.as_str(), profile.server.as_str()),
            ("Test world", "example.org"),
            "saved under the server's own name"
        );
        assert_eq!(saved.token(), Some("token"));
        assert_eq!(session.view().saved_name.as_deref(), Some("Test world"));
        assert!(session.view().logged_in);
        session.apply(Event::SessionExpired);
        assert_eq!(
            (session.status().tone, session.status().word),
            (Tone::Fault, "login expired")
        );
        assert!(!session.view().logged_in);
        session.apply(Event::Failed("server unreachable".to_owned()));
        assert_eq!(session.status(), &Status::error("server unreachable"));
    }

    #[test]
    fn a_saved_server_is_picked_renamed_and_removed() {
        let (_dir, mut session) = session();
        session.apply(Event::Connected("example.org".to_owned(), api(), info()));
        session.rename(" ");
        assert_eq!(
            session.view().saved_name.as_deref(),
            Some("Test world"),
            "an empty name keeps the old one"
        );
        session.rename("Main");
        let saved = Settings::load(&session.settings_path).expect("load");
        assert_eq!(saved.profiles[0].name, "Main");
        assert!(session.connect("example.org").is_some());
        assert_eq!(session.view().server_input, "example.org");
        session.apply(Event::Failed("stopped".to_owned()));
        session.remove();
        assert_eq!(session.status(), &Status::not_connected());
        let view = session.view();
        assert!(view.facts.is_none() && view.server_input.is_empty());
        let saved = Settings::load(&session.settings_path).expect("load");
        assert!(saved.profiles.is_empty() && saved.selected.is_none());
    }

    #[test]
    fn the_launcher_starts_on_the_selected_saved_server() {
        let dir = tempfile::tempdir().expect("dir");
        let mut settings = Settings::default();
        settings.connected("example.org", "Test world");
        settings.connected("local.example.org", "Local world");
        settings.connected("example.org", "Test world");
        let mut session =
            Session::new(dir.path().join("settings.json"), settings, Found::default());
        assert_eq!(session.view().server_input, "example.org");
        assert!(session.start_job().is_some());
        assert_eq!(session.status().word, "connecting");
        let servers = session.view().servers;
        assert_eq!(servers.len(), 2);
        assert!(servers[0].selected && !servers[1].selected);
    }

    #[test]
    fn game_started_returns_the_child_and_marks_the_game_running() {
        let (_dir, mut session) = session();
        let mut child = session
            .apply(Event::GameStarted(short_process()))
            .expect("the child to watch");
        assert!(session.view().game_running);
        assert!(
            session.play().is_none(),
            "no second start while the game runs"
        );
        child.wait().expect("wait");
        session.game_ended();
        assert!(!session.view().game_running);
        assert_eq!(session.status().word, "game closed");
    }

    #[test]
    fn play_and_log_out_need_a_login() {
        let (_dir, mut session) = session();
        assert!(session.play().is_none() && session.log_out().is_none());
        session.apply(Event::Connected("example.org".to_owned(), api(), info()));
        assert!(session.play().is_none() && session.log_out().is_none());
        assert!(session.log_in("a".to_owned(), "b".to_owned()).is_some());
    }

    #[test]
    fn the_view_serializes_in_camel_case() {
        let (_dir, session) = session();
        let json = serde_json::to_value(session.view()).expect("json");
        for key in [
            "gameRunning",
            "usesProton",
            "settingsFile",
            "serverInput",
            "protonSwitches",
        ] {
            assert!(json.get(key).is_some(), "{key}");
        }
        assert_eq!(json["status"]["tone"], "idle");
        assert_eq!(json["theme"], "night");
        assert_eq!(json["protonSwitches"][0]["key"], "log");
        assert_eq!(json["version"], VERSION);
    }

    #[test]
    fn path_states_name_what_is_wrong() {
        let dir = tempfile::tempdir().expect("dir");
        let folder = dir.path().display().to_string();
        let file = dir.path().join("BlightedNewWorld.exe");
        std::fs::write(&file, "").expect("file");
        let file = file.display().to_string();
        let missing = dir.path().join("none").display().to_string();
        let cases = [
            ("", PathCheck::RequiredFile, (Tone::Fault, "not set")),
            ("", PathCheck::OptionalFile, (Tone::Idle, "not set")),
            ("", PathCheck::Prefix, (Tone::Idle, "default")),
            (
                file.as_str(),
                PathCheck::RequiredFile,
                (Tone::Ready, "found"),
            ),
            (
                file.as_str(),
                PathCheck::RequiredFolder,
                (Tone::Fault, "missing"),
            ),
            (
                folder.as_str(),
                PathCheck::RequiredFolder,
                (Tone::Ready, "found"),
            ),
            (
                missing.as_str(),
                PathCheck::OptionalFile,
                (Tone::Fault, "missing"),
            ),
            (folder.as_str(), PathCheck::Prefix, (Tone::Ready, "found")),
            (missing.as_str(), PathCheck::Prefix, (Tone::Idle, "new")),
            (
                "/x/steamapps/compatdata/1063730",
                PathCheck::Prefix,
                (Tone::Fault, "retail"),
            ),
        ];
        for (value, check, state) in cases {
            assert_eq!(path_state(value, check), state, "{value:?} {check:?}");
        }
    }

    #[test]
    fn login_modes_have_plain_names() {
        assert_eq!(auth_mode_name(AuthMode::Discord), "Discord");
        assert_eq!(auth_mode_name(AuthMode::Password), "Username and password");
    }

    #[test]
    fn an_update_waits_for_the_game_and_stops_play() {
        let (_dir, mut session) = session();
        let mut child = session
            .apply(Event::GameStarted(short_process()))
            .expect("the child to watch");
        assert_eq!(session.begin_update(), Err(GAME_RUNNING_REFUSAL));
        child.wait().expect("wait");
        session.game_ended();
        assert!(session.connect("example.org").is_some());
        assert_eq!(session.begin_update(), Err(BUSY_REFUSAL));
        session.apply(Event::Connected("example.org".to_owned(), api(), info()));
        session.apply(Event::LoggedIn("token".to_owned()));
        assert_eq!(session.begin_update(), Ok(()));
        assert!(session.view().updating);
        assert!(
            session.play().is_none(),
            "no game starts while the update installs"
        );
        session.end_update();
        assert!(!session.view().updating);
    }

    #[test]
    fn a_job_that_panics_ends_as_a_failure() {
        let job: Job = Box::new(|| panic!("broken job"));
        assert!(matches!(run_guarded(job), Event::Failed(text) if text == CALL_STOPPED));
        let job: Job = Box::new(|| Event::LoggedOut);
        assert!(matches!(run_guarded(job), Event::LoggedOut));
    }

    #[test]
    fn the_end_of_the_game_keeps_the_status_of_a_running_call() {
        let (_dir, mut session) = session();
        let mut child = session
            .apply(Event::GameStarted(short_process()))
            .expect("the child to watch");
        child.wait().expect("wait");
        assert!(session.connect("example.org").is_some());
        session.game_ended();
        assert_eq!(session.status().word, "connecting");
    }
}

#[cfg(test)]
mod sign_up_tests {
    use super::*;

    #[test]
    fn email_addresses_are_checked() {
        for good in ["ada@example.org", "a.b+c@mail.example.co.uk"] {
            assert!(email_looks_valid(good), "{good}");
        }
        for bad in [
            "",
            "ada",
            "ada@",
            "@example.org",
            "ada@example",
            "a b@example.org",
            "a@b@c.org",
            "ada@example.",
        ] {
            assert!(!email_looks_valid(bad), "{bad}");
        }
    }

    #[test]
    fn server_codes_get_friendly_text_without_the_address() {
        let server = |code: &str| ApiError::Server {
            status: 400,
            code: code.to_owned(),
            message: "raw".to_owned(),
        };
        for code in [
            "invalid_email",
            "email_taken",
            "username_taken",
            "weak_password",
            "rate_limited",
        ] {
            assert_ne!(friendly(&server(code)), "raw", "{code}");
        }
        assert_eq!(friendly(&server("something_new")), "raw");
    }
}

/// The authenticator step against fake servers shaped like `totp-contract.md`.
#[cfg(test)]
mod second_factor_flow_tests {
    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use nw_protocol::aws_mirror::{AwsMirror, CLIENT_PING_PORT};
    use nw_protocol::launcher_api::{ErrorBody, LOGIN_PATH};
    use serde_json::{Value, json};

    use super::*;
    use crate::api::{EMAIL_PATH, SECOND_FACTOR_PATH, V2_LOGIN_PATH, V2_REGISTER_PATH};
    use crate::test_server::serve;

    const URI: &str = "otpauth://totp/Project%20Undying:ada?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Project%20Undying&algorithm=SHA1&digits=6&period=30";

    fn error(status: StatusCode, code: &str, message: &str) -> (StatusCode, Json<ErrorBody>) {
        (
            status,
            Json(ErrorBody {
                code: code.to_owned(),
                message: message.to_owned(),
            }),
        )
    }

    /// A connected session on the fake server `router`.
    fn connected(router: Router) -> (tempfile::TempDir, Session) {
        crate::install_crypto_provider();
        let dir = tempfile::tempdir().expect("dir");
        let mut session = Session::new(
            dir.path().join("settings.json"),
            Settings::default(),
            Found::default(),
        );
        let info = LauncherInfo {
            server_name: "Test world".to_owned(),
            auth_mode: AuthMode::Password,
            allow_registration: true,
            launch_arguments: Vec::new(),
            aws_mirror: AwsMirror {
                hosts: Vec::new(),
                certificate_pem: String::new(),
                ping_port: CLIENT_PING_PORT,
            },
        };
        let api = LauncherApi::new(serve(router)).expect("api");
        session.apply(Event::Connected("example.org".to_owned(), api, info));
        (dir, session)
    }

    fn run(session: &mut Session, job: Option<Job>) {
        let event = run_guarded(job.expect("a call starts"));
        session.apply(event);
    }

    fn step_kind(session: &Session) -> Option<String> {
        session
            .view()
            .auth_step
            .map(|step| serde_json::to_value(step).expect("json")["kind"].to_string())
    }

    #[test]
    fn a_server_with_the_switch_off_logs_in_after_the_password() {
        let (_dir, mut session) = connected(Router::new().route(
            V2_LOGIN_PATH,
            post(|| async { Json(json!({"step":"session","launcher_token":"t1","expires_at":1})) }),
        ));
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        assert!(session.view().logged_in);
        assert_eq!(session.settings.token(), Some("t1"));
        assert_eq!(step_kind(&session), None);
    }

    #[test]
    fn an_older_server_without_v2_uses_the_old_login() {
        let (_dir, mut session) = connected(Router::new().route(
            LOGIN_PATH,
            post(|| async { Json(json!({"launcher_token":"old","expires_at":1})) }),
        ));
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        assert_eq!(session.settings.token(), Some("old"));
    }

    #[test]
    fn a_wrong_code_asks_again_and_a_right_one_logs_in() {
        let (_dir, mut session) = connected(
            Router::new()
                .route(
                    V2_LOGIN_PATH,
                    post(|| async {
                        Json(json!({"step":"second_factor","pending_token":"p_1","pending_expires_at":5}))
                    }),
                )
                .route(
                    SECOND_FACTOR_PATH,
                    post(|Json(body): Json<Value>| async move {
                        if body["pending_token"] == "p_1" && body["code"] == "123456" {
                            Ok(Json(json!({"step":"session","launcher_token":"t2","expires_at":1})))
                        } else {
                            Err(error(StatusCode::UNAUTHORIZED, "invalid_code", "wrong"))
                        }
                    }),
                ),
        );
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        assert_eq!(step_kind(&session).as_deref(), Some("\"code\""));
        assert!(!session.view().logged_in);
        assert!(session.play().is_none());
        assert!(session.submit_code("12").is_none(), "too short: no call");
        let job = session.submit_code("654 321");
        run(&mut session, job);
        assert_eq!(step_kind(&session).as_deref(), Some("\"code\""), "kept");
        assert_eq!(session.status().tone, Tone::Fault);
        let job = session.submit_code("123 456");
        run(&mut session, job);
        assert_eq!(step_kind(&session), None);
        assert_eq!(session.settings.token(), Some("t2"));
    }

    #[test]
    fn enrolment_shows_a_qr_code_then_the_recovery_codes_once() {
        let (_dir, mut session) = connected(
            Router::new()
                .route(
                    V2_REGISTER_PATH,
                    post(|Json(body): Json<Value>| async move {
                        assert_eq!(body["email"], "ada@example.org");
                        Json(json!({"step":"enrol","pending_token":"p_e","pending_expires_at":5,
                            "secret":"JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP","otpauth_uri":URI,
                            "issuer":"Project Undying","account_name":"ada","digits":6,"period":30}))
                    }),
                )
                .route(
                    SECOND_FACTOR_PATH,
                    post(|| async {
                        Json(json!({"step":"enrolled","launcher_token":"t3","expires_at":1,
                            "recovery_codes":["abcde-fghij","klmno-pqrst"]}))
                    }),
                ),
        );
        let job = session.sign_up(
            "ada@example.org".to_owned(),
            "ada".to_owned(),
            "password-ok".to_owned(),
        );
        run(&mut session, job);
        let view = serde_json::to_value(session.view().auth_step).expect("json");
        assert_eq!(view["kind"], "enrol");
        assert!(
            view["qr"]
                .as_str()
                .expect("qr")
                .starts_with("data:image/svg+xml;base64,")
        );
        assert_eq!(view["secret"], "JBSW Y3DP EHPK 3PXP JBSW Y3DP EHPK 3PXP");
        assert!(
            session.submit_code("abcde-fghij").is_none(),
            "no recovery code at enrolment"
        );
        let job = session.submit_code("123456");
        run(&mut session, job);
        assert_eq!(session.settings.token(), Some("t3"));
        assert_eq!(step_kind(&session).as_deref(), Some("\"recovery\""));
        assert!(
            session.play().is_none(),
            "no play before the codes are saved"
        );
        let text = session.recovery_codes_text().expect("codes");
        assert!(text.contains("abcde-fghij") && text.contains("klmno-pqrst"));
        session.cancel_second_factor();
        assert!(
            session.recovery_codes_text().is_some(),
            "cancel does not skip the codes"
        );
        session.recovery_saved();
        assert_eq!(step_kind(&session), None);
        assert_eq!(session.recovery_codes_text(), None, "dropped from memory");
        let saved = std::fs::read_to_string(&session.settings_path).expect("settings");
        assert!(!saved.contains("abcde") && !saved.contains("JBSWY3DP") && !saved.contains("t3"));
    }

    #[test]
    fn an_expired_or_locked_sign_in_goes_back_to_the_password() {
        for (code, message) in [
            ("pending_expired", "expired"),
            ("second_factor_locked", "Try again in 15 minutes."),
        ] {
            let message = message.to_owned();
            let code = code.to_owned();
            let (_dir, mut session) = connected(
                Router::new()
                    .route(
                        V2_LOGIN_PATH,
                        post(|| async {
                            Json(json!({"step":"second_factor","pending_token":"p","pending_expires_at":5}))
                        }),
                    )
                    .route(
                        SECOND_FACTOR_PATH,
                        post(move || async move {
                            error(StatusCode::TOO_MANY_REQUESTS, &code, &message)
                        }),
                    ),
            );
            let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
            run(&mut session, job);
            let job = session.submit_code("123456");
            run(&mut session, job);
            assert_eq!(step_kind(&session), None);
            assert_eq!(session.status().tone, Tone::Fault);
        }
    }

    const B32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

    fn base32(bytes: &[u8]) -> String {
        let bits: Vec<bool> = bytes
            .iter()
            .flat_map(|b| (0..8).rev().map(move |i| b >> i & 1 == 1))
            .collect();
        bits.chunks(5)
            .map(|c| {
                let v = c
                    .iter()
                    .enumerate()
                    .fold(0, |v, (i, &b)| v | (usize::from(b) << (4 - i)));
                B32[v] as char
            })
            .collect()
    }

    fn unbase32(text: &str) -> Vec<u8> {
        let bits: Vec<bool> = text
            .bytes()
            .filter(|c| *c != b' ')
            .flat_map(|c| {
                let v = B32.iter().position(|x| *x == c).expect("base32");
                (0..5).rev().map(move |i| v >> i & 1 == 1)
            })
            .collect();
        bits.chunks_exact(8)
            .map(|c| c.iter().fold(0u8, |v, &b| v << 1 | u8::from(b)))
            .collect()
    }

    /// RFC 6238 code for time step `step` (HMAC-SHA1, 6 digits).
    fn totp(key: &[u8], step: u64) -> String {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
        let mac = ring::hmac::sign(&key, &step.to_be_bytes());
        let mac = mac.as_ref();
        let at = usize::from(mac[19] & 0x0f);
        let value =
            u32::from_be_bytes([mac[at], mac[at + 1], mac[at + 2], mac[at + 3]]) & 0x7fff_ffff;
        format!("{:06}", value % 1_000_000)
    }

    fn now_step() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs()
            / 30
    }

    #[test]
    fn totp_matches_the_rfc_6238_vector() {
        // RFC 6238 appendix B, SHA1, T = 59 s: 94287082 (8 digits).
        assert_eq!(totp(b"12345678901234567890", 1), "287082");
        assert_eq!(
            unbase32(&base32(b"12345678901234567890")),
            b"12345678901234567890"
        );
    }

    #[derive(Default)]
    struct Account {
        secret: Vec<u8>,
        confirmed: bool,
        used_steps: Vec<u64>,
        recovery: Vec<String>,
        pending: Vec<(String, bool)>,
        serial: u32,
        email: Option<String>,
        email_pending: Vec<String>,
        switch_off: bool,
    }

    fn norm(code: &str) -> String {
        code.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase()
    }

    type Shared = std::sync::Arc<std::sync::Mutex<Account>>;
    type Reply = Result<Json<Value>, (StatusCode, Json<ErrorBody>)>;

    /// The password step: `email_required` first for an account without email, then the step of
    /// the switch (`off`: session; `required`: enrol or second_factor).
    fn password_step(account: &Shared) -> Json<Value> {
        let mut a = account.lock().expect("lock");
        a.serial += 1;
        if a.email.is_none() {
            let token = format!("e_{}", a.serial);
            a.email_pending.push(token.clone());
            return Json(
                json!({"step":"email_required","pending_token":token,"pending_expires_at":9}),
            );
        }
        next_step(&mut a)
    }

    fn email_step(account: &Shared, body: &Value) -> Reply {
        let mut a = account.lock().expect("lock");
        let token = body["pending_token"].as_str().unwrap_or_default();
        let Some(at) = a.email_pending.iter().position(|t| t == token) else {
            return Err(error(
                StatusCode::UNAUTHORIZED,
                "pending_expired",
                "Start again.",
            ));
        };
        let email = body["email"].as_str().unwrap_or_default();
        if !email.contains('@') {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "invalid_email",
                "Not an email.",
            ));
        }
        if email == "taken@example.org" {
            return Err(error(StatusCode::CONFLICT, "email_taken", "Taken."));
        }
        a.email_pending.remove(at);
        a.email = Some(email.to_owned());
        a.serial += 1;
        Ok(next_step(&mut a))
    }

    fn next_step(a: &mut Account) -> Json<Value> {
        if a.switch_off {
            return Json(
                json!({"step":"session","launcher_token":format!("t_{}", a.serial),"expires_at":1}),
            );
        }
        let token = format!("p_{}", a.serial);
        if a.confirmed {
            a.pending.push((token.clone(), false));
            return Json(
                json!({"step":"second_factor","pending_token":token,"pending_expires_at":9}),
            );
        }
        use ring::rand::SecureRandom;
        let mut secret = [0u8; 20];
        ring::rand::SystemRandom::new()
            .fill(&mut secret)
            .expect("rand");
        a.secret = secret.to_vec();
        a.pending.push((token.clone(), true));
        let secret = base32(&secret);
        Json(
            json!({"step":"enrol","pending_token":token,"pending_expires_at":9,"secret":secret,
            "otpauth_uri":format!("otpauth://totp/Project%20Undying:ada?secret={secret}&issuer=Project%20Undying&algorithm=SHA1&digits=6&period=30"),
            "issuer":"Project Undying","account_name":"ada","digits":6,"period":30}),
        )
    }

    fn second_factor_step(account: &Shared, body: &Value) -> Reply {
        let mut a = account.lock().expect("lock");
        let token = body["pending_token"].as_str().unwrap_or_default();
        let Some(at) = a.pending.iter().position(|(t, _)| t == token) else {
            return Err(error(
                StatusCode::UNAUTHORIZED,
                "pending_expired",
                "Start again.",
            ));
        };
        let enrolling = a.pending[at].1;
        let code: String = body["code"]
            .as_str()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let now = now_step();
        let step = [now - 1, now, now + 1]
            .into_iter()
            .find(|s| totp(&a.secret, *s) == code && !a.used_steps.contains(s));
        let recovery = (!enrolling)
            .then(|| a.recovery.iter().position(|r| *r == norm(&code)))
            .flatten();
        if let Some(step) = step {
            a.used_steps.push(step);
        } else if let Some(r) = recovery {
            a.recovery.remove(r);
        } else {
            return Err(error(
                StatusCode::UNAUTHORIZED,
                "invalid_code",
                "Wrong code.",
            ));
        }
        a.pending.remove(at);
        a.serial += 1;
        let launcher_token = format!("t_{}", a.serial);
        if enrolling {
            a.confirmed = true;
            let codes: Vec<String> = (0..10).map(|i| format!("rcod{i}-x{i}y{i}z")).collect();
            a.recovery = codes.iter().map(|c| norm(c)).collect();
            return Ok(Json(
                json!({"step":"enrolled","launcher_token":launcher_token,
                "expires_at":1,"recovery_codes":codes}),
            ));
        }
        Ok(Json(
            json!({"step":"session","launcher_token":launcher_token,"expires_at":1}),
        ))
    }

    /// The stateful contract server for `account`.
    fn contract_server(account: &Shared) -> Router {
        let (a1, a2, a3, a4) = (
            account.clone(),
            account.clone(),
            account.clone(),
            account.clone(),
        );
        Router::new()
            .route(
                V2_REGISTER_PATH,
                post(move |Json(body): Json<Value>| async move {
                    a1.lock().expect("lock").email = body["email"].as_str().map(str::to_owned);
                    password_step(&a1)
                }),
            )
            .route(
                V2_LOGIN_PATH,
                post(move || async move { password_step(&a2) }),
            )
            .route(
                SECOND_FACTOR_PATH,
                post(move |Json(body): Json<Value>| async move { second_factor_step(&a3, &body) }),
            )
            .route(
                EMAIL_PATH,
                post(move |Json(body): Json<Value>| async move { email_step(&a4, &body) }),
            )
            .route(
                nw_protocol::launcher_api::LOGOUT_PATH,
                post(|| async { Json(json!({})) }),
            )
    }

    /// Older account without email, switch required: email step, enrol, codes, log out, log in
    /// with a computed code.
    #[test]
    fn an_older_account_adds_its_email_then_sets_up_the_app() {
        let account = Shared::default();
        let (_dir, mut session) = connected(contract_server(&account));
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        assert_eq!(step_kind(&session).as_deref(), Some("\"email\""));
        assert!(session.play().is_none());
        assert!(
            session.submit_code("123456").is_none(),
            "no code on the email screen"
        );
        assert!(
            session.submit_email("not-an-email").is_none(),
            "checked here first"
        );
        let job = session.submit_email("taken@example.org");
        run(&mut session, job);
        assert_eq!(
            step_kind(&session).as_deref(),
            Some("\"email\""),
            "taken: asked again"
        );
        assert_eq!(session.status().tone, Tone::Fault);
        let job = session.submit_email(" ada@example.org ");
        run(&mut session, job);
        assert_eq!(
            account.lock().expect("lock").email.as_deref(),
            Some("ada@example.org")
        );
        let view = serde_json::to_value(session.view().auth_step).expect("json");
        assert_eq!(view["kind"], "enrol");
        let key = unbase32(view["secret"].as_str().expect("secret"));
        let used = now_step();
        let job = session.submit_code(&totp(&key, used));
        run(&mut session, job);
        assert_eq!(step_kind(&session).as_deref(), Some("\"recovery\""));
        session.recovery_saved();
        assert!(session.view().logged_in);
        let job = session.log_out();
        run(&mut session, job);
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        assert_eq!(
            step_kind(&session).as_deref(),
            Some("\"code\""),
            "no email step again"
        );
        let job = session.submit_code(&totp(&key, used + 1));
        run(&mut session, job);
        assert!(session.view().logged_in);
    }

    /// Switch off: the email step leads straight to the session.
    #[test]
    fn with_the_switch_off_the_email_step_logs_in() {
        let account = Shared::default();
        account.lock().expect("lock").switch_off = true;
        let (_dir, mut session) = connected(contract_server(&account));
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        assert_eq!(step_kind(&session).as_deref(), Some("\"email\""));
        let job = session.submit_email("ada@example.org");
        run(&mut session, job);
        assert!(session.view().logged_in);
        assert_eq!(step_kind(&session), None);
        let saved = std::fs::read_to_string(&session.settings_path).expect("settings");
        assert!(!saved.contains("e_1"));
    }

    #[test]
    fn an_expired_email_step_goes_back_to_the_password() {
        let account = Shared::default();
        let (_dir, mut session) = connected(contract_server(&account));
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        account.lock().expect("lock").email_pending.clear();
        let job = session.submit_email("ada@example.org");
        run(&mut session, job);
        assert_eq!(step_kind(&session), None);
        assert_eq!(session.status().tone, Tone::Fault);
    }

    /// Enrol, log out, log in with a computed code, log out, log in with a recovery code.
    #[test]
    fn a_full_round_trip_with_real_codes() {
        let account = Shared::default();
        let (_dir, mut session) = connected(contract_server(&account));
        let job = session.sign_up(
            "ada@example.org".to_owned(),
            "Ada".to_owned(),
            "password-ok".to_owned(),
        );
        run(&mut session, job);
        let view = serde_json::to_value(session.view().auth_step).expect("json");
        assert_eq!(view["kind"], "enrol");
        let key = unbase32(view["secret"].as_str().expect("secret"));
        assert_eq!(
            key,
            account.lock().expect("lock").secret,
            "shown secret is the server's"
        );

        // A new password step gives a new secret; the screen follows it.
        session.cancel_second_factor();
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        let view = serde_json::to_value(session.view().auth_step).expect("json");
        let key = unbase32(view["secret"].as_str().expect("secret"));
        assert_eq!(
            key,
            account.lock().expect("lock").secret,
            "newest secret shown"
        );

        let used = now_step();
        let job = session.submit_code(&totp(&key, used));
        run(&mut session, job);
        assert_eq!(step_kind(&session).as_deref(), Some("\"recovery\""));
        let codes = session.recovery_codes_text().expect("codes");
        let first_code = codes
            .lines()
            .find(|l| l.trim().starts_with("rcod0"))
            .expect("code line")
            .trim()
            .to_owned();
        session.recovery_saved();
        assert!(session.view().logged_in);

        let job = session.log_out();
        run(&mut session, job);
        assert!(!session.view().logged_in);

        // Log in again with the app code of the next step (the last one is used up).
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        assert_eq!(step_kind(&session).as_deref(), Some("\"code\""));
        let job = session.submit_code(&totp(&key, used));
        run(&mut session, job);
        assert_eq!(
            step_kind(&session).as_deref(),
            Some("\"code\""),
            "a used code is refused"
        );
        let job = session.submit_code(&totp(&key, used + 1));
        run(&mut session, job);
        assert!(session.view().logged_in);

        let job = session.log_out();
        run(&mut session, job);
        let job = session.log_in("ada".to_owned(), "password-ok".to_owned());
        run(&mut session, job);
        let job = session.submit_code(&first_code.to_uppercase());
        run(&mut session, job);
        assert!(session.view().logged_in, "recovery code works");
        assert_eq!(account.lock().expect("lock").recovery.len(), 9, "used once");
        let saved = std::fs::read_to_string(&session.settings_path).expect("settings");
        assert!(!saved.contains("rcod") && !saved.contains(&base32(&key)[..8]));
    }

    #[test]
    fn errors_of_the_contract_have_friendly_text() {
        let server = |status: u16, code: &str, message: &str| ApiError::Server {
            status,
            code: code.to_owned(),
            message: message.to_owned(),
        };
        assert!(friendly(&server(426, "update_launcher", "raw")).contains("newer launcher"));
        assert_eq!(
            friendly(&server(
                429,
                "second_factor_locked",
                "Try again in 15 minutes."
            )),
            "Too many wrong codes. Try again in 15 minutes."
        );
        for code in [
            "invalid_code",
            "pending_expired",
            "rate_limited",
            "unavailable",
            "banned",
            "bad_request",
        ] {
            assert_ne!(friendly(&server(400, code, "raw")), "raw", "{code}");
        }
    }
}
