// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T084): a login on another sim takes a character over from this one. The director
//! asks every sim; the sim that holds the character kicks and saves it, and answers only once
//! no save of the character runs or waits, so the director reads the newest state. No I/O.

use uuid::Uuid;

/// Longest wait for the saves of a taken-over character before the sim answers anyway; inferred
/// to fit the director's answer wait (`world-director` `takeover.rs`).
pub const TAKEOVER_SAVE_WAIT_MS: u64 = 500;

/// How a take-over ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeoverEnd {
    /// Every save of the character is in the database.
    Saved,
    /// The wait ran out with a save still running or waiting.
    TimedOut,
}

struct Wait<R> {
    character: Uuid,
    until_ms: u64,
    request: R,
}

/// The take-over requests that wait for saves; `R` is the request to answer.
pub struct TakeoverWaits<R> {
    waits: Vec<Wait<R>>,
}

impl<R> Default for TakeoverWaits<R> {
    fn default() -> Self {
        Self { waits: Vec::new() }
    }
}

impl<R> TakeoverWaits<R> {
    /// `request` waits for the saves of `character`, at most until `now_ms` plus
    /// [`TAKEOVER_SAVE_WAIT_MS`].
    pub fn wait(&mut self, character: Uuid, now_ms: u64, request: R) {
        self.waits.push(Wait {
            character,
            until_ms: now_ms.saturating_add(TAKEOVER_SAVE_WAIT_MS),
            request,
        });
    }

    /// The requests to answer at `now_ms`; `pending` tells whether a save of a character still
    /// runs or waits.
    pub fn due(
        &mut self,
        now_ms: u64,
        pending: impl Fn(Uuid) -> bool,
    ) -> Vec<(Uuid, R, TakeoverEnd)> {
        let mut due = Vec::new();
        let mut kept = Vec::with_capacity(self.waits.len());
        for wait in self.waits.drain(..) {
            if !pending(wait.character) {
                due.push((wait.character, wait.request, TakeoverEnd::Saved));
            } else if now_ms >= wait.until_ms {
                due.push((wait.character, wait.request, TakeoverEnd::TimedOut));
            } else {
                kept.push(wait);
            }
        }
        self.waits = kept;
        due
    }

    /// Whether no request waits.
    pub fn is_empty(&self) -> bool {
        self.waits.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_take_over_is_answered_once_the_saves_end_or_the_wait_runs_out() {
        let (ada, bea) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut waits = TakeoverWaits::default();
        waits.wait(ada, 1_000, "ada");
        waits.wait(bea, 1_000, "bea");
        // Both still save: nobody is answered.
        let before_the_end = 1_000 + TAKEOVER_SAVE_WAIT_MS - 1;
        assert!(waits.due(before_the_end, |_| true).is_empty());
        // Ada's saves ended.
        assert_eq!(
            waits.due(before_the_end, |character| character == bea),
            vec![(ada, "ada", TakeoverEnd::Saved)]
        );
        // Bea's save hangs past the wait.
        assert_eq!(
            waits.due(1_000 + TAKEOVER_SAVE_WAIT_MS, |_| true),
            vec![(bea, "bea", TakeoverEnd::TimedOut)]
        );
        assert!(waits.is_empty());
    }
}
