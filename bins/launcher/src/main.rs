// SPDX-License-Identifier: GPL-3.0-or-later
//! `UndyingLauncher`: the player launcher window.

// A window program on Windows: no console window opens beside the launcher.
#![windows_subsystem = "windows"]

use std::fmt::Display;
use std::path::Path;
use std::process::ExitCode;

use launcher::commands::{self, AppState, PatchState};
use launcher::game::migrate_legacy_patched_exe;
use launcher::install_crypto_provider;
use launcher::news::{NewsCache, NewsState};
use launcher::prepare::PrepareState;
use launcher::server::configured_server;
use launcher::session::Session;
use launcher::settings::{Settings, default_settings_path};
use launcher::steam;
use launcher::updates::{self, UpdateState};

/// Title of the error box. The window title is in `tauri.conf.json`.
const APP_NAME: &str = "Project Undying";

fn main() -> ExitCode {
    install_crypto_provider();
    let path = match default_settings_path() {
        Ok(path) => path,
        Err(error) => {
            report_start_error(&error);
            return ExitCode::FAILURE;
        }
    };
    // A settings file that cannot be read stops the start, so it is never overwritten.
    let mut settings = match Settings::load(&path) {
        Ok(settings) => settings,
        Err(error) => {
            report_start_error(&error);
            return ExitCode::FAILURE;
        }
    };
    let lookup = |name: &str| std::env::var(name).ok();
    settings.options.fill_from_env(lookup);
    let found = steam::scan(lookup);
    settings.options.fill_from_scan(&found);
    // A pre-0.2.0 patched copy takes the Undying name.
    if let Some(renamed) = migrate_legacy_patched_exe(&settings.options.game_exe) {
        settings.options.game_exe = renamed.display().to_string();
        // Not fatal: the next save writes it.
        let _ = settings.save(&path);
    }
    let settings_dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let server = configured_server(lookup, &settings_dir);
    let session = Session::new(path, settings, found).with_server(server);
    let news = NewsState::open(NewsCache::new(session.settings_dir()));
    // The updater plugin needs a `plugins.updater` block in `tauri.conf.json` to start. This
    // launcher has none while its update check is off (`updates::UPDATES_ENABLED`), so the plugin
    // is not registered and nothing is fetched from the upstream releases.
    let builder = tauri::Builder::default();
    let builder = if updates::UPDATES_ENABLED {
        builder.plugin(tauri_plugin_updater::Builder::new().build())
    } else {
        builder
    };
    let result = builder
        .manage(AppState::new(session, news))
        .manage(UpdateState::default())
        .manage(PrepareState::default())
        .manage(PatchState::default())
        .invoke_handler(tauri::generate_handler![
            commands::view,
            commands::reconnect,
            commands::log_in,
            commands::sign_up,
            commands::discord_log_in,
            commands::play,
            commands::log_out,
            commands::submit_code,
            commands::submit_email,
            commands::cancel_second_factor,
            commands::recovery_saved,
            commands::save_recovery_codes,
            commands::patch_view,
            commands::remove_interface_update,
            commands::set_options,
            commands::find_paths,
            commands::set_theme,
            commands::open_link,
            commands::news_view,
            commands::news_picture,
            commands::update_view,
            commands::install_update,
            commands::prepare_view,
            commands::prepare_game,
        ])
        .setup(|app| {
            commands::start(app.handle());
            updates::start_check(app.handle().clone());
            Ok(())
        })
        .run(tauri::generate_context!());
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_start_error(&error);
            ExitCode::FAILURE
        }
    }
}

/// Shows an error that stops the launcher before or while its window opens: a message box on
/// Windows, where the launcher has no console, and standard error elsewhere.
fn report_start_error(error: &dyn Display) {
    #[cfg(windows)]
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(APP_NAME)
        .set_description(error.to_string())
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
    #[cfg(not(windows))]
    eprintln!("{APP_NAME}: {error}");
}
