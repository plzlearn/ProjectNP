// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where each mob stood in the last moments (lag compensation): a client shows a mob where the
//! server had it a little earlier (its interpolation and the network), and a mob's lunge moves it
//! metres in a few ticks. Retail confirms a melee hit on a target up to 0.2 s back
//! (`javelin.server-melee-hit-confirmation-max-lookback-time-sec`), so a swing tests the mob at
//! each of its places of that time.

use std::collections::{HashMap, VecDeque};

use nw_sim_core::Position;

/// How far back a swing looks: the default of
/// `javelin.server-melee-hit-confirmation-max-lookback-time-sec`, 0.2 s (Observed: the client
/// registers it with the `f32` at .rdata 0x147fbe048, `cdcc4c3e`, in `FUN_141082780`).
const TRAIL_MS: u64 = 200;

/// The recent places of the mobs.
#[derive(Debug, Default)]
pub(super) struct MobTrails {
    /// Undying (loop3): each trail with the round that last recorded it, kept in place.
    trails: HashMap<u64, (u64, VecDeque<(u64, Position)>)>,
    /// The rounds recorded.
    round: u64,
}

impl MobTrails {
    /// The mobs `mobs` (entity number, place) stand where they are at `now_ms`; mobs not among
    /// them are forgotten.
    pub(super) fn record(&mut self, now_ms: u64, mobs: impl Iterator<Item = (u64, Position)>) {
        let oldest_ms = now_ms.saturating_sub(TRAIL_MS);
        // Undying (loop3): no new map each tick. A mob named twice in one round starts again
        // from its second place, as the map that was built anew each round had it.
        self.round = self.round.wrapping_add(1);
        let round = self.round;
        for (mob, at) in mobs {
            let (seen, trail) = self.trails.entry(mob).or_default();
            if *seen == round {
                trail.clear();
            }
            *seen = round;
            trail.push_back((now_ms, at));
            while trail.front().is_some_and(|(at_ms, _)| *at_ms < oldest_ms) {
                trail.pop_front();
            }
        }
        self.trails.retain(|_, (seen, _)| *seen == round);
    }

    /// Where mob `mob` stood in the last [`TRAIL_MS`], oldest first.
    pub(super) fn recent(&self, mob: u64) -> impl Iterator<Item = Position> + '_ {
        self.trails
            .get(&mob)
            .into_iter()
            .flat_map(|(_, trail)| trail.iter().map(|(_, at)| *at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOB: u64 = 9;
    const TICK_MS: u64 = 33;

    fn at(x: f32) -> Position {
        Position { x, y: 0.0, z: 0.0 }
    }

    #[test]
    fn a_trail_keeps_the_last_places_and_forgets_gone_mobs() {
        let mut trails = MobTrails::default();
        trails.record(0, [(MOB, at(0.0))].into_iter());
        trails.record(TICK_MS, [(MOB, at(1.0))].into_iter());
        assert_eq!(trails.recent(MOB).collect::<Vec<_>>(), [at(0.0), at(1.0)]);
        trails.record(TRAIL_MS + TICK_MS, [(MOB, at(2.0))].into_iter());
        assert_eq!(
            trails.recent(MOB).collect::<Vec<_>>(),
            [at(1.0), at(2.0)],
            "older places go"
        );
        trails.record(TRAIL_MS + 2 * TICK_MS, std::iter::empty());
        assert_eq!(trails.recent(MOB).count(), 0, "a gone mob is forgotten");
    }

    /// Undying (loop3): the trails kept in place are those of a map built anew each round (the
    /// old way), over mobs that come, go, come back and are named twice in a round.
    #[test]
    fn trails_kept_in_place_are_the_rebuilt_ones() {
        fn rebuilt(
            old: HashMap<u64, VecDeque<(u64, Position)>>,
            now_ms: u64,
            mobs: &[(u64, Position)],
        ) -> HashMap<u64, VecDeque<(u64, Position)>> {
            let mut old = old;
            let oldest_ms = now_ms.saturating_sub(TRAIL_MS);
            let mut seen = HashMap::new();
            for (mob, at) in mobs {
                let mut trail = old.remove(mob).unwrap_or_default();
                trail.push_back((now_ms, *at));
                while trail.front().is_some_and(|(at_ms, _)| *at_ms < oldest_ms) {
                    trail.pop_front();
                }
                seen.insert(*mob, trail);
            }
            seen
        }
        let mut trails = MobTrails::default();
        let mut reference = HashMap::new();
        for round in 0_u64..60 {
            #[allow(clippy::cast_precision_loss, reason = "a test round")]
            let mut mobs: Vec<(u64, Position)> = (0..12)
                .filter(|mob| (round + mob) % 5 != 0)
                .map(|mob| (mob, at(round as f32 + mob as f32)))
                .collect();
            if round % 7 == 3 {
                mobs.push((4, at(-1.0)));
            }
            let now_ms = round * TICK_MS;
            trails.record(now_ms, mobs.iter().copied());
            reference = rebuilt(reference, now_ms, &mobs);
            assert_eq!(trails.trails.len(), reference.len(), "round {round}");
            for (mob, trail) in &reference {
                let kept: Vec<Position> = trails.recent(*mob).collect();
                let want: Vec<Position> = trail.iter().map(|(_, at)| *at).collect();
                assert_eq!(kept, want, "round {round} mob {mob}");
            }
        }
    }
}
