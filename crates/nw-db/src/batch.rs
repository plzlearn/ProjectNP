// SPDX-License-Identifier: AGPL-3.0-or-later
//! Multi-row INSERTs (Undying t-10): one statement for many rows instead of one per row. Each
//! row binds the same values with the same types as the single-row INSERT it replaces.

use sqlx::query_builder::Separated;
use sqlx::{PgConnection, Postgres, QueryBuilder};

use crate::error::DbError;

/// Rows per statement: 14 binds a row at most, well under PostgreSQL's 65 535 binds.
pub(crate) const ROWS_PER_STATEMENT: usize = 1_000;

#[cfg(test)]
thread_local! {
    /// A test's rows per statement; 1 gives the old one INSERT per row.
    static TEST_ROWS_PER_STATEMENT: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn rows_per_statement() -> usize {
    #[cfg(test)]
    if let Some(rows) = TEST_ROWS_PER_STATEMENT.with(std::cell::Cell::get) {
        return rows.max(1);
    }
    ROWS_PER_STATEMENT
}

/// Runs `body` with `rows` rows per statement on this thread (tests).
#[cfg(test)]
pub(crate) async fn with_rows_per_statement<T>(rows: usize, body: impl AsyncFnOnce() -> T) -> T {
    let before = TEST_ROWS_PER_STATEMENT.with(|cell| cell.replace(Some(rows)));
    let value = body().await;
    TEST_ROWS_PER_STATEMENT.with(|cell| cell.set(before));
    value
}

/// Inserts `rows` in order with `head` (`INSERT INTO table (columns) `), `bind` pushing the
/// values of one row; no rows, no statement.
///
/// # Errors
///
/// Returns [`DbError::Database`] when a statement fails.
pub(crate) async fn insert_rows<T>(
    connection: &mut PgConnection,
    head: &'static str,
    rows: &[T],
    bind: impl FnMut(&mut Separated<'_, Postgres, &'static str>, &T),
) -> Result<(), DbError> {
    insert_rows_then(connection, head, rows, "", bind).await
}

/// As [`insert_rows`], with `tail` (such as an `ON CONFLICT` clause) after the rows.
///
/// # Errors
///
/// Returns [`DbError::Database`] when a statement fails.
pub(crate) async fn insert_rows_then<T>(
    connection: &mut PgConnection,
    head: &'static str,
    rows: &[T],
    tail: &'static str,
    mut bind: impl FnMut(&mut Separated<'_, Postgres, &'static str>, &T),
) -> Result<(), DbError> {
    for chunk in rows.chunks(rows_per_statement()) {
        let mut builder = QueryBuilder::<Postgres>::new(head);
        builder.push_values(chunk, |mut row, value| bind(&mut row, value));
        builder.push(tail);
        // Every row count is its own SQL: kept out of the statement cache.
        builder
            .build()
            .persistent(false)
            .execute(&mut *connection)
            .await?;
    }
    Ok(())
}

/// Test helpers: the rows of a table as JSON text, to compare two saves column by column.
#[cfg(all(test, feature = "infra"))]
pub(crate) mod compare {
    use sqlx::PgPool;
    use uuid::Uuid;

    /// Every row of `table` for `character` without its `character_id`, as sorted JSON text.
    pub(crate) async fn character_rows(pool: &PgPool, table: &str, character: Uuid) -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT (to_jsonb(t) - 'character_id')::text FROM {table} t \
             WHERE character_id = $1 ORDER BY 1"
        )))
        .bind(character)
        .fetch_all(pool)
        .await
        .expect("rows")
    }

    /// Every row of `table` without its `skip` columns, in `order`, as JSON text.
    pub(crate) async fn table_rows(
        pool: &PgPool,
        table: &str,
        skip: &[&str],
        order: &str,
    ) -> Vec<String> {
        let skip = skip
            .iter()
            .map(|column| format!(" - '{column}'"))
            .collect::<String>();
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT (to_jsonb(t){skip})::text FROM {table} t ORDER BY {order}"
        )))
        .fetch_all(pool)
        .await
        .expect("rows")
    }
}
