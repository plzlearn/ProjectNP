// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying account security (global migration 0013): sealed emails, the IP addresses each
//! account used, IP and email bans, account bans with a reason, and the owner's account rows.
//! This module stores only sealed bytes and keyed hashes; `nw-login::pii` makes and opens them.

use sqlx::PgPool;
use uuid::Uuid;

use crate::Account;
use crate::account::{ACCOUNT_COLUMNS, AccountRow, account_from_row, insert_account};
use crate::error::{DbError, is_unique_violation};

const PASSWORD_LOGIN_PKEY: &str = "password_login_pkey";
const EMAIL_HASH_KEY: &str = "account_email_hash_key";

/// A sealed value and its lookup hash, as `nw-login::pii` makes them.
#[derive(Clone, Copy)]
pub struct SealedRef<'a> {
    /// HMAC-SHA256 of the normalised value.
    pub hash: &'a [u8],
    /// The sealed value.
    pub enc: &'a [u8],
}

impl std::fmt::Debug for SealedRef<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SealedRef(..)")
    }
}

/// What a value ban is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BanKind {
    /// An IP address.
    Ip,
    /// An email address.
    Email,
}

impl BanKind {
    /// The stored name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ip => "ip",
            Self::Email => "email",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "ip" => Some(Self::Ip),
            "email" => Some(Self::Email),
            _ => None,
        }
    }
}

/// Creates an account with a password login and, when given, a sealed email. Errors:
/// [`DbError::DuplicateUsername`], [`DbError::DuplicateEmail`].
pub async fn create_password_account_with_email(
    pool: &PgPool,
    username: &str,
    password_hash: &str,
    email: Option<SealedRef<'_>>,
) -> Result<Account, DbError> {
    let mut transaction = pool.begin().await?;
    let account = insert_account(&mut transaction, username).await?;
    let inserted = sqlx::query(
        "INSERT INTO password_login (username, account_id, password_hash) VALUES ($1, $2, $3)",
    )
    .bind(username)
    .bind(account.id)
    .bind(password_hash)
    .execute(&mut *transaction)
    .await;
    match inserted {
        Ok(_) => {}
        Err(error) if is_unique_violation(&error, PASSWORD_LOGIN_PKEY) => {
            return Err(DbError::DuplicateUsername);
        }
        Err(error) => return Err(error.into()),
    }
    if let Some(email) = email {
        let updated = sqlx::query(
            "UPDATE account SET email_enc = $2, email_hash = $3, email_verified = false \
             WHERE account_id = $1",
        )
        .bind(account.id)
        .bind(email.enc)
        .bind(email.hash)
        .execute(&mut *transaction)
        .await;
        match updated {
            Ok(_) => {}
            Err(error) if is_unique_violation(&error, EMAIL_HASH_KEY) => {
                return Err(DbError::DuplicateEmail);
            }
            Err(error) => return Err(error.into()),
        }
    }
    transaction.commit().await?;
    Ok(account)
}

/// Undying: whether `account` has an email.
pub async fn account_has_email(pool: &PgPool, account: Uuid) -> Result<bool, DbError> {
    let found: Option<bool> =
        sqlx::query_scalar("SELECT email_hash IS NOT NULL FROM account WHERE account_id = $1")
            .bind(account)
            .fetch_optional(pool)
            .await?;
    Ok(found.unwrap_or(false))
}

/// Undying: gives an account without an email its sealed email (not verified). `false`: it has
/// one already. Error: [`DbError::DuplicateEmail`].
pub async fn add_account_email(
    pool: &PgPool,
    account: Uuid,
    email: SealedRef<'_>,
) -> Result<bool, DbError> {
    let updated = sqlx::query(
        "UPDATE account SET email_enc = $2, email_hash = $3, email_verified = false \
         WHERE account_id = $1 AND email_hash IS NULL",
    )
    .bind(account)
    .bind(email.enc)
    .bind(email.hash)
    .execute(pool)
    .await;
    match updated {
        Ok(done) => Ok(done.rows_affected() == 1),
        Err(error) if is_unique_violation(&error, EMAIL_HASH_KEY) => Err(DbError::DuplicateEmail),
        Err(error) => Err(error.into()),
    }
}

/// Records that `account` used the address `ip` now (sign-up or login) and sets its last login.
pub async fn record_account_ip(
    pool: &PgPool,
    account: Uuid,
    ip: SealedRef<'_>,
) -> Result<(), DbError> {
    let mut transaction = pool.begin().await?;
    sqlx::query(
        "INSERT INTO account_ip (account_id, ip_hash, ip_enc) VALUES ($1, $2, $3) \
         ON CONFLICT (account_id, ip_hash) DO UPDATE SET last_seen = now(), \
         seen_count = account_ip.seen_count + 1",
    )
    .bind(account)
    .bind(ip.hash)
    .bind(ip.enc)
    .execute(&mut *transaction)
    .await?;
    sqlx::query("UPDATE account SET last_login_at = now() WHERE account_id = $1")
        .bind(account)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(())
}

/// A ban on an address or an email.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueBan {
    /// Row id.
    pub id: i64,
    /// What it is on.
    pub kind: BanKind,
    /// The sealed value.
    pub value_enc: Vec<u8>,
    /// Why.
    pub reason: String,
    /// When, Unix seconds.
    pub created_at_unix: i64,
    /// End, Unix seconds; `None` for good.
    pub expires_at_unix: Option<i64>,
    /// Who (the OS user of the admin command).
    pub created_by: String,
    /// Whether it is on now.
    pub active: bool,
}

const BAN_COLUMNS: &str = "id, kind, value_enc, reason, \
     CAST(EXTRACT(EPOCH FROM created_at) AS BIGINT), \
     CAST(EXTRACT(EPOCH FROM expires_at) AS BIGINT), created_by, \
     (lifted_at IS NULL AND (expires_at IS NULL OR expires_at > now()))";

type BanRow = (i64, String, Vec<u8>, String, i64, Option<i64>, String, bool);

fn ban_from_row(row: BanRow) -> Result<ValueBan, DbError> {
    let (id, kind, value_enc, reason, created_at_unix, expires_at_unix, created_by, active) = row;
    Ok(ValueBan {
        id,
        kind: BanKind::from_name(&kind).ok_or(DbError::OutOfRange { field: "ban kind" })?,
        value_enc,
        reason,
        created_at_unix,
        expires_at_unix,
        created_by,
        active,
    })
}

/// The newest ban on now on the value with lookup hash `hash`, if any.
pub async fn active_value_ban(
    pool: &PgPool,
    kind: BanKind,
    hash: &[u8],
) -> Result<Option<ValueBan>, DbError> {
    let row: Option<BanRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BAN_COLUMNS} FROM value_ban WHERE kind = $1 AND value_hash = $2 \
         AND lifted_at IS NULL AND (expires_at IS NULL OR expires_at > now()) \
         ORDER BY id DESC LIMIT 1"
    )))
    .bind(kind.name())
    .bind(hash)
    .fetch_optional(pool)
    .await?;
    row.map(ban_from_row).transpose()
}

/// Adds a ban on a value until `expires_at_unix` (`None`: for good). Returns its id.
pub async fn add_value_ban(
    pool: &PgPool,
    kind: BanKind,
    value: SealedRef<'_>,
    reason: &str,
    expires_at_unix: Option<i64>,
    created_by: &str,
) -> Result<i64, DbError> {
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO value_ban (kind, value_hash, value_enc, reason, expires_at, created_by) \
         VALUES ($1, $2, $3, $4, to_timestamp($5::double precision), $6) RETURNING id",
    )
    .bind(kind.name())
    .bind(value.hash)
    .bind(value.enc)
    .bind(reason)
    .bind(expires_at_unix)
    .bind(created_by)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Lifts every ban on the value with lookup hash `hash`; returns how many were on.
pub async fn lift_value_bans(pool: &PgPool, kind: BanKind, hash: &[u8]) -> Result<u64, DbError> {
    let done = sqlx::query(
        "UPDATE value_ban SET lifted_at = now() WHERE kind = $1 AND value_hash = $2 \
         AND lifted_at IS NULL",
    )
    .bind(kind.name())
    .bind(hash)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// Every value ban, newest first; lifted and ended ones only with `all`.
pub async fn value_bans(pool: &PgPool, all: bool) -> Result<Vec<ValueBan>, DbError> {
    let rows: Vec<BanRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {BAN_COLUMNS} FROM value_ban WHERE $1 OR (lifted_at IS NULL \
         AND (expires_at IS NULL OR expires_at > now())) ORDER BY id DESC"
    )))
    .bind(all)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(ban_from_row).collect()
}

/// Bans `account` with `reason` until `until_unix` (`None`: for good). False for an unknown
/// account.
pub async fn ban_account_with_reason(
    pool: &PgPool,
    account: Uuid,
    reason: &str,
    until_unix: Option<i64>,
) -> Result<bool, DbError> {
    let done = sqlx::query(
        "UPDATE account SET banned = ($3::bigint IS NULL), \
         banned_until = to_timestamp($3::double precision), ban_reason = $2 \
         WHERE account_id = $1",
    )
    .bind(account)
    .bind(reason)
    .bind(until_unix)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Ends the permanent and temporary ban of `account` and clears its reason.
pub async fn unban_account(pool: &PgPool, account: Uuid) -> Result<bool, DbError> {
    let done = sqlx::query(
        "UPDATE account SET banned = false, banned_until = NULL, ban_reason = NULL \
         WHERE account_id = $1",
    )
    .bind(account)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// One account as the owner sees it (sealed values still sealed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRecord {
    /// The account (its `banned` counts email bans too).
    pub account: Account,
    /// Password login name.
    pub username: Option<String>,
    /// Discord user id.
    pub discord_user_id: Option<String>,
    /// Sealed email.
    pub email_enc: Option<Vec<u8>>,
    /// Whether the email was confirmed (always false until mail exists).
    pub email_verified: bool,
    /// Last launcher login, Unix seconds.
    pub last_login_unix: Option<i64>,
    /// Permanent account ban.
    pub banned_for_good: bool,
    /// End of a temporary ban, Unix seconds.
    pub banned_until_unix: Option<i64>,
    /// Reason of the account ban.
    pub ban_reason: Option<String>,
}

type RecordRow = (
    Uuid,
    String,
    i64,
    bool,
    Option<String>,
    Option<String>,
    Option<Vec<u8>>,
    bool,
    Option<i64>,
    bool,
    Option<i64>,
    Option<String>,
);

const RECORD_SELECT: &str = "SELECT {ACCOUNT_COLUMNS}, password_login.username, \
     discord_login.discord_user_id, account.email_enc, account.email_verified, \
     CAST(EXTRACT(EPOCH FROM account.last_login_at) AS BIGINT), account.banned, \
     CAST(EXTRACT(EPOCH FROM account.banned_until) AS BIGINT), account.ban_reason \
     FROM account \
     LEFT JOIN password_login ON password_login.account_id = account.account_id \
     LEFT JOIN discord_login ON discord_login.account_id = account.account_id";

fn record_from_row(row: RecordRow) -> AccountRecord {
    let (
        id,
        name,
        created,
        banned,
        username,
        discord,
        email_enc,
        verified,
        last,
        good,
        until,
        reason,
    ) = row;
    let account: AccountRow = (id, name, created, banned);
    AccountRecord {
        account: account_from_row(account),
        username,
        discord_user_id: discord,
        email_enc,
        email_verified: verified,
        last_login_unix: last,
        banned_for_good: good,
        banned_until_unix: until,
        ban_reason: reason,
    }
}

fn record_query(filter: &str) -> String {
    format!(
        "{} {filter} ORDER BY account.created_at, account.account_id",
        RECORD_SELECT.replace("{ACCOUNT_COLUMNS}", ACCOUNT_COLUMNS)
    )
}

/// Every account, oldest first.
pub async fn account_records(pool: &PgPool) -> Result<Vec<AccountRecord>, DbError> {
    let rows: Vec<RecordRow> = sqlx::query_as(sqlx::AssertSqlSafe(record_query("")))
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(record_from_row).collect())
}

/// The accounts with the ids `ids`, oldest first.
pub async fn account_records_by_id(
    pool: &PgPool,
    ids: &[Uuid],
) -> Result<Vec<AccountRecord>, DbError> {
    let rows: Vec<RecordRow> = sqlx::query_as(sqlx::AssertSqlSafe(record_query(
        "WHERE account.account_id = ANY($1)",
    )))
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(record_from_row).collect())
}

/// The account whose email has the lookup hash `hash`.
pub async fn account_id_by_email_hash(pool: &PgPool, hash: &[u8]) -> Result<Option<Uuid>, DbError> {
    Ok(
        sqlx::query_scalar("SELECT account_id FROM account WHERE email_hash = $1")
            .bind(hash)
            .fetch_optional(pool)
            .await?,
    )
}

/// The accounts that used the address with lookup hash `hash`.
pub async fn account_ids_by_ip_hash(pool: &PgPool, hash: &[u8]) -> Result<Vec<Uuid>, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT account_id FROM account_ip WHERE ip_hash = $1 ORDER BY last_seen DESC",
    )
    .bind(hash)
    .fetch_all(pool)
    .await?)
}

/// One address an account used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountIp {
    /// The account.
    pub account_id: Uuid,
    /// The sealed address.
    pub ip_enc: Vec<u8>,
    /// First use, Unix seconds.
    pub first_seen_unix: i64,
    /// Last use, Unix seconds.
    pub last_seen_unix: i64,
    /// Sign-ups and logins from it.
    pub seen_count: i64,
}

/// The addresses of the accounts `ids`, newest use first.
pub async fn account_ips(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<AccountIp>, DbError> {
    let rows: Vec<(Uuid, Vec<u8>, i64, i64, i64)> = sqlx::query_as(
        "SELECT account_id, ip_enc, CAST(EXTRACT(EPOCH FROM first_seen) AS BIGINT), \
         CAST(EXTRACT(EPOCH FROM last_seen) AS BIGINT), seen_count FROM account_ip \
         WHERE account_id = ANY($1) ORDER BY account_id, last_seen DESC",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(account_id, ip_enc, first_seen_unix, last_seen_unix, seen_count)| AccountIp {
                account_id,
                ip_enc,
                first_seen_unix,
                last_seen_unix,
                seen_count,
            },
        )
        .collect())
}

#[cfg(all(test, feature = "infra"))]
mod tests {
    use super::*;
    use crate::migrate::GLOBAL_MIGRATOR;
    use crate::test_db::with_test_schema;
    use crate::{account_by_id, password_login};

    const HASH: &str = "$argon2id$stored";
    const EMAIL_HASH: [u8; 32] = [7; 32];
    const IP_HASH: [u8; 32] = [9; 32];
    const SEALED: &[u8] = b"\x01sealed-bytes";

    fn email() -> SealedRef<'static> {
        SealedRef {
            hash: &EMAIL_HASH,
            enc: SEALED,
        }
    }

    #[tokio::test]
    async fn emails_are_unique_and_optional() {
        with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let ada = create_password_account_with_email(pool, "ada", HASH, Some(email()))
                .await
                .expect("ada");
            let again = create_password_account_with_email(pool, "bob", HASH, Some(email())).await;
            assert!(matches!(again, Err(DbError::DuplicateEmail)));
            assert!(
                password_login(pool, "bob").await.expect("bob").is_none(),
                "rolled back"
            );
            let name = create_password_account_with_email(pool, "ada", HASH, None).await;
            assert!(matches!(name, Err(DbError::DuplicateUsername)));
            let old = crate::create_password_account(pool, "old", HASH)
                .await
                .expect("old");
            assert_eq!(
                account_id_by_email_hash(pool, &EMAIL_HASH)
                    .await
                    .expect("find"),
                Some(ada.id)
            );
            let records = account_records(pool).await.expect("records");
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].email_enc.as_deref(), Some(SEALED));
            assert!(!records[0].email_verified);
            let old_record = account_records_by_id(pool, &[old.id]).await.expect("old");
            assert_eq!(old_record[0].email_enc, None, "old accounts keep no email");
            assert_eq!(old_record[0].username.as_deref(), Some("old"));
        })
        .await;
    }

    #[tokio::test]
    async fn ips_are_counted_per_account() {
        with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let ada = crate::create_password_account(pool, "ada", HASH)
                .await
                .expect("ada");
            let bob = crate::create_password_account(pool, "bob", HASH)
                .await
                .expect("bob");
            let ip = SealedRef {
                hash: &IP_HASH,
                enc: SEALED,
            };
            for _ in 0..3 {
                record_account_ip(pool, ada.id, ip).await.expect("ada ip");
            }
            record_account_ip(pool, bob.id, ip).await.expect("bob ip");
            let mut users = account_ids_by_ip_hash(pool, &IP_HASH).await.expect("by ip");
            users.sort();
            let mut expected = vec![ada.id, bob.id];
            expected.sort();
            assert_eq!(users, expected);
            let ips = account_ips(pool, &[ada.id]).await.expect("ips");
            assert_eq!(ips.len(), 1);
            assert_eq!(ips[0].seen_count, 3);
            assert!(ips[0].last_seen_unix >= ips[0].first_seen_unix);
            let record = account_records_by_id(pool, &[ada.id])
                .await
                .expect("record");
            assert!(record[0].last_login_unix.is_some());
        })
        .await;
    }

    #[tokio::test]
    async fn bans_hold_until_lifted_or_ended() {
        with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let ada = create_password_account_with_email(pool, "ada", HASH, Some(email()))
                .await
                .expect("ada");
            let ip = SealedRef {
                hash: &IP_HASH,
                enc: SEALED,
            };
            assert!(
                active_value_ban(pool, BanKind::Ip, &IP_HASH)
                    .await
                    .expect("none")
                    .is_none()
            );
            add_value_ban(pool, BanKind::Ip, ip, "spam", None, "owner")
                .await
                .expect("ban");
            add_value_ban(
                pool,
                BanKind::Ip,
                SealedRef {
                    hash: &[1; 32],
                    enc: SEALED,
                },
                "old",
                Some(1),
                "owner",
            )
            .await
            .expect("ended ban");
            let found = active_value_ban(pool, BanKind::Ip, &IP_HASH)
                .await
                .expect("ban")
                .expect("on");
            assert_eq!(found.reason, "spam");
            assert!(
                active_value_ban(pool, BanKind::Ip, &[1; 32])
                    .await
                    .expect("ended")
                    .is_none()
            );
            assert_eq!(value_bans(pool, false).await.expect("on").len(), 1);
            assert_eq!(value_bans(pool, true).await.expect("all").len(), 2);
            assert_eq!(
                lift_value_bans(pool, BanKind::Ip, &IP_HASH)
                    .await
                    .expect("lift"),
                1
            );
            assert!(
                active_value_ban(pool, BanKind::Ip, &IP_HASH)
                    .await
                    .expect("lifted")
                    .is_none()
            );

            // An email ban counts as an account ban everywhere accounts are read.
            assert!(
                !account_by_id(pool, ada.id)
                    .await
                    .expect("a")
                    .expect("a")
                    .banned
            );
            add_value_ban(pool, BanKind::Email, email(), "fraud", None, "owner")
                .await
                .expect("email ban");
            assert!(
                account_by_id(pool, ada.id)
                    .await
                    .expect("a")
                    .expect("a")
                    .banned
            );
            lift_value_bans(pool, BanKind::Email, &EMAIL_HASH)
                .await
                .expect("lift");
            assert!(
                !account_by_id(pool, ada.id)
                    .await
                    .expect("a")
                    .expect("a")
                    .banned
            );

            assert!(
                ban_account_with_reason(pool, ada.id, "cheating", None)
                    .await
                    .expect("ban")
            );
            let record = account_records_by_id(pool, &[ada.id]).await.expect("r");
            assert!(record[0].account.banned && record[0].banned_for_good);
            assert_eq!(record[0].ban_reason.as_deref(), Some("cheating"));
            assert!(unban_account(pool, ada.id).await.expect("unban"));
            let until = i64::try_from(nw_common_now()).expect("now") + 3_600;
            assert!(
                ban_account_with_reason(pool, ada.id, "cooldown", Some(until))
                    .await
                    .expect("temp")
            );
            let record = account_records_by_id(pool, &[ada.id]).await.expect("r");
            assert!(record[0].account.banned && !record[0].banned_for_good);
            assert_eq!(record[0].banned_until_unix, Some(until));
            assert!(unban_account(pool, ada.id).await.expect("unban"));
            assert!(
                !account_by_id(pool, ada.id)
                    .await
                    .expect("a")
                    .expect("a")
                    .banned
            );
        })
        .await;
    }

    fn nw_common_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs()
    }
}
