// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (t-10): the leaderboard stats, world audit rows and economy changes of the loop.
//! The loop gathers them in memory; about once a second it hands them to one writer task per
//! pool, which stores them as multi-row statements. A failed write is kept and tried again
//! with the next round; above a cap the oldest rows are dropped with a WARN. At shutdown the
//! loop hands over the rest and waits for the writers.

use std::future::Future;
use std::time::{Duration, Instant};

use nw_db::{
    DbError, EconomyChange, PgPool, StatUpdate, WorldAuditEntry, insert_economy_changes,
    insert_world_audit, submit_stats,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::JoinHandle;

use crate::server::{METRIC_FAILED_STATS, METRIC_STAT_UPDATES};

/// How often the loop hands its rows to a writer, and a writer retries a failed write.
pub const FLUSH_EVERY: Duration = Duration::from_secs(1);
/// Batches waiting for a writer; the loop keeps gathering while it is full.
const QUEUE: usize = 4;
/// Most stat updates kept unwritten (about 200 bytes each).
pub const MAX_STATS: usize = 200_000;
/// Most audit rows kept unwritten.
pub const MAX_AUDIT_ROWS: usize = 100_000;
/// Most economy changes kept unwritten.
pub const MAX_ECONOMY_ROWS: usize = 100_000;
/// Writes a writer tries after the loop closed it.
const LAST_TRIES: u32 = 3;
/// Metric: unwritten rows dropped above a cap.
pub const METRIC_DROPPED_DB_ROWS: &str = "sim_dropped_db_rows_total";

/// Rows that a writer stores together.
pub trait Batch: Default + Send + 'static {
    /// The rows in it.
    fn len(&self) -> usize;
    /// Whether it has no row.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Adds `newer` after its rows.
    fn append(&mut self, newer: Self);
    /// Drops the oldest rows above its caps; gives how many it dropped.
    fn trim(&mut self) -> usize;
}

/// Where a writer stores its batches.
pub trait Store<B>: Send + 'static {
    /// Stores `batch` and empties it; what fails stays in it.
    fn store(&mut self, batch: &mut B) -> impl Future<Output = Result<(), DbError>> + Send;
}

/// Leaderboard stat updates (global database).
#[derive(Debug, Default)]
pub struct StatBatch(pub Vec<StatUpdate>);

impl Batch for StatBatch {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn append(&mut self, newer: Self) {
        self.0.extend(newer.0);
    }

    fn trim(&mut self) -> usize {
        trim_oldest(&mut self.0, MAX_STATS)
    }
}

/// World audit rows and economy changes (world database).
#[derive(Debug, Default)]
pub struct WorldBatch {
    /// GM commands and flags.
    pub audit: Vec<WorldAuditEntry>,
    /// Coin and item changes by reason.
    pub economy: Vec<EconomyChange>,
}

impl Batch for WorldBatch {
    fn len(&self) -> usize {
        self.audit.len() + self.economy.len()
    }

    fn append(&mut self, newer: Self) {
        self.audit.extend(newer.audit);
        self.economy.extend(newer.economy);
    }

    fn trim(&mut self) -> usize {
        trim_oldest(&mut self.audit, MAX_AUDIT_ROWS)
            + trim_oldest(&mut self.economy, MAX_ECONOMY_ROWS)
    }
}

/// Drops the oldest of `rows` above `cap`; gives how many.
fn trim_oldest<T>(rows: &mut Vec<T>, cap: usize) -> usize {
    let excess = rows.len().saturating_sub(cap);
    rows.drain(..excess);
    excess
}

/// Stores stat updates in one transaction ([`submit_stats`]).
pub struct StatStore(pub PgPool);

impl Store<StatBatch> for StatStore {
    async fn store(&mut self, batch: &mut StatBatch) -> Result<(), DbError> {
        match submit_stats(&self.0, &batch.0).await {
            Ok(()) => {
                metrics::counter!(METRIC_STAT_UPDATES)
                    .increment(u64::try_from(batch.0.len()).unwrap_or(u64::MAX));
                batch.0.clear();
                Ok(())
            }
            Err(error) => {
                metrics::counter!(METRIC_FAILED_STATS).increment(1);
                Err(error)
            }
        }
    }
}

/// Stores audit rows and economy changes of sim `.1`, each kind in its own transaction.
pub struct WorldStore(pub PgPool, pub String);

impl Store<WorldBatch> for WorldStore {
    async fn store(&mut self, batch: &mut WorldBatch) -> Result<(), DbError> {
        let mut result = Ok(());
        if !batch.audit.is_empty() {
            match insert_world_audit(&self.0, &self.1, &batch.audit).await {
                Ok(()) => batch.audit.clear(),
                Err(error) => result = Err(error),
            }
        }
        if !batch.economy.is_empty() {
            match insert_economy_changes(&self.0, &self.1, &batch.economy).await {
                Ok(()) => batch.economy.clear(),
                Err(error) => result = Err(error),
            }
        }
        result
    }
}

/// One write of `pending`; on a failure it keeps the rows up to the caps.
async fn write<B: Batch, S: Store<B>>(store: &mut S, pending: &mut B, name: &'static str) {
    if let Err(error) = store.store(pending).await {
        tracing::warn!(%error, rows = pending.len(), writer = name, "database write failed, kept for the next round");
        let dropped = pending.trim();
        if dropped > 0 {
            metrics::counter!(METRIC_DROPPED_DB_ROWS).increment(dropped as u64);
            tracing::warn!(dropped, writer = name, "unwritten rows above the cap dropped");
        }
    }
}

/// The writer task: stores what arrives, retries what failed each [`FLUSH_EVERY`], and when
/// the loop closes the queue, tries the rest [`LAST_TRIES`] times.
async fn run<B: Batch, S: Store<B>>(mut store: S, mut queue: mpsc::Receiver<B>, name: &'static str) {
    let mut pending = B::default();
    loop {
        let next = if pending.is_empty() {
            queue.recv().await
        } else {
            match tokio::time::timeout(FLUSH_EVERY, queue.recv()).await {
                Ok(next) => next,
                Err(_) => {
                    write(&mut store, &mut pending, name).await;
                    continue;
                }
            }
        };
        let Some(batch) = next else {
            break;
        };
        pending.append(batch);
        while let Ok(more) = queue.try_recv() {
            pending.append(more);
        }
        write(&mut store, &mut pending, name).await;
    }
    for _ in 0..LAST_TRIES {
        if pending.is_empty() {
            return;
        }
        write(&mut store, &mut pending, name).await;
        if !pending.is_empty() {
            tokio::time::sleep(FLUSH_EVERY).await;
        }
    }
    if !pending.is_empty() {
        tracing::error!(rows = pending.len(), writer = name, "rows not written at shutdown");
    }
}

/// The loop's side of one writer: what it gathered since the last hand-over.
pub struct Writer<B: Batch> {
    gathered: B,
    queue: Option<mpsc::Sender<B>>,
    task: Option<JoinHandle<()>>,
    handed: Instant,
    name: &'static str,
}

impl<B: Batch> Writer<B> {
    /// Starts the writer task of `store` (needs a Tokio runtime).
    pub fn start<S: Store<B>>(store: S, name: &'static str) -> Self {
        let (queue, received) = mpsc::channel(QUEUE);
        Self {
            gathered: B::default(),
            queue: Some(queue),
            task: Some(tokio::spawn(run(store, received, name))),
            handed: Instant::now(),
            name,
        }
    }

    /// The rows gathered since the last hand-over.
    pub fn gathered(&mut self) -> &mut B {
        &mut self.gathered
    }

    /// Hands the gathered rows to the writer when [`FLUSH_EVERY`] passed since the last time.
    /// A full queue keeps them (up to the caps) for the next time.
    pub fn flush_due(&mut self, now: Instant) {
        if self.gathered.is_empty() || now.saturating_duration_since(self.handed) < FLUSH_EVERY {
            return;
        }
        self.handed = now;
        let Some(queue) = &self.queue else {
            return;
        };
        match queue.try_send(std::mem::take(&mut self.gathered)) {
            Ok(()) => {}
            Err(TrySendError::Full(batch)) => {
                self.gathered = batch;
                let dropped = self.gathered.trim();
                if dropped > 0 {
                    metrics::counter!(METRIC_DROPPED_DB_ROWS).increment(dropped as u64);
                    tracing::warn!(dropped, writer = self.name, "unwritten rows above the cap dropped");
                }
            }
            Err(TrySendError::Closed(batch)) => {
                tracing::error!(rows = batch.len(), writer = self.name, "database writer stopped: rows lost");
            }
        }
    }

    /// Hands over the rest and closes the queue; the writer ends when it wrote it. Gives the
    /// writer task to wait for.
    pub async fn close(&mut self) -> Option<JoinHandle<()>> {
        let rest = std::mem::take(&mut self.gathered);
        if let Some(queue) = self.queue.take()
            && !rest.is_empty()
            && let Err(error) = queue.send(rest).await
        {
            tracing::error!(rows = error.0.len(), writer = self.name, "database writer stopped: rows lost");
        }
        self.task.take()
    }
}

/// The loop's writers: stats to the global database, audit rows and economy changes to the
/// world database.
pub struct Writers {
    /// Leaderboard stats.
    pub stats: Writer<StatBatch>,
    /// World audit rows and economy changes.
    pub world: Writer<WorldBatch>,
}

impl Writers {
    /// Starts both writer tasks; `sim` names this sim in the world rows.
    pub fn start(world: &PgPool, global: &PgPool, sim: String) -> Self {
        Self {
            stats: Writer::start(StatStore(global.clone()), "stats"),
            world: Writer::start(WorldStore(world.clone(), sim), "world audit"),
        }
    }

    /// Hands over what is due ([`Writer::flush_due`]).
    pub fn flush_due(&mut self, now: Instant) {
        self.stats.flush_due(now);
        self.world.flush_due(now);
    }

    /// Hands over the rest and closes both writers (waiting for queue room until `deadline`);
    /// gives the writer tasks for [`wait`].
    pub async fn close(&mut self, deadline: Instant) -> Vec<JoinHandle<()>> {
        let deadline = tokio::time::Instant::from_std(deadline);
        let mut tasks = Vec::new();
        for task in [
            tokio::time::timeout_at(deadline, self.stats.close()).await,
            tokio::time::timeout_at(deadline, self.world.close()).await,
        ] {
            match task {
                Ok(task) => tasks.extend(task),
                Err(_) => tracing::error!("a database writer took no rows at shutdown"),
            }
        }
        tasks
    }
}

/// Waits for `tasks` until `deadline`; gives whether all ended.
pub async fn wait(tasks: Vec<JoinHandle<()>>, deadline: Instant) -> bool {
    let waited = tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), async {
        for task in tasks {
            if let Err(error) = task.await {
                tracing::error!(%error, "database writer task failed");
            }
        }
    })
    .await;
    waited.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Rows as numbers; a store that fails its first `failures` writes and records the rest.
    #[derive(Debug, Default)]
    struct Numbers(Vec<u32>);

    impl Batch for Numbers {
        fn len(&self) -> usize {
            self.0.len()
        }
        fn append(&mut self, newer: Self) {
            self.0.extend(newer.0);
        }
        fn trim(&mut self) -> usize {
            trim_oldest(&mut self.0, 5)
        }
    }

    #[derive(Clone, Default)]
    struct Recorder {
        failures: Arc<Mutex<u32>>,
        stored: Arc<Mutex<Vec<Vec<u32>>>>,
    }

    impl Store<Numbers> for Recorder {
        async fn store(&mut self, batch: &mut Numbers) -> Result<(), DbError> {
            let mut failures = self.failures.lock().expect("lock");
            if *failures > 0 {
                *failures -= 1;
                return Err(DbError::NoSuchCharacter);
            }
            self.stored
                .lock()
                .expect("lock")
                .push(std::mem::take(&mut batch.0));
            Ok(())
        }
    }

    fn stored(recorder: &Recorder) -> Vec<u32> {
        recorder
            .stored
            .lock()
            .expect("lock")
            .iter()
            .flatten()
            .copied()
            .collect()
    }

    #[tokio::test]
    async fn rows_wait_a_second_and_all_are_written_at_close() {
        let recorder = Recorder::default();
        let mut writer = Writer::start(recorder.clone(), "test");
        let start = writer.handed;
        writer.gathered().0.extend([1, 2]);
        writer.flush_due(start + Duration::from_millis(500));
        tokio::task::yield_now().await;
        assert!(stored(&recorder).is_empty(), "not a second yet");
        writer.flush_due(start + FLUSH_EVERY);
        writer.gathered().0.push(3);
        let task = writer.close().await.expect("task");
        task.await.expect("writer");
        assert_eq!(stored(&recorder), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_failed_write_is_kept_and_retried_in_order() {
        let recorder = Recorder::default();
        *recorder.failures.lock().expect("lock") = 2;
        let mut writer = Writer::start(recorder.clone(), "test");
        let start = writer.handed;
        writer.gathered().0.extend([1, 2]);
        writer.flush_due(start + FLUSH_EVERY);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(stored(&recorder).is_empty(), "the first write failed");
        writer.gathered().0.push(3);
        writer.flush_due(start + FLUSH_EVERY * 2);
        // The second write fails too; the retry a second later stores all three.
        tokio::time::sleep(FLUSH_EVERY * 3).await;
        assert_eq!(stored(&recorder), [1, 2, 3]);
        let task = writer.close().await.expect("task");
        task.await.expect("writer");
        assert_eq!(stored(&recorder), [1, 2, 3]);
    }

    #[tokio::test]
    async fn failing_writes_keep_at_most_the_cap_and_drop_the_oldest() {
        let recorder = Recorder::default();
        *recorder.failures.lock().expect("lock") = 3;
        let mut writer = Writer::start(recorder.clone(), "test");
        let start = writer.handed;
        writer.gathered().0.extend(1..=4);
        writer.flush_due(start + FLUSH_EVERY);
        tokio::time::sleep(Duration::from_millis(10)).await;
        writer.gathered().0.extend(5..=8);
        writer.flush_due(start + FLUSH_EVERY * 2);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let task = writer.close().await.expect("task");
        task.await.expect("writer");
        assert_eq!(stored(&recorder), [4, 5, 6, 7, 8], "the cap of 5 keeps the newest");
    }

    #[test]
    fn world_batches_trim_each_kind_to_its_cap() {
        let mut rows = vec![0_u8; MAX_AUDIT_ROWS + 3];
        assert_eq!(trim_oldest(&mut rows, MAX_AUDIT_ROWS), 3);
        assert_eq!(rows.len(), MAX_AUDIT_ROWS);
        assert_eq!(trim_oldest(&mut rows, MAX_AUDIT_ROWS), 0);
        assert_eq!(WorldBatch::default().len(), 0);
    }
}
