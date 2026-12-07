// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T003/T089): the clean maintenance of a sim. A notice
//! ([`nw_bus::MaintenanceNotice`]) starts the same countdown on every sim; each sim tells its
//! players at the marks, then saves each player and sends its client to the menu with the retail
//! maintenance rejection (1630 reason 14 `Maintenance_Mode`, retail `MSQ5-lv25`), and from then
//! on takes no player until it stops or the maintenance is cancelled.
//!
//! Before this, a restart sent the rejection only at the sim's shutdown, after the stop script
//! had stopped the gateway: the client lost its connection with no message and crashed
//! (Inferred from `undying-stop.sh`, which stops the gateway first).

/// Milliseconds per second.
const MS_PER_SECOND: u64 = 1_000;
/// Seconds per minute.
const SECONDS_PER_MINUTE: u64 = 60;
/// The most minutes a countdown takes.
pub const MAX_MINUTES: u32 = 24 * 60;
/// The seconds before the close at which the players are told again.
const MARKS_S: [u64; 10] = [3_600, 1_800, 900, 600, 300, 120, 60, 30, 10, 0];

/// A running maintenance countdown of one sim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Maintenance {
    /// Sim ms of the close.
    closes_at_ms: u64,
    /// The text of each announcement.
    text: Option<String>,
    /// The marks not announced yet, as an index into [`MARKS_S`].
    next_mark: usize,
    /// The players were sent to the menu; no player may stay.
    closed: bool,
}

impl Maintenance {
    /// A countdown of `minutes` from sim ms `now_ms` (at most [`MAX_MINUTES`]), and its first
    /// announcement.
    pub fn start(now_ms: u64, minutes: u32, text: Option<String>) -> (Self, String) {
        let seconds = u64::from(minutes.min(MAX_MINUTES)) * SECONDS_PER_MINUTE;
        let next_mark = MARKS_S
            .iter()
            .position(|mark| *mark < seconds)
            .unwrap_or(MARKS_S.len());
        let maintenance = Self {
            closes_at_ms: now_ms.saturating_add(seconds * MS_PER_SECOND),
            text: text.filter(|text| !text.trim().is_empty()),
            next_mark,
            closed: false,
        };
        let line = maintenance.line(seconds);
        (maintenance, line)
    }

    /// The announcement of the mark that `now_ms` passed since the last call, if any (only the
    /// latest of several passed marks).
    pub fn due(&mut self, now_ms: u64) -> Option<String> {
        let left_s = self.closes_at_ms.saturating_sub(now_ms) / MS_PER_SECOND;
        let mut passed = None;
        while let Some(mark) = MARKS_S.get(self.next_mark) {
            if left_s > *mark || *mark == 0 {
                break;
            }
            passed = Some(*mark);
            self.next_mark += 1;
        }
        passed.map(|mark| self.line(mark))
    }

    /// Whether the players go now: `true` once, when the countdown ends.
    pub fn closing_due(&mut self, now_ms: u64) -> bool {
        if self.closed || now_ms < self.closes_at_ms {
            return false;
        }
        self.closed = true;
        true
    }

    /// Whether the players were sent to the menu: no player may join or stay.
    pub const fn closed(&self) -> bool {
        self.closed
    }

    /// The announcement with `seconds` left.
    fn line(&self, seconds: u64) -> String {
        let when = match seconds {
            0 => "now".to_owned(),
            1 => "in 1 second".to_owned(),
            seconds if seconds < SECONDS_PER_MINUTE => format!("in {seconds} seconds"),
            seconds if seconds < 2 * SECONDS_PER_MINUTE => "in 1 minute".to_owned(),
            seconds => format!("in {} minutes", seconds / SECONDS_PER_MINUTE),
        };
        let mut line = format!(
            "Server maintenance {when}: your character is saved and you return to the menu."
        );
        if let Some(text) = &self.text {
            line.push(' ');
            line.push_str(text.trim());
        }
        line
    }
}

/// The announcement of a cancelled countdown.
pub const CANCELLED_LINE: &str = "The server maintenance is cancelled.";

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;
    const MINUTE: u64 = 60_000;

    #[test]
    fn a_five_minute_countdown_tells_the_marks_then_closes_once() {
        let (mut maintenance, first) = Maintenance::start(NOW, 5, Some("Patch 2".to_owned()));
        assert_eq!(
            first,
            "Server maintenance in 5 minutes: your character is saved and you return to the menu. Patch 2"
        );
        assert_eq!(maintenance.due(NOW + 1_000), None, "5 minutes was the start");
        assert_eq!(
            maintenance.due(NOW + 3 * MINUTE).as_deref(),
            Some(
                "Server maintenance in 2 minutes: your character is saved and you return to the menu. Patch 2"
            )
        );
        assert_eq!(maintenance.due(NOW + 3 * MINUTE + 1), None);
        assert!(
            maintenance
                .due(NOW + 4 * MINUTE)
                .is_some_and(|line| line.contains("in 1 minute:"))
        );
        // A late step tells the latest passed mark only.
        assert!(
            maintenance
                .due(NOW + 5 * MINUTE - 5_000)
                .is_some_and(|line| line.contains("in 10 seconds"))
        );
        assert!(!maintenance.closing_due(NOW + 5 * MINUTE - 1));
        assert!(!maintenance.closed());
        assert!(maintenance.closing_due(NOW + 5 * MINUTE));
        assert!(maintenance.closed());
        assert!(!maintenance.closing_due(NOW + 6 * MINUTE), "once");
        assert_eq!(maintenance.due(NOW + 6 * MINUTE), None);
    }

    #[test]
    fn a_zero_minute_maintenance_closes_at_once() {
        let (mut maintenance, first) = Maintenance::start(NOW, 0, None);
        assert!(first.starts_with("Server maintenance now:"));
        assert_eq!(maintenance.due(NOW), None);
        assert!(maintenance.closing_due(NOW));
    }

    #[test]
    fn a_long_countdown_is_capped_and_blank_text_is_dropped() {
        let (mut maintenance, first) = Maintenance::start(NOW, u32::MAX, Some("  ".to_owned()));
        assert!(first.ends_with("return to the menu."));
        assert!(first.contains("in 1440 minutes"));
        assert!(!maintenance.closing_due(NOW + u64::from(MAX_MINUTES) * MINUTE - 1));
        assert!(maintenance.closing_due(NOW + u64::from(MAX_MINUTES) * MINUTE));
    }
}
