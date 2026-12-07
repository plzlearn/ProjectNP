// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying authenticator second step (global migrations 0013 and 0014): the sealed TOTP secret,
//! the last accepted step, wrong-code lockout, hashed recovery codes, pending logins and the
//! second-step mark of launcher sessions. `nw-login` makes and checks the codes.

use sqlx::PgPool;
use uuid::Uuid;

use crate::account_security::SealedRef;
use crate::error::DbError;

/// The second factor of an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecondFactorRow {
    /// `none` or `totp` (`email` is reserved).
    pub factor: String,
    /// The sealed TOTP secret: the confirmed one, or one waiting for its first code.
    pub secret_enc: Option<Vec<u8>>,
    /// The newest accepted 30-second step.
    pub last_step: Option<i64>,
    /// Wrong codes in a row.
    pub failures: i32,
    /// End of a lockout that is still on, Unix seconds.
    pub locked_until_unix: Option<i64>,
    /// Recovery codes not used yet.
    pub recovery_left: i64,
}

impl SecondFactorRow {
    /// True once a code confirmed the authenticator.
    pub fn confirmed(&self) -> bool {
        self.factor == "totp" && self.secret_enc.is_some()
    }
}

/// What a pending login waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PendingPurpose {
    /// The first code of a new authenticator.
    Enrol,
    /// The code of a login.
    Login,
}

impl PendingPurpose {
    /// The stored name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Enrol => "enrol",
            Self::Login => "login",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "enrol" => Some(Self::Enrol),
            "login" => Some(Self::Login),
            _ => None,
        }
    }
}

/// A pending login that has not expired.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLogin {
    /// The account.
    pub account_id: Uuid,
    /// Lookup hash of the address that typed the password.
    pub ip_hash: Vec<u8>,
    /// What it waits for.
    pub purpose: PendingPurpose,
    /// End, Unix seconds.
    pub expires_at_unix: i64,
}

/// factor, secret, last step, failures, locked until, recovery codes left.
type StateRow = (String, Option<Vec<u8>>, Option<i64>, i32, Option<i64>, i64);

/// The second factor of `account`; `None` for an unknown account.
pub async fn second_factor_state(
    pool: &PgPool,
    account: Uuid,
) -> Result<Option<SecondFactorRow>, DbError> {
    let row: Option<StateRow> = sqlx::query_as(
        "SELECT second_factor, totp_secret_enc, totp_last_step, totp_failures, \
             CASE WHEN totp_locked_until > now() \
                  THEN CAST(EXTRACT(EPOCH FROM totp_locked_until) AS BIGINT) END, \
             (SELECT count(*) FROM account_recovery_code r \
              WHERE r.account_id = account.account_id AND r.used_at IS NULL) \
             FROM account WHERE account_id = $1",
    )
    .bind(account)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(factor, secret_enc, last_step, failures, locked_until_unix, recovery_left)| {
            SecondFactorRow {
                factor,
                secret_enc,
                last_step,
                failures,
                locked_until_unix,
                recovery_left,
            }
        },
    ))
}

/// Stores a new secret that waits for its first code; the old authenticator stops working.
pub async fn set_enrol_secret(pool: &PgPool, account: Uuid, enc: &[u8]) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE account SET totp_secret_enc = $2, second_factor = 'none', totp_last_step = NULL \
         WHERE account_id = $1",
    )
    .bind(account)
    .bind(enc)
    .execute(pool)
    .await?;
    Ok(())
}

/// Confirms the waiting secret with the accepted `step` and replaces the recovery codes. False
/// when there is no waiting secret.
pub async fn confirm_totp(
    pool: &PgPool,
    account: Uuid,
    step: i64,
    recovery_hashes: &[[u8; 32]],
) -> Result<bool, DbError> {
    let mut transaction = pool.begin().await?;
    let done = sqlx::query(
        "UPDATE account SET second_factor = 'totp', totp_last_step = $2, totp_failures = 0, \
         totp_locked_until = NULL WHERE account_id = $1 AND second_factor = 'none' \
         AND totp_secret_enc IS NOT NULL",
    )
    .bind(account)
    .bind(step)
    .execute(&mut *transaction)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("DELETE FROM account_recovery_code WHERE account_id = $1")
        .bind(account)
        .execute(&mut *transaction)
        .await?;
    for hash in recovery_hashes {
        sqlx::query("INSERT INTO account_recovery_code (account_id, code_hash) VALUES ($1, $2)")
            .bind(account)
            .bind(hash.as_slice())
            .execute(&mut *transaction)
            .await?;
    }
    transaction.commit().await?;
    Ok(true)
}

/// Accepts `step` for a confirmed authenticator when it is newer than the last one (a code
/// works once); clears the wrong-code count.
pub async fn accept_totp_step(pool: &PgPool, account: Uuid, step: i64) -> Result<bool, DbError> {
    let done = sqlx::query(
        "UPDATE account SET totp_last_step = $2, totp_failures = 0 WHERE account_id = $1 \
         AND second_factor = 'totp' AND (totp_last_step IS NULL OR totp_last_step < $2)",
    )
    .bind(account)
    .bind(step)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Burns the unused recovery code with hash `hash`; clears the wrong-code count.
pub async fn use_recovery_code(pool: &PgPool, account: Uuid, hash: &[u8]) -> Result<bool, DbError> {
    let mut transaction = pool.begin().await?;
    let done = sqlx::query(
        "UPDATE account_recovery_code SET used_at = now() WHERE account_id = $1 \
         AND code_hash = $2 AND used_at IS NULL",
    )
    .bind(account)
    .bind(hash)
    .execute(&mut *transaction)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    sqlx::query("UPDATE account SET totp_failures = 0 WHERE account_id = $1")
        .bind(account)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(true)
}

/// Counts a wrong code. At `max_failures` the account is locked for `lock_seconds`, the count
/// starts again and its pending logins end; returns the lock end then.
pub async fn second_factor_failure(
    pool: &PgPool,
    account: Uuid,
    max_failures: u32,
    lock_seconds: u64,
) -> Result<Option<i64>, DbError> {
    let mut transaction = pool.begin().await?;
    let failures: Option<i32> = sqlx::query_scalar(
        "UPDATE account SET totp_failures = totp_failures + 1 WHERE account_id = $1 \
         RETURNING totp_failures",
    )
    .bind(account)
    .fetch_optional(&mut *transaction)
    .await?;
    let Some(failures) = failures else {
        return Ok(None);
    };
    if u32::try_from(failures).unwrap_or(u32::MAX) < max_failures {
        transaction.commit().await?;
        return Ok(None);
    }
    let lock = i64::try_from(lock_seconds).map_err(|_| DbError::OutOfRange { field: "lockout" })?;
    let until: i64 = sqlx::query_scalar(
        "UPDATE account SET totp_failures = 0, \
         totp_locked_until = now() + make_interval(secs => $2::double precision) \
         WHERE account_id = $1 RETURNING CAST(EXTRACT(EPOCH FROM totp_locked_until) AS BIGINT)",
    )
    .bind(account)
    .bind(lock)
    .fetch_one(&mut *transaction)
    .await?;
    sqlx::query("DELETE FROM pending_login WHERE account_id = $1")
        .bind(account)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(Some(until))
}

/// Stores a pending login; expired ones are deleted first.
pub async fn create_pending_login(
    pool: &PgPool,
    token_hash: &[u8],
    account: Uuid,
    ip_hash: &[u8],
    purpose: PendingPurpose,
    expires_at_unix: i64,
) -> Result<(), DbError> {
    sqlx::query("DELETE FROM pending_login WHERE expires_at <= now()")
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO pending_login (token_hash, account_id, ip_hash, purpose, expires_at) \
         VALUES ($1, $2, $3, $4, to_timestamp($5))",
    )
    .bind(token_hash)
    .bind(account)
    .bind(ip_hash)
    .bind(purpose.name())
    .bind(expires_at_unix)
    .execute(pool)
    .await?;
    Ok(())
}

/// The pending login of `token_hash` when it has not expired.
pub async fn pending_login(
    pool: &PgPool,
    token_hash: &[u8],
) -> Result<Option<PendingLogin>, DbError> {
    let row: Option<(Uuid, Vec<u8>, String, i64)> = sqlx::query_as(
        "SELECT account_id, ip_hash, purpose, CAST(EXTRACT(EPOCH FROM expires_at) AS BIGINT) \
         FROM pending_login WHERE token_hash = $1 AND expires_at > now()",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await?;
    row.map(|(account_id, ip_hash, purpose, expires_at_unix)| {
        Ok(PendingLogin {
            account_id,
            ip_hash,
            purpose: PendingPurpose::from_name(&purpose).ok_or(DbError::OutOfRange {
                field: "pending purpose",
            })?,
            expires_at_unix,
        })
    })
    .transpose()
}

/// Uses up a pending login; false when it was gone already (single use).
pub async fn take_pending_login(pool: &PgPool, token_hash: &[u8]) -> Result<bool, DbError> {
    let done =
        sqlx::query("DELETE FROM pending_login WHERE token_hash = $1 AND expires_at > now()")
            .bind(token_hash)
            .execute(pool)
            .await?;
    Ok(done.rows_affected() > 0)
}

/// Marks a launcher session as made after the second step.
pub async fn mark_launcher_session_verified(
    pool: &PgPool,
    token_hash: &[u8],
) -> Result<(), DbError> {
    sqlx::query("UPDATE launcher_session SET second_factor_done = true WHERE token_hash = $1")
        .bind(token_hash)
        .execute(pool)
        .await?;
    Ok(())
}

/// Whether a live launcher session was made after the second step.
pub async fn launcher_session_verified(pool: &PgPool, token_hash: &[u8]) -> Result<bool, DbError> {
    Ok(sqlx::query_scalar(
        "SELECT second_factor_done FROM launcher_session \
         WHERE token_hash = $1 AND expires_at > now()",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await?
    .unwrap_or(false))
}

/// Owner reset: forgets the authenticator, its recovery codes, pending logins and launcher
/// sessions, so the next login enrols again. False for an unknown account.
pub async fn reset_second_factor(pool: &PgPool, account: Uuid) -> Result<bool, DbError> {
    let mut transaction = pool.begin().await?;
    let done = sqlx::query(
        "UPDATE account SET second_factor = 'none', totp_secret_enc = NULL, \
         totp_last_step = NULL, totp_failures = 0, totp_locked_until = NULL \
         WHERE account_id = $1",
    )
    .bind(account)
    .execute(&mut *transaction)
    .await?;
    if done.rows_affected() == 0 {
        return Ok(false);
    }
    for table in ["account_recovery_code", "pending_login", "launcher_session"] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM {table} WHERE account_id = $1"
        )))
        .bind(account)
        .execute(&mut *transaction)
        .await?;
    }
    sqlx::query(
        "INSERT INTO account_security_event (account_id, event) VALUES ($1, 'second_factor_reset')",
    )
    .bind(account)
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;
    Ok(true)
}

/// Adds a security event of `account` with the sealed address, if known.
pub async fn insert_security_event(
    pool: &PgPool,
    account: Uuid,
    event: &str,
    ip: Option<SealedRef<'_>>,
) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO account_security_event (account_id, event, ip_hash, ip_enc) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(account)
    .bind(event)
    .bind(ip.map(|ip| ip.hash))
    .bind(ip.map(|ip| ip.enc))
    .execute(pool)
    .await?;
    Ok(())
}

/// The security events of `account`: `(Unix seconds, event)`, oldest first.
pub async fn security_events(pool: &PgPool, account: Uuid) -> Result<Vec<(i64, String)>, DbError> {
    Ok(sqlx::query_as(
        "SELECT CAST(EXTRACT(EPOCH FROM at) AS BIGINT), event FROM account_security_event \
         WHERE account_id = $1 ORDER BY id",
    )
    .bind(account)
    .fetch_all(pool)
    .await?)
}

#[cfg(all(test, feature = "infra"))]
mod tests {
    use super::*;
    use crate::migrate::GLOBAL_MIGRATOR;
    use crate::test_db::with_test_schema;

    const SECRET: &[u8] = b"\x01sealed-secret";
    const TOKEN: [u8; 32] = [3; 32];
    const IP: [u8; 32] = [4; 32];
    const FAR: i64 = 4_102_444_800;

    #[tokio::test]
    async fn enrol_confirm_replay_and_recovery() {
        with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let ada = crate::create_password_account(pool, "ada", "h")
                .await
                .expect("ada");
            let state = second_factor_state(pool, ada.id)
                .await
                .expect("s")
                .expect("row");
            assert!(!state.confirmed() && state.secret_enc.is_none());
            assert!(
                !confirm_totp(pool, ada.id, 10, &[])
                    .await
                    .expect("no secret")
            );
            set_enrol_secret(pool, ada.id, SECRET)
                .await
                .expect("secret");
            assert!(
                !accept_totp_step(pool, ada.id, 10)
                    .await
                    .expect("not confirmed yet")
            );
            assert!(
                confirm_totp(pool, ada.id, 10, &[[1; 32], [2; 32]])
                    .await
                    .expect("confirm")
            );
            let state = second_factor_state(pool, ada.id)
                .await
                .expect("s")
                .expect("row");
            assert!(state.confirmed());
            assert_eq!((state.last_step, state.recovery_left), (Some(10), 2));
            assert!(!accept_totp_step(pool, ada.id, 10).await.expect("replay"));
            assert!(!accept_totp_step(pool, ada.id, 9).await.expect("older"));
            assert!(accept_totp_step(pool, ada.id, 11).await.expect("newer"));
            assert!(
                use_recovery_code(pool, ada.id, &[1; 32])
                    .await
                    .expect("code")
            );
            assert!(
                !use_recovery_code(pool, ada.id, &[1; 32])
                    .await
                    .expect("burned")
            );
            assert!(
                !use_recovery_code(pool, ada.id, &[9; 32])
                    .await
                    .expect("unknown")
            );
            let state = second_factor_state(pool, ada.id)
                .await
                .expect("s")
                .expect("row");
            assert_eq!(state.recovery_left, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn wrong_codes_lock_and_pending_logins_are_single_use() {
        with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let ada = crate::create_password_account(pool, "ada", "h")
                .await
                .expect("ada");
            create_pending_login(pool, &TOKEN, ada.id, &IP, PendingPurpose::Login, FAR)
                .await
                .expect("pending");
            create_pending_login(pool, &[5; 32], ada.id, &IP, PendingPurpose::Enrol, 1)
                .await
                .expect("expired pending");
            assert!(
                pending_login(pool, &[5; 32]).await.expect("p").is_none(),
                "expired"
            );
            let found = pending_login(pool, &TOKEN).await.expect("p").expect("live");
            assert_eq!(
                (found.account_id, found.purpose),
                (ada.id, PendingPurpose::Login)
            );
            assert!(take_pending_login(pool, &TOKEN).await.expect("take"));
            assert!(!take_pending_login(pool, &TOKEN).await.expect("once"));

            create_pending_login(pool, &TOKEN, ada.id, &IP, PendingPurpose::Login, FAR)
                .await
                .expect("pending again");
            for _ in 0..2 {
                assert_eq!(
                    second_factor_failure(pool, ada.id, 3, 600)
                        .await
                        .expect("f"),
                    None
                );
            }
            let until = second_factor_failure(pool, ada.id, 3, 600)
                .await
                .expect("f")
                .expect("locked");
            let state = second_factor_state(pool, ada.id)
                .await
                .expect("s")
                .expect("row");
            assert_eq!(state.locked_until_unix, Some(until));
            assert_eq!(state.failures, 0);
            assert!(
                pending_login(pool, &TOKEN).await.expect("p").is_none(),
                "lock ends pending"
            );
            insert_security_event(
                pool,
                ada.id,
                "second_factor_lockout",
                Some(SealedRef {
                    hash: &IP,
                    enc: SECRET,
                }),
            )
            .await
            .expect("event");

            nw_session(pool, ada.id).await;
            assert!(reset_second_factor(pool, ada.id).await.expect("reset"));
            let state = second_factor_state(pool, ada.id)
                .await
                .expect("s")
                .expect("row");
            assert!(state.locked_until_unix.is_none() && state.secret_enc.is_none());
            assert!(
                !launcher_session_verified(pool, &[7; 32])
                    .await
                    .expect("gone")
            );
            let events = security_events(pool, ada.id).await.expect("events");
            let names: Vec<&str> = events.iter().map(|(_, name)| name.as_str()).collect();
            assert_eq!(names, ["second_factor_lockout", "second_factor_reset"]);
        })
        .await;
    }

    async fn nw_session(pool: &PgPool, account: Uuid) {
        crate::create_launcher_session(pool, &[7; 32], account, FAR)
            .await
            .expect("session");
        assert!(
            !launcher_session_verified(pool, &[7; 32])
                .await
                .expect("not yet")
        );
        mark_launcher_session_verified(pool, &[7; 32])
            .await
            .expect("mark");
        assert!(
            launcher_session_verified(pool, &[7; 32])
                .await
                .expect("marked")
        );
    }
}
