// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (loop1): where the loop thread's time goes. The whole loop of a sim (inputs, ghosts,
//! handoffs, the tick, the half tick, saves) runs on one thread, and at 55 to 70 players that
//! thread was at 68 to 75 % of a core (2026-12-04, VPS build 0047) while the tick parts showed
//! only the world tick. Each part adds its busy microseconds to a counter, and the thread's own
//! CPU time is read once a heartbeat, so "other" (the `select!`, timers, the small branches) is
//! the CPU less the parts. Two clock reads and one atomic add per timed call; no allocation.

use std::time::{Duration, Instant};

use metrics::Counter;

/// Metric: busy microseconds of the loop thread by `part`.
pub const METRIC_LOOP_BUSY_US: &str = "sim_loop_busy_microseconds_total";
/// Metric: CPU microseconds of the loop thread (Linux; absent elsewhere).
pub const METRIC_LOOP_CPU_US: &str = "sim_loop_thread_cpu_microseconds_total";
/// Label of a loop part.
const PART_LABEL: &str = "part";

/// A part of the loop thread's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopPart {
    /// Input batches: their records, client calls and departures.
    Inputs,
    /// Handoff offers, cancels and answers.
    Handoffs,
    /// Ghost rounds of other sims.
    Ghosts,
    /// The world tick and what the loop does with its output.
    Tick,
    /// The players' states at the half tick.
    Half,
    /// The save round and the ends of saves.
    Saves,
    /// Undying (tail1): admits.
    Admits,
}

impl LoopPart {
    const ALL: [Self; 7] = [
        Self::Inputs,
        Self::Handoffs,
        Self::Ghosts,
        Self::Tick,
        Self::Half,
        Self::Saves,
        Self::Admits,
    ];

    /// The metric label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Inputs => "inputs",
            Self::Handoffs => "handoffs",
            Self::Ghosts => "ghosts",
            Self::Tick => "tick",
            Self::Half => "half",
            Self::Saves => "saves",
            Self::Admits => "admits",
        }
    }
}

/// The counters of the loop thread's parts, made once.
pub struct LoopClock {
    busy: [Counter; LoopPart::ALL.len()],
    cpu: Counter,
    /// Undying (tail1): busy microseconds by part since [`Self::take_since_tick`].
    since_tick: std::cell::Cell<[u64; LoopPart::ALL.len()]>,
}

impl Default for LoopClock {
    fn default() -> Self {
        Self::new()
    }
}

impl LoopClock {
    /// The counters, registered with the installed recorder.
    pub fn new() -> Self {
        Self {
            busy: LoopPart::ALL.map(|part| {
                metrics::counter!(METRIC_LOOP_BUSY_US, PART_LABEL => part.label())
            }),
            cpu: metrics::counter!(METRIC_LOOP_CPU_US),
            since_tick: std::cell::Cell::new([0; LoopPart::ALL.len()]),
        }
    }

    /// Adds `elapsed` to `part`.
    pub fn add(&self, part: LoopPart, elapsed: Duration) {
        let index = LoopPart::ALL
            .iter()
            .position(|known| *known == part)
            .unwrap_or_default();
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.busy[index].increment(micros);
        let mut since = self.since_tick.get();
        since[index] = since[index].saturating_add(micros);
        self.since_tick.set(since);
    }

    /// Undying (tail1): the busy microseconds since the last call by part: inputs, handoffs,
    /// ghosts, half, saves, admits (the tick's own part left out).
    pub fn take_since_tick(&self) -> [u64; 6] {
        let since = self.since_tick.replace([0; LoopPart::ALL.len()]);
        [since[0], since[1], since[2], since[4], since[5], since[6]]
    }

    /// Adds the time since `started` to `part`.
    pub fn since(&self, part: LoopPart, started: Instant) {
        self.add(part, started.elapsed());
    }

    /// Sets the CPU counter to the calling thread's CPU time; call it from the loop thread.
    pub fn sample_thread_cpu(&self) {
        if let Some(cpu_us) = thread_cpu_us() {
            self.cpu.absolute(cpu_us);
        }
    }
}

/// The calling thread's CPU time in microseconds: the first field of
/// `/proc/thread-self/schedstat` (nanoseconds on the CPU). `None` where there is none.
fn thread_cpu_us() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
    schedstat_cpu_us(&text)
}

/// The CPU microseconds of a `schedstat` line.
fn schedstat_cpu_us(text: &str) -> Option<u64> {
    let ns: u64 = text.split_whitespace().next()?.parse().ok()?;
    Some(ns / 1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schedstat_line_gives_its_cpu_microseconds() {
        assert_eq!(schedstat_cpu_us("123456789 2000 31\n"), Some(123_456));
        assert_eq!(schedstat_cpu_us(""), None);
        assert_eq!(schedstat_cpu_us("x 1 2"), None);
    }

    #[test]
    fn every_part_has_its_own_label() {
        let mut labels: Vec<&str> = LoopPart::ALL.iter().map(|part| part.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), LoopPart::ALL.len());
    }
}
