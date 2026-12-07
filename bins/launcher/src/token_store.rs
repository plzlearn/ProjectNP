// SPDX-License-Identifier: GPL-3.0-or-later
//! Where launcher tokens are kept. On Windows: Windows Credential Manager, one generic credential
//! per server, never the settings file. Tests use a per-thread map. Elsewhere the token stays in
//! the owner-only settings file. Passwords are never stored anywhere.

/// Whether tokens live outside the settings file.
pub const OUTSIDE_SETTINGS_FILE: bool = cfg!(any(windows, test));

/// The saved token of the server with API key `key`.
pub fn load(key: &str) -> Option<String> {
    store::load(key)
}

/// Saves (`Some`) or forgets (`None`) the token of the server with API key `key`.
///
/// # Errors
/// The credential store refused the change.
pub fn save(key: &str, token: Option<&str>) -> Result<(), String> {
    store::save(key, token)
}

#[cfg(all(windows, not(test)))]
mod store {
    use keyring::Entry;

    /// Service name of the credentials (shown in Credential Manager).
    const SERVICE: &str = "Project Undying launcher";

    pub fn load(key: &str) -> Option<String> {
        Entry::new(SERVICE, key).ok()?.get_password().ok()
    }

    pub fn save(key: &str, token: Option<&str>) -> Result<(), String> {
        let entry = Entry::new(SERVICE, key).map_err(|error| error.to_string())?;
        match token {
            Some(token) => entry.set_password(token).map_err(|error| error.to_string()),
            None => match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(error.to_string()),
            },
        }
    }
}

#[cfg(all(not(windows), not(test)))]
mod store {
    pub fn load(_key: &str) -> Option<String> {
        None
    }

    #[allow(clippy::unnecessary_wraps)]
    pub fn save(_key: &str, _token: Option<&str>) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod store {
    use std::cell::RefCell;
    use std::collections::HashMap;

    thread_local! {
        static TOKENS: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
    }

    pub fn load(key: &str) -> Option<String> {
        TOKENS.with(|tokens| tokens.borrow().get(key).cloned())
    }

    #[allow(clippy::unnecessary_wraps)]
    pub fn save(key: &str, token: Option<&str>) -> Result<(), String> {
        TOKENS.with(|tokens| match token {
            Some(token) => tokens.borrow_mut().insert(key.to_owned(), token.to_owned()),
            None => tokens.borrow_mut().remove(key),
        });
        Ok(())
    }
}
