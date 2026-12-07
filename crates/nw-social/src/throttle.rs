// SPDX-License-Identifier: AGPL-3.0-or-later
//! The rate limits of the players' calls: chat lines and player reports.
//!
//! The chat limit has the values of the player prefab's `ChatComponent`
//! (`slices/player.dynamicslice`, SharedDataStrm-part8.pak: `m_minTimeBetweenChatMsgsMS` 500,
//! `m_chatThrottleWindowSize` 10, `m_numThrottledChatMessages` 4). The client keeps the same
//! limit and shows `@ui_error_chatthrottle` itself, so a line over it is only a client that does
//! not keep it; the server drops such a line. The window unit is not in the slice; it is taken
//! as seconds (Inferred from the 500 ms gap).
//!
//! The report limit is [`REPORT_LIMIT`].

use std::collections::VecDeque;

/// Least time between two lines of one player.
pub const MIN_GAP_MS: u64 = 500;
/// The window of the line count.
pub const WINDOW_MS: u64 = 10_000;
/// Most lines of one player in one window.
pub const WINDOW_LINES: usize = 4;
/// The window of the report count: one hour (anti-cheat notes 2026-11-28: a limit of reports
/// per player per hour).
pub const REPORT_WINDOW_MS: u64 = 3_600_000;
/// Most reports of one player in one window (Inferred: retail data has no limit; two retail
/// reports in all captures, each of one player. Ten reports an hour is more than an honest
/// player sends, and far fewer than a spam script).
pub const REPORTS_PER_WINDOW: usize = 10;
/// Least time between two reports of one player (Inferred: the retail report window sends
/// one report a click, and a person needs seconds to fill a new one).
pub const REPORT_MIN_GAP_MS: u64 = 5_000;

/// A rate limit: the least time between two uses and the most uses in a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    /// Least time between two uses.
    pub min_gap_ms: u64,
    /// The window of the use count.
    pub window_ms: u64,
    /// Most uses in one window.
    pub most: usize,
}

/// The limit of chat lines.
pub const CHAT_LIMIT: Limit = Limit {
    min_gap_ms: MIN_GAP_MS,
    window_ms: WINDOW_MS,
    most: WINDOW_LINES,
};

/// The limit of player reports.
pub const REPORT_LIMIT: Limit = Limit {
    min_gap_ms: REPORT_MIN_GAP_MS,
    window_ms: REPORT_WINDOW_MS,
    most: REPORTS_PER_WINDOW,
};

/// Undying (T383): the limit of group invites of one player: no gap (a raid leader clicks
/// fast), at most 30 in 10 s. Inferred: a leader fills a players' raid of 20 in one burst; a
/// script sends hundreds a second.
pub const GROUP_INVITE_LIMIT: Limit = Limit {
    min_gap_ms: 0,
    window_ms: 10_000,
    most: 30,
};

/// The recent uses of one player under one limit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Throttle {
    used_ms: VecDeque<u64>,
}

impl Throttle {
    /// Whether a use at `now_ms` keeps `limit`; when it does, it counts.
    pub fn allow(&mut self, now_ms: u64, limit: Limit) -> bool {
        while self
            .used_ms
            .front()
            .is_some_and(|used| now_ms.saturating_sub(*used) >= limit.window_ms)
        {
            self.used_ms.pop_front();
        }
        let too_soon = self
            .used_ms
            .back()
            .is_some_and(|last| now_ms.saturating_sub(*last) < limit.min_gap_ms);
        if too_soon || self.used_ms.len() >= limit.most {
            return false;
        }
        self.used_ms.push_back(now_ms);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks `limit`: a use needs the gap, the window holds `most` uses, and a use counts
    /// again when the first left the window.
    fn uses_need_the_gap_and_fit_the_window(limit: Limit) {
        let mut throttle = Throttle::default();
        assert!(throttle.allow(0, limit));
        assert!(!throttle.allow(limit.min_gap_ms - 1, limit), "too soon");
        let uses: Vec<u64> = (1..limit.most as u64)
            .map(|count| count * limit.min_gap_ms)
            .collect();
        for at in &uses {
            assert!(throttle.allow(*at, limit));
        }
        let after = uses.last().copied().unwrap_or_default() + limit.min_gap_ms;
        assert!(!throttle.allow(after, limit), "one use over the window");
        assert!(
            throttle.allow(limit.window_ms, limit),
            "the first use left the window"
        );
    }

    #[test]
    fn lines_need_the_gap_and_fit_the_window() {
        uses_need_the_gap_and_fit_the_window(CHAT_LIMIT);
    }

    #[test]
    fn reports_need_the_gap_and_fit_the_hour() {
        uses_need_the_gap_and_fit_the_window(REPORT_LIMIT);
    }

    #[test]
    fn group_invites_come_in_a_burst_and_fit_the_window() {
        let limit = GROUP_INVITE_LIMIT;
        let mut throttle = Throttle::default();
        for _ in 0..limit.most {
            assert!(throttle.allow(0, limit), "a burst at one time");
        }
        assert!(!throttle.allow(limit.window_ms - 1, limit), "one over the window");
        assert!(throttle.allow(limit.window_ms, limit), "the burst left the window");
    }

    #[test]
    fn a_refused_use_does_not_count() {
        let mut throttle = Throttle::default();
        assert!(throttle.allow(0, REPORT_LIMIT));
        assert!(!throttle.allow(1, REPORT_LIMIT));
        assert!(
            throttle.allow(REPORT_MIN_GAP_MS, REPORT_LIMIT),
            "the refused use did not move the gap"
        );
    }
}
