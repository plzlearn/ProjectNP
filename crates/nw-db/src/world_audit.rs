// SPDX-License-Identifier: AGPL-3.0-or-later
//! The audit log of the world (world migration 0050): the GM commands that the sims run and
//! the flags of players whose refused actions look like a cheat. It has the shape of the
//! global admin audit ([`crate::AuditEntry`]), with the kind, the character and the sim.

use sqlx::PgPool;
use uuid::Uuid;

use crate::batch::insert_rows;
use crate::error::DbError;
use crate::progression::to_column;

/// Milliseconds per second, for the row time.
const MS_PER_SECOND: f64 = 1_000.0;

/// What a row of the world audit log records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorldAuditKind {
    /// A GM command that a sim ran.
    GmCommand,
    /// A flag of a player whose refused actions look like a cheat.
    Suspect,
    /// A jump of the world's daily coin or item totals (world migration 0052); it names no
    /// player.
    Economy,
}

impl WorldAuditKind {
    /// The stored name (the `world_audit_kind` check).
    pub const fn name(self) -> &'static str {
        match self {
            Self::GmCommand => "gm_command",
            Self::Suspect => "suspect",
            Self::Economy => "economy",
        }
    }
}

/// A new row of the world audit log.
#[derive(Debug, Clone, PartialEq)]
pub struct WorldAuditEntry {
    /// What the row records.
    pub kind: WorldAuditKind,
    /// When it happened, Unix time in milliseconds.
    pub at_unix_ms: u64,
    /// The account of the player.
    pub account: Uuid,
    /// The character of the player.
    pub character: Uuid,
    /// The GM command word, or the source of the refusals of a flag.
    pub command: String,
    /// The words after the command, or the reason of the refusal that made the flag.
    pub target: String,
    /// The values of the row.
    pub detail: serde_json::Value,
    /// `accepted`, `refused: <why>` or `flagged`.
    pub result: String,
}

/// Adds `entries` of sim `sim` to the world audit log in one transaction.
///
/// # Errors
///
/// Returns [`DbError::OutOfRange`] for a time its column cannot hold, and [`DbError::Database`]
/// when a query fails; then no row is stored.
pub async fn insert_world_audit(
    world: &PgPool,
    sim: &str,
    entries: &[WorldAuditEntry],
) -> Result<(), DbError> {
    let rows = entries
        .iter()
        .map(|entry| Ok((entry, to_column(entry.at_unix_ms, "world audit time")?)))
        .collect::<Result<Vec<_>, DbError>>()?;
    let mut transaction = world.begin().await?;
    // Undying (t-10): one statement for the rows, in order (the ids follow it).
    insert_rows(
        &mut transaction,
        "INSERT INTO world_audit \
         (at, kind, sim, account_id, character_id, command, target, detail, result) ",
        &rows,
        |row, (entry, at)| {
            row.push("to_timestamp(")
                .push_bind_unseparated(*at)
                .push_unseparated("::double precision / ")
                .push_bind_unseparated(MS_PER_SECOND)
                .push_unseparated(")")
                .push_bind(entry.kind.name())
                .push_bind(sim)
                .push_bind(entry.account)
                .push_bind(entry.character)
                .push_bind(&entry.command)
                .push_bind(&entry.target)
                .push_bind(&entry.detail)
                .push_bind(&entry.result);
        },
    )
    .await?;
    transaction.commit().await?;
    Ok(())
}

#[cfg(all(test, feature = "infra"))]
mod infra_tests {
    use super::*;
    use crate::migrate::WORLD_MIGRATOR;
    use crate::test_db::with_test_schema;

    const SIM: &str = "sim-test";
    const AT_UNIX_MS: u64 = 1_795_000_000_123;
    const ACCOUNT: Uuid = Uuid::from_u128(7);
    const CHARACTER: Uuid = Uuid::from_u128(8);

    /// A stored row: kind, sim, account, character, command, target, detail, result, time (ms).
    type StoredRow = (
        String,
        String,
        Uuid,
        Uuid,
        String,
        String,
        serde_json::Value,
        String,
        i64,
    );

    fn entry(kind: WorldAuditKind, command: &str, result: &str) -> WorldAuditEntry {
        WorldAuditEntry {
            kind,
            at_unix_ms: AT_UNIX_MS,
            account: ACCOUNT,
            character: CHARACTER,
            command: command.to_owned(),
            target: "too_fast".to_owned(),
            detail: serde_json::json!({ "score": 30.5 }),
            result: result.to_owned(),
        }
    }

    #[tokio::test]
    async fn the_migration_applies_and_rows_of_each_kind_are_stored_in_order() {
        let rows: Vec<StoredRow> = with_test_schema(async |pool| {
            WORLD_MIGRATOR.run(pool).await.expect("migrate");
            insert_world_audit(
                pool,
                SIM,
                &[
                    entry(WorldAuditKind::GmCommand, "level", "accepted"),
                    entry(WorldAuditKind::Suspect, "move", "flagged"),
                ],
            )
            .await
            .expect("insert");
            sqlx::query_as(
                "SELECT kind, sim, account_id, character_id, command, target, detail, result, \
                 CAST(EXTRACT(EPOCH FROM at) * 1000 AS BIGINT) FROM world_audit ORDER BY id",
            )
            .fetch_all(pool)
            .await
            .expect("rows")
        })
        .await;
        assert_eq!(rows.len(), 2);
        let (kind, sim, account, character, command, _, detail, result, at) = &rows[0];
        assert_eq!(
            (
                kind.as_str(),
                sim.as_str(),
                command.as_str(),
                result.as_str()
            ),
            ("gm_command", SIM, "level", "accepted")
        );
        assert_eq!((*account, *character), (ACCOUNT, CHARACTER));
        assert_eq!(detail["score"], 30.5);
        assert_eq!(*at, i64::try_from(AT_UNIX_MS).expect("time"));
        assert_eq!(rows[1].0, "suspect");
        assert_eq!(rows[1].7, "flagged");
    }

    /// t-10: 50 rows in one statement store what one INSERT per row stores, in order, also
    /// across statement boundaries; economy changes too.
    #[tokio::test]
    async fn batched_rows_are_the_rows_of_one_insert_per_row() {
        use crate::batch::compare::table_rows;
        use crate::batch::with_rows_per_statement;
        use crate::{ChangeKind, EconomyChange, insert_economy_changes};
        let entries: Vec<WorldAuditEntry> = (0..50_u64)
            .map(|n| WorldAuditEntry {
                at_unix_ms: AT_UNIX_MS + n * 37,
                detail: serde_json::json!({ "n": n, "s": "a'b" }),
                ..entry(
                    [WorldAuditKind::GmCommand, WorldAuditKind::Suspect][(n % 2) as usize],
                    &format!("cmd{n}"),
                    "accepted",
                )
            })
            .collect();
        let changes: Vec<EconomyChange> = (0..50_u64)
            .map(|n| EconomyChange {
                at_unix_ms: AT_UNIX_MS + n,
                character: Uuid::from_u128(u128::from(n)),
                kind: if n % 2 == 0 {
                    ChangeKind::Coins
                } else {
                    ChangeKind::Items
                },
                reason: format!("reason{}", n % 5),
                item_id: (n % 2 == 1).then(|| format!("Item{n}")),
                gained: n * 100,
                lost: n,
            })
            .collect();
        let tables = with_test_schema(async |pool| {
            WORLD_MIGRATOR.run(pool).await.expect("migrate");
            let mut tables = Vec::new();
            for size in [1, crate::batch::ROWS_PER_STATEMENT, 7] {
                with_rows_per_statement(size, async || {
                    insert_world_audit(pool, SIM, &entries).await.expect("audit");
                    insert_economy_changes(pool, SIM, &changes)
                        .await
                        .expect("changes");
                })
                .await;
                tables.push((
                    table_rows(pool, "world_audit", &["id"], "id").await,
                    table_rows(pool, "economy_change", &["change_id"], "change_id").await,
                ));
                sqlx::query("DELETE FROM world_audit")
                    .execute(pool)
                    .await
                    .expect("clear");
                sqlx::query("DELETE FROM economy_change")
                    .execute(pool)
                    .await
                    .expect("clear");
            }
            tables
        })
        .await;
        assert_eq!(tables[0].0.len(), 50);
        assert_eq!(tables[0].1.len(), 50);
        assert!(tables[0].0[3].contains("cmd3"), "rows in order");
        assert_eq!(tables[1], tables[0]);
        assert_eq!(tables[2], tables[0]);
    }

    #[tokio::test]
    async fn a_kind_the_check_does_not_know_is_refused() {
        let refused = with_test_schema(async |pool| {
            WORLD_MIGRATOR.run(pool).await.expect("migrate");
            sqlx::query(
                "INSERT INTO world_audit \
                 (at, kind, sim, account_id, character_id, command, target, detail, result) \
                 VALUES (now(), 'gold', $1, $2, $3, 'x', 'y', '{}'::jsonb, 'z')",
            )
            .bind(SIM)
            .bind(ACCOUNT)
            .bind(CHARACTER)
            .execute(pool)
            .await
            .is_err()
        })
        .await;
        assert!(refused, "a kind that no migration added is refused");
    }
}
