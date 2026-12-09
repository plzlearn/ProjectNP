// SPDX-License-Identifier: GPL-3.0-or-later
//! The bridge between the page (`bins/launcher/ui`) and the launcher: the Tauri commands the page
//! calls and the events it listens to. Each command changes the [`Session`] and sends the new
//! [`View`] as the `view` event. A call that waits on the network runs on a worker thread; the
//! news refresh, the game watch and the game preparation ([`crate::prepare`]) run on their own
//! threads too.

use std::process::Child;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::api::LauncherApi;
use crate::client_patch;
use crate::game::open_outside;
use crate::news::{NewsCache, NewsState, NewsView};
use crate::news_html::safe_link;
use crate::options::LaunchOptions;
use crate::prepare::{self, PrepareState, PrepareStep, PrepareView};
use crate::session::{Job, Session, View, run_guarded};
use crate::settings::ThemeChoice;
use crate::updates::{self, UpdateState, UpdateView};

/// Event with the [`View`], sent at each change.
pub const VIEW_EVENT: &str = "view";
/// Event with the interface update line (text or null), sent when it changes.
pub const PATCH_EVENT: &str = "patch";
/// Event with the [`NewsView`], sent when the news or a picture arrives.
pub const NEWS_EVENT: &str = "news";
/// Time between two looks at a running news refresh.
const NEWS_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// Start of a picture address the page shows.
const JPEG_DATA_PREFIX: &str = "data:image/jpeg;base64,";
/// Why a news link does not open.
const REFUSED_LINK: &str = "This link does not open: only web and mail links do.";

/// The launcher state the commands share.
pub struct AppState {
    session: Mutex<Session>,
    news: Mutex<NewsState>,
}

impl AppState {
    /// The shared state.
    pub fn new(session: Session, news: NewsState) -> Self {
        Self {
            session: Mutex::new(session),
            news: Mutex::new(news),
        }
    }
}

/// The interface update passes ([`client_patch`]): one at a time, and the quiet line they show.
#[derive(Default)]
pub struct PatchState {
    inner: Mutex<PatchInner>,
    idle: Condvar,
}

#[derive(Default)]
struct PatchInner {
    running: bool,
    /// The pass after login of this launch has started.
    after_login_started: bool,
    line: Option<String>,
}

impl PatchState {
    /// The line the page shows.
    pub fn line(&self) -> Option<String> {
        lock(&self.inner).line.clone()
    }

    fn set_line(&self, app: &AppHandle, line: Option<String>) {
        lock(&self.inner).line.clone_from(&line);
        let _ = app.emit(PATCH_EVENT, line);
    }

    /// Marks a pass as running; `false` when one already runs.
    fn begin(&self) -> bool {
        let mut inner = lock(&self.inner);
        if inner.running {
            return false;
        }
        inner.running = true;
        true
    }

    fn end(&self) {
        lock(&self.inner).running = false;
        self.idle.notify_all();
    }

    fn wait_idle(&self) {
        let mut inner = lock(&self.inner);
        while inner.running {
            inner = self
                .idle
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// One interface update pass, on the calling thread: nothing without a built-in key, without a
/// login or while the game runs. When a pass already runs, waits for it instead.
fn patch_pass(app: &AppHandle) {
    let settings_dir = lock(&app.state::<AppState>().session).settings_dir();
    let Some(key) = client_patch::signing_key(&settings_dir) else {
        return;
    };
    let Some((api, assets)) = lock(&app.state::<AppState>().session).patch_target() else {
        return;
    };
    let patch = app.state::<PatchState>();
    if !patch.begin() {
        patch.wait_idle();
        return;
    }
    let outcome = client_patch::run(&api, &assets, &key, |serial| {
        patch.set_line(app, Some(client_patch::applying_line(serial)));
    });
    if let Some(line) = outcome.line() {
        patch.set_line(app, Some(line));
    }
    patch.end();
}

/// Starts the first interface update pass of this launch on its own thread, once logged in.
fn start_patch_after_login(app: &AppHandle) {
    let ready = lock(&app.state::<AppState>().session)
        .patch_target()
        .is_some();
    {
        let state = app.state::<PatchState>();
        let mut inner = lock(&state.inner);
        if !ready || inner.after_login_started {
            return;
        }
        inner.after_login_started = true;
    }
    let app = app.clone();
    std::thread::spawn(move || patch_pass(&app));
}

/// The value behind `mutex`; a thread that panicked while holding it leaves a usable value.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sends the [`View`] to the page.
fn send_view(app: &AppHandle) {
    let view = lock(&app.state::<AppState>().session).view();
    // A closed window has nobody to tell.
    let _ = app.emit(VIEW_EVENT, view);
}

/// Starts the news refresh of the server of `api`, unless this launch already fetched it.
fn start_news(app: &AppHandle, api: LauncherApi) {
    {
        let state = app.state::<AppState>();
        let mut news = lock(&state.news);
        if !news.refresh_due(api.host()) {
            return;
        }
        news.start_refresh(api);
    }
    let app = app.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(NEWS_POLL_INTERVAL);
            let (changed, busy, view) = {
                let state = app.state::<AppState>();
                let mut news = lock(&state.news);
                let changed = news.poll();
                (changed, news.busy(), news.view())
            };
            if changed {
                let _ = app.emit(NEWS_EVENT, view);
            }
            if !busy {
                return;
            }
        }
    });
}

/// Waits for the game process to end, then tells the session and the page.
fn watch_game(app: &AppHandle, mut child: Child) {
    let app = app.clone();
    std::thread::spawn(move || {
        // An error means the process is gone too.
        let _ = child.wait();
        lock(&app.state::<AppState>().session).game_ended();
        send_view(&app);
    });
}

/// Sends the new view, then runs `job` (when there is one) on a worker thread and gives its
/// result to the session.
fn run_job(app: &AppHandle, job: Option<Job>) {
    send_view(app);
    let Some(job) = job else {
        return;
    };
    let app = app.clone();
    std::thread::spawn(move || {
        let event = run_guarded(job);
        let (child, api) = {
            let state = app.state::<AppState>();
            let mut session = lock(&state.session);
            let child = session.apply(event);
            (child, session.api().cloned())
        };
        if let Some(api) = api {
            start_news(&app, api);
        }
        start_patch_after_login(&app);
        if let Some(child) = child {
            watch_game(&app, child);
        }
        send_view(&app);
    });
}

/// Starts the game preparation on a worker thread: the patch script writes the patched game
/// copy, each line it prints goes to the page as the `prepare` event, and at its end the session
/// takes the copy as the Game option. Play is off until then ([`Session::begin_prepare`]).
///
/// # Errors
/// The text to show when the preparation cannot start now.
fn start_prepare(app: &AppHandle) -> Result<(), String> {
    let bin64 = lock(&app.state::<AppState>().session)
        .begin_prepare()
        .map_err(str::to_owned)?;
    app.state::<PrepareState>().show(
        app,
        PrepareView::Running {
            step: PrepareStep::Starting,
            line: String::new(),
        },
    );
    send_view(app);
    let app = app.clone();
    std::thread::spawn(move || {
        let state = app.state::<PrepareState>();
        let result = prepare::run(bin64.as_deref(), |step, line| {
            state.show(
                &app,
                PrepareView::Running {
                    step,
                    line: line.to_owned(),
                },
            );
        });
        let (exe, view) = match result {
            Ok(exe) => (Some(exe), PrepareView::Done),
            Err(error) => (
                None,
                PrepareView::Failed {
                    error: error.to_string(),
                },
            ),
        };
        lock(&app.state::<AppState>().session).end_prepare(exe);
        state.show(&app, view);
        send_view(&app);
    });
    Ok(())
}

/// The first jobs of the launcher: preparing the game copy when it is missing (on Windows), and
/// connecting to the selected saved server. Neither waits for the other.
pub fn start(app: &AppHandle) {
    let missing = lock(&app.state::<AppState>().session).needs_prepare();
    if missing {
        // Nothing else runs yet, so the session does not refuse; a failure shows on the page.
        let _ = start_prepare(app);
    }
    let job = lock(&app.state::<AppState>().session).start_job();
    run_job(app, job);
}

/// The link of a news post when it may open: web and mail links only.
fn checked_link(url: &str) -> Result<String, String> {
    safe_link(url).ok_or_else(|| REFUSED_LINK.to_owned())
}

/// The cached picture of post `id` as an address the page can show.
fn picture_data_url(cache: &NewsCache, id: i64) -> Option<String> {
    cache
        .load_picture(id)
        .map(|jpeg| format!("{JPEG_DATA_PREFIX}{}", STANDARD.encode(jpeg)))
}

/// Everything the page shows, apart from the news and the update.
#[tauri::command]
pub fn view(state: State<'_, AppState>) -> View {
    lock(&state.session).view()
}

/// Connects again to the built-in server (the page has no server field).
#[tauri::command]
pub fn reconnect(app: AppHandle, state: State<'_, AppState>) {
    let job = lock(&state.session).reconnect();
    run_job(&app, job);
}

/// Logs in with a user name and password. The password is only sent, never stored.
#[tauri::command]
pub fn log_in(app: AppHandle, state: State<'_, AppState>, username: String, password: String) {
    let job = lock(&state.session).log_in(username, password);
    run_job(&app, job);
}

/// Makes an account (email, user name, password) and logs in.
#[tauri::command]
pub fn sign_up(
    app: AppHandle,
    state: State<'_, AppState>,
    email: String,
    username: String,
    password: String,
) {
    let job = lock(&state.session).sign_up(email, username, password);
    run_job(&app, job);
}

/// Logs in through Discord in the browser.
#[tauri::command]
pub fn discord_log_in(app: AppHandle, state: State<'_, AppState>) {
    let job = lock(&state.session).discord_log_in();
    run_job(&app, job);
}

/// Starts the game. The interface update is checked first: it must be in place before the
/// game opens its paks. Its failure never stops the start.
#[tauri::command]
pub fn play(app: AppHandle, state: State<'_, AppState>) {
    let job = lock(&state.session).play().map(|start| {
        let app = app.clone();
        Box::new(move || {
            patch_pass(&app);
            start()
        }) as Job
    });
    run_job(&app, job);
}

/// Sends the authenticator code (or a recovery code) of the pending sign-in.
#[tauri::command]
pub fn submit_code(app: AppHandle, state: State<'_, AppState>, code: String) {
    let job = lock(&state.session).submit_code(&code);
    run_job(&app, job);
}

/// Sends the email asked for an older account.
#[tauri::command]
pub fn submit_email(app: AppHandle, state: State<'_, AppState>, email: String) {
    let job = lock(&state.session).submit_email(&email);
    run_job(&app, job);
}

/// Back from the code or set-up screen to the password screen.
#[tauri::command]
pub fn cancel_second_factor(app: AppHandle, state: State<'_, AppState>) {
    lock(&state.session).cancel_second_factor();
    send_view(&app);
}

/// The player ticked "I saved these": the recovery codes are dropped.
#[tauri::command]
pub fn recovery_saved(app: AppHandle, state: State<'_, AppState>) {
    lock(&state.session).recovery_saved();
    send_view(&app);
    start_patch_after_login(&app);
}

/// Saves the recovery codes to a text file the player picks. `Ok(false)`: the player cancelled.
///
/// # Errors
/// No codes are shown, or the file could not be written.
#[tauri::command]
pub fn save_recovery_codes(state: State<'_, AppState>) -> Result<bool, String> {
    let text = lock(&state.session)
        .recovery_codes_text()
        .ok_or_else(|| "There are no recovery codes to save.".to_owned())?;
    save_text_file(&text)
}

#[cfg(windows)]
fn save_text_file(text: &str) -> Result<bool, String> {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Save your recovery codes")
        .set_file_name("project-undying-recovery-codes.txt")
        .add_filter("Text file", &["txt"])
        .save_file()
    else {
        return Ok(false);
    };
    std::fs::write(&path, text)
        .map(|()| true)
        .map_err(|error| format!("The file could not be saved: {error}"))
}

#[cfg(not(windows))]
fn save_text_file(_text: &str) -> Result<bool, String> {
    Err("Saving to a file works on Windows only. Copy the codes instead.".to_owned())
}

/// The interface update line.
#[tauri::command]
pub fn patch_view(state: State<'_, PatchState>) -> Option<String> {
    state.line()
}

/// Removes the interface update from the game; returns the text to show.
///
/// # Errors
/// The game runs, or no game folder is set.
#[tauri::command]
pub async fn remove_interface_update(app: AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || remove_update(&app))
        .await
        .map_err(|_| "The interface update could not be removed.".to_owned())?
}

fn remove_update(app: &AppHandle) -> Result<String, String> {
    let assets = {
        let state = app.state::<AppState>();
        let session = lock(&state.session);
        if session.game_running() {
            return Err("Close the game first.".to_owned());
        }
        session
            .assets_dir()
            .ok_or_else(|| "No game folder is set.".to_owned())?
    };
    let patch = app.state::<PatchState>();
    patch.wait_idle();
    let text = client_patch::remove(&assets);
    patch.set_line(app, None);
    Ok(text)
}

/// Ends the launcher session.
#[tauri::command]
pub fn log_out(app: AppHandle, state: State<'_, AppState>) {
    let job = lock(&state.session).log_out();
    run_job(&app, job);
}

/// Saves new launch options.
#[tauri::command]
pub fn set_options(app: AppHandle, state: State<'_, AppState>, options: LaunchOptions) {
    lock(&state.session).set_options(options);
    send_view(&app);
}

/// Scans this PC for the game, Steam and Proton paths.
#[tauri::command]
pub fn find_paths(app: AppHandle, state: State<'_, AppState>) {
    lock(&state.session).find_paths();
    send_view(&app);
}

/// Saves the page theme.
#[tauri::command]
pub fn set_theme(app: AppHandle, state: State<'_, AppState>, theme: ThemeChoice) {
    lock(&state.session).set_theme(theme);
    send_view(&app);
}

/// Opens a news link in the browser.
///
/// # Errors
/// The link is not a web or mail link, or the browser did not start.
#[tauri::command]
pub fn open_link(url: String) -> Result<(), String> {
    let link = checked_link(&url)?;
    open_outside(&link).map_err(|error| format!("cannot open the browser: {error}"))
}

/// The news as the page shows it.
#[tauri::command]
pub fn news_view(state: State<'_, AppState>) -> NewsView {
    lock(&state.news).view()
}

/// The cached picture of post `id`, as a `data:` address.
#[tauri::command]
pub fn news_picture(state: State<'_, AppState>, id: i64) -> Option<String> {
    picture_data_url(lock(&state.news).cache(), id)
}

/// The game preparation state.
#[tauri::command]
pub fn prepare_view(state: State<'_, PrepareState>) -> PrepareView {
    state.view()
}

/// Makes the patched game copy again ("Prepare game" in Options, or "Try again").
///
/// # Errors
/// The text to show when the preparation cannot start now: the game runs, a preparation already
/// runs, or a call runs.
#[tauri::command]
pub fn prepare_game(app: AppHandle) -> Result<(), String> {
    start_prepare(&app)
}

/// The update state.
#[tauri::command]
pub fn update_view(state: State<'_, UpdateState>) -> UpdateView {
    state.view()
}

/// Installs the waiting update and starts the new launcher.
///
/// # Errors
/// The text to show when the update cannot install now or failed.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Result<(), String> {
    lock(&app.state::<AppState>().session)
        .begin_update()
        .map_err(str::to_owned)?;
    send_view(&app);
    let result = updates::install(app.clone()).await;
    if result.is_err() {
        lock(&app.state::<AppState>().session).end_update();
        send_view(&app);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command the page may not call fails only at run time ("not allowed"), so check that
    /// every command `main.rs` registers is in `build.rs` and granted in the capability file.
    #[test]
    fn every_registered_command_is_granted_to_the_page() {
        let main = include_str!("main.rs");
        let build = include_str!("../build.rs");
        let capabilities = include_str!("../capabilities/default.json");
        let mut count = 0;
        for line in main.lines() {
            let Some(name) = line
                .trim()
                .strip_prefix("commands::")
                .and_then(|rest| rest.strip_suffix(','))
            else {
                continue;
            };
            count += 1;
            assert!(
                build.contains(&format!("\"{name}\"")),
                "{name} not in build.rs"
            );
            let permission = format!("\"allow-{}\"", name.replace('_', "-"));
            assert!(capabilities.contains(&permission), "{name} not granted");
        }
        assert!(count > 20, "commands found in main.rs: {count}");
    }

    #[test]
    fn open_link_refuses_other_schemes() {
        assert_eq!(
            checked_link("javascript:alert(1)"),
            Err(REFUSED_LINK.to_owned())
        );
        assert!(checked_link("file:///etc/passwd").is_err());
        assert!(checked_link("https://example.org/x").is_ok());
        assert!(checked_link("mailto:team@example.org").is_ok());
    }

    #[test]
    fn a_news_picture_is_a_jpeg_data_url() {
        let dir = tempfile::tempdir().expect("dir");
        let cache = NewsCache::new(dir.path().to_path_buf());
        cache.save_picture(7, &[0xff, 0xd8, 0xff]).expect("picture");
        assert_eq!(
            picture_data_url(&cache, 7).as_deref(),
            Some("data:image/jpeg;base64,/9j/")
        );
        assert_eq!(picture_data_url(&cache, 8), None);
    }
}
