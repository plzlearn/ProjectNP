// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying earn store (global migration 0012): Marks of Fortune an account earns by playing.
//! Each write is one transaction that also pays, so a repeat (a sim restart, a second sim, a
//! layer change) never pays twice: active time adds up and only full periods are paid, a level
//! milestone and an event key are paid once per account.

use uuid::Uuid;

use crate::entitlements::{Wallet, credit};
use crate::error::DbError;
use sqlx::PgPool;

/// What an earn write paid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Earned {
    /// The Marks of Fortune paid now (0: nothing new).
    pub marks: i64,
    /// The wallet after the payment; `None` when nothing was paid.
    pub wallet: Option<Wallet>,
    /// Active play not yet paid, in ms (active time only).
    pub remainder_ms: i64,
    /// The level milestones paid now (milestones only).
    pub levels: Vec<i32>,
}

impl Earned {
    fn nothing(remainder_ms: i64) -> Self {
        Self {
            marks: 0,
            wallet: None,
            remainder_ms,
            levels: Vec::new(),
        }
    }
}

/// Adds `add_ms` of active play to `account` and pays `marks_per_period` for each full
/// `period_ms` it holds now; the rest stays for later.
///
/// # Errors
///
/// Returns [`DbError`] when the account does not exist or a query fails.
pub async fn earn_active_time(
    global: &PgPool,
    account: Uuid,
    add_ms: i64,
    period_ms: i64,
    marks_per_period: i64,
) -> Result<Earned, DbError> {
    let mut transaction = global.begin().await?;
    let total: i64 = sqlx::query_scalar(
        "INSERT INTO account_earn (account_id, active_ms) VALUES ($1, $2) \
         ON CONFLICT (account_id) DO UPDATE SET active_ms = account_earn.active_ms + $2, \
         updated_at = now() RETURNING active_ms",
    )
    .bind(account)
    .bind(add_ms.max(0))
    .fetch_one(&mut *transaction)
    .await?;
    let periods = if period_ms > 0 { total / period_ms } else { 0 };
    if periods == 0 {
        transaction.commit().await?;
        return Ok(Earned::nothing(total));
    }
    let remainder_ms = total - periods * period_ms;
    sqlx::query("UPDATE account_earn SET active_ms = $2 WHERE account_id = $1")
        .bind(account)
        .bind(remainder_ms)
        .execute(&mut *transaction)
        .await?;
    let marks = periods.saturating_mul(marks_per_period);
    let wallet = credit(&mut transaction, account, marks).await?;
    transaction.commit().await?;
    Ok(Earned {
        marks,
        wallet: Some(wallet),
        remainder_ms,
        levels: Vec::new(),
    })
}

/// Pays `account` `marks` for the event `key` unless it was paid for it before.
///
/// # Errors
///
/// Returns [`DbError`] when the account does not exist or a query fails.
pub async fn earn_event(
    global: &PgPool,
    account: Uuid,
    key: &str,
    marks: i64,
) -> Result<Earned, DbError> {
    let mut transaction = global.begin().await?;
    let new = sqlx::query(
        "INSERT INTO account_earn_event (account_id, event_key) VALUES ($1, $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(account)
    .bind(key)
    .execute(&mut *transaction)
    .await?
    .rows_affected()
        == 1;
    if !new {
        transaction.commit().await?;
        return Ok(Earned::nothing(0));
    }
    let wallet = credit(&mut transaction, account, marks).await?;
    transaction.commit().await?;
    Ok(Earned {
        marks,
        wallet: Some(wallet),
        remainder_ms: 0,
        levels: Vec::new(),
    })
}

/// Pays `account` `marks_each` for every level of `levels` it was not paid for before.
///
/// # Errors
///
/// Returns [`DbError`] when the account does not exist or a query fails.
pub async fn earn_milestones(
    global: &PgPool,
    account: Uuid,
    levels: &[i32],
    marks_each: i64,
) -> Result<Earned, DbError> {
    let mut transaction = global.begin().await?;
    let mut paid = Vec::new();
    for level in levels {
        let new = sqlx::query(
            "INSERT INTO account_earn_milestone (account_id, level) VALUES ($1, $2) \
             ON CONFLICT DO NOTHING",
        )
        .bind(account)
        .bind(level)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            == 1;
        if new {
            paid.push(*level);
        }
    }
    if paid.is_empty() {
        transaction.commit().await?;
        return Ok(Earned::nothing(0));
    }
    let marks = marks_each.saturating_mul(i64::try_from(paid.len()).unwrap_or(i64::MAX));
    let wallet = credit(&mut transaction, account, marks).await?;
    transaction.commit().await?;
    Ok(Earned {
        marks,
        wallet: Some(wallet),
        remainder_ms: 0,
        levels: paid,
    })
}

#[cfg(all(test, feature = "infra"))]
mod infra_tests {
    use super::*;
    use crate::account::create_password_account;
    use crate::migrate::GLOBAL_MIGRATOR;
    use crate::test_db::with_test_schema;

    const HOUR_MS: i64 = 3_600_000;

    #[tokio::test]
    async fn time_pays_each_full_hour_once_and_events_and_milestones_pay_once() {
        let (part, whole, event, repeat, levels, again) = with_test_schema(async |pool| {
            GLOBAL_MIGRATOR.run(pool).await.expect("migrate");
            let account = create_password_account(pool, "earner", "$argon2id$x")
                .await
                .expect("account");
            let part = earn_active_time(pool, account.id, HOUR_MS / 2, HOUR_MS, 5)
                .await
                .expect("part");
            let whole = earn_active_time(pool, account.id, HOUR_MS * 2, HOUR_MS, 5)
                .await
                .expect("whole");
            let event = earn_event(pool, account.id, "dungeon:1", 5).await.expect("event");
            let repeat = earn_event(pool, account.id, "dungeon:1", 5).await.expect("repeat");
            let levels = earn_milestones(pool, account.id, &[10, 20], 100)
                .await
                .expect("levels");
            let again = earn_milestones(pool, account.id, &[10, 20, 30], 100)
                .await
                .expect("again");
            (part, whole, event, repeat, levels, again)
        })
        .await;
        assert_eq!((part.marks, part.remainder_ms), (0, HOUR_MS / 2));
        assert_eq!((whole.marks, whole.remainder_ms), (10, HOUR_MS / 2));
        assert_eq!(whole.wallet.map(|wallet| wallet.marks), Some(10));
        assert_eq!(event.wallet.map(|wallet| wallet.marks), Some(15));
        assert_eq!(repeat.marks, 0, "an event pays once");
        assert_eq!((levels.marks, levels.levels.clone()), (200, vec![10, 20]));
        assert_eq!((again.marks, again.levels), (100, vec![30]));
    }
}
