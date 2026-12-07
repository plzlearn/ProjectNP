// SPDX-License-Identifier: AGPL-3.0-or-later
//! How fast the other players see a player's action (replication note, 2026-09-18): the bots of
//! one swarm run in one process, so a bot that changes its block notes when on a shared
//! [`SyncProbe`], and every bot that then sees that block state of it in its bundles
//! ([`crate::view::SyncView`]) takes the time from the change to the sight as one sample.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The block changes of the bots of one run, by entity number: when and to which state.
#[derive(Debug, Default)]
pub struct SyncProbe {
    changes: Mutex<HashMap<u64, (Instant, bool)>>,
    /// Undying: each bot's last crossing of its start line, by entity number.
    crossings: Mutex<HashMap<u64, Instant>>,
}

impl SyncProbe {
    /// Bot `entity` changed its block to `blocking` at `at`.
    pub fn changed(&self, entity: u64, blocking: bool, at: Instant) {
        if let Ok(mut changes) = self.changes.lock() {
            changes.insert(entity, (at, blocking));
        }
    }

    /// Undying: bot `entity` crossed its start line at `at`.
    pub fn crossed(&self, entity: u64, at: Instant) {
        if let Ok(mut crossings) = self.crossings.lock() {
            crossings.insert(entity, at);
        }
    }

    fn crossed_at(&self, entity: u64) -> Option<Instant> {
        self.crossings.lock().ok()?.get(&entity).copied()
    }

    /// When bot `entity` changed its block to `blocking`, when that is its last change.
    fn change_to(&self, entity: u64, blocking: bool) -> Option<Instant> {
        let changes = self.changes.lock().ok()?;
        changes
            .get(&entity)
            .filter(|(_, state)| *state == blocking)
            .map(|(at, _)| *at)
    }
}

/// Undying: what came before a sample, to tell a late change from a late sight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SampleKind {
    /// The first sight of the entity.
    First,
    /// The entity was in no bundle for [`SIGHT_GAP`] or longer before this one.
    Regap,
    /// The other bot crossed its start line since [`CROSSING_NEAR`] before its change.
    ActorCrossed,
    /// This bot crossed its start line since [`CROSSING_NEAR`] before the change.
    OwnCrossed,
    /// None of the above.
    Steady,
}

impl SampleKind {
    /// Every kind, in order.
    pub const ALL: [Self; 5] = [
        Self::First,
        Self::Regap,
        Self::ActorCrossed,
        Self::OwnCrossed,
        Self::Steady,
    ];

    /// Its name in the summary.
    pub const fn label(self) -> &'static str {
        match self {
            Self::First => "first sight",
            Self::Regap => "seen again after a gap",
            Self::ActorCrossed => "actor crossed",
            Self::OwnCrossed => "observer crossed",
            Self::Steady => "steady",
        }
    }
}

/// Undying: an entity in no bundle this long was out of view.
pub const SIGHT_GAP: Duration = Duration::from_millis(400);
/// Undying: a crossing this long before a change counts for its sample.
pub const CROSSING_NEAR: Duration = Duration::from_millis(1000);

/// What one bot saw of the others' blocks, and its samples.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncTrack {
    seen: HashMap<u64, bool>,
    samples: Vec<Duration>,
    /// Undying: when each entity was last in a bundle.
    last_in: HashMap<u64, Instant>,
    /// Undying: the samples with their kinds, and the sight gaps before `Regap` samples.
    kinds: Vec<(SampleKind, Duration)>,
    gaps: Vec<Duration>,
    own_crossed: Option<Instant>,
    /// Undying: each sight of a state that is not the other bot's last change, and whether
    /// that bot crossed its start line within [`CROSSING_NEAR`] before.
    wrong: Vec<bool>,
}

impl SyncTrack {
    /// The bot saw entity `entity` with its block `blocking` at `at`: a new state that is the
    /// last change on `probe` is one sample.
    pub fn saw(&mut self, probe: &SyncProbe, entity: u64, blocking: bool, at: Instant) {
        let before = self.seen.insert(entity, blocking);
        if before == Some(blocking) {
            return;
        }
        if before.is_some() && probe.change_to(entity, blocking).is_none() {
            // Undying: a state the other bot did not set last (a block that fell for a moment).
            let crossed = probe
                .crossed_at(entity)
                .is_some_and(|crossed| crossed + CROSSING_NEAR >= at && crossed <= at);
            self.wrong.push(crossed);
        }
        if let Some(changed) = probe.change_to(entity, blocking) {
            let delay = at.saturating_duration_since(changed);
            self.samples.push(delay);
            let near = |crossed: Option<Instant>| {
                crossed.is_some_and(|crossed| crossed + CROSSING_NEAR >= changed && crossed <= at)
            };
            let gap = self
                .last_in
                .get(&entity)
                .map(|last| at.saturating_duration_since(*last));
            let kind = if before.is_none() {
                SampleKind::First
            } else if let Some(gap) = gap.filter(|gap| *gap >= SIGHT_GAP) {
                self.gaps.push(gap);
                SampleKind::Regap
            } else if near(probe.crossed_at(entity)) {
                SampleKind::ActorCrossed
            } else if near(self.own_crossed) {
                SampleKind::OwnCrossed
            } else {
                SampleKind::Steady
            };
            self.kinds.push((kind, delay));
        }
    }

    /// Undying: entity `entity` was in a bundle at `at` (after its [`Self::saw`]).
    pub fn present(&mut self, entity: u64, at: Instant) {
        self.last_in.insert(entity, at);
    }

    /// Undying: this bot crossed its start line at `at`.
    pub fn own_crossed(&mut self, at: Instant) {
        self.own_crossed = Some(at);
    }

    /// The samples, in the order they came.
    pub fn samples(&self) -> &[Duration] {
        &self.samples
    }

    /// Undying: the samples with their kinds.
    pub fn kinds(&self) -> &[(SampleKind, Duration)] {
        &self.kinds
    }

    /// Undying: the sight gaps before the `Regap` samples.
    pub fn gaps(&self) -> &[Duration] {
        &self.gaps
    }

    /// Undying: sights of a state the other bot did not set last: all, and those just after
    /// its crossing.
    pub fn wrong_states(&self) -> (usize, usize) {
        let near = self.wrong.iter().filter(|crossed| **crossed).count();
        (self.wrong.len(), near)
    }
}

/// The `share` quantile (0 to 1) of `samples`; `None` without samples.
pub fn quantile(samples: &[Duration], share: f64) -> Option<Duration> {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "an index into a list of samples"
    )]
    let index = ((sorted.len() as f64 - 1.0) * share).round() as usize;
    sorted.get(index).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTOR: u64 = 7;
    const DELAY: Duration = Duration::from_millis(40);

    #[test]
    fn a_change_seen_once_is_one_sample() {
        let probe = SyncProbe::default();
        let mut track = SyncTrack::default();
        let start = Instant::now();
        track.saw(&probe, ACTOR, false, start);
        assert!(track.samples().is_empty(), "no change yet");
        probe.changed(ACTOR, true, start);
        track.saw(&probe, ACTOR, true, start + DELAY);
        track.saw(&probe, ACTOR, true, start + DELAY * 2);
        assert_eq!(
            track.samples(),
            [DELAY],
            "the same state again is no sample"
        );
        track.saw(&probe, ACTOR, false, start + DELAY * 3);
        assert_eq!(
            track.samples().len(),
            1,
            "a state that is not the last change"
        );
    }

    #[test]
    fn quantiles_pick_from_the_sorted_samples() {
        let samples: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(quantile(&samples, 0.5), Some(Duration::from_millis(51)));
        assert_eq!(quantile(&samples, 0.99), Some(Duration::from_millis(99)));
        assert_eq!(quantile(&[], 0.5), None);
    }
}
