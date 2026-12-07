// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T083): the reason log of every coin and item change of a player, one JSON line each,
//! appended by its own thread to `<ledger_dir>/ledger-<sim>-<YYYY-MM-DD>.jsonl` (a new file each
//! UTC day). The changes come from the wallet ([`crate::world`] `wallet.rs`) and the gear ledger
//! (`gear/ledger.rs`), the common write paths, once a second and at each leave. Off unless
//! `ledger_dir` is set. Old files are not deleted here.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};

use serde::Serialize;
use uuid::Uuid;

/// Batches that may wait for the writer thread; a full queue drops the batch (counted).
const QUEUE: usize = 256;
const MS_PER_DAY: u64 = 86_400_000;
/// Metric: reason log lines dropped because the writer fell behind or failed.
pub const METRIC_LEDGER_DROPPED: &str = "sim_ledger_lines_dropped_total";

/// One coin or item change of a player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LedgerLine {
    /// When the sim read it, Unix ms (within a second of the change).
    pub at_unix_ms: u64,
    /// The character.
    pub character: Uuid,
    /// Its account.
    pub account: Uuid,
    /// The character's name.
    pub name: String,
    /// `coins` or `items`.
    pub kind: &'static str,
    /// The reason's name (`loot`, `quest`, `trade`, `gm_give`, ...).
    pub reason: &'static str,
    /// The item, for items.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// What it gained (below 0: lost); coins in hundredths.
    pub delta: i64,
    /// The coins after the change, for coins.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coins_after: Option<u64>,
}

static SINK: OnceLock<SyncSender<Vec<LedgerLine>>> = OnceLock::new();

/// Starts the writer thread of sim `sim` into `dir`.
///
/// # Errors
///
/// Returns the error when `dir` cannot be made or the thread cannot start.
pub fn start(dir: PathBuf, sim: String) -> std::io::Result<()> {
    std::fs::create_dir_all(&dir)?;
    let (sink, lines) = sync_channel(QUEUE);
    std::thread::Builder::new()
        .name("ledger".to_owned())
        .spawn(move || write_lines(&dir, &sim, &lines))?;
    // A second start keeps the first writer.
    let _ = SINK.set(sink);
    Ok(())
}

/// Hands `lines` to the writer; nothing when the log is off.
pub fn send(lines: Vec<LedgerLine>) {
    if lines.is_empty() {
        return;
    }
    let Some(sink) = SINK.get() else {
        return;
    };
    let count = lines.len();
    match sink.try_send(lines) {
        Ok(()) => {}
        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
            metrics::counter!(METRIC_LEDGER_DROPPED)
                .increment(u64::try_from(count).unwrap_or(u64::MAX));
            tracing::warn!(lines = count, "reason log lines dropped");
        }
    }
}

fn write_lines(dir: &Path, sim: &str, batches: &Receiver<Vec<LedgerLine>>) {
    let mut file = LedgerFile::new(dir.to_owned(), sim.to_owned());
    while let Ok(batch) = batches.recv() {
        if let Err(error) = file.append(&batch) {
            metrics::counter!(METRIC_LEDGER_DROPPED)
                .increment(u64::try_from(batch.len()).unwrap_or(u64::MAX));
            tracing::error!(%error, lines = batch.len(), "reason log write failed");
        }
    }
}

/// The open day file.
struct LedgerFile {
    dir: PathBuf,
    sim: String,
    open: Option<(u64, BufWriter<File>)>,
}

impl LedgerFile {
    fn new(dir: PathBuf, sim: String) -> Self {
        Self {
            dir,
            sim,
            open: None,
        }
    }

    /// Appends `lines`, each into the file of its day, and flushes.
    fn append(&mut self, lines: &[LedgerLine]) -> std::io::Result<()> {
        for line in lines {
            let day = line.at_unix_ms / MS_PER_DAY;
            if self.open.as_ref().is_none_or(|(open, _)| *open != day) {
                if let Some((_, mut old)) = self.open.take() {
                    old.flush()?;
                }
                let path = self.dir.join(file_name(&self.sim, line.at_unix_ms));
                let file = OpenOptions::new().create(true).append(true).open(path)?;
                self.open = Some((day, BufWriter::new(file)));
            }
            if let Some((_, out)) = self.open.as_mut() {
                serde_json::to_writer(&mut *out, line)?;
                out.write_all(b"\n")?;
            }
        }
        if let Some((_, out)) = self.open.as_mut() {
            out.flush()?;
        }
        Ok(())
    }
}

/// `ledger-<sim>-<YYYY-MM-DD>.jsonl` of the UTC day of `at_unix_ms`.
fn file_name(sim: &str, at_unix_ms: u64) -> String {
    let (year, month, day) = civil_date(at_unix_ms / MS_PER_DAY);
    format!("ledger-{sim}-{year:04}-{month:02}-{day:02}.jsonl")
}

/// The UTC date of day `days` since 1970-01-01 (H. Hinnant's `civil_from_days`).
fn civil_date(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-02T09:12:18Z.
    const DEC_2_MS: u64 = 1_796_202_738_000;

    fn line(at_unix_ms: u64, delta: i64) -> LedgerLine {
        LedgerLine {
            at_unix_ms,
            character: Uuid::from_u128(1),
            account: Uuid::from_u128(2),
            name: "Ada".to_owned(),
            kind: "coins",
            reason: "loot",
            item: None,
            delta,
            coins_after: Some(500),
        }
    }

    #[test]
    fn the_reason_log_appends_json_lines_into_a_file_per_utc_day() {
        assert_eq!(file_name("sim-1", DEC_2_MS), "ledger-sim-1-2026-12-02.jsonl");
        assert_eq!(file_name("sim-1", 0), "ledger-sim-1-1970-01-01.jsonl");
        let dir = std::env::temp_dir().join(format!("ledger-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let mut file = LedgerFile::new(dir.clone(), "sim-1".to_owned());
        file.append(&[line(DEC_2_MS, 300), line(DEC_2_MS + 1, -100)])
            .expect("append");
        file.append(&[line(DEC_2_MS + MS_PER_DAY, 7)]).expect("next day");
        let first = std::fs::read_to_string(dir.join("ledger-sim-1-2026-12-02.jsonl"))
            .expect("first day");
        let second = std::fs::read_to_string(dir.join("ledger-sim-1-2026-12-03.jsonl"))
            .expect("second day");
        std::fs::remove_dir_all(&dir).expect("clean up");
        let deltas: Vec<i64> = first
            .lines()
            .map(|text| {
                serde_json::from_str::<serde_json::Value>(text).expect("json")["delta"]
                    .as_i64()
                    .expect("delta")
            })
            .collect();
        assert_eq!(deltas, [300, -100]);
        assert_eq!(second.lines().count(), 1);
        assert!(first.contains(r#""reason":"loot""#) && !first.contains("\"item\""));
    }
}
