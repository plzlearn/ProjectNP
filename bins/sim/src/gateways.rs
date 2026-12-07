// SPDX-License-Identifier: AGPL-3.0-or-later
//! Which gateways are alive (M4 spec section 11), with no I/O. A gateway that restarts or stops
//! beating loses its players. A gateway known only from a join is watched too, so a player whose
//! join finished after its gateway was given up cannot stay forever.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use nw_bus::{BusId, Heartbeat, heartbeat_silence};

struct Seen {
    started_at_ms: Option<u64>,
    last_seen: Instant,
}

/// The gateways of one sim.
pub struct GatewayTracker {
    silence: Duration,
    gateways: BTreeMap<BusId, Seen>,
    /// Undying (t-06): every gateway went silent at once and nobody was dropped; no beat since.
    held_all: bool,
}

/// What one silence check found.
#[derive(Debug, PartialEq, Eq)]
pub struct SilenceCheck {
    /// The gateways given up, in id order.
    pub silent: Vec<BusId>,
    /// Every gateway (two or more) was silent at once; taken as the sim's own delay.
    pub held_all: bool,
}

impl GatewayTracker {
    /// A gateway is silent after `misses` missed heartbeats of `interval`.
    pub fn new(interval: Duration, misses: u32) -> Self {
        Self {
            silence: heartbeat_silence(interval, misses),
            gateways: BTreeMap::new(),
            held_all: false,
        }
    }

    /// A heartbeat at `now`. Returns `true` when the gateway restarted: its players must leave.
    pub fn beat(&mut self, beat: &Heartbeat, now: Instant) -> bool {
        let seen = self.gateways.entry(beat.id.clone()).or_insert(Seen {
            started_at_ms: None,
            last_seen: now,
        });
        let restarted = seen
            .started_at_ms
            .is_some_and(|known| known != beat.started_at_ms);
        seen.started_at_ms = Some(beat.started_at_ms);
        seen.last_seen = now;
        self.held_all = false;
        restarted
    }

    /// A join from `gateway` finished at `now`; an unknown gateway is watched from now on.
    pub fn joined(&mut self, gateway: &BusId, now: Instant) {
        self.gateways.entry(gateway.clone()).or_insert(Seen {
            started_at_ms: None,
            last_seen: now,
        });
        self.held_all = false;
    }

    /// The sim itself did not run for `held`: it could read no heartbeat in that time, so no
    /// gateway counts as silent for it. Live 2026-11-27 22:38:02Z: the tick stood for 2 s, the
    /// sim then called its gateway silent and dropped all 38 players.
    pub fn sim_was_held(&mut self, held: Duration) {
        for seen in self.gateways.values_mut() {
            seen.last_seen += held;
        }
    }

    /// The gateways silent for longer than the limit at `now`, in id order; they are forgotten.
    pub fn silent(&mut self, now: Instant) -> Vec<BusId> {
        self.check(now).silent
    }

    /// As [`Self::silent`], but when every gateway (two or more) is silent at once, the sim
    /// itself most likely read no beat (live: a starved loop dropped 98 of 100 players). Nobody
    /// goes then; each gets one more window, and if none beats in it, all go at the next check.
    /// The world director keeps its sims the same way (`SimRegistry::drop_silent`).
    pub fn check(&mut self, now: Instant) -> SilenceCheck {
        let silent: Vec<BusId> = self
            .gateways
            .iter()
            .filter(|(_, seen)| now.saturating_duration_since(seen.last_seen) > self.silence)
            .map(|(id, _)| id.clone())
            .collect();
        let all = self.gateways.len() >= 2 && silent.len() == self.gateways.len();
        if all && !self.held_all {
            self.held_all = true;
            for seen in self.gateways.values_mut() {
                seen.last_seen = now;
            }
            return SilenceCheck {
                silent: Vec::new(),
                held_all: true,
            };
        }
        for id in &silent {
            self.gateways.remove(id);
        }
        if self.gateways.is_empty() {
            self.held_all = false;
        }
        SilenceCheck {
            silent,
            held_all: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL: Duration = Duration::from_secs(1);
    const MISSES: u32 = 3;
    const STARTED_AT_MS: u64 = 100;

    fn id(name: &str) -> BusId {
        BusId::try_from(name.to_owned()).expect("id")
    }

    fn beat(name: &str, started_at_ms: u64) -> Heartbeat {
        Heartbeat {
            id: id(name),
            started_at_ms,
        }
    }

    #[test]
    fn a_new_start_time_is_a_restart() {
        let start = Instant::now();
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        assert!(!gateways.beat(&beat("gw-1", STARTED_AT_MS), start));
        assert!(!gateways.beat(&beat("gw-1", STARTED_AT_MS), start + INTERVAL));
        assert!(gateways.beat(&beat("gw-1", STARTED_AT_MS + 1), start + INTERVAL));
    }

    #[test]
    fn a_gateway_is_not_silent_for_the_time_the_sim_itself_was_held() {
        const HELD: Duration = Duration::from_secs(5);
        let start = Instant::now();
        let silence = heartbeat_silence(INTERVAL, MISSES);
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        gateways.beat(&beat("gw-1", STARTED_AT_MS), start);
        // The sim stood for 5 s and read no heartbeat: longer than the limit of 3 s.
        gateways.sim_was_held(HELD);
        assert!(gateways.silent(start + HELD + INTERVAL).is_empty());
        assert_eq!(
            gateways.silent(start + HELD + silence + INTERVAL),
            vec![id("gw-1")],
            "a gateway that still does not beat after it is silent"
        );
    }

    #[test]
    fn a_gateway_that_stops_beating_is_silent_once() {
        let start = Instant::now();
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        gateways.beat(&beat("gw-1", STARTED_AT_MS), start);
        gateways.beat(&beat("gw-2", STARTED_AT_MS), start);
        let limit = INTERVAL * MISSES;
        gateways.beat(&beat("gw-2", STARTED_AT_MS), start + limit);
        assert!(gateways.silent(start + limit).is_empty());
        assert_eq!(gateways.silent(start + limit + INTERVAL), vec![id("gw-1")]);
        assert!(gateways.silent(start + limit + INTERVAL).is_empty());
    }

    #[test]
    fn a_gateway_known_only_from_a_join_is_watched() {
        let start = Instant::now();
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        gateways.joined(&id("gw-1"), start);
        assert!(!gateways.beat(&beat("gw-1", STARTED_AT_MS), start));
        gateways.joined(&id("gw-2"), start);
        let after = start + INTERVAL * MISSES + INTERVAL;
        // A live third gateway, so this is not the all-silent case.
        gateways.beat(&beat("gw-3", STARTED_AT_MS), after);
        assert_eq!(gateways.silent(after), vec![id("gw-1"), id("gw-2")]);
    }

    #[test]
    fn all_gateways_silent_at_once_get_one_more_window() {
        let start = Instant::now();
        let silence = heartbeat_silence(INTERVAL, MISSES);
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        for name in ["gw-1", "gw-2", "gw-3"] {
            gateways.beat(&beat(name, STARTED_AT_MS), start);
        }
        let first = start + silence + INTERVAL;
        assert_eq!(
            gateways.check(first),
            SilenceCheck {
                silent: Vec::new(),
                held_all: true
            }
        );
        // Still inside the extra window.
        assert!(gateways.silent(first + silence).is_empty());
        let second = first + silence + INTERVAL;
        assert_eq!(
            gateways.check(second),
            SilenceCheck {
                silent: vec![id("gw-1"), id("gw-2"), id("gw-3")],
                held_all: false
            },
            "a real outage still drops them after one more window"
        );
        assert!(gateways.silent(second + silence + INTERVAL).is_empty());
    }

    #[test]
    fn a_beat_in_the_extra_window_keeps_the_others_on_their_own_limit() {
        let start = Instant::now();
        let silence = heartbeat_silence(INTERVAL, MISSES);
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        gateways.beat(&beat("gw-1", STARTED_AT_MS), start);
        gateways.beat(&beat("gw-2", STARTED_AT_MS), start);
        let first = start + silence + INTERVAL;
        assert!(gateways.silent(first).is_empty());
        gateways.beat(&beat("gw-1", STARTED_AT_MS), first + INTERVAL);
        assert_eq!(
            gateways.silent(first + silence + INTERVAL),
            vec![id("gw-2")]
        );
    }

    #[test]
    fn one_silent_gateway_of_three_is_dropped() {
        let start = Instant::now();
        let silence = heartbeat_silence(INTERVAL, MISSES);
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        for name in ["gw-1", "gw-2", "gw-3"] {
            gateways.beat(&beat(name, STARTED_AT_MS), start);
        }
        let later = start + silence + INTERVAL;
        gateways.beat(&beat("gw-1", STARTED_AT_MS), later);
        gateways.beat(&beat("gw-3", STARTED_AT_MS), later);
        assert_eq!(
            gateways.check(later),
            SilenceCheck {
                silent: vec![id("gw-2")],
                held_all: false
            }
        );
    }

    #[test]
    fn a_restart_is_seen_after_all_were_held() {
        let start = Instant::now();
        let silence = heartbeat_silence(INTERVAL, MISSES);
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        gateways.beat(&beat("gw-1", STARTED_AT_MS), start);
        gateways.beat(&beat("gw-2", STARTED_AT_MS), start);
        let first = start + silence + INTERVAL;
        assert!(gateways.check(first).held_all);
        assert!(!gateways.beat(&beat("gw-1", STARTED_AT_MS), first));
        assert!(gateways.beat(&beat("gw-2", STARTED_AT_MS + 1), first));
    }

    #[test]
    fn one_gateway_alone_is_dropped_as_before() {
        let start = Instant::now();
        let silence = heartbeat_silence(INTERVAL, MISSES);
        let mut gateways = GatewayTracker::new(INTERVAL, MISSES);
        gateways.beat(&beat("gw-1", STARTED_AT_MS), start);
        assert_eq!(
            gateways.check(start + silence + INTERVAL),
            SilenceCheck {
                silent: vec![id("gw-1")],
                held_all: false
            }
        );
    }
}
