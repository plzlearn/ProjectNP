// SPDX-License-Identifier: GPL-3.0-or-later
//! The server the launcher uses, turned into the launcher API base URL. Players never type or
//! see it: it is [`BUILT_IN_SERVER`], unless a developer override is set ([`configured_server`]).

use std::path::Path;

use nw_protocol::launcher_api::is_forbidden_host;

/// The project's own domain. The launcher reads news only from it (and its subdomains).
pub const PROJECT_DOMAIN: &str = "projectundying.com";
/// The public Project Undying server (its API is `https://login.<this>`). Under
/// [`PROJECT_DOMAIN`].
pub const BUILT_IN_SERVER: &str = "central.projectundying.com";

/// Whether `host` is [`PROJECT_DOMAIN`] or one of its subdomains.
pub fn is_project_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == PROJECT_DOMAIN
        || host
            .strip_suffix(PROJECT_DOMAIN)
            .is_some_and(|rest| rest.ends_with('.'))
}
/// Developer override: an environment variable naming another server (a test server).
pub const SERVER_OVERRIDE_ENV: &str = "UNDYING_SERVER";
/// Developer override file in the settings folder; never created by the launcher. Its first
/// non-empty line names the server.
pub const SERVER_OVERRIDE_FILE: &str = "dev-server.txt";

/// Whether an override may name a server outside [`PROJECT_DOMAIN`]: debug builds only, for a
/// developer's own test world (for example `undying.test:8443`). A release build that players get
/// keeps the project's domain, so a planted override file cannot send it to another server.
pub const OVERRIDE_ANY_SERVER: bool = cfg!(debug_assertions);

/// The server to use: the override variable, else the override file in `settings_dir`, else
/// [`BUILT_IN_SERVER`]. An override that is not a valid address is ignored, and so is one outside
/// [`PROJECT_DOMAIN`] unless [`OVERRIDE_ANY_SERVER`].
pub fn configured_server(lookup: impl Fn(&str) -> Option<String>, settings_dir: &Path) -> String {
    configured_server_with(lookup, settings_dir, OVERRIDE_ANY_SERVER)
}

/// [`configured_server`] with the domain rule given, so the tests cover both builds.
fn configured_server_with(
    lookup: impl Fn(&str) -> Option<String>,
    settings_dir: &Path,
    any_server: bool,
) -> String {
    let usable = |value: &String| usable_override(value, any_server);
    let from_file = || {
        std::fs::read_to_string(settings_dir.join(SERVER_OVERRIDE_FILE))
            .ok()
            .and_then(|text| {
                text.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_owned)
            })
    };
    lookup(SERVER_OVERRIDE_ENV)
        .map(|value| value.trim().to_owned())
        .filter(usable)
        .or_else(|| from_file().filter(usable))
        .unwrap_or_else(|| BUILT_IN_SERVER.to_owned())
}

/// Debug builds only: a local stub server for trying the screens, as
/// `http://127.0.0.1:<port>`. Compiled out of release builds.
#[cfg(debug_assertions)]
pub const DEV_API_BASE_ENV: &str = "UNDYING_DEV_API_BASE";

/// The launcher API base URL of `server` ([`api_base_url`]); debug builds take
/// [`DEV_API_BASE_ENV`] first when it names a loopback `http` address.
pub fn launcher_base_url(server: &str) -> Result<String, ServerAddressError> {
    #[cfg(debug_assertions)]
    if let Ok(base) = std::env::var(DEV_API_BASE_ENV)
        && base.starts_with("http://127.0.0.1:")
    {
        return Ok(base.trim_end_matches('/').to_owned());
    }
    api_base_url(server)
}

/// An override must be a valid address, under [`PROJECT_DOMAIN`] unless `any_server`.
fn usable_override(value: &str, any_server: bool) -> bool {
    api_base_url(value).is_ok_and(|base| any_server || is_project_host(api_host_name(&base)))
}

/// Host label of the launcher API: `login.<domain>`.
pub const LOGIN_HOST_LABEL: &str = "login";
/// The HTTPS port of a base URL that names none.
pub const DEFAULT_HTTPS_PORT: u16 = 443;
const HTTPS_PREFIX: &str = "https://";
/// Separator between the host and the port.
const PORT_SEPARATOR: char = ':';

/// A server address that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServerAddressError {
    /// Empty, or not a plain domain name with an optional port.
    #[error("enter the server domain, for example example.org or example.org:8443")]
    Invalid,
    /// An Amazon or CloudFront domain (master spec 4.1).
    #[error("Amazon and CloudFront addresses are refused")]
    Forbidden,
}

/// The host and port of a base URL from [`api_base_url`]: `https://login.example.org:8443` gives
/// `login.example.org:8443`.
pub fn api_host(base_url: &str) -> &str {
    base_url.trim_start_matches(HTTPS_PREFIX)
}

/// The host name of a base URL from [`api_base_url`], without the port: the name to look up.
pub fn api_host_name(base_url: &str) -> &str {
    let authority = api_host(base_url);
    authority
        .split_once(PORT_SEPARATOR)
        .map_or(authority, |(host, _)| host)
}

/// The HTTPS port of a base URL from [`api_base_url`]: the named port, else
/// [`DEFAULT_HTTPS_PORT`].
pub fn api_port(base_url: &str) -> u16 {
    api_host(base_url)
        .split_once(PORT_SEPARATOR)
        .and_then(|(_, port)| port.parse().ok())
        .unwrap_or(DEFAULT_HTTPS_PORT)
}

/// The port text after a host: digits of a port above 0. [`DEFAULT_HTTPS_PORT`] gives `None`, so
/// a base URL never names it.
fn typed_port(text: &str) -> Result<Option<u16>, ServerAddressError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ServerAddressError::Invalid);
    }
    match text.parse::<u16>() {
        Ok(0) | Err(_) => Err(ServerAddressError::Invalid),
        Ok(DEFAULT_HTTPS_PORT) => Ok(None),
        Ok(port) => Ok(Some(port)),
    }
}

/// The launcher API base URL for a typed address: `example.org`, `login.example.org` and
/// `https://login.example.org` all give `https://login.example.org`. A port after the domain
/// stays on the URL (`example.org:8443` gives `https://login.example.org:8443`), except 443.
pub fn api_base_url(input: &str) -> Result<String, ServerAddressError> {
    let typed = input
        .trim()
        .trim_start_matches(HTTPS_PREFIX)
        .trim_end_matches('/')
        .to_ascii_lowercase();
    let (host, port) = match typed.split_once(PORT_SEPARATOR) {
        Some((host, port)) => (host.to_owned(), typed_port(port)?),
        None => (typed, None),
    };
    let valid = !host.is_empty()
        && host.contains('.')
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-');
    if !valid {
        return Err(ServerAddressError::Invalid);
    }
    if is_forbidden_host(&host) {
        return Err(ServerAddressError::Forbidden);
    }
    let login_prefix = format!("{LOGIN_HOST_LABEL}.");
    let login_host = if host.starts_with(&login_prefix) {
        host
    } else {
        format!("{login_prefix}{host}")
    };
    Ok(match port {
        Some(port) => format!("{HTTPS_PREFIX}{login_host}{PORT_SEPARATOR}{port}"),
        None => format!("{HTTPS_PREFIX}{login_host}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_hosts_are_the_domain_and_its_subdomains() {
        assert!(is_project_host(PROJECT_DOMAIN));
        assert!(is_project_host("Login.Central.ProjectUndying.com"));
        assert!(!is_project_host("evilprojectundying.com"));
        assert!(!is_project_host("projectundying.com.evil.net"));
        let base = api_base_url(BUILT_IN_SERVER).expect("base");
        assert!(is_project_host(api_host_name(&base)));
    }

    #[test]
    fn debug_builds_take_an_override_to_any_server() {
        let dir = tempfile::tempdir().expect("dir");
        let test_world = |_: &str| Some(" undying.test:8443 ".to_owned());
        assert_eq!(
            configured_server_with(test_world, dir.path(), true),
            "undying.test:8443"
        );
        assert_eq!(
            configured_server_with(test_world, dir.path(), false),
            BUILT_IN_SERVER
        );
        let forbidden = |_: &str| Some("d2c74t4zimux3r.cloudfront.net".to_owned());
        assert_eq!(
            configured_server_with(forbidden, dir.path(), true),
            BUILT_IN_SERVER
        );
        let bad = |_: &str| Some("not a server".to_owned());
        assert_eq!(
            configured_server_with(bad, dir.path(), true),
            BUILT_IN_SERVER
        );
        assert_eq!(OVERRIDE_ANY_SERVER, cfg!(debug_assertions));
    }

    #[test]
    fn the_built_in_server_is_used_unless_overridden() {
        let dir = tempfile::tempdir().expect("dir");
        let none = |_: &str| None;
        // The rule of a release build, which players get.
        fn configured_server(lookup: impl Fn(&str) -> Option<String>, dir: &Path) -> String {
            configured_server_with(lookup, dir, false)
        }
        assert_eq!(configured_server(none, dir.path()), BUILT_IN_SERVER);
        assert!(api_base_url(BUILT_IN_SERVER).is_ok());
        let env = |name: &str| {
            (name == SERVER_OVERRIDE_ENV).then(|| " test.projectundying.com ".to_owned())
        };
        assert_eq!(
            configured_server(env, dir.path()),
            "test.projectundying.com"
        );
        let bad_env = |_: &str| Some("not a server".to_owned());
        let other_domain = |_: &str| Some("example.org".to_owned());
        assert_eq!(configured_server(other_domain, dir.path()), BUILT_IN_SERVER);
        assert_eq!(configured_server(bad_env, dir.path()), BUILT_IN_SERVER);
        std::fs::write(
            dir.path().join(SERVER_OVERRIDE_FILE),
            "\n file.projectundying.com:8443\n",
        )
        .expect("write");
        assert_eq!(
            configured_server(none, dir.path()),
            "file.projectundying.com:8443"
        );
        assert_eq!(
            configured_server(env, dir.path()),
            "test.projectundying.com"
        );
    }

    #[test]
    fn typed_forms_give_the_login_host() {
        for input in [
            "example.org",
            "login.example.org",
            "https://login.example.org/",
            " Example.ORG ",
        ] {
            assert_eq!(
                api_base_url(input).as_deref(),
                Ok("https://login.example.org"),
                "{input}"
            );
        }
    }

    #[test]
    fn the_host_is_the_base_url_without_the_scheme() {
        let base = api_base_url("example.org").expect("base");
        assert_eq!(api_host(&base), "login.example.org");
        assert_eq!(api_host_name(&base), "login.example.org");
        assert_eq!(api_port(&base), DEFAULT_HTTPS_PORT);
    }

    #[test]
    fn a_typed_port_stays_on_the_base_url() {
        const TYPED_PORT: u16 = 8443;
        for input in [
            "example.org:8443",
            "login.example.org:8443",
            "https://login.example.org:8443/",
        ] {
            let base = api_base_url(input).expect("base");
            assert_eq!(base, "https://login.example.org:8443", "{input}");
            assert_eq!(api_host(&base), "login.example.org:8443");
            assert_eq!(api_host_name(&base), "login.example.org");
            assert_eq!(api_port(&base), TYPED_PORT);
        }
        assert_eq!(
            api_base_url("example.org:443").as_deref(),
            Ok("https://login.example.org")
        );
    }

    #[test]
    fn bad_and_forbidden_addresses_are_refused() {
        assert_eq!(api_base_url(""), Err(ServerAddressError::Invalid));
        assert_eq!(api_base_url("localhost"), Err(ServerAddressError::Invalid));
        assert_eq!(
            api_base_url("http://example.org"),
            Err(ServerAddressError::Invalid)
        );
        assert_eq!(
            api_base_url("example.org/path"),
            Err(ServerAddressError::Invalid)
        );
        for bad_port in [
            "example.org:",
            "example.org:0",
            "example.org:65536",
            "example.org:+80",
            "example.org:80:81",
        ] {
            assert_eq!(
                api_base_url(bad_port),
                Err(ServerAddressError::Invalid),
                "{bad_port}"
            );
        }
        assert_eq!(
            api_base_url("d2c74t4zimux3r.cloudfront.net:8443"),
            Err(ServerAddressError::Forbidden)
        );
        assert_eq!(
            api_base_url("d2c74t4zimux3r.cloudfront.net"),
            Err(ServerAddressError::Forbidden)
        );
        assert_eq!(
            api_base_url("login.amazongames.com"),
            Err(ServerAddressError::Forbidden)
        );
    }
}
