// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: the owner's account commands (`blighted-admin accounts ...`). They read the global
//! database, open emails and addresses with `NW_SECRET_PII_KEY`, and write one `admin_audit`
//! row per read of personal data (who, what, how many rows; never the data itself).

use std::io::Write as _;
use std::path::{Path, PathBuf};

use nw_db::{AccountRecord, AuditEntry, BanKind, PgPool, SealedRef, SecondFactorRow, ValueBan};
use nw_login::pii::{PiiKey, PiiKind, normalize_email, parse_ip};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::config::{AdminConfigError, load_admin_config};

/// Shortest export passphrase.
pub const MIN_PASSPHRASE_CHARS: usize = 12;
/// Shown for a value that cannot be opened with this key.
const UNREADABLE: &str = "<cannot decrypt: wrong key?>";
/// Seconds per unit of a ban length.
const UNITS: [(char, i64); 4] = [('m', 60), ('h', 3_600), ('d', 86_400), ('w', 604_800)];

/// An account command failed. Messages never hold personal data.
#[derive(Debug, thiserror::Error)]
pub enum AccountsError {
    /// The configuration cannot be used.
    #[error(transparent)]
    Config(#[from] AdminConfigError),
    /// `[access]` names no global database.
    #[error("[access] needs global_database and global_database_password_env")]
    NoDatabase,
    /// A secret variable is not set.
    #[error("the variable {0} is not set")]
    MissingSecret(String),
    /// The personal data key is bad.
    #[error(transparent)]
    Key(#[from] nw_login::pii::PiiError),
    /// The database failed.
    #[error("database: {0}")]
    Database(String),
    /// No such account.
    #[error("no account has that name")]
    UnknownUser,
    /// A value the owner typed is not valid.
    #[error("{0}")]
    Input(&'static str),
    /// A file or the terminal failed.
    #[error("{0}")]
    Io(#[source] std::io::Error),
    /// The export could not be written.
    #[error("export: {0}")]
    Export(String),
}

fn db(error: nw_db::DbError) -> AccountsError {
    AccountsError::Database(error.to_string())
}

/// One address an account used, opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpView {
    /// The address.
    pub ip: String,
    /// First use, Unix seconds.
    pub first_seen: i64,
    /// Last use, Unix seconds.
    pub last_seen: i64,
    /// Sign-ups and logins from it.
    pub count: i64,
}

/// One account, opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountView {
    /// The stored row.
    pub record: AccountRecord,
    /// The email, opened.
    pub email: Option<String>,
    /// Its addresses, newest use first.
    pub ips: Vec<IpView>,
    /// `(world id, character name)` from the `[staff]` world database.
    pub characters: Vec<(Uuid, String)>,
    /// The second-factor state in words (never the secret).
    pub second_factor: String,
}

/// Undying: the second-factor state in words; never the secret.
pub fn second_factor_text(row: Option<&SecondFactorRow>) -> String {
    let Some(row) = row else {
        return "-".to_owned();
    };
    let mut text = if row.confirmed() {
        format!("authenticator ({} recovery codes left)", row.recovery_left)
    } else if row.secret_enc.is_some() {
        "authenticator not confirmed yet".to_owned()
    } else {
        "not set up".to_owned()
    };
    if let Some(until) = row.locked_until_unix {
        text.push_str(&format!(", locked until {}", time_text(until)));
    } else if row.failures > 0 {
        text.push_str(&format!(", {} wrong codes", row.failures));
    }
    text
}

impl AccountView {
    /// The ban state in words.
    pub fn ban_text(&self) -> String {
        let record = &self.record;
        let reason = record.ban_reason.as_deref().unwrap_or("-");
        if record.banned_for_good {
            format!("banned for good ({reason})")
        } else if let Some(until) = record.banned_until_unix.filter(|_| record.account.banned) {
            format!("banned until {} ({reason})", time_text(until))
        } else if record.account.banned {
            "banned (email ban)".to_owned()
        } else {
            "not banned".to_owned()
        }
    }
}

/// A value ban, opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BanView {
    /// The stored row.
    pub ban: ValueBan,
    /// The address or email.
    pub value: String,
}

/// UTC time text of a Unix second.
pub fn time_text(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0).map_or_else(
        || unix.to_string(),
        |time| time.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

fn optional_time(unix: Option<i64>) -> String {
    unix.map_or_else(|| "-".to_owned(), time_text)
}

/// A ban end from `30d`, `12h`, `90m`, `2w` (from `now`), or `None` for `never`/absent.
pub fn parse_until(text: Option<&str>, now: i64) -> Result<Option<i64>, AccountsError> {
    let Some(text) = text
        .map(str::trim)
        .filter(|text| !text.eq_ignore_ascii_case("never"))
    else {
        return Ok(None);
    };
    let bad = AccountsError::Input("--for takes a length such as 90m, 12h, 30d or 2w");
    let unit = text
        .chars()
        .last()
        .ok_or(AccountsError::Input("--for is empty"))?;
    let seconds = UNITS
        .iter()
        .find(|(name, _)| *name == unit)
        .map(|(_, seconds)| *seconds);
    let (Some(seconds), Ok(count)) = (seconds, text[..text.len() - 1].parse::<i64>()) else {
        return Err(bad);
    };
    if count <= 0 {
        return Err(bad);
    }
    count
        .checked_mul(seconds)
        .and_then(|length| now.checked_add(length))
        .map(Some)
        .ok_or(bad)
}

/// The OS user who runs the command, for the audit log.
pub fn actor() -> String {
    ["SUDO_USER", "USER", "USERNAME"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The databases and the key of the owner's commands.
pub struct Owner {
    /// Global database.
    pub global: PgPool,
    /// `(world id, world database)` of `[staff]`/`[live]`, when configured.
    pub world: Option<(Uuid, PgPool)>,
    /// The personal data key.
    pub key: PiiKey,
    /// Who runs the commands.
    pub actor: String,
}

/// Runs `job` with the databases of `config_path` and the key from the environment.
pub fn with_owner<T>(
    config_path: &Path,
    job: impl AsyncFnOnce(&Owner) -> Result<T, AccountsError>,
) -> Result<T, AccountsError> {
    let config = load_admin_config(config_path)?;
    let (database, password_env) = config
        .access
        .as_ref()
        .and_then(|access| {
            access
                .global_database
                .as_ref()
                .zip(access.global_database_password_env.as_ref())
        })
        .ok_or(AccountsError::NoDatabase)?;
    let password = Zeroizing::new(
        std::env::var(password_env)
            .map_err(|_| AccountsError::MissingSecret(password_env.clone()))?,
    );
    let key = PiiKey::from_env(|name| std::env::var(name).ok())?
        .ok_or_else(|| AccountsError::MissingSecret(nw_login::pii::PII_KEY_ENV.to_owned()))?;
    let world =
        match (&config.staff, &config.live) {
            (Some(staff), Some(live)) => Some((
                live.world_id,
                staff.world_database.clone(),
                Zeroizing::new(std::env::var(&staff.world_database_password_env).map_err(
                    |_| AccountsError::MissingSecret(staff.world_database_password_env.clone()),
                )?),
            )),
            _ => None,
        };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(AccountsError::Io)?
        .block_on(async {
            let global = nw_db::connect(database, &password)
                .await
                .map_err(|error| AccountsError::Database(error.to_string()))?;
            let world = match world {
                Some((id, database, password)) => Some((
                    id,
                    nw_db::connect(&database, &password)
                        .await
                        .map_err(|error| AccountsError::Database(error.to_string()))?,
                )),
                None => None,
            };
            let owner = Owner {
                global,
                world,
                key,
                actor: actor(),
            };
            job(&owner).await
        })
}

impl Owner {
    /// Writes the audit row of a command: who, which command, how many rows.
    pub async fn audit(
        &self,
        command: &str,
        rows: usize,
        result: &str,
    ) -> Result<(), AccountsError> {
        nw_db::insert_audit(
            &self.global,
            &AuditEntry {
                account: None,
                rank: None,
                command: format!("accounts {command}"),
                target: format!("cli:{}", self.actor),
                detail: serde_json::json!({ "rows": rows }),
                result: result.to_owned(),
            },
        )
        .await
        .map_err(db)?;
        Ok(())
    }

    fn open(&self, kind: PiiKind, enc: &[u8]) -> String {
        self.key
            .open(kind, enc)
            .unwrap_or_else(|_| UNREADABLE.to_owned())
    }

    /// Opens `records` with their addresses and characters.
    pub async fn views(
        &self,
        records: Vec<AccountRecord>,
    ) -> Result<Vec<AccountView>, AccountsError> {
        let ids: Vec<Uuid> = records.iter().map(|record| record.account.id).collect();
        let ips = nw_db::account_ips(&self.global, &ids).await.map_err(db)?;
        let mut views = Vec::with_capacity(records.len());
        for record in records {
            let id = record.account.id;
            let characters = match &self.world {
                Some((world_id, pool)) => nw_db::characters_for_account(pool, id)
                    .await
                    .map_err(db)?
                    .into_iter()
                    .map(|character| (*world_id, character.name))
                    .collect(),
                None => Vec::new(),
            };
            let second_factor = nw_db::second_factor_state(&self.global, id)
                .await
                .map_err(db)?;
            views.push(AccountView {
                second_factor: second_factor_text(second_factor.as_ref()),
                email: record
                    .email_enc
                    .as_deref()
                    .map(|enc| self.open(PiiKind::Email, enc)),
                ips: ips
                    .iter()
                    .filter(|ip| ip.account_id == id)
                    .map(|ip| IpView {
                        ip: self.open(PiiKind::Ip, &ip.ip_enc),
                        first_seen: ip.first_seen_unix,
                        last_seen: ip.last_seen_unix,
                        count: ip.seen_count,
                    })
                    .collect(),
                characters,
                record,
            });
        }
        Ok(views)
    }

    /// Undying: clears the authenticator of `user` so the next login enrols again; ends the
    /// account's launcher sessions. Writes a security event and an audit row.
    pub async fn reset_second_factor(&self, user: &str) -> Result<Uuid, AccountsError> {
        let account = nw_db::account_by_login_name(&self.global, user)
            .await
            .map_err(db)?
            .ok_or(AccountsError::UnknownUser)?;
        let done = nw_db::reset_second_factor(&self.global, account.id)
            .await
            .map_err(db)?;
        self.audit(
            "reset-2fa",
            usize::from(done),
            if done { "done" } else { "not_found" },
        )
        .await?;
        Ok(account.id)
    }

    /// Every account.
    pub async fn all(&self) -> Result<Vec<AccountView>, AccountsError> {
        let records = nw_db::account_records(&self.global).await.map_err(db)?;
        self.views(records).await
    }

    /// The account named `user` (login name, Discord id or Discord username).
    pub async fn named(&self, user: &str) -> Result<AccountView, AccountsError> {
        let account = nw_db::account_by_login_name(&self.global, user)
            .await
            .map_err(db)?
            .ok_or(AccountsError::UnknownUser)?;
        let records = nw_db::account_records_by_id(&self.global, &[account.id])
            .await
            .map_err(db)?;
        self.views(records)
            .await?
            .pop()
            .ok_or(AccountsError::UnknownUser)
    }

    /// The accounts that used the address `ip`.
    pub async fn by_ip(&self, ip: &str) -> Result<Vec<AccountView>, AccountsError> {
        let ip = parse_ip(ip).ok_or(AccountsError::Input("not an IP address"))?;
        let ids =
            nw_db::account_ids_by_ip_hash(&self.global, &self.key.lookup_hash(PiiKind::Ip, &ip))
                .await
                .map_err(db)?;
        let records = nw_db::account_records_by_id(&self.global, &ids)
            .await
            .map_err(db)?;
        self.views(records).await
    }

    /// The account with the email `email`.
    pub async fn by_email(&self, email: &str) -> Result<Vec<AccountView>, AccountsError> {
        let email =
            normalize_email(email).map_err(|_| AccountsError::Input("not an email address"))?;
        let id = nw_db::account_id_by_email_hash(
            &self.global,
            &self.key.lookup_hash(PiiKind::Email, &email),
        )
        .await
        .map_err(db)?;
        let records =
            nw_db::account_records_by_id(&self.global, &id.into_iter().collect::<Vec<_>>())
                .await
                .map_err(db)?;
        self.views(records).await
    }

    /// Value bans, opened (lifted and ended ones too with `all`).
    pub async fn bans(&self, all: bool) -> Result<Vec<BanView>, AccountsError> {
        Ok(nw_db::value_bans(&self.global, all)
            .await
            .map_err(db)?
            .into_iter()
            .map(|ban| BanView {
                value: self.open(
                    match ban.kind {
                        BanKind::Ip => PiiKind::Ip,
                        BanKind::Email => PiiKind::Email,
                    },
                    &ban.value_enc,
                ),
                ban,
            })
            .collect())
    }

    /// Bans an address or an email; returns the ban id.
    pub async fn ban_value(
        &self,
        kind: BanKind,
        value: &str,
        reason: &str,
        until: Option<i64>,
    ) -> Result<i64, AccountsError> {
        let (pii, normal) = normal_value(kind, value)?;
        let sealed = self.key.seal(pii, &normal)?;
        nw_db::add_value_ban(
            &self.global,
            kind,
            SealedRef {
                hash: &sealed.hash,
                enc: &sealed.enc,
            },
            reason,
            until,
            &self.actor,
        )
        .await
        .map_err(db)
    }

    /// Lifts the bans on an address or an email; returns how many were on.
    pub async fn unban_value(&self, kind: BanKind, value: &str) -> Result<u64, AccountsError> {
        let (pii, normal) = normal_value(kind, value)?;
        nw_db::lift_value_bans(&self.global, kind, &self.key.lookup_hash(pii, &normal))
            .await
            .map_err(db)
    }
}

fn normal_value(kind: BanKind, value: &str) -> Result<(PiiKind, String), AccountsError> {
    match kind {
        BanKind::Ip => parse_ip(value)
            .map(|ip| (PiiKind::Ip, ip))
            .ok_or(AccountsError::Input("not an IP address")),
        BanKind::Email => normalize_email(value)
            .map(|email| (PiiKind::Email, email))
            .map_err(|_| AccountsError::Input("not an email address")),
    }
}

/// The lines `accounts show` prints for one account.
pub fn account_lines(view: &AccountView) -> Vec<String> {
    let record = &view.record;
    let mut lines = vec![
        format!(
            "{}  user {}  display {}{}",
            record.account.id,
            record.username.as_deref().unwrap_or("-"),
            record.account.display_name,
            record
                .discord_user_id
                .as_deref()
                .map(|id| format!("  discord {id}"))
                .unwrap_or_default()
        ),
        format!(
            "  email {}{}",
            view.email.as_deref().unwrap_or("-"),
            if view.email.is_some() && !record.email_verified {
                " (not verified)"
            } else {
                ""
            }
        ),
        format!(
            "  created {}  last login {}  {}",
            time_text(record.account.created_at_unix),
            optional_time(record.last_login_unix),
            view.ban_text()
        ),
        format!("  second factor {}", view.second_factor),
    ];
    for ip in &view.ips {
        lines.push(format!(
            "  ip {}  first {}  last {}  x{}",
            ip.ip,
            time_text(ip.first_seen),
            time_text(ip.last_seen),
            ip.count
        ));
    }
    for (world, name) in &view.characters {
        lines.push(format!("  character {name}  world {world}"));
    }
    lines
}

/// The line `accounts list` prints for one account.
pub fn list_line(view: &AccountView) -> String {
    format!(
        "{}  {}  {}  created {}  last {}  ips {}  chars {}  {}",
        view.record.account.id,
        view.record
            .username
            .as_deref()
            .unwrap_or(&view.record.account.display_name),
        view.email.as_deref().unwrap_or("-"),
        time_text(view.record.account.created_at_unix),
        optional_time(view.record.last_login_unix),
        view.ips.len(),
        view.characters.len(),
        view.ban_text()
    )
}

/// The line `accounts bans` prints for one value ban.
pub fn ban_line(view: &BanView) -> String {
    let ban = &view.ban;
    format!(
        "#{} {} {}  reason {}  from {}  until {}  by {}{}",
        ban.id,
        ban.kind.name(),
        view.value,
        ban.reason,
        time_text(ban.created_at_unix),
        optional_time(ban.expires_at_unix),
        ban.created_by,
        if ban.active { "" } else { "  (not on)" }
    )
}

/// The workbook of an export: Accounts, IPs, Characters and Bans sheets.
pub fn workbook(views: &[AccountView], bans: &[BanView]) -> Result<Vec<u8>, AccountsError> {
    use rust_xlsxwriter::Workbook;
    let export = |error: rust_xlsxwriter::XlsxError| AccountsError::Export(error.to_string());
    let mut book = Workbook::new();
    let rows = |sheet: &mut rust_xlsxwriter::Worksheet,
                name: &str,
                head: &[&str],
                body: Vec<Vec<String>>|
     -> Result<(), rust_xlsxwriter::XlsxError> {
        sheet.set_name(name)?;
        for (column, text) in (0_u16..).zip(head) {
            sheet.write_string(0, column, *text)?;
        }
        for (row, cells) in (1_u32..).zip(body) {
            for (column, text) in (0_u16..).zip(cells) {
                sheet.write_string(row, column, text)?;
            }
        }
        Ok(())
    };
    let id = |view: &AccountView| view.record.account.id.to_string();
    let user = |view: &AccountView| {
        view.record
            .username
            .clone()
            .unwrap_or_else(|| view.record.account.display_name.clone())
    };
    rows(
        book.add_worksheet(),
        "Accounts",
        &[
            "account id",
            "user name",
            "display name",
            "discord id",
            "email",
            "email verified",
            "created (UTC)",
            "last login (UTC)",
            "addresses",
            "characters",
            "ban",
            "second factor",
        ],
        views
            .iter()
            .map(|view| {
                vec![
                    id(view),
                    user(view),
                    view.record.account.display_name.clone(),
                    view.record.discord_user_id.clone().unwrap_or_default(),
                    view.email.clone().unwrap_or_default(),
                    view.record.email_verified.to_string(),
                    time_text(view.record.account.created_at_unix),
                    optional_time(view.record.last_login_unix),
                    view.ips.len().to_string(),
                    view.characters.len().to_string(),
                    view.ban_text(),
                    view.second_factor.clone(),
                ]
            })
            .collect(),
    )
    .map_err(export)?;
    rows(
        book.add_worksheet(),
        "IPs",
        &[
            "account id",
            "user name",
            "ip",
            "first seen (UTC)",
            "last seen (UTC)",
            "count",
        ],
        views
            .iter()
            .flat_map(|view| {
                view.ips.iter().map(move |ip| {
                    vec![
                        id(view),
                        user(view),
                        ip.ip.clone(),
                        time_text(ip.first_seen),
                        time_text(ip.last_seen),
                        ip.count.to_string(),
                    ]
                })
            })
            .collect(),
    )
    .map_err(export)?;
    rows(
        book.add_worksheet(),
        "Characters",
        &["account id", "user name", "world id", "character"],
        views
            .iter()
            .flat_map(|view| {
                view.characters.iter().map(move |(world, name)| {
                    vec![id(view), user(view), world.to_string(), name.clone()]
                })
            })
            .collect(),
    )
    .map_err(export)?;
    rows(
        book.add_worksheet(),
        "Bans",
        &[
            "id",
            "kind",
            "value",
            "reason",
            "from (UTC)",
            "until (UTC)",
            "by",
            "on",
        ],
        bans.iter()
            .map(|view| {
                vec![
                    view.ban.id.to_string(),
                    view.ban.kind.name().to_owned(),
                    view.value.clone(),
                    view.ban.reason.clone(),
                    time_text(view.ban.created_at_unix),
                    optional_time(view.ban.expires_at_unix),
                    view.ban.created_by.clone(),
                    view.ban.active.to_string(),
                ]
            })
            .collect(),
    )
    .map_err(export)?;
    book.save_to_buffer().map_err(export)
}

/// Encrypts `plain` with an age passphrase recipient (scrypt).
pub fn encrypt_with_passphrase(plain: &[u8], passphrase: &str) -> Result<Vec<u8>, AccountsError> {
    let encryptor = age::Encryptor::with_user_passphrase(age::secrecy::SecretString::from(
        passphrase.to_owned(),
    ));
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).map_err(AccountsError::Io)?;
    writer.write_all(plain).map_err(AccountsError::Io)?;
    writer.finish().map_err(AccountsError::Io)?;
    Ok(out)
}

/// The export file name: `out` with `.age` added unless it ends so already.
pub fn export_path(out: &Path) -> PathBuf {
    if out.extension().is_some_and(|ext| ext == "age") {
        out.to_owned()
    } else {
        let mut name = out.as_os_str().to_owned();
        name.push(".age");
        PathBuf::from(name)
    }
}

/// Asks twice for the export passphrase on the terminal (never an argument or a variable).
pub fn prompt_passphrase() -> Result<Zeroizing<String>, AccountsError> {
    let first = Zeroizing::new(
        rpassword::prompt_password("Export passphrase: ").map_err(AccountsError::Io)?,
    );
    if first.chars().count() < MIN_PASSPHRASE_CHARS {
        return Err(AccountsError::Input(
            "the passphrase needs at least 12 characters",
        ));
    }
    let second = Zeroizing::new(
        rpassword::prompt_password("Same passphrase again: ").map_err(AccountsError::Io)?,
    );
    if *first != *second {
        return Err(AccountsError::Input("the passphrases differ"));
    }
    Ok(first)
}

/// Writes `bytes` to a new file only its owner can read (mode 600); never replaces a file.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), AccountsError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(AccountsError::Io)?;
    file.write_all(bytes).map_err(AccountsError::Io)?;
    file.sync_all().map_err(AccountsError::Io)
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use super::*;

    #[test]
    fn the_second_factor_text_never_holds_the_secret() {
        let row = |factor: &str, secret: Option<&[u8]>, locked: Option<i64>| SecondFactorRow {
            factor: factor.to_owned(),
            secret_enc: secret.map(<[u8]>::to_vec),
            last_step: None,
            failures: 2,
            locked_until_unix: locked,
            recovery_left: 7,
        };
        assert_eq!(second_factor_text(None), "-");
        assert_eq!(
            second_factor_text(Some(&row("none", None, None))),
            "not set up, 2 wrong codes"
        );
        assert_eq!(
            second_factor_text(Some(&row("none", Some(b"sealed"), None))),
            "authenticator not confirmed yet, 2 wrong codes"
        );
        let locked = second_factor_text(Some(&row("totp", Some(b"sealed"), Some(0))));
        assert_eq!(
            locked,
            format!(
                "authenticator (7 recovery codes left), locked until {}",
                time_text(0)
            )
        );
        assert!(!locked.contains("sealed"));
    }

    #[test]
    fn ban_lengths_are_read() {
        assert_eq!(parse_until(None, 100).expect("none"), None);
        assert_eq!(parse_until(Some("never"), 100).expect("never"), None);
        assert_eq!(parse_until(Some("90m"), 100).expect("m"), Some(100 + 5_400));
        assert_eq!(parse_until(Some("2d"), 0).expect("d"), Some(172_800));
        for bad in ["", "d", "0d", "-1d", "5y", "1.5h"] {
            assert!(parse_until(Some(bad), 0).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_export_opens_with_the_passphrase_only() {
        let plain = workbook(&[], &[]).expect("workbook");
        assert_eq!(&plain[..2], b"PK", "an xlsx is a zip");
        let sealed = encrypt_with_passphrase(&plain, "correct horse battery").expect("encrypt");
        assert!(sealed.starts_with(b"age-encryption.org/v1"));
        let open = |passphrase: &str| -> Option<Vec<u8>> {
            let decryptor = age::Decryptor::new(&sealed[..]).ok()?;
            let identity =
                age::scrypt::Identity::new(age::secrecy::SecretString::from(passphrase.to_owned()));
            let mut reader = decryptor
                .decrypt(std::iter::once(&identity as &dyn age::Identity))
                .ok()?;
            let mut out = Vec::new();
            reader.read_to_end(&mut out).ok()?;
            Some(out)
        };
        assert_eq!(open("correct horse battery"), Some(plain));
        assert_eq!(open("wrong passphrase!!"), None);
    }

    #[test]
    fn the_export_file_is_new_and_private() {
        let dir = tempfile::tempdir().expect("dir");
        let path = export_path(&dir.path().join("accounts.xlsx"));
        assert!(path.ends_with("accounts.xlsx.age"));
        write_private(&path, b"x").expect("write");
        assert!(write_private(&path, b"y").is_err(), "never replaces");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn errors_hold_no_values() {
        // A throwaway test key.
        let key = PiiKey::from_hex(&"0a1b".repeat(16)).expect("key");
        let sealed = key.seal(PiiKind::Email, "ada@example.org").expect("seal");
        assert_eq!(
            key.open(PiiKind::Email, &sealed.enc).as_deref(),
            Ok("ada@example.org")
        );
        let error = normal_value(BanKind::Email, "secret-person at example").expect_err("bad");
        assert!(!error.to_string().contains("secret"));
    }
}
