// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T353): spread the bots of a load test (`swarm`, `hunt`) over their start points.
//! The world director puts every new character at its own start, and a bot comes back where it
//! logged out, so without help all bots stand at one place. With `spread = true` bot `n` asks
//! for start `n` modulo the count with the GM chat command `!tp x y z` once it sees itself
//! (its account needs the game master rank), and begins only there. A bot whose `!tp` brings
//! no place within [`SPREAD_WAIT`] begins where it stands, as without the option.

use std::time::Duration;

use nw_messages::WorldPosition;
use nw_sim_core::Ground;

use crate::play::say_in_area;
use crate::rep::{RepClient, RepError};

/// A bot this near its start point has arrived, in metres.
pub const SPREAD_REACHED_M: f32 = 30.0;
/// How long a bot waits for the place its `!tp` asked for.
pub const SPREAD_WAIT: Duration = Duration::from_secs(15);
/// The `!tp` asks for this much above the ground, so the bot lands on it.
const TP_LIFT_M: f32 = 1.0;

/// What a spreading bot does next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpreadStep {
    /// It begins where it stands.
    Begin,
    /// It asks for its start point.
    Ask([f32; 2]),
    /// It waits for the place it asked for.
    Wait,
}

/// The way of one bot to its start point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpreadTrip {
    /// Its start point; `None` without the option.
    point: Option<[f32; 2]>,
    /// When it asked.
    asked: Option<Duration>,
    /// It began: nothing more to do.
    begun: bool,
}

impl SpreadTrip {
    /// The trip of bot `n` to start `n` modulo the count of `starts`; none when `spread` is off
    /// or there is no start.
    pub fn new(starts: &[[f32; 2]], n: usize, spread: bool) -> Self {
        let point = (spread && !starts.is_empty()).then(|| starts[n % starts.len()]);
        Self {
            point,
            asked: None,
            begun: false,
        }
    }

    /// The next step of a bot at `own` (east, north) at `since`.
    pub fn step(&mut self, own: [f32; 2], since: Duration) -> SpreadStep {
        if self.begun {
            return SpreadStep::Begin;
        }
        let Some(point) = self.point else {
            self.begun = true;
            return SpreadStep::Begin;
        };
        let near = (own[0] - point[0]).hypot(own[1] - point[1]) <= SPREAD_REACHED_M;
        let waited = self
            .asked
            .is_some_and(|asked| since.saturating_sub(asked) >= SPREAD_WAIT);
        if near || waited {
            self.begun = true;
            return SpreadStep::Begin;
        }
        if self.asked.is_some() {
            return SpreadStep::Wait;
        }
        self.asked = Some(since);
        SpreadStep::Ask(point)
    }

    /// Whether the bot `own_number` at `own` may begin at `since`; sends its `!tp` once, on the
    /// ground of `ground` (else at its own height).
    ///
    /// # Errors
    ///
    /// Returns [`RepError`] when the chat line cannot be sent.
    pub fn ready(
        &mut self,
        client: &mut RepClient,
        own_number: Option<u64>,
        own: WorldPosition,
        ground: &(dyn Ground + Send + Sync),
        since: Duration,
    ) -> Result<bool, RepError> {
        if self.begun {
            return Ok(true);
        }
        let Some(number) = own_number else {
            return Ok(false);
        };
        match self.step([own.x, own.y], since) {
            SpreadStep::Begin => Ok(true),
            SpreadStep::Wait => Ok(false),
            SpreadStep::Ask([x, y]) => {
                let z = ground.height_at(x, y).unwrap_or_else(|| own.z()) + TP_LIFT_M;
                say_in_area(client, number, &tp_line(x, y, z))?;
                Ok(false)
            }
        }
    }
}

/// The GM chat line that puts the sender at (`x`, `y`, `z`).
pub fn tp_line(x: f32, y: f32, z: f32) -> String {
    format!("!tp {x:.1} {y:.1} {z:.1}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const STARTS: [[f32; 2]; 3] = [[100.0, 100.0], [5000.0, 200.0], [9000.0, 9000.0]];
    const AT_ONE: [f32; 2] = [100.0, 100.0];

    #[test]
    fn bots_take_the_starts_in_turn() {
        let points: Vec<_> = (0..6)
            .map(|n| SpreadTrip::new(&STARTS, n, true).point)
            .collect();
        assert_eq!(
            points,
            [0, 1, 2, 0, 1, 2].map(|index| Some(STARTS[index])).to_vec()
        );
        assert_eq!(SpreadTrip::new(&STARTS, 4, false).point, None, "off");
    }

    #[test]
    fn a_bot_asks_once_then_begins_at_its_point() {
        let mut trip = SpreadTrip::new(&STARTS, 1, true);
        assert_eq!(trip.step(AT_ONE, Duration::ZERO), SpreadStep::Ask(STARTS[1]));
        assert_eq!(trip.step(AT_ONE, Duration::from_secs(1)), SpreadStep::Wait);
        let arrived = [STARTS[1][0] + 2.0, STARTS[1][1]];
        assert_eq!(trip.step(arrived, Duration::from_secs(2)), SpreadStep::Begin);
        assert_eq!(trip.step(AT_ONE, Duration::from_secs(3)), SpreadStep::Begin);
    }

    #[test]
    fn a_bot_at_its_point_or_without_the_option_begins_at_once() {
        let mut here = SpreadTrip::new(&STARTS, 0, true);
        assert_eq!(here.step(AT_ONE, Duration::ZERO), SpreadStep::Begin);
        let mut off = SpreadTrip::new(&STARTS, 1, false);
        assert_eq!(off.step(AT_ONE, Duration::ZERO), SpreadStep::Begin);
    }

    #[test]
    fn a_refused_tp_begins_where_the_bot_stands_after_the_wait() {
        let mut trip = SpreadTrip::new(&STARTS, 2, true);
        assert!(matches!(trip.step(AT_ONE, Duration::ZERO), SpreadStep::Ask(_)));
        assert_eq!(trip.step(AT_ONE, SPREAD_WAIT / 2), SpreadStep::Wait);
        assert_eq!(trip.step(AT_ONE, SPREAD_WAIT), SpreadStep::Begin);
    }

    #[test]
    fn the_tp_line_reads_as_the_gm_command() {
        assert_eq!(tp_line(1297.46, 1442.94, 930.3), "!tp 1297.5 1442.9 930.3");
    }
}
