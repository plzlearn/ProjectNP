// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: `!stats`, live numbers of this sim for play-tests. The answer is system chat lines,
//! the channel every GM command answers on: no server message we send or found in the retail
//! recordings writes free text in the top left of the client (report `stats-command.md`).
//! Chat lines only append, so `!stats` prints one block, after one second of counting for its
//! rates; `!stats on` or `!stats <seconds>` prints one short line that often, until
//! `!stats off`, the logout or a handoff (the next sim does not know about it).
//!
//! Cost: the server loop hands each tick's times to a fixed ring ([`SimWorld::note_tick`]); a
//! connection's bytes are counted only while its player watches. The rest is read from the
//! world when a line is due.

use std::time::Duration;

use bevy_ecs::entity::Entity;
use nw_bus::ConnectionRef;
use nw_sim_core::{MobState, TICKS_PER_SECOND};

use super::{Body, Player, SimWorld, TickParts};

/// Ticks kept: one minute.
const KEPT_TICKS: usize = 60 * TICKS_PER_SECOND as usize;
/// Window of the tick rate.
const RATE_WINDOW_MS: u64 = 1_000;
/// Window of the tick times and the short late share.
const SHORT_WINDOW_MS: u64 = 10_000;
/// Window of the long late share.
const LONG_WINDOW_MS: u64 = 60_000;
/// `!stats on`.
pub(super) const DEFAULT_EVERY_S: u64 = 2;
/// Shortest and longest refresh (our choice).
pub(super) const MIN_EVERY_S: u64 = 1;
pub(super) const MAX_EVERY_S: u64 = 60;
/// A print-once counts this long first, for its rates.
const ONCE_WAIT_MS: u64 = 1_000;
const MS_PER_S: u64 = 1_000;
/// Tick parts, in [`TickParts::labelled`] order.
const PARTS: usize = 5;
const PART_NAMES: [&str; PARTS] = [
    TickParts::GHOSTS,
    TickParts::MOBS,
    TickParts::GAMEPLAY,
    TickParts::CARDS,
    TickParts::BUNDLES,
];
/// The usage line.
pub(super) const USAGE: &str = "!stats [on|off|<seconds 1-60>]";
/// The answer to `!stats off`.
pub(super) const STATS_OFF: &str = "Stats off.";
const ON: &str = "on";
const OFF: &str = "off";
/// The commit of the binary (`build.rs`) and the build number when the build gave one.
const COMMIT: &str = env!("SIM_GIT_HASH");
const BUILD_NUMBER: Option<&str> = option_env!("UNDYING_BUILD");

/// The answer to `!stats on`.
fn stats_on(seconds: u64) -> String {
    format!("Stats every {seconds} s until !stats off or you leave this server.")
}

/// What `!stats` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatsCommand {
    /// One full block.
    Once,
    /// One short line every `seconds`.
    Every { seconds: u64 },
    /// No more lines.
    Off,
}

/// The `!stats` command of the words after it.
pub(super) fn read(words: &[&str]) -> Option<StatsCommand> {
    match words {
        [] => Some(StatsCommand::Once),
        [word] if word.eq_ignore_ascii_case(ON) => Some(StatsCommand::Every {
            seconds: DEFAULT_EVERY_S,
        }),
        [word] if word.eq_ignore_ascii_case(OFF) => Some(StatsCommand::Off),
        [word] => word
            .parse::<u64>()
            .ok()
            .filter(|seconds| (MIN_EVERY_S..=MAX_EVERY_S).contains(seconds))
            .map(|seconds| StatsCommand::Every { seconds }),
        _ => None,
    }
}

/// Whether a player may use `!stats`: staff, or anyone with `[admin] stats_for_everyone`.
pub(super) const fn may_ask(game_master: bool, open_to_everyone: bool) -> bool {
    game_master || open_to_everyone
}

/// One tick as the server loop timed it.
#[derive(Debug, Clone, Copy, Default)]
struct TickSample {
    at_ms: u64,
    took_us: u32,
    missed: u32,
    parts_us: [u32; PARTS],
}

/// The last [`KEPT_TICKS`] ticks, allocated once.
pub(super) struct TickRing {
    samples: Box<[TickSample]>,
    next: usize,
    len: usize,
}

impl Default for TickRing {
    fn default() -> Self {
        Self {
            samples: vec![TickSample::default(); KEPT_TICKS].into_boxed_slice(),
            next: 0,
            len: 0,
        }
    }
}

/// The tick numbers of one stats line.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct TickSummary {
    /// Ticks run in the last second.
    pub(super) hz: f64,
    /// Tick time over the short window, ms.
    pub(super) mean_ms: f64,
    pub(super) p99_ms: f64,
    pub(super) max_ms: f64,
    /// Missed ticks of all due ticks, percent, over the short and the long window.
    pub(super) late_short_pct: f64,
    pub(super) late_long_pct: f64,
    /// Tick time of the short window's wall time, percent.
    pub(super) busy_pct: f64,
    /// Mean time of each part over the short window, ms.
    pub(super) parts_ms: [f64; PARTS],
}

fn percent(part: f64, whole: f64) -> f64 {
    if whole > 0.0 { part * 100.0 / whole } else { 0.0 }
}

impl TickRing {
    fn push(&mut self, sample: TickSample) {
        let cap = self.samples.len();
        if let Some(slot) = self.samples.get_mut(self.next) {
            *slot = sample;
        }
        self.next = (self.next + 1) % cap;
        self.len = (self.len + 1).min(cap);
    }

    /// The samples of the last `window_ms` before `now_ms`, newest first.
    fn within(&self, now_ms: u64, window_ms: u64) -> impl Iterator<Item = &TickSample> {
        let cap = self.samples.len();
        (1..=self.len)
            .map(move |back| &self.samples[(self.next + cap - back) % cap])
            .take_while(move |sample| now_ms.saturating_sub(sample.at_ms) < window_ms)
    }

    /// Missed ticks of all due ticks over `window_ms`, percent.
    fn late_pct(&self, now_ms: u64, window_ms: u64) -> f64 {
        let (run, missed) = self
            .within(now_ms, window_ms)
            .fold((0_u64, 0_u64), |(run, missed), sample| {
                (run + 1, missed + u64::from(sample.missed))
            });
        percent(missed as f64, (run + missed) as f64)
    }

    pub(super) fn summary(&self, now_ms: u64) -> TickSummary {
        let mut took: Vec<u32> = Vec::new();
        let mut parts = [0_u64; PARTS];
        for sample in self.within(now_ms, SHORT_WINDOW_MS) {
            took.push(sample.took_us);
            for (sum, part) in parts.iter_mut().zip(sample.parts_us) {
                *sum += u64::from(part);
            }
        }
        let count = took.len();
        let total_us: u64 = took.iter().copied().map(u64::from).sum();
        took.sort_unstable();
        let at = |index: usize| took.get(index).map_or(0.0, |us| f64::from(*us) / 1_000.0);
        let mean_ms = |sum: u64| {
            if count == 0 { 0.0 } else { sum as f64 / count as f64 / 1_000.0 }
        };
        TickSummary {
            hz: self.within(now_ms, RATE_WINDOW_MS).count() as f64 * MS_PER_S as f64
                / RATE_WINDOW_MS as f64,
            mean_ms: mean_ms(total_us),
            p99_ms: at((count * 99).div_ceil(100).saturating_sub(1)),
            max_ms: at(count.saturating_sub(1)),
            late_short_pct: self.late_pct(now_ms, SHORT_WINDOW_MS),
            late_long_pct: self.late_pct(now_ms, LONG_WINDOW_MS),
            busy_pct: percent(total_us as f64 / 1_000.0, SHORT_WINDOW_MS as f64),
            parts_ms: parts.map(mean_ms),
        }
    }
}

/// A player who asked for stats.
#[derive(Debug, Clone)]
struct Watcher {
    connection: ConnectionRef,
    /// `None`: one block, then gone.
    every_ms: Option<u64>,
    due_ms: u64,
    /// Start of the counting window.
    from_ms: u64,
    sent_bytes: u64,
    received_bytes: u64,
    bundles_from: u64,
    paths_from: Option<u64>,
}

/// The `!stats` state of a sim.
#[derive(Default)]
pub(super) struct LiveStats {
    ticks: TickRing,
    watchers: Vec<Watcher>,
}

/// Path searches of the mobs.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct PathLoad {
    pub(super) per_s: f64,
    pub(super) waiting: usize,
}

/// The numbers of one stats answer.
#[derive(Debug, Clone, PartialEq, Default)]
pub(super) struct StatsView {
    pub(super) sim: String,
    /// `None` on a tutorial or instance sim.
    pub(super) layer: Option<u16>,
    pub(super) level: &'static str,
    pub(super) cell: Option<(u32, u32)>,
    pub(super) cell_owner: Option<String>,
    pub(super) gateway: String,
    pub(super) uptime_ms: u64,
    pub(super) tick: TickSummary,
    pub(super) players_here: usize,
    pub(super) mobs_awake: usize,
    pub(super) mobs_total: usize,
    pub(super) ghost_players: usize,
    pub(super) ghost_mobs: usize,
    pub(super) paths: Option<PathLoad>,
    pub(super) view_players: usize,
    pub(super) view_mobs: usize,
    pub(super) window_ms: u64,
    pub(super) sent_bytes: u64,
    pub(super) received_bytes: u64,
    pub(super) bundles: u64,
    pub(super) handoffs: u64,
    /// Most other players the client draws (its cull limit, 3967).
    pub(super) draws: usize,
}

fn build_label() -> String {
    match BUILD_NUMBER {
        Some(number) => format!("build {number} ({COMMIT})"),
        None => format!("commit {COMMIT}"),
    }
}

/// `3h12m`, `4m05s`, `12s`.
pub(super) fn uptime(ms: u64) -> String {
    let seconds = ms / MS_PER_S;
    let (hours, minutes, seconds) = (seconds / 3_600, seconds / 60 % 60, seconds % 60);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, _) => format!("{minutes}m{seconds:02}s"),
        _ => format!("{hours}h{minutes:02}m"),
    }
}

/// Bytes over `window_ms` as kbit/s.
fn kbit_s(bytes: u64, window_ms: u64) -> f64 {
    bytes as f64 * 8.0 / window_ms.max(1) as f64
}

fn per_s(count: u64, window_ms: u64) -> f64 {
    count as f64 * MS_PER_S as f64 / window_ms.max(1) as f64
}

impl StatsView {
    fn place(&self) -> String {
        let layer = self
            .layer
            .map_or_else(|| "none (instance)".to_owned(), |layer| layer.to_string());
        let cell = match (self.cell, &self.cell_owner) {
            (Some((column, row)), Some(owner)) if *owner == self.sim => {
                format!("{column},{row} (this sim)")
            }
            (Some((column, row)), Some(owner)) => format!("{column},{row} of {owner}"),
            (Some((column, row)), None) => format!("{column},{row} (no owner)"),
            (None, _) => "none".to_owned(),
        };
        format!(
            "Where: sim {}, layer {layer}, level {}, cell {cell}, gateway {}",
            self.sim, self.level, self.gateway
        )
    }

    fn paths(&self) -> String {
        self.paths.map_or_else(
            || "paths in the tick".to_owned(),
            |paths| format!("paths {:.0}/s, {} waiting", paths.per_s, paths.waiting),
        )
    }

    /// The block of `!stats`.
    pub(super) fn full_lines(&self) -> Vec<String> {
        let tick = &self.tick;
        let parts = PART_NAMES
            .iter()
            .zip(tick.parts_ms)
            .map(|(name, ms)| format!("{name} {ms:.2}"))
            .collect::<Vec<_>>()
            .join(", ");
        vec![
            format!("Stats: {}, sim up {}", build_label(), uptime(self.uptime_ms)),
            self.place(),
            format!(
                "Tick: {:.1} Hz, mean {:.1} ms, p99 {:.1} ms, max {:.1} ms (10 s); late {:.1}% (10 s), {:.1}% (1 min); tick busy {:.0}%",
                tick.hz,
                tick.mean_ms,
                tick.p99_ms,
                tick.max_ms,
                tick.late_short_pct,
                tick.late_long_pct,
                tick.busy_pct
            ),
            format!("Tick parts, mean ms: {parts}"),
            format!(
                "Load: {} players on this sim (layer and world totals: not known here); mobs {} awake of {}; ghosts {} players, {} mobs; {}",
                self.players_here,
                self.mobs_awake,
                self.mobs_total,
                self.ghost_players,
                self.ghost_mobs,
                self.paths()
            ),
            format!(
                "You: in view {} players, {} mobs; to you {:.0} kbit/s, from you {:.0} kbit/s (payload); {:.0} bundles/s; {} handoffs; client draws up to {} players",
                self.view_players,
                self.view_mobs,
                kbit_s(self.sent_bytes, self.window_ms),
                kbit_s(self.received_bytes, self.window_ms),
                per_s(self.bundles, self.window_ms),
                self.handoffs,
                self.draws
            ),
            "Not known to the sim: round trip (gateway only), client FPS (client Settings: Show FPS)"
                .to_owned(),
        ]
    }

    /// The line of `!stats on`.
    pub(super) fn short_line(&self) -> String {
        let tick = &self.tick;
        format!(
            "Stats {:.1} Hz | tick {:.1}/{:.1} ms p99 | late {:.1}% | {} pl, mobs {}/{} | view {} pl {} mobs | you {:.0}/{:.0} kbit/s | {}",
            tick.hz,
            tick.mean_ms,
            tick.p99_ms,
            tick.late_short_pct,
            self.players_here,
            self.mobs_awake,
            self.mobs_total,
            self.view_players,
            self.view_mobs,
            kbit_s(self.sent_bytes, self.window_ms),
            kbit_s(self.received_bytes, self.window_ms),
            self.paths()
        )
    }
}

impl SimWorld {
    /// Undying: the server loop ran a tick at `now_ms` in `took`, after `missed` ticks it did not
    /// run on time, with `parts`; the due stats lines are queued.
    pub fn note_tick(&mut self, now_ms: u64, missed: u64, took: Duration, parts: &TickParts) {
        let micros = |seconds: f64| (seconds * 1_000_000.0) as u32;
        self.live_stats.ticks.push(TickSample {
            at_ms: now_ms,
            took_us: u32::try_from(took.as_micros()).unwrap_or(u32::MAX),
            missed: u32::try_from(missed).unwrap_or(u32::MAX),
            parts_us: parts.labelled().map(|(_, seconds)| micros(seconds)),
        });
        if !self.live_stats.watchers.is_empty() {
            self.stats_due(now_ms);
        }
    }

    /// Undying: `envelopes` go to `connection` (counted only while its player watches).
    pub fn note_sent(&mut self, connection: &ConnectionRef, envelopes: &[Vec<u8>]) {
        if self.live_stats.watchers.is_empty() {
            return;
        }
        let bytes = envelopes.iter().map(Vec::len).sum::<usize>() as u64;
        for watcher in &mut self.live_stats.watchers {
            if watcher.connection == *connection {
                watcher.sent_bytes += bytes;
            }
        }
    }

    /// Undying: `bytes` came from `connection` (counted only while its player watches).
    pub fn note_received(&mut self, connection: &ConnectionRef, bytes: usize) {
        if self.live_stats.watchers.is_empty() {
            return;
        }
        for watcher in &mut self.live_stats.watchers {
            if watcher.connection == *connection {
                watcher.received_bytes += bytes as u64;
            }
        }
    }

    /// `!stats` of player `sender`: the answer now; the stats lines come later.
    pub(super) fn stats_command(
        &mut self,
        sender: Entity,
        command: StatsCommand,
        now_ms: u64,
    ) -> Vec<String> {
        let Some(player) = self.world.get::<Player>(sender) else {
            return Vec::new();
        };
        let (connection, bundles_from) = (player.connection.clone(), player.bundles_sent);
        let paths_from = self.mobs.path_load().map(|(asked, _)| asked);
        let watcher = |every_ms: Option<u64>| Watcher {
            connection: connection.clone(),
            every_ms,
            due_ms: now_ms + every_ms.unwrap_or(ONCE_WAIT_MS),
            from_ms: now_ms,
            sent_bytes: 0,
            received_bytes: 0,
            bundles_from,
            paths_from,
        };
        let watchers = &mut self.live_stats.watchers;
        match command {
            StatsCommand::Off => {
                watchers.retain(|watcher| watcher.connection != connection);
                vec![STATS_OFF.to_owned()]
            }
            StatsCommand::Once => {
                watchers.retain(|watcher| {
                    watcher.connection != connection || watcher.every_ms.is_some()
                });
                watchers.push(watcher(None));
                Vec::new()
            }
            StatsCommand::Every { seconds } => {
                watchers.retain(|watcher| {
                    watcher.connection != connection || watcher.every_ms.is_none()
                });
                watchers.push(watcher(Some(seconds * MS_PER_S)));
                vec![stats_on(seconds)]
            }
        }
    }

    /// Queues the stats lines due at `now_ms`; a watcher who left is dropped.
    fn stats_due(&mut self, now_ms: u64) {
        if !self
            .live_stats
            .watchers
            .iter()
            .any(|watcher| watcher.due_ms <= now_ms)
        {
            return;
        }
        let mut watchers = std::mem::take(&mut self.live_stats.watchers);
        watchers.retain_mut(|watcher| {
            if watcher.due_ms > now_ms {
                return true;
            }
            let Some(view) = self.take_stats_view(watcher, now_ms) else {
                return false;
            };
            let lines = match watcher.every_ms {
                None => view.full_lines(),
                Some(_) => vec![view.short_line()],
            };
            let connection = watcher.connection.clone();
            self.answer_gm_chat(&connection, lines);
            match watcher.every_ms {
                None => false,
                Some(every_ms) => {
                    // The beat stays; a late sim does not stack lines.
                    watcher.due_ms = (watcher.due_ms + every_ms).max(now_ms + 1);
                    true
                }
            }
        });
        self.live_stats.watchers = watchers;
    }

    /// The numbers for `watcher` at `now_ms`, and a new counting window from now; `None` when
    /// its player is not on this sim.
    fn take_stats_view(&self, watcher: &mut Watcher, now_ms: u64) -> Option<StatsView> {
        let entity = *self.by_connection.get(&watcher.connection)?;
        let at = self.world.get::<Body>(entity)?.motion.position();
        let player = self.world.get::<Player>(entity)?;
        let in_view = player.slots.assigned();
        let view_players = self
            .by_connection
            .values()
            .filter_map(|other| self.world.get::<Player>(*other))
            .filter(|other| other.number != player.number && in_view.contains_key(&other.number))
            .count();
        let mut view_mobs = in_view
            .keys()
            .filter(|entity| self.mobs.get(**entity).is_some())
            .count();
        let (mut ghost_players, mut ghost_mobs, mut view_ghosts) = (0, 0, 0);
        for ghost in self.ghosts.values().flat_map(|ghosts| &ghosts.entities) {
            let seen = in_view.contains_key(&ghost.entity);
            if ghost.player.is_some() {
                ghost_players += 1;
                view_ghosts += usize::from(seen);
            } else if ghost.mob.is_some() {
                ghost_mobs += 1;
                view_mobs += usize::from(seen);
            }
        }
        let counts = self.mobs.counts();
        let mobs_total: usize = counts.iter().map(|(_, count)| count).sum();
        let asleep = counts
            .iter()
            .find(|(state, _)| *state == MobState::Asleep)
            .map_or(0, |(_, count)| *count);
        let path_load = self.mobs.path_load();
        let window_ms = now_ms.saturating_sub(watcher.from_ms).max(1);
        let paths = path_load
            .zip(watcher.paths_from)
            .map(|((asked, waiting), from)| PathLoad {
                per_s: per_s(asked.saturating_sub(from), window_ms),
                waiting,
            });
        let cell = self.cells.as_ref();
        let view = StatsView {
            sim: self.me.id.to_string(),
            layer: (!self.is_tutorial() && !self.instance_sim).then_some(self.settings.layer),
            level: self.settings.level.folder,
            cell: cell
                .and_then(|cells| cells.owners.grid().cell_of(at.x, at.y))
                .map(|cell| (cell.column, cell.row)),
            cell_owner: cell.and_then(|cells| {
                let owner = cells.owners.owner_at(at)?;
                cells
                    .sims
                    .get(usize::from(owner))
                    .map(|slot| slot.id.to_string())
            }),
            gateway: watcher.connection.gateway.to_string(),
            uptime_ms: now_ms,
            tick: self.live_stats.ticks.summary(now_ms),
            players_here: self.players(),
            mobs_awake: mobs_total - asleep,
            mobs_total,
            ghost_players,
            ghost_mobs,
            paths,
            view_players: view_players + view_ghosts,
            view_mobs,
            window_ms,
            sent_bytes: watcher.sent_bytes,
            received_bytes: watcher.received_bytes,
            bundles: player.bundles_sent.saturating_sub(watcher.bundles_from),
            handoffs: player.handoffs,
            draws: player.interest.max_visible(),
        };
        watcher.from_ms = now_ms;
        watcher.sent_bytes = 0;
        watcher.received_bytes = 0;
        watcher.bundles_from = player.bundles_sent;
        watcher.paths_from = path_load.map(|(asked, _)| asked);
        Some(view)
    }
}

#[cfg(test)]
mod tests {
    use nw_messages::FacetHeader;
    use nw_messages::social::chat::SEND_CHAT_MESSAGE_TYPE_INDEX;
    use nw_messages::social::{ChatCall, ChatChannel};

    use super::super::gm_chat::tests::answers;
    use super::*;
    use crate::world::tests::{NOW, SERVER_TIME, admit_at, connection, world_with_spawns};

    const GM: u64 = 41;
    const PLAYER: u64 = 42;
    const TICK_MS: u64 = 33;

    fn world(open_to_everyone: bool) -> SimWorld {
        let mut world = world_with_spawns(Vec::new());
        world.settings.stats_for_everyone = open_to_everyone;
        let gm = nw_bus::Admit {
            game_master: true,
            ..admit_at(GM, 0.0, true)
        };
        world.admit(&gm, NOW, SERVER_TIME).expect("gm");
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("player");
        world.take_messages();
        world
    }

    fn chat(world: &mut SimWorld, number: u64, line: &str) -> Option<super::super::gm_chat::GmChat> {
        let body = ChatCall::Send {
            channel: ChatChannel::Area.wire(),
            body: line.to_owned(),
            recipient_name: String::new(),
            links: Vec::new(),
        }
        .encode(FacetHeader {
            target: 0,
            entity: 0,
        })
        .expect("line");
        world.gm_chat(&connection(number), SEND_CHAT_MESSAGE_TYPE_INDEX, &body, NOW)
    }

    /// Ticks of `took_ms` from `from_ms` to `to_ms`, one every [`TICK_MS`].
    fn ticks(world: &mut SimWorld, from_ms: u64, to_ms: u64, took_ms: u64) {
        let parts = TickParts {
            gameplay: took_ms as f64 / 2_000.0,
            ..TickParts::default()
        };
        for at in (from_ms..to_ms).step_by(TICK_MS as usize) {
            world.note_tick(at, 0, Duration::from_millis(took_ms), &parts);
        }
    }

    fn texts(world: &mut SimWorld, number: u64) -> Vec<String> {
        answers(world, number)
            .into_iter()
            .map(|line| line.body)
            .collect()
    }

    #[test]
    fn stats_reads_once_on_off_and_seconds() {
        assert_eq!(read(&[]), Some(StatsCommand::Once));
        assert_eq!(
            read(&["ON"]),
            Some(StatsCommand::Every {
                seconds: DEFAULT_EVERY_S
            })
        );
        assert_eq!(read(&["off"]), Some(StatsCommand::Off));
        assert_eq!(read(&["5"]), Some(StatsCommand::Every { seconds: 5 }));
        assert_eq!(read(&["1"]), Some(StatsCommand::Every { seconds: 1 }));
        assert_eq!(read(&["0"]), None, "below the shortest refresh");
        assert_eq!(read(&["61"]), None, "above the longest refresh");
        assert_eq!(read(&["fast"]), None);
        assert_eq!(read(&["on", "5"]), None);
    }

    #[test]
    fn staff_may_ask_and_everyone_only_when_opened() {
        assert!(may_ask(true, false));
        assert!(may_ask(true, true));
        assert!(!may_ask(false, false));
        assert!(may_ask(false, true));
    }

    #[test]
    fn a_player_without_the_rank_gets_no_stats_unless_the_config_opens_them() {
        let mut closed = world(false);
        assert_eq!(chat(&mut closed, PLAYER, "!stats"), None, "plain chat");
        ticks(&mut closed, NOW, NOW + 2_000, 5);
        assert!(texts(&mut closed, PLAYER).is_empty());

        let mut open = world(true);
        assert!(chat(&mut open, PLAYER, "!stats").is_some());
        ticks(&mut open, NOW, NOW + 2_000, 5);
        let lines = texts(&mut open, PLAYER);
        assert!(lines[0].starts_with("Stats: "), "{lines:?}");
    }

    #[test]
    fn stats_prints_one_block_after_a_second() {
        let mut world = world(false);
        assert!(chat(&mut world, GM, "!stats").is_some());
        assert!(texts(&mut world, GM).is_empty(), "no answer before the counting");
        world.note_sent(&connection(GM), &[vec![0; 1_000], vec![0; 250]]);
        world.note_received(&connection(GM), 125);
        world.note_sent(&connection(PLAYER), &[vec![0; 9_999]]);
        ticks(&mut world, NOW, NOW + ONCE_WAIT_MS - 1, 4);
        assert!(texts(&mut world, GM).is_empty(), "not due yet");
        ticks(&mut world, NOW + ONCE_WAIT_MS, NOW + 3_000, 4);
        let lines = texts(&mut world, GM);
        assert_eq!(lines.len(), 7, "{lines:?}");
        assert!(lines[2].starts_with("Tick: 3"), "{lines:?}");
        assert!(lines[2].contains("mean 4.0 ms"), "{lines:?}");
        assert!(lines[3].contains("gameplay 2.00"), "{lines:?}");
        assert!(lines[4].contains("2 players on this sim"), "{lines:?}");
        assert!(lines[5].contains("to you 10 kbit/s, from you 1 kbit/s"), "{lines:?}");
        ticks(&mut world, NOW + 3_000, NOW + 6_000, 4);
        assert!(texts(&mut world, GM).is_empty(), "printed once");
    }

    #[test]
    fn stats_on_refreshes_until_off() {
        let mut world = world(false);
        assert!(chat(&mut world, GM, "!stats 1").is_some());
        assert_eq!(texts(&mut world, GM), vec![stats_on(1)]);
        ticks(&mut world, NOW, NOW + 3_010, 4);
        let lines = texts(&mut world, GM);
        assert_eq!(lines.len(), 3, "one line a second: {lines:?}");
        assert!(lines.iter().all(|line| line.starts_with("Stats ")));
        assert!(chat(&mut world, GM, "!stats off").is_some());
        assert_eq!(texts(&mut world, GM), vec![STATS_OFF.to_owned()]);
        ticks(&mut world, NOW + 3_010, NOW + 6_000, 4);
        assert!(texts(&mut world, GM).is_empty(), "stopped");
    }

    #[test]
    fn the_refresh_stops_when_the_player_leaves() {
        let mut world = world(false);
        assert!(chat(&mut world, GM, "!stats on").is_some());
        world.take_messages();
        assert!(world.leave(&connection(GM)).is_some());
        ticks(&mut world, NOW, NOW + 5_000, 4);
        assert!(world.live_stats.watchers.is_empty());
        world.note_sent(&connection(GM), &[vec![0; 10]]);
    }

    #[test]
    fn late_ticks_and_the_tick_times_count_over_their_windows() {
        let mut ring = TickRing::default();
        let parts = [0; PARTS];
        // 1 min ago: one tick 3 late; the last 10 s: 300 ticks of 2 ms, four of them 20 ms.
        ring.push(TickSample {
            at_ms: 1_000,
            took_us: 50_000,
            missed: 3,
            parts_us: parts,
        });
        for index in 0..300_u64 {
            ring.push(TickSample {
                at_ms: 50_000 + index * TICK_MS,
                took_us: if index % 75 == 0 { 20_000 } else { 2_000 },
                missed: 0,
                parts_us: parts,
            });
        }
        let now = 50_000 + 299 * TICK_MS;
        let summary = ring.summary(now);
        assert_eq!(summary.late_short_pct, 0.0);
        assert!((summary.late_long_pct - 3.0 * 100.0 / 304.0).abs() < 1e-9);
        assert_eq!(summary.max_ms, 20.0);
        assert_eq!(summary.p99_ms, 20.0);
        assert!((summary.mean_ms - 2.24).abs() < 1e-9, "{summary:?}");
        assert!((29.0..=31.0).contains(&summary.hz), "{summary:?}");
    }

    #[test]
    fn the_ring_keeps_one_minute() {
        let mut ring = TickRing::default();
        for index in 0..(KEPT_TICKS as u64 + 10) {
            ring.push(TickSample {
                at_ms: index,
                ..TickSample::default()
            });
        }
        assert_eq!(ring.len, KEPT_TICKS);
        assert_eq!(ring.within(u64::MAX / 2, u64::MAX).count(), KEPT_TICKS);
        assert_eq!(ring.within(KEPT_TICKS as u64 + 9, 5).count(), 5);
    }

    #[test]
    fn part_names_follow_the_tick_order() {
        let labels = TickParts::default().labelled().map(|(name, _)| name);
        assert_eq!(labels, PART_NAMES);
    }

    #[test]
    fn uptime_reads_short() {
        assert_eq!(uptime(12_400), "12s");
        assert_eq!(uptime(245_000), "4m05s");
        assert_eq!(uptime(11_520_000), "3h12m");
    }

    #[test]
    fn a_view_formats_as_a_block_and_a_line() {
        let view = StatsView {
            sim: "sim-ow-2".to_owned(),
            layer: Some(1),
            level: "newworld_vitaeeterna",
            cell: Some((14, 22)),
            cell_owner: Some("sim-ow-2".to_owned()),
            gateway: "rep-1".to_owned(),
            uptime_ms: 11_520_000,
            tick: TickSummary {
                hz: 30.0,
                mean_ms: 4.12,
                p99_ms: 9.8,
                max_ms: 14.0,
                late_short_pct: 0.0,
                late_long_pct: 0.3,
                busy_pct: 12.4,
                parts_ms: [0.1, 1.9, 1.2, 0.2, 0.7],
            },
            players_here: 41,
            mobs_awake: 812,
            mobs_total: 5_230,
            ghost_players: 6,
            ghost_mobs: 64,
            paths: Some(PathLoad {
                per_s: 42.0,
                waiting: 3,
            }),
            view_players: 12,
            view_mobs: 34,
            window_ms: 2_000,
            sent_bytes: 78_000,
            received_bytes: 4_500,
            bundles: 60,
            handoffs: 2,
            draws: 500,
        };
        let lines = view.full_lines();
        assert_eq!(
            lines[1],
            "Where: sim sim-ow-2, layer 1, level newworld_vitaeeterna, cell 14,22 (this sim), gateway rep-1"
        );
        assert_eq!(
            lines[2],
            "Tick: 30.0 Hz, mean 4.1 ms, p99 9.8 ms, max 14.0 ms (10 s); late 0.0% (10 s), 0.3% (1 min); tick busy 12%"
        );
        assert_eq!(
            lines[3],
            "Tick parts, mean ms: ghosts 0.10, mobs 1.90, gameplay 1.20, cards 0.20, bundles 0.70"
        );
        assert_eq!(
            lines[4],
            "Load: 41 players on this sim (layer and world totals: not known here); mobs 812 awake of 5230; ghosts 6 players, 64 mobs; paths 42/s, 3 waiting"
        );
        assert_eq!(
            lines[5],
            "You: in view 12 players, 34 mobs; to you 312 kbit/s, from you 18 kbit/s (payload); 30 bundles/s; 2 handoffs; client draws up to 500 players"
        );
        assert_eq!(
            view.short_line(),
            "Stats 30.0 Hz | tick 4.1/9.8 ms p99 | late 0.0% | 41 pl, mobs 812/5230 | view 12 pl 34 mobs | you 312/18 kbit/s | paths 42/s, 3 waiting"
        );
        let elsewhere = StatsView {
            cell_owner: Some("sim-ow-3".to_owned()),
            layer: None,
            paths: None,
            ..view
        };
        assert!(elsewhere.full_lines()[1].contains("layer none (instance)"));
        assert!(elsewhere.full_lines()[1].contains("cell 14,22 of sim-ow-3"));
        assert!(elsewhere.short_line().ends_with("paths in the tick"));
    }
}
