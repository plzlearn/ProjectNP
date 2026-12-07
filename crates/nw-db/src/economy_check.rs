// SPDX-License-Identifier: AGPL-3.0-or-later
//! The daily economy check (world migration 0052): the world's total coins and item units, one
//! row a day, and a world audit row of the kind `economy` when a day's totals jump. Since world
//! migration 0054 the sims write the reasons of their players' coin and item changes
//! ([`insert_economy_changes`]), and the check sums each day by reason: a reason whose gains
//! jump from its last day writes its own audit row.

use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::batch::insert_rows;
use crate::error::DbError;
use crate::progression::{from_column, to_column};
use crate::trading_post::{OrderKind, STATUS_AVAILABLE};
use crate::world_audit::WorldAuditKind;

/// The command of a jump's audit row.
const DAILY_CHECK: &str = "daily_check";
/// The command of the audit row of a reason's jump.
const DAILY_REASON_CHECK: &str = "daily_reason_check";
/// How long the changes stay, seconds: a month of proof for staff (Inferred: no retail rule).
const CHANGE_RETENTION_SECONDS: i64 = 31 * SECONDS_PER_DAY;
/// The result of a jump's audit row.
const JUMPED: &str = "jumped";
/// The sim of a jump's audit row: the director writes it.
const DIRECTOR: &str = "world-director";
/// Seconds per day, for the day's start.
const SECONDS_PER_DAY: i64 = 86_400;
/// Milliseconds per second.
const MS_PER_SECOND: i64 = 1_000;

/// The world's totals of one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EconomyTotals {
    /// Every coin of the world, hundredths of a coin.
    pub coins: u64,
    /// Every item unit of the world.
    pub items: u64,
}

/// When a day's totals jump: a rise above `share` of the day before and above the floors.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpRule {
    /// The share of the day before that a rise must pass (0.5: half again).
    pub share: f64,
    /// The least rise of the coins that counts.
    pub min_coins: u64,
    /// The least rise of the item units that counts.
    pub min_items: u64,
}

/// What the check of one day found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EconomyDay {
    /// The totals now.
    pub totals: EconomyTotals,
    /// The totals of the newest day before, when one is stored.
    pub previous: Option<EconomyTotals>,
    /// Whether the rise from it is a jump (an audit row was written).
    pub jumped: bool,
    /// The reasons whose gains of the day before jumped (an audit row each).
    pub reason_jumps: Vec<ReasonJump>,
}

/// Coins or items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// Coins, hundredths of a coin.
    Coins,
    /// Item units.
    Items,
}

impl ChangeKind {
    /// Its column value.
    pub const fn column(self) -> &'static str {
        match self {
            Self::Coins => "coins",
            Self::Items => "items",
        }
    }
}

/// What one player gained and lost for one reason (of one item) over a short time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EconomyChange {
    /// When the sim wrote it, Unix ms.
    pub at_unix_ms: u64,
    /// The character.
    pub character: Uuid,
    /// Coins or items.
    pub kind: ChangeKind,
    /// The reason's name.
    pub reason: String,
    /// The item, for items.
    pub item_id: Option<String>,
    /// What it gained.
    pub gained: u64,
    /// What it lost.
    pub lost: u64,
}

/// A reason whose gains of one day jumped from its last day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasonJump {
    /// Coins or items.
    pub kind: String,
    /// The reason's name.
    pub reason: String,
    /// The gains of its newest day before.
    pub before: u64,
    /// The gains of the day.
    pub gained: u64,
}

/// Adds `changes` of sim `sim` in one transaction.
///
/// # Errors
///
/// Returns [`DbError::OutOfRange`] for a value its column cannot hold, and
/// [`DbError::Database`] when a query fails; then no row is stored.
pub async fn insert_economy_changes(
    world: &PgPool,
    sim: &str,
    changes: &[EconomyChange],
) -> Result<(), DbError> {
    let rows = changes
        .iter()
        .map(|change| {
            Ok((
                change,
                to_column(change.at_unix_ms, "economy change time")?,
                to_column(change.gained, "economy change gained")?,
                to_column(change.lost, "economy change lost")?,
            ))
        })
        .collect::<Result<Vec<_>, DbError>>()?;
    let mut transaction = world.begin().await?;
    // Undying (t-10): one statement for the rows.
    insert_rows(
        &mut transaction,
        "INSERT INTO economy_change \
         (at, sim, character_id, kind, reason, item_id, gained, lost) ",
        &rows,
        |row, (change, at, gained, lost)| {
            row.push("to_timestamp(")
                .push_bind_unseparated(*at)
                .push_unseparated("::double precision / ")
                .push_bind_unseparated(MS_PER_SECOND)
                .push_unseparated(")")
                .push_bind(sim)
                .push_bind(change.character)
                .push_bind(change.kind.column())
                .push_bind(&change.reason)
                .push_bind(change.item_id.as_deref())
                .push_bind(*gained)
                .push_bind(*lost);
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(())
}

/// Sums the changes of the day before the day that starts at `day_seconds` by kind and reason
/// (once), drops the changes past [`CHANGE_RETENTION_SECONDS`], and gives the reasons whose
/// gains jumped from their newest day before under `rule` (an audit row each, in
/// `transaction`).
async fn reason_jumps(
    transaction: &mut Transaction<'_, Postgres>,
    day_seconds: i64,
    rule: &JumpRule,
) -> Result<Vec<ReasonJump>, DbError> {
    let summed: Vec<(String, String, i64)> = sqlx::query_as(
        "INSERT INTO economy_daily_reason (day, kind, reason, gained, lost) \
         SELECT to_timestamp($1)::date - 1, kind, reason, CAST(SUM(gained) AS BIGINT), \
         CAST(SUM(lost) AS BIGINT) FROM economy_change \
         WHERE at >= to_timestamp($1 - $2) AND at < to_timestamp($1) GROUP BY kind, reason \
         ON CONFLICT DO NOTHING RETURNING kind, reason, gained",
    )
    .bind(day_seconds)
    .bind(SECONDS_PER_DAY)
    .fetch_all(&mut **transaction)
    .await?;
    sqlx::query("DELETE FROM economy_change WHERE at < to_timestamp($1)")
        .bind(day_seconds - CHANGE_RETENTION_SECONDS)
        .execute(&mut **transaction)
        .await?;
    let mut jumped = Vec::new();
    for (kind, reason, gained) in summed {
        let before: Option<(i64,)> = sqlx::query_as(
            "SELECT gained FROM economy_daily_reason WHERE kind = $1 AND reason = $2 \
             AND day < to_timestamp($3)::date - 1 ORDER BY day DESC LIMIT 1",
        )
        .bind(&kind)
        .bind(&reason)
        .bind(day_seconds)
        .fetch_optional(&mut **transaction)
        .await?;
        let Some((before,)) = before else {
            continue;
        };
        let (before, gained): (u64, u64) = (
            from_column(before, "economy reason gained")?,
            from_column(gained, "economy reason gained")?,
        );
        let floor = if kind == ChangeKind::Coins.column() {
            rule.min_coins
        } else {
            rule.min_items
        };
        if !jumps(before, gained, rule.share, floor) {
            continue;
        }
        sqlx::query(
            "INSERT INTO world_audit (at, kind, sim, command, target, detail, result) \
             VALUES (now(), $1, $2, $3, (to_timestamp($4)::date - 1)::text || ' ' || $5 || ' ' \
             || $6, $7, $8)",
        )
        .bind(WorldAuditKind::Economy.name())
        .bind(DIRECTOR)
        .bind(DAILY_REASON_CHECK)
        .bind(day_seconds)
        .bind(&kind)
        .bind(&reason)
        .bind(serde_json::json!({
            "kind": kind,
            "reason": reason,
            "gained_before": before,
            "gained": gained,
        }))
        .bind(JUMPED)
        .execute(&mut **transaction)
        .await?;
        jumped.push(ReasonJump {
            kind,
            reason,
            before,
            gained,
        });
    }
    Ok(jumped)
}

/// The world's totals now, in `transaction`.
async fn totals(transaction: &mut Transaction<'_, Postgres>) -> Result<EconomyTotals, DbError> {
    let (coins, items): (i64, i64) = sqlx::query_as(
        "SELECT CAST( \
         (SELECT COALESCE(SUM(coins), 0) FROM player_character) \
         + (SELECT COALESCE(SUM(treasury), 0) FROM company) \
         + (SELECT COALESCE(SUM(coins), 0) FROM trading_post_delivery) \
         + (SELECT COALESCE(SUM(price * quantity_open), 0) FROM trading_post_contract \
            WHERE kind = $1 AND status = $3) AS BIGINT), CAST( \
         (SELECT COALESCE(SUM(quantity), 0) FROM character_item) \
         + (SELECT COALESCE(SUM(quantity), 0) FROM character_storage_item) \
         + (SELECT COALESCE(SUM(quantity), 0) FROM trading_post_delivery) \
         + (SELECT COALESCE(SUM(quantity_open), 0) FROM trading_post_contract \
            WHERE kind = $2 AND status = $3) AS BIGINT)",
    )
    .bind(OrderKind::Buy.column())
    .bind(OrderKind::Sell.column())
    .bind(STATUS_AVAILABLE)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(EconomyTotals {
        coins: from_column(coins, "economy coins")?,
        items: from_column(items, "economy items")?,
    })
}

/// Whether the rise from `before` to `now` of one total is a jump under `share` and `floor`.
#[allow(clippy::cast_precision_loss, reason = "totals far below 2^52")]
fn jumps(before: u64, now: u64, share: f64, floor: u64) -> bool {
    let rise = now.saturating_sub(before);
    rise > floor && rise as f64 > before as f64 * share
}

impl JumpRule {
    /// Whether the totals `now` jumped from `before`.
    pub fn jumped(&self, before: EconomyTotals, now: EconomyTotals) -> bool {
        jumps(before.coins, now.coins, self.share, self.min_coins)
            || jumps(before.items, now.items, self.share, self.min_items)
    }
}

/// Stores the totals of the day of `now_unix_ms` (UTC) once: the first check of a day writes
/// them, a later check of the same day changes nothing. A new day's totals that jumped from the
/// newest day before under `rule` write a world audit row of the kind `economy`, in the same
/// transaction; so does each reason whose gains of the day before jumped ([`reason_jumps`]).
/// `None` when the day had its row already.
///
/// # Errors
///
/// Returns [`DbError::OutOfRange`] for a total or a time its column cannot hold, and
/// [`DbError::Database`] when a query fails; then nothing is stored.
pub async fn check_economy_day(
    world: &PgPool,
    now_unix_ms: u64,
    rule: &JumpRule,
) -> Result<Option<EconomyDay>, DbError> {
    let now_seconds = to_column(now_unix_ms, "economy check time")? / MS_PER_SECOND;
    let day_seconds = now_seconds - now_seconds.rem_euclid(SECONDS_PER_DAY);
    let mut transaction = world.begin().await?;
    let stored: Option<(i32,)> =
        sqlx::query_as("SELECT 1 FROM economy_daily WHERE day = to_timestamp($1)::date")
            .bind(day_seconds)
            .fetch_optional(&mut *transaction)
            .await?;
    if stored.is_some() {
        return Ok(None);
    }
    let totals = totals(&mut transaction).await?;
    let previous: Option<(i64, i64)> = sqlx::query_as(
        "SELECT coins, items FROM economy_daily WHERE day < to_timestamp($1)::date \
         ORDER BY day DESC LIMIT 1",
    )
    .bind(day_seconds)
    .fetch_optional(&mut *transaction)
    .await?;
    let previous = previous
        .map(|(coins, items)| {
            Ok::<_, DbError>(EconomyTotals {
                coins: from_column(coins, "economy coins")?,
                items: from_column(items, "economy items")?,
            })
        })
        .transpose()?;
    sqlx::query(
        "INSERT INTO economy_daily (day, coins, items) VALUES (to_timestamp($1)::date, $2, $3)",
    )
    .bind(day_seconds)
    .bind(to_column(totals.coins, "economy coins")?)
    .bind(to_column(totals.items, "economy items")?)
    .execute(&mut *transaction)
    .await?;
    let jumped = previous.is_some_and(|before| rule.jumped(before, totals));
    if let Some(before) = previous.filter(|_| jumped) {
        sqlx::query(
            "INSERT INTO world_audit (at, kind, sim, command, target, detail, result) \
             VALUES (now(), $1, $2, $3, to_timestamp($4)::date::text, $5, $6)",
        )
        .bind(WorldAuditKind::Economy.name())
        .bind(DIRECTOR)
        .bind(DAILY_CHECK)
        .bind(day_seconds)
        .bind(serde_json::json!({
            "coins_before": before.coins,
            "coins": totals.coins,
            "items_before": before.items,
            "items": totals.items,
        }))
        .bind(JUMPED)
        .execute(&mut *transaction)
        .await?;
    }
    let reason_jumps = reason_jumps(&mut transaction, day_seconds, rule).await?;
    transaction.commit().await?;
    Ok(Some(EconomyDay {
        totals,
        previous,
        jumped,
        reason_jumps,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: JumpRule = JumpRule {
        share: 0.5,
        min_coins: 1_000,
        min_items: 100,
    };

    #[test]
    fn a_rise_is_a_jump_only_above_its_share_and_its_floor() {
        let day = |coins, items| EconomyTotals { coins, items };
        assert!(
            !RULE.jumped(day(10_000, 1_000), day(14_000, 1_400)),
            "normal growth"
        );
        assert!(
            RULE.jumped(day(10_000, 1_000), day(20_000, 1_000)),
            "coins doubled"
        );
        assert!(
            RULE.jumped(day(10_000, 1_000), day(10_000, 2_000)),
            "items doubled"
        );
        assert!(
            !RULE.jumped(day(100, 10), day(900, 90)),
            "a small world's rise is below the floors"
        );
        assert!(
            !RULE.jumped(day(10_000, 1_000), day(5_000, 500)),
            "a fall is no jump"
        );
    }
}

#[cfg(all(test, feature = "infra"))]
mod infra_tests {
    use uuid::Uuid;

    use super::*;
    use crate::migrate::WORLD_MIGRATOR;
    use crate::test_db::with_test_schema;

    const DAY_MS: u64 = 86_400_000;
    /// 2026-11-28 12:00 UTC.
    const TODAY_MS: u64 = 1_795_867_200_000;
    const RULE: JumpRule = JumpRule {
        share: 0.5,
        min_coins: 1_000,
        min_items: 100,
    };

    async fn character_with_coins(world: &PgPool, coins: i64) {
        let character = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO player_character (character_id, account_id, name, appearance, coins) \
             VALUES ($1, $2, $3, '{}'::jsonb, $4)",
        )
        .bind(character)
        .bind(Uuid::new_v4())
        .bind(format!("Tester{}", character.simple()))
        .bind(coins)
        .execute(world)
        .await
        .expect("character");
    }

    #[tokio::test]
    async fn a_day_is_stored_once_and_a_jump_writes_an_economy_audit_row() {
        let (first, again, next, rows) = with_test_schema(async |pool| {
            WORLD_MIGRATOR.run(pool).await.expect("migrate");
            character_with_coins(pool, 10_000).await;
            let first = check_economy_day(pool, TODAY_MS, &RULE)
                .await
                .expect("first");
            let again = check_economy_day(pool, TODAY_MS + 1, &RULE)
                .await
                .expect("again");
            character_with_coins(pool, 50_000).await;
            let next = check_economy_day(pool, TODAY_MS + DAY_MS, &RULE)
                .await
                .expect("next");
            let rows: Vec<(String, Option<Uuid>, String)> =
                sqlx::query_as("SELECT kind, character_id, result FROM world_audit ORDER BY id")
                    .fetch_all(pool)
                    .await
                    .expect("rows");
            (first, again, next, rows)
        })
        .await;
        let first = first.expect("stored");
        assert_eq!(first.totals.coins, 10_000);
        assert_eq!(first.previous, None);
        assert!(!first.jumped);
        assert_eq!(again, None, "one row a day");
        let next = next.expect("next day");
        assert_eq!(next.totals.coins, 60_000);
        assert!(next.jumped);
        assert_eq!(rows, [("economy".to_owned(), None, JUMPED.to_owned())]);
    }

    /// Migration 0054: the sims' changes are summed by reason for each day, and a reason whose
    /// gains jump from its last day writes its own audit row; the others write none.
    #[tokio::test]
    async fn a_reason_whose_daily_gains_jump_writes_its_own_audit_row() {
        const SIM: &str = "sim-test";
        const STEADY: u64 = 50_000;
        let change = |at_unix_ms, kind, reason: &str, gained| EconomyChange {
            at_unix_ms,
            character: Uuid::from_u128(7),
            kind,
            reason: reason.to_owned(),
            item_id: (kind == ChangeKind::Items).then(|| "IronOreT1".to_owned()),
            gained,
            lost: 0,
        };
        let (first, second, sums, rows) = with_test_schema(async |pool| {
            WORLD_MIGRATOR.run(pool).await.expect("migrate");
            insert_economy_changes(
                pool,
                SIM,
                &[
                    change(TODAY_MS - 2 * DAY_MS, ChangeKind::Coins, "loot", STEADY),
                    change(TODAY_MS - 2 * DAY_MS, ChangeKind::Items, "gather", STEADY),
                ],
            )
            .await
            .expect("changes");
            let first = check_economy_day(pool, TODAY_MS - DAY_MS, &RULE)
                .await
                .expect("first day");
            insert_economy_changes(
                pool,
                SIM,
                &[
                    change(TODAY_MS - DAY_MS, ChangeKind::Coins, "loot", STEADY * 40),
                    change(TODAY_MS - DAY_MS, ChangeKind::Items, "gather", STEADY),
                ],
            )
            .await
            .expect("changes");
            let second = check_economy_day(pool, TODAY_MS, &RULE)
                .await
                .expect("second day");
            let sums: i64 = sqlx::query_scalar("SELECT count(*) FROM economy_daily_reason")
                .fetch_one(pool)
                .await
                .expect("sums");
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT command, target FROM world_audit WHERE command = $1 ORDER BY at",
            )
            .bind(DAILY_REASON_CHECK)
            .fetch_all(pool)
            .await
            .expect("rows");
            (first, second, sums, rows)
        })
        .await;
        assert!(
            first.expect("stored").reason_jumps.is_empty(),
            "no day before"
        );
        let jumps = second.expect("stored").reason_jumps;
        assert_eq!(
            jumps,
            [ReasonJump {
                kind: "coins".to_owned(),
                reason: "loot".to_owned(),
                before: STEADY,
                gained: STEADY * 40,
            }]
        );
        assert_eq!(sums, 4, "two days of two reasons");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].1.ends_with("coins loot"), "{rows:?}");
    }

    #[tokio::test]
    async fn a_player_row_without_ids_is_still_refused() {
        let refused = with_test_schema(async |pool| {
            WORLD_MIGRATOR.run(pool).await.expect("migrate");
            sqlx::query(
                "INSERT INTO world_audit (at, kind, sim, command, target, detail, result) \
                 VALUES (now(), 'suspect', 's', 'c', 't', '{}'::jsonb, 'r')",
            )
            .execute(pool)
            .await
            .is_err()
        })
        .await;
        assert!(refused, "a suspect row names its player");
    }
}
