// SPDX-License-Identifier: GPL-3.0-or-later
//! Saved launcher settings (M2 spec section 6): the saved servers (a name and an address), the
//! selected server, theme and launch options. The launcher token of each server is kept in the
//! OS credential store on Windows ([`crate::token_store`]), not in this file; elsewhere it stays
//! in this file, readable only by the user. No password is ever saved.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::options::LaunchOptions;
use crate::server::{BUILT_IN_SERVER, api_base_url};
use crate::token_store;

/// Folder under the user config folder. It is this launcher's own, so it never shares settings
/// with the upstream launcher.
pub const SETTINGS_DIR: &str = "undying-launcher";
/// The server a new launcher already has saved and selected.
pub const DEFAULT_SERVER: &str = BUILT_IN_SERVER;
/// The name the default server is saved under.
pub const DEFAULT_SERVER_NAME: &str = "Project Undying";
/// Settings file name.
pub const SETTINGS_FILE: &str = "settings.json";
/// File mode of the settings file on Unix: owner read and write only.
#[cfg(unix)]
const OWNER_ONLY_MODE: u32 = 0o600;

/// The theme the player picked; night is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    /// The dark theme (ember on a dark ground).
    #[default]
    Night,
    /// A light theme of the same colours.
    Day,
}

/// One saved server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerProfile {
    /// The name the player sees; at first the server's own name.
    pub name: String,
    /// The server address as typed.
    pub server: String,
    /// Launcher session token of this server, when logged in. A token belongs to one server
    /// (review finding 5), so each saved server keeps its own. Read from older files, but on
    /// Windows written only to the credential store.
    #[cfg_attr(any(windows, test), serde(skip_serializing))]
    pub launcher_token: Option<String>,
}

/// What the launcher remembers. Keys of older launchers (`steam_path`, from when the game started
/// through Steam's launcher) are ignored; their one `server` and `launcher_token` become the
/// first saved server ([`Settings::load`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The saved servers, in the order they were saved.
    pub profiles: Vec<ServerProfile>,
    /// The address of the selected saved server.
    pub selected: Option<String>,
    /// The page theme; files of older launchers have none and give night.
    pub theme: ThemeChoice,
    /// How the game starts; files of older launchers have none and give empty options.
    pub options: LaunchOptions,
    /// The one server of an older launcher's file; read, never written.
    #[serde(skip_serializing)]
    server: String,
    /// The token of an older launcher's server; read, never written.
    #[serde(skip_serializing)]
    launcher_token: Option<String>,
}

/// Whether two typed addresses name the same server: the same launcher API base URL
/// (`Example.org` and `example.org:443` are one server).
pub fn same_server(one: &str, other: &str) -> bool {
    match (api_base_url(one), api_base_url(other)) {
        (Ok(one), Ok(other)) => one == other,
        _ => one.trim() == other.trim(),
    }
}

/// The credential store key of a server: its API base URL, so equal addresses share one login.
fn token_key(server: &str) -> String {
    api_base_url(server).unwrap_or_else(|_| server.trim().to_owned())
}

/// The settings file could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// No user config folder is known on this system.
    #[error("no user config folder found")]
    NoConfigDir,
    /// The file could not be read or written.
    #[error("cannot access {}: {source}", .path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The credential store refused to keep or forget a login.
    #[error("cannot save the login in the Windows credential store: {0}")]
    TokenStore(String),
    /// The file is not valid JSON settings.
    #[error("settings file {} is not valid: {source}", .path.display())]
    Parse {
        /// The file.
        path: PathBuf,
        /// The JSON error.
        #[source]
        source: serde_json::Error,
    },
}

/// Environment variable of the user config folder on Windows.
#[cfg(windows)]
const CONFIG_DIR_ENV: &str = "APPDATA";
/// Environment variable of the user config folder on Linux (XDG base directories).
#[cfg(not(windows))]
const CONFIG_DIR_ENV: &str = "XDG_CONFIG_HOME";
/// Home folder variable; the XDG default config folder is `$HOME/.config`.
#[cfg(not(windows))]
const HOME_ENV: &str = "HOME";
#[cfg(not(windows))]
const XDG_DEFAULT_CONFIG_DIR: &str = ".config";

/// The user config folder from environment variables.
fn config_dir(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| {
        lookup(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    {
        set(CONFIG_DIR_ENV)
    }
    #[cfg(not(windows))]
    {
        set(CONFIG_DIR_ENV).or_else(|| set(HOME_ENV).map(|home| home.join(XDG_DEFAULT_CONFIG_DIR)))
    }
}

/// `<user config folder>/undying-launcher/settings.json`.
pub fn default_settings_path() -> Result<PathBuf, SettingsError> {
    config_dir(|name| std::env::var(name).ok())
        .map(|dir| dir.join(SETTINGS_DIR).join(SETTINGS_FILE))
        .ok_or(SettingsError::NoConfigDir)
}

impl Settings {
    /// The saved server with address `server`.
    fn profile_mut(&mut self, server: &str) -> Option<&mut ServerProfile> {
        self.profiles
            .iter_mut()
            .find(|profile| same_server(&profile.server, server))
    }

    /// The selected saved server.
    pub fn selected_profile(&self) -> Option<&ServerProfile> {
        let selected = self.selected.as_deref()?;
        self.profiles
            .iter()
            .find(|profile| same_server(&profile.server, selected))
    }

    /// The launcher token of the selected server, when logged in.
    pub fn token(&self) -> Option<&str> {
        self.selected_profile()?.launcher_token.as_deref()
    }

    /// Sets the launcher token of the selected server (`None`: logged out).
    pub fn set_token(&mut self, token: Option<String>) {
        if let Some(selected) = self.selected.clone()
            && let Some(profile) = self.profile_mut(&selected)
        {
            profile.launcher_token = token;
        }
    }

    /// The launcher connected to `server`, whose own name is `server_name`: it is saved, when it
    /// is new, under that name, and selected. A server saved under its address alone (from an
    /// older launcher's file) takes the server's name.
    pub fn connected(&mut self, server: &str, server_name: &str) {
        match self.profile_mut(server) {
            Some(profile) => {
                if profile.name == profile.server {
                    profile.name = server_name.to_owned();
                }
            }
            None => self.profiles.push(ServerProfile {
                name: server_name.to_owned(),
                server: server.to_owned(),
                launcher_token: None,
            }),
        }
        self.selected = self
            .profile_mut(server)
            .map(|profile| profile.server.clone());
    }

    /// Renames the saved server `server`; an empty name keeps the old one.
    pub fn rename(&mut self, server: &str, name: &str) {
        let name = name.trim();
        if let Some(profile) = self.profile_mut(server)
            && !name.is_empty()
        {
            profile.name = name.to_owned();
        }
    }

    /// Forgets the saved server `server` and its login; when it was selected, none is.
    pub fn remove(&mut self, server: &str) {
        if token_store::OUTSIDE_SETTINGS_FILE {
            // A login that stays behind is harmless; it is replaced at the next login.
            let _ = token_store::save(&token_key(server), None);
        }
        self.profiles
            .retain(|profile| !same_server(&profile.server, server));
        if self
            .selected
            .as_deref()
            .is_some_and(|selected| same_server(selected, server))
        {
            self.selected = None;
        }
    }

    /// The one server of an older launcher's file becomes the first saved server, named by its
    /// address until the launcher connects ([`Self::connected`]).
    fn adopt_older_server(&mut self) {
        let server = std::mem::take(&mut self.server);
        let token = self.launcher_token.take();
        if server.is_empty() || self.profile_mut(&server).is_some() {
            return;
        }
        self.profiles.push(ServerProfile {
            name: server.clone(),
            server: server.clone(),
            launcher_token: token,
        });
        self.selected.get_or_insert(server);
    }

    /// The settings of a launcher that starts for the first time: the defaults, with
    /// [`DEFAULT_SERVER`] saved and selected, so the player does not type it. Other servers can
    /// still be added, and this one can be removed.
    pub fn first_run() -> Self {
        Self {
            profiles: vec![ServerProfile {
                name: DEFAULT_SERVER_NAME.to_owned(),
                server: DEFAULT_SERVER.to_owned(),
                launcher_token: None,
            }],
            selected: Some(DEFAULT_SERVER.to_owned()),
            ..Self::default()
        }
    }

    /// Reads the settings; a missing file gives the first-run settings ([`Self::first_run`]).
    pub fn load(path: &Path) -> Result<Self, SettingsError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::first_run());
            }
            Err(source) => {
                return Err(SettingsError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let mut settings: Self =
            serde_json::from_str(&text).map_err(|source| SettingsError::Parse {
                path: path.to_path_buf(),
                source,
            })?;
        settings.adopt_older_server();
        if token_store::OUTSIDE_SETTINGS_FILE {
            let mut token_in_file = false;
            for profile in &mut settings.profiles {
                if profile.launcher_token.is_some() {
                    token_in_file = true;
                } else {
                    profile.launcher_token = token_store::load(&token_key(&profile.server));
                }
            }
            // An older launcher's file had tokens in it: move them to the credential store.
            if token_in_file {
                settings.save(path)?;
            }
        }
        Ok(settings)
    }

    /// Writes the settings, creating the folder. On Unix only the owner can read the file.
    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let io_error = |source| SettingsError::Io {
            path: path.to_path_buf(),
            source,
        };
        if token_store::OUTSIDE_SETTINGS_FILE {
            for profile in &self.profiles {
                token_store::save(
                    &token_key(&profile.server),
                    profile.launcher_token.as_deref(),
                )
                .map_err(SettingsError::TokenStore)?;
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(|source| SettingsError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.mode(OWNER_ONLY_MODE);
            // An older file may have wider rights; narrow them before writing the token.
            if path.exists() {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(OWNER_ONLY_MODE))
                    .map_err(io_error)?;
            }
        }
        let mut file = options.open(path).map_err(io_error)?;
        file.write_all(text.as_bytes()).map_err(io_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(name: &str, server: &str, token: Option<&str>) -> ServerProfile {
        ServerProfile {
            name: name.to_owned(),
            server: server.to_owned(),
            launcher_token: token.map(str::to_owned),
        }
    }

    fn sample() -> Settings {
        Settings {
            profiles: vec![profile("Test world", "example.org", Some("token"))],
            selected: Some("example.org".to_owned()),
            theme: ThemeChoice::Day,
            options: LaunchOptions {
                game_exe: "/g/BlightedNewWorld.exe".to_owned(),
                environment: "DXVK_HUD=fps".to_owned(),
                ..LaunchOptions::default()
            },
            ..Settings::default()
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn config_dir_follows_xdg() {
        let lookup = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(
            config_dir(lookup(&[("XDG_CONFIG_HOME", "/cfg"), ("HOME", "/home/a")])),
            Some(PathBuf::from("/cfg"))
        );
        assert_eq!(
            config_dir(lookup(&[("HOME", "/home/a")])),
            Some(PathBuf::from("/home/a/.config"))
        );
        assert_eq!(config_dir(lookup(&[])), None);
    }

    #[test]
    fn each_server_is_saved_once_under_its_name_with_its_own_login() {
        let mut settings = sample();
        settings.connected("Example.org:443", "Renamed world");
        assert_eq!(
            settings,
            sample(),
            "the same server: no new entry, its name kept"
        );
        settings.connected("local.example.org", "Test world");
        assert_eq!(settings.profiles.len(), 2);
        assert_eq!(settings.selected.as_deref(), Some("local.example.org"));
        assert_eq!(settings.token(), None, "the new server has no login yet");
        settings.set_token(Some("local token".to_owned()));
        settings.connected("example.org", "Test world");
        assert_eq!(
            settings.token(),
            Some("token"),
            "the first server kept its login"
        );
        settings.connected("local.example.org", "Test world");
        assert_eq!(settings.token(), Some("local token"));
    }

    #[test]
    fn a_saved_server_is_renamed_and_removed() {
        let mut settings = sample();
        settings.rename("example.org", "  ");
        assert_eq!(
            settings.profiles[0].name, "Test world",
            "an empty name keeps the old one"
        );
        settings.rename("example.org", " Main ");
        assert_eq!(settings.profiles[0].name, "Main");
        settings.connected("local.example.org", "Test world");
        settings.remove("example.org");
        assert_eq!(settings.selected.as_deref(), Some("local.example.org"));
        settings.remove("local.example.org");
        assert!(settings.profiles.is_empty());
        assert_eq!(settings.selected, None);
        assert_eq!(settings.token(), None);
    }

    #[test]
    fn missing_file_gives_the_first_run_settings() {
        let dir = tempfile::tempdir().expect("dir");
        let loaded = Settings::load(&dir.path().join("none.json")).expect("load");
        assert_eq!(loaded, Settings::first_run());
        assert_eq!(
            loaded.profiles,
            [profile("Project Undying", DEFAULT_SERVER, None)]
        );
        assert_eq!(
            loaded.selected_profile().map(|saved| saved.server.as_str()),
            Some(DEFAULT_SERVER),
            "the default server is selected"
        );
        assert!(api_base_url(DEFAULT_SERVER).is_ok());
    }

    #[test]
    fn an_existing_file_does_not_get_the_default_server_again() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        let mut settings = Settings::first_run();
        settings.remove(DEFAULT_SERVER);
        settings.save(&path).expect("save");
        let loaded = Settings::load(&path).expect("load");
        assert!(loaded.profiles.is_empty());
        assert_eq!(loaded.selected, None);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_DIR).join(SETTINGS_FILE);
        sample().save(&path).expect("save");
        assert_eq!(Settings::load(&path).expect("load"), sample());
    }

    #[test]
    fn the_token_is_not_in_the_settings_file() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        sample().save(&path).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(!text.contains("launcher_token"), "{text}");
        assert_eq!(
            token_store::load(&token_key("example.org")).as_deref(),
            Some("token")
        );
    }

    /// Mode of a file that others can read.
    #[cfg(unix)]
    const WORLD_READABLE_MODE: u32 = 0o644;
    /// Permission bits of a mode.
    #[cfg(unix)]
    const PERMISSION_BITS: u32 = 0o777;

    #[cfg(unix)]
    #[test]
    fn settings_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(&path, "{}").expect("old file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(WORLD_READABLE_MODE))
            .expect("open rights");
        sample().save(&path).expect("save");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & PERMISSION_BITS, OWNER_ONLY_MODE);
    }

    #[test]
    fn an_older_file_s_server_becomes_the_first_saved_server() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(
            &path,
            r#"{"server":"example.org","launcher_token":"token","steam_path":null}"#,
        )
        .expect("write");
        let mut loaded = Settings::load(&path).expect("load");
        assert_eq!(
            loaded,
            Settings {
                profiles: vec![profile("example.org", "example.org", Some("token"))],
                theme: ThemeChoice::Night,
                options: LaunchOptions::default(),
                ..sample()
            }
        );
        loaded.connected("example.org", "Test world");
        assert_eq!(
            loaded.profiles[0].name, "Test world",
            "it takes the server's name"
        );
        loaded.save(&path).expect("save");
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        for older in ["server", "launcher_token"] {
            assert!(written.get(older).is_none(), "{older} is not written again");
        }
        assert!(
            !std::fs::read_to_string(&path)
                .expect("read")
                .contains("token\""),
            "the token moved to the credential store"
        );
        assert_eq!(Settings::load(&path).expect("load"), loaded);
    }

    #[test]
    fn broken_file_is_an_error() {
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(&path, "not json").expect("write");
        assert!(matches!(
            Settings::load(&path),
            Err(SettingsError::Parse { .. })
        ));
    }
}
