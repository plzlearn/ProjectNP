// SPDX-License-Identifier: AGPL-3.0-or-later
//! PostgreSQL connections. The URL comes from a config file, the password from the environment.

use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

/// A PostgreSQL connection. The password comes from the environment.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    /// URL without a password.
    pub url: String,
    /// Pool size.
    pub max_connections: u32,
    /// Undying (t-10): the longest wait for a pooled connection, ms; unset: sqlx's 30 s (for
    /// [`connect_lazy`], its caller's wait).
    #[serde(default)]
    pub acquire_timeout_ms: Option<u64>,
    /// Undying (t-10): a wait for a connection longer than this, ms, logs a WARN; unset:
    /// sqlx's default.
    #[serde(default)]
    pub acquire_slow_threshold_ms: Option<u64>,
    /// Undying (t-10): connections the pool keeps open; unset: 0 (sqlx's default).
    #[serde(default)]
    pub min_connections: Option<u32>,
}

impl DatabaseConfig {
    /// `options` with the optional pool settings of this config.
    fn pool_options(&self, options: PgPoolOptions) -> PgPoolOptions {
        let mut options = options.max_connections(self.max_connections);
        if let Some(ms) = self.acquire_timeout_ms {
            options = options.acquire_timeout(Duration::from_millis(ms));
        }
        if let Some(ms) = self.acquire_slow_threshold_ms {
            options = options.acquire_slow_threshold(Duration::from_millis(ms));
        }
        if let Some(connections) = self.min_connections {
            options = options.min_connections(connections);
        }
        options
    }
}

/// The global database of a world service and the environment variable with its password (it
/// starts with `NW_SECRET_`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalDatabase {
    /// Where it is.
    pub database: DatabaseConfig,
    /// The environment variable with its password.
    pub password_env: String,
}

/// Connection options: the URL from the config file and the password from the environment.
///
/// # Errors
///
/// Returns the `sqlx` error for a URL that does not parse.
pub fn connect_options(
    database: &DatabaseConfig,
    password: &str,
) -> Result<PgConnectOptions, sqlx::Error> {
    Ok(PgConnectOptions::from_str(&database.url)?.password(password))
}

/// A pool for one database.
///
/// # Errors
///
/// Returns the `sqlx` error when the URL does not parse or the database cannot be reached.
pub async fn connect(database: &DatabaseConfig, password: &str) -> Result<PgPool, sqlx::Error> {
    database
        .pool_options(PgPoolOptions::new())
        .connect_with(connect_options(database, password)?)
        .await
}

/// A pool for one database that connects at its first use, so a database that is down at start
/// stops only the callers that need it; a caller waits at most `acquire_timeout` (or the
/// config's `acquire_timeout_ms`) for a connection.
///
/// # Errors
///
/// Returns the `sqlx` error when the URL does not parse.
pub fn connect_lazy(
    database: &DatabaseConfig,
    password: &str,
    acquire_timeout: Duration,
) -> Result<PgPool, sqlx::Error> {
    Ok(database
        .pool_options(PgPoolOptions::new().acquire_timeout(acquire_timeout))
        .connect_lazy_with(connect_options(database, password)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "postgres://nw@127.0.0.1:5432/nw_global";
    const MAX_CONNECTIONS: u32 = 5;

    fn config(url: &str) -> DatabaseConfig {
        DatabaseConfig {
            url: url.to_owned(),
            max_connections: MAX_CONNECTIONS,
            acquire_timeout_ms: None,
            acquire_slow_threshold_ms: None,
            min_connections: None,
        }
    }

    #[test]
    fn password_comes_from_the_secret() {
        let database = config(URL);
        let options = connect_options(&database, "s3cret").expect("options");
        assert_eq!(options.get_username(), "nw");
        assert_eq!(options.get_database(), Some("nw_global"));
        assert_eq!(options.get_port(), 5432);
    }

    #[tokio::test]
    async fn a_lazy_pool_starts_without_the_database() {
        let database = config("postgres://nw@127.0.0.1:1/nw_global");
        let pool =
            connect_lazy(&database, "pw", std::time::Duration::from_millis(100)).expect("a pool");
        assert!(sqlx::query("SELECT 1").execute(&pool).await.is_err());
    }

    #[test]
    fn bad_url_is_an_error() {
        let database = config("not a url");
        assert!(connect_options(&database, "pw").is_err());
    }

    /// t-10: the pool settings are optional; unset, the pool is as before.
    #[test]
    fn pool_settings_are_optional_and_unset_keeps_the_defaults() {
        let old: DatabaseConfig =
            serde_json::from_str(r#"{"url": "postgres://nw@h/db", "max_connections": 8}"#)
                .expect("config without the new keys");
        assert_eq!(old, config("postgres://nw@h/db").with_max(8));
        let defaults = PgPoolOptions::new();
        let options = old.pool_options(PgPoolOptions::new());
        assert_eq!(options.get_max_connections(), 8);
        assert_eq!(options.get_acquire_timeout(), defaults.get_acquire_timeout());
        assert_eq!(
            options.get_acquire_slow_threshold(),
            defaults.get_acquire_slow_threshold()
        );
        assert_eq!(options.get_min_connections(), defaults.get_min_connections());
        assert_eq!(
            options.get_test_before_acquire(),
            defaults.get_test_before_acquire()
        );
        let lazy = old.pool_options(PgPoolOptions::new().acquire_timeout(Duration::from_secs(3)));
        assert_eq!(lazy.get_acquire_timeout(), Duration::from_secs(3));
    }

    #[test]
    fn pool_settings_apply_when_set() {
        let set: DatabaseConfig = serde_json::from_str(
            r#"{"url": "postgres://nw@h/db", "max_connections": 8, "acquire_timeout_ms": 5000,
                "acquire_slow_threshold_ms": 250, "min_connections": 2}"#,
        )
        .expect("config with the new keys");
        let options = set.pool_options(PgPoolOptions::new().acquire_timeout(Duration::from_secs(3)));
        assert_eq!(options.get_acquire_timeout(), Duration::from_millis(5_000));
        assert_eq!(
            options.get_acquire_slow_threshold(),
            Duration::from_millis(250)
        );
        assert_eq!(options.get_min_connections(), 2);
        assert!(
            serde_json::from_str::<DatabaseConfig>(
                r#"{"url": "u", "max_connections": 1, "acquire_timeout": 5}"#
            )
            .is_err(),
            "unknown keys stay refused"
        );
    }

    impl DatabaseConfig {
        fn with_max(mut self, max_connections: u32) -> Self {
            self.max_connections = max_connections;
            self
        }
    }
}
