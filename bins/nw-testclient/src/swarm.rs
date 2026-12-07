// SPDX-License-Identifier: AGPL-3.0-or-later
//! `nw-testclient swarm` (M5 spec section 11): many bots log in, walk from where they appear to
//! their own lane and then back and forth across the start line, which the operator puts on a
//! `sim` border. Each bot follows the ground of the world file. The checks read what each bot saw
//! of itself, and the handoffs, refused moves and tick times from the metrics of every sim. With
//! `block_toggle`, each bot also changes its block that often, and every bot times how fast it sees
//! the others' changes ([`crate::sync`]): the action-to-visible delay of the player replication.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_messages::FrameKey;
use nw_messages::WorldPosition;
use nw_reflect::REGISTRATION_STATUS_AUTHORIZED;
use nw_sim_core::{Ground, Position};
use reqwest::Client;
use sim::mob_ai::floor_line;

use crate::crossing_state::CrossingCheck;
use crate::fleet::{
    BOTS_CONNECTED, BOTS_REGISTERED, BUNDLES_STEADY, BundleClock, FleetBot, FleetRun,
    FleetSettings, NewBot, NewClient, error_kinds, p99, ratio, run_fleet,
};
use crate::hunt::{Life, LifeStep, send_input, send_respawn};
use crate::pair::Check;
use crate::play::say_in_area;
use crate::record_walk::{InputDevice, Mover, WalkGround};
use crate::rep::{RepClient, RepError};
use crate::route::{Route, RouteError};
use crate::spread::SpreadTrip;
use crate::sync::{SampleKind, SyncProbe, SyncTrack, quantile};
use crate::udp::RepOutcome;
use crate::view::SyncView;
use tokio::sync::watch;

/// Check: every bot crossed the start line at least `min_crossings` times.
pub const BOTS_CROSSED: &str = "every bot crossed the sim border often enough";
/// Check: every bot kept its health, its running quest steps and its group over each sim
/// crossing ([`crate::crossing_state`]).
pub const BOTS_KEPT_STATE: &str =
    "every bot kept its health, quest steps and group over each crossing";
/// Check: every own position of every bot was on its route.
pub const BOTS_ON_ROUTE: &str = "every bot stayed on its route";
/// Check: enough handoffs, and none refused or late.
pub const HANDOFFS_DONE: &str = "enough handoffs and none failed";
/// Check: 99 % of the handoffs took at most one tick.
pub const HANDOFFS_FAST: &str = "handoff p99 within one tick";
/// Check: every bot got at least [`MIN_BUNDLE_SHARE`] of its bundles.
pub const BUNDLES_ARRIVED: &str = "every bot got 99 % of its bundles";
/// Share of the own bundles (one per tick) that must arrive (M5 load spec section 7.3).
pub const MIN_BUNDLE_SHARE: f64 = 0.99;
/// Check: 99 % of the others' block changes were seen within `max_sync_latency`.
pub const SYNC_FAST: &str = "action-to-visible p99 within its limit";
/// The quantiles the summary gives of the action-to-visible delays.
const MEDIAN: f64 = 0.5;
const P99: f64 = 0.99;

/// What the swarm needs besides the clients and the ground.
#[derive(Debug, Clone, PartialEq)]
pub struct SwarmSettings {
    /// The bots and how they log in.
    pub fleet: FleetSettings,
    /// Lanes are spread this far north and south of the start, in metres.
    pub lane_spread_m: f32,
    /// Bots walk this far east and west of the start line, in metres.
    pub swing_m: f32,
    /// Walking speed, in metres per second.
    pub speed_mps: f32,
    /// Fewest crossings of the start line per bot.
    pub min_crossings: u32,
    /// Longest gap between two own bundles.
    pub max_bundle_gap: Duration,
    /// Largest distance of an own position from the route, in metres.
    pub path_tolerance_m: f32,
    /// The director's start positions, east and north, in metres; their x are sim borders.
    pub starts: Vec<[f32; 2]>,
    /// Each bot changes its block this often, and the action-to-visible delays are measured.
    pub block_toggle: Option<Duration>,
    /// The longest p99 action-to-visible delay.
    pub max_sync_latency: Duration,
    /// Undying (T353): bot `n` asks for start `n` modulo the count with `!tp`
    /// ([`crate::spread`]); off: each bot walks from the start nearest where it appears.
    pub spread: bool,
    /// Undying (T359): each bot sends [`GOD_LINE`] once it is in the world and after each
    /// respawn (its account needs the game master rank).
    pub god: bool,
    /// Undying (T389): the bots ask the way search around solids (`[swarm] way_search`).
    pub way_search: bool,
}

/// Undying (T359): the GM chat line that keeps a bot from dying.
pub const GOD_LINE: &str = "!god on";
/// Undying (T359): time from a bot's death to its respawn request, as the hunt's default.
pub const RESPAWN_WAIT: Duration = Duration::from_millis(2500);

/// Undying (T359): what a swarm bot does about its life on one tick ([`SwarmLife::turn`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LifeTurn {
    /// It sends [`GOD_LINE`] now.
    pub god: bool,
    /// It sends a respawn request now.
    pub respawn: bool,
    /// It lives and may walk.
    pub walk: bool,
    /// Its route starts again where the server placed it.
    pub restart: bool,
}

/// Undying (T359): the life of a swarm bot ([`Life`], shared with the hunt) and its `!god on`.
#[derive(Debug, Clone, PartialEq)]
pub struct SwarmLife {
    life: Life,
    god: bool,
    god_due: bool,
    /// The server placed it while it was dead: its route starts again there.
    restart_due: bool,
}

impl SwarmLife {
    /// A bot that sends `!god on` with `god`.
    pub fn new(god: bool) -> Self {
        Self {
            life: Life::default(),
            god,
            god_due: god,
            restart_due: false,
        }
    }

    /// One tick `since` the registration: `in_world` once it knows its own number and place,
    /// `placed` when the server sent an own place after an earlier one, `dead` what its own
    /// vitals say, `deaths` its 4299 count.
    pub fn turn(
        &mut self,
        in_world: bool,
        placed: bool,
        dead: bool,
        deaths: u64,
        since: Duration,
    ) -> LifeTurn {
        self.life.saw_own_life(dead, since);
        let step = self.life.step(placed, deaths, since, RESPAWN_WAIT);
        if placed && !self.life.alive() {
            self.restart_due = true;
        }
        if step == LifeStep::LivedAgain {
            self.restart_due = true;
            self.god_due = self.god;
        }
        let god = self.god_due && in_world;
        if god {
            self.god_due = false;
        }
        let walk = self.life.alive();
        let restart = walk && std::mem::take(&mut self.restart_due);
        LifeTurn {
            god,
            respawn: step == LifeStep::Respawn,
            walk,
            restart,
        }
    }

    /// Its life so far.
    pub const fn life(&self) -> &Life {
        &self.life
    }
}

/// Undying (T353): the lowest, the median and the highest of `values`; `None` when empty.
pub fn low_median_high<T: Copy>(
    mut values: Vec<T>,
    order: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Option<(T, T, T)> {
    values.sort_by(&order);
    let (first, last) = (values.first()?, values.last()?);
    Some((*first, values[values.len() / 2], *last))
}

/// What one bot saw.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BotReport {
    /// Registration status 0.
    pub registered: bool,
    /// The server closed the connection.
    pub closed: bool,
    /// Crossings of the start line.
    pub crossings: u32,
    /// Undying (T382): it reached its lane.
    pub on_lane: bool,
    /// Longest gap between two own bundles.
    pub max_gap: Duration,
    /// Largest distance of an own position from the route, in metres.
    pub worst_off_route_m: f32,
    /// Own bundles that arrived.
    pub bundles_received: u64,
    /// Own bundles that the ticks from the first one to the end of the run hold.
    pub bundles_expected: u64,
    /// The delays from another bot's block change to its sight in this bot's bundles.
    pub sync_delays: Vec<Duration>,
    /// Undying: the same delays with their kinds ([`SampleKind`]).
    pub sync_kinds: Vec<(SampleKind, Duration)>,
    /// Undying: the sight gaps before the samples of entities seen again.
    pub sight_gaps: Vec<Duration>,
    /// Undying: sights of a block state the other bot did not set last, and those within 1 s
    /// after its crossing.
    pub wrong_states: (usize, usize),
    /// The crossings whose own state the bot compared ([`crate::crossing_state`]).
    pub crossings_checked: u32,
    /// The differences of its own state over its crossings, in words.
    pub state_changes: Vec<String>,
    /// Undying (T359): it was dead at some time (at login or later).
    pub was_dead: bool,
    /// Undying (T359): respawn requests it sent.
    pub respawn_requests: u64,
    /// Undying (T359): respawns seen to work.
    pub lived_again: u64,
    /// Why the bot could not run, if it could not.
    pub error: Option<String>,
}

/// Every bot and the sim totals of the run.
pub type SwarmReport = FleetRun<BotReport>;

impl SwarmReport {
    /// Every check, in order (M5 spec section 11.3).
    pub fn checks(&self, settings: &SwarmSettings) -> Vec<Check> {
        let all =
            |rule: &dyn Fn(&BotReport) -> bool| !self.bots.is_empty() && self.bots.iter().all(rule);
        let wanted = settings.fleet.bots as f64 * f64::from(settings.min_crossings);
        let mut checks = vec![
            Check {
                name: BOTS_REGISTERED,
                passed: self.bots.len() == settings.fleet.bots && all(&|bot| bot.registered),
            },
            Check {
                name: BOTS_CROSSED,
                passed: all(&|bot| bot.crossings >= settings.min_crossings),
            },
            Check {
                name: BOTS_KEPT_STATE,
                passed: all(&|bot| bot.state_changes.is_empty()),
            },
            Check {
                name: BOTS_ON_ROUTE,
                passed: all(&|bot| bot.worst_off_route_m <= settings.path_tolerance_m),
            },
            Check {
                name: BOTS_CONNECTED,
                passed: all(&|bot| !bot.closed),
            },
            Check {
                name: BUNDLES_STEADY,
                passed: all(&|bot| bot.max_gap <= settings.max_bundle_gap),
            },
            Check {
                name: HANDOFFS_DONE,
                passed: self.sims.moved >= wanted && self.sims.failed == 0.0,
            },
            Check {
                name: HANDOFFS_FAST,
                passed: p99(self.sims.handoffs_within_tick, self.sims.handoffs),
            },
            Check {
                name: BUNDLES_ARRIVED,
                passed: all(&|bot| {
                    bot.bundles_expected > 0
                        && bot.bundles_received as f64
                            >= bot.bundles_expected as f64 * MIN_BUNDLE_SHARE
                }),
            },
        ];
        if settings.block_toggle.is_some() {
            checks.push(Check {
                name: SYNC_FAST,
                passed: quantile(&self.sync_delays(), P99)
                    .is_some_and(|p99| p99 <= settings.max_sync_latency),
            });
        }
        checks.extend(
            self.sims
                .checks(self.unread_metrics, &settings.fleet.metrics_urls),
        );
        checks
    }

    /// Every action-to-visible delay of every bot.
    fn sync_delays(&self) -> Vec<Duration> {
        self.bots
            .iter()
            .flat_map(|bot| bot.sync_delays.iter().copied())
            .collect()
    }

    /// Whether every check passed.
    pub fn passed(&self, settings: &SwarmSettings) -> bool {
        self.checks(settings).iter().all(|check| check.passed)
    }

    /// How many bots stopped with each error, by error text.
    pub fn error_kinds(&self) -> std::collections::BTreeMap<&str, usize> {
        error_kinds(self.bots.iter().filter_map(|bot| bot.error.as_deref()))
    }

    /// Undying (T353): the numbers of every bot that started, low, median and high: its
    /// longest bundle gap, its bundle share and its crossings.
    pub fn per_bot(&self) -> String {
        let started: Vec<&BotReport> = self.bots.iter().filter(|bot| bot.error.is_none()).collect();
        let gaps = low_median_high(
            started.iter().map(|bot| bot.max_gap.as_millis()).collect(),
            Ord::cmp,
        );
        let shares = low_median_high(
            started
                .iter()
                .map(|bot| ratio(bot.bundles_received as f64, bot.bundles_expected as f64))
                .collect(),
            f64::total_cmp,
        );
        let crossings =
            low_median_high(started.iter().map(|bot| bot.crossings).collect(), Ord::cmp);
        match (gaps, shares, crossings) {
            (Some(gaps), Some(shares), Some(crossings)) => format!(
                "per bot ({} started), low / median / high: bundle gap {} / {} / {} ms, \
                 bundles {:.4} / {:.4} / {:.4}, crossings {} / {} / {}",
                started.len(),
                gaps.0,
                gaps.1,
                gaps.2,
                shares.0,
                shares.1,
                shares.2,
                crossings.0,
                crossings.1,
                crossings.2,
            ),
            _ => "per bot: no bot started".to_owned(),
        }
    }

    /// Undying: the action-to-visible delays by kind ([`SampleKind`]): count, p50, p99 and
    /// how many took over 500 ms; then the sight gaps before the samples seen again.
    pub fn sync_kinds(&self) -> String {
        let millis = |samples: &[Duration], share| {
            quantile(samples, share).unwrap_or_default().as_millis()
        };
        let mut parts = Vec::new();
        for kind in SampleKind::ALL {
            let delays: Vec<Duration> = self
                .bots
                .iter()
                .flat_map(|bot| bot.sync_kinds.iter())
                .filter(|(of, _)| *of == kind)
                .map(|(_, delay)| *delay)
                .collect();
            let slow = delays
                .iter()
                .filter(|delay| **delay > Duration::from_millis(500))
                .count();
            parts.push(format!(
                "{} {} (p50 {} p99 {} ms, over 500 ms {slow})",
                kind.label(),
                delays.len(),
                millis(&delays, MEDIAN),
                millis(&delays, P99),
            ));
        }
        let gaps: Vec<Duration> = self
            .bots
            .iter()
            .flat_map(|bot| bot.sight_gaps.iter().copied())
            .collect();
        let wrong: usize = self.bots.iter().map(|bot| bot.wrong_states.0).sum();
        let wrong_near: usize = self.bots.iter().map(|bot| bot.wrong_states.1).sum();
        format!(
            "action-to-visible by kind: {}; sight gaps before seen again p50 {} p99 {} ms; \
             block states the other bot did not set {wrong} ({wrong_near} within 1 s after its \
             crossing)",
            parts.join(", "),
            millis(&gaps, MEDIAN),
            millis(&gaps, P99),
        )
    }

    /// One line of numbers for the operator.
    pub fn summary(&self) -> String {
        let worst_gap = self.bots.iter().map(|bot| bot.max_gap).max();
        let worst_share = self
            .bots
            .iter()
            .map(|bot| ratio(bot.bundles_received as f64, bot.bundles_expected as f64))
            .fold(1.0, f64::min);
        let fewest = self.bots.iter().map(|bot| bot.crossings).min();
        let errors = self.bots.iter().filter(|bot| bot.error.is_some()).count();
        let checked: u32 = self.bots.iter().map(|bot| bot.crossings_checked).sum();
        let changes: Vec<&str> = self
            .bots
            .iter()
            .flat_map(|bot| bot.state_changes.iter().map(String::as_str))
            .collect();
        let delays = self.sync_delays();
        let millis = |share| quantile(&delays, share).unwrap_or_default().as_millis();
        // Undying (T359): the bots that died, their requests and their respawns.
        let was_dead = self.bots.iter().filter(|bot| bot.was_dead).count();
        let requests: u64 = self.bots.iter().map(|bot| bot.respawn_requests).sum();
        let lived_again: u64 = self.bots.iter().map(|bot| bot.lived_again).sum();
        // Undying (T382): the bots that reached their lane.
        let on_lane = self.bots.iter().filter(|bot| bot.on_lane).count();
        format!(
            "bots {}, failed to start {errors}, on their lane {on_lane}, fewest crossings {}, \
             worst bundle gap {} ms, \
             fewest bundles {worst_share:.4}, handoffs {} (failed {}), within one tick: handoffs \
             {:.4}, ticks {:.4}, action-to-visible p50 {} ms p99 {} ms ({} samples), \
             crossings state-checked {checked}, state changes {} {:?}, bots dead at some time \
             {was_dead}, respawn requests {requests}, lived again {lived_again}",
            self.bots.len(),
            fewest.unwrap_or_default(),
            worst_gap.unwrap_or_default().as_millis(),
            self.sims.moved,
            self.sims.failed,
            ratio(self.sims.handoffs_within_tick, self.sims.handoffs),
            ratio(self.sims.ticks_within_tick, self.sims.ticks),
            millis(MEDIAN),
            millis(P99),
            delays.len(),
            changes.len(),
            changes,
        )
    }
}

/// The lane of bot `n` of `bots`: metres north of the start, spread evenly over
/// `lane_spread_m` either side of it.
pub fn lane_of(n: usize, bots: usize, lane_spread_m: f32) -> f32 {
    if bots > 1 {
        -lane_spread_m + 2.0 * lane_spread_m * n as f32 / (bots - 1) as f32
    } else {
        0.0
    }
}

/// Undying (T382): the lanes of the start line at `start` that a body can walk over `ground`,
/// metres north of the start: one each [`LANE_STEP_M`] across `lane_spread_m` either side,
/// where the floor joins the lane's ends `swing_m` west and east both ways (no wall, no climb,
/// no step off an edge). The test border of run 1202-192251 lies on a hillside: 13 of the 65
/// lanes 5 m apart within 160 m of the start had such a floor.
pub fn walkable_lanes(
    ground: &dyn Ground,
    start: [f32; 2],
    lane_spread_m: f32,
    swing_m: f32,
) -> Vec<f32> {
    let place = |east: f32, north: f32| {
        let (x, y) = (start[0] + east, start[1] + north);
        ground.height_at(x, y).map(|z| Position { x, y, z })
    };
    let steps = (lane_spread_m / LANE_STEP_M).floor() as i32;
    (-steps..=steps)
        .map(|step| step as f32 * LANE_STEP_M)
        .filter(
            |&north| match (place(-swing_m, north), place(swing_m, north)) {
                (Some(west), Some(east)) => {
                    floor_line(ground, west, east, None).is_some()
                        && floor_line(ground, east, west, None).is_some()
                }
                _ => false,
            },
        )
        .collect()
}

/// Undying (T382): the lane of bot `n` of `bots` among the walkable `lanes`, spread evenly over
/// them; [`lane_of`] when none is walkable.
pub fn pick_lane(lanes: &[f32], n: usize, bots: usize, lane_spread_m: f32) -> f32 {
    match lanes.len() {
        0 => lane_of(n, bots, lane_spread_m),
        count if bots > 1 => lanes[n.min(bots - 1) * (count - 1) / (bots - 1)],
        count => lanes[count / 2],
    }
}

/// The start of `starts` nearest to `position`.
pub fn nearest_start(starts: &[[f32; 2]], position: WorldPosition) -> Option<[f32; 2]> {
    let distance = |start: &[f32; 2]| (start[0] - position.x).hypot(start[1] - position.y);
    starts
        .iter()
        .copied()
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
}

/// The numbers one bot collects from its own positions, against the start.
#[derive(Debug, Clone, PartialEq)]
pub struct BotTrack {
    start: [f32; 2],
    east_of_start: Option<bool>,
    clock: BundleClock,
    crossings: u32,
    worst_off_route_m: f32,
}

impl BotTrack {
    /// A bot that saw nothing yet; crossings count against the x of `start`.
    pub const fn new(start: [f32; 2]) -> Self {
        Self {
            start,
            east_of_start: None,
            clock: BundleClock::new(),
            crossings: 0,
            worst_off_route_m: 0.0,
        }
    }

    /// New own positions that arrived `since` the registration: the bundles and the places.
    pub fn saw(&mut self, route: &Route, positions: &[WorldPosition], since: Duration) {
        self.saw_bundles(positions.len(), since);
        for position in positions {
            self.stood_at(Some(route), [position.x, position.y]);
        }
    }

    /// `count` own bundles arrived `since` the registration.
    pub fn saw_bundles(&mut self, count: usize, since: Duration) {
        self.clock.saw(count, since);
    }

    /// The bot stood at `at` (east, north): its distance off `route` and its crossings of the
    /// start line. Undying (T382): `None` on its way to its lane, which goes round what stands
    /// on it.
    pub fn stood_at(&mut self, route: Option<&Route>, at: [f32; 2]) {
        let offset = [at[0] - self.start[0], at[1] - self.start[1]];
        if let Some(route) = route {
            self.worst_off_route_m = self.worst_off_route_m.max(route.distance_to(offset));
        }
        let east = at[0] > self.start[0];
        if self.east_of_start.is_some_and(|before| before != east) {
            self.crossings += 1;
        }
        self.east_of_start = Some(east);
    }

    /// Undying (T359): the server put the bot elsewhere (a respawn): that jump is no crossing.
    pub const fn placed(&mut self) {
        self.east_of_start = None;
    }

    /// When the own bundles came.
    pub const fn clock(&self) -> &BundleClock {
        &self.clock
    }
}

/// One bot during its run. Its route and its start line come from where it first sees itself.
struct Bot {
    settings: Arc<SwarmSettings>,
    n: usize,
    ground: Arc<dyn Ground + Send + Sync>,
    /// Its own body: every input record ([`Mover`]). The server sends no own place for the
    /// bot's own moves, so its crossings are its body's.
    mover: Mover,
    view: SyncView,
    walk: Option<Walk>,
    /// The block changes of every bot of the run.
    probe: Arc<SyncProbe>,
    /// What it saw of the others' blocks.
    sync: SyncTrack,
    /// It holds block, and when it changes it next.
    blocking: bool,
    next_toggle: Option<Duration>,
    /// Its own state over its crossings.
    state: CrossingCheck,
    /// Undying (T353): when every bundle came, with the own place or not.
    clock: BundleClock,
    /// Undying (T353): the last own place the server sent.
    last_own: Option<WorldPosition>,
    /// Undying (T353): its way to its start point ([`crate::spread`]).
    spread: SpreadTrip,
    /// Undying (T359): its life: a dead bot asks to respawn; and its `!god on`.
    life: SwarmLife,
}

impl Bot {
    /// The walk of a bot that first sees itself at `first` at `since`: its route from the start
    /// nearest to it; `None` with no start.
    fn first_walk(&self, first: WorldPosition) -> Result<Option<Walk>, RouteError> {
        let settings = &*self.settings;
        let Some(start) = nearest_start(&settings.starts, first) else {
            return Ok(None);
        };
        let lanes = walkable_lanes(
            &*self.ground,
            start,
            settings.lane_spread_m,
            settings.swing_m,
        );
        let lane = pick_lane(&lanes, self.n, settings.fleet.bots, settings.lane_spread_m);
        Walk::new(settings, lane, start, first).map(Some)
    }

    /// Whether it holds block at `since`: the state changes once per `block_toggle`, from a time
    /// spread by the bot's number, and the change goes on the probe.
    fn block_at(&mut self, since: Duration) -> bool {
        let Some(period) = self.settings.block_toggle else {
            return false;
        };
        let due = *self.next_toggle.get_or_insert_with(|| {
            since + period.mul_f64(self.n as f64 / self.settings.fleet.bots.max(1) as f64)
        });
        if since >= due
            && let Some(own) = self.view.own_number()
        {
            self.blocking = !self.blocking;
            self.next_toggle = Some(due + period);
            self.probe.changed(own, self.blocking, Instant::now());
        }
        self.blocking
    }
}

/// The walk of a bot that has seen itself. Undying (T382): to the west end of its lane, then
/// from end to end. Each goal stays until the bot stands there: a goal that ran on a timetable
/// left the walker behind on slopes, where it saw no progress and took detours (run
/// 1202-192251: 79 of 80 bots never reached the line; offline over the same ground, 6 of 10).
struct Walk {
    /// Its lane, from its west end to its east end, east and north of the start.
    lane: Route,
    start: [f32; 2],
    track: BotTrack,
    height: f32,
    /// It stood at its lane's west end once.
    on_lane: bool,
    /// On its lane, it walks to the east end, else to the west end.
    east: bool,
}

impl Walk {
    /// The walk on lane `north` (metres north of `start`) of a bot first seen at `at`.
    fn new(
        settings: &SwarmSettings,
        north: f32,
        start: [f32; 2],
        at: WorldPosition,
    ) -> Result<Self, RouteError> {
        let swing = settings.swing_m;
        Ok(Self {
            lane: Route::new(vec![[-swing, north], [swing, north]], settings.speed_mps)?,
            start,
            track: BotTrack::new(start),
            height: at.z(),
            on_lane: false,
            east: true,
        })
    }

    /// The place it walks to (east and north of the start) with its body at `body`: its lane's
    /// west end until it first stands there, then the other end each time it reaches one.
    fn goal(&mut self, body: [f32; 2]) -> [f32; 2] {
        let (west, east) = (self.lane.offset_at(Duration::ZERO), self.lane.end());
        let at = [body[0] - self.start[0], body[1] - self.start[1]];
        let goal = if self.on_lane && self.east {
            east
        } else {
            west
        };
        if (at[0] - goal[0]).hypot(at[1] - goal[1]) <= LANE_END_REACH_M {
            self.east = !self.on_lane || !self.east;
            self.on_lane = true;
        }
        if self.on_lane && self.east {
            east
        } else {
            west
        }
    }

    /// Undying (T359): the server put the bot at `at` (a respawn): it walks back to its lane,
    /// and the jump is no crossing.
    fn restart(&mut self, at: WorldPosition) {
        self.on_lane = false;
        self.height = at.z();
        self.track.placed();
    }
}

impl FleetBot for Bot {
    type Report = BotReport;

    fn tick(
        &mut self,
        client: &mut RepClient,
        outcome: &mut RepOutcome,
        since: Duration,
    ) -> Result<(), RepError> {
        let mut bundles = 0;
        // Undying (T359): a new own place after an earlier one: the server placed the bot.
        let mut placed = false;
        for received in outcome.messages.drain(..) {
            // A message that does not decode is not a position; the checks miss it.
            let Ok(read) = self.view.read(&received) else {
                continue;
            };
            // Undying (T353): every bundle counts; the own place comes only when the server
            // places the bot (its spawn, a correction), so counting those showed ~149 s gaps.
            if read.bundle {
                bundles += 1;
            }
            let now = Instant::now();
            for (entity, blocking) in read.blocks {
                self.sync.saw(&self.probe, entity, blocking, now);
            }
            for entity in read.present {
                self.sync.present(entity, now);
            }
            if let Some(position) = read.own_position {
                placed |= self.last_own.is_some();
                self.last_own = Some(position);
                self.mover.server_place(Position {
                    x: position.x,
                    y: position.y,
                    z: position.z(),
                });
            }
            for state in &read.own_states {
                self.state.apply(state);
            }
        }
        self.clock.saw(bundles, since);
        // Undying (T359): a dead bot cannot move: it waits, asks to respawn, and walks on from
        // where the server put it.
        let turn = self.life.turn(
            self.view.own_number().is_some() && self.last_own.is_some(),
            placed,
            self.view.own_dead(),
            self.view.deaths(),
            since,
        );
        if turn.god
            && let Some(own) = self.view.own_number()
        {
            say_in_area(client, own, GOD_LINE)?;
        }
        if turn.respawn {
            send_respawn(client)?;
        }
        if !turn.walk {
            self.state.tick(since);
            return Ok(());
        }
        if turn.restart
            && let Some(own) = self.last_own
        {
            self.mover.moved_to(Position {
                x: own.x,
                y: own.y,
                z: own.z(),
            });
            if let Some(walk) = &mut self.walk {
                walk.restart(own);
            }
        }
        if self.walk.is_none()
            && let Some(own) = self.last_own
            && self
                .spread
                .ready(client, self.view.own_number(), own, &*self.ground, since)?
        {
            self.walk = self.first_walk(own)?;
        }
        self.state.tick(since);
        if self.walk.is_none() {
            return Ok(());
        }
        let blocking = self.block_at(since);
        self.mover
            .hold(if blocking { &[FrameKey::Block] } else { &[] });
        let Some(walk) = &mut self.walk else {
            return Ok(());
        };
        if let Some(body) = self.mover.place() {
            let [east, north] = walk.goal([body.x, body.y]);
            let (x, y) = (walk.start[0] + east, walk.start[1] + north);
            let z = self.ground.height_at(x, y).unwrap_or(walk.height);
            self.mover.go_to(Position { x, y, z }, 0.0);
        }
        let Some(input) = self.mover.frame(since) else {
            return Ok(());
        };
        if let Some(body) = self.mover.place() {
            // Each place in order: the state before a crossing is the one held before it.
            let before = walk.track.crossings;
            let measured = walk.on_lane.then_some(&walk.lane);
            walk.track.stood_at(measured, [body.x, body.y]);
            if walk.track.crossings > before {
                self.state.crossed(walk.track.crossings, since);
                let now = Instant::now();
                self.sync.own_crossed(now);
                if let Some(own) = self.view.own_number() {
                    self.probe.crossed(own, now);
                }
            }
        }
        send_input(client, &input)
    }

    fn time_sync_due(&mut self) -> Option<u64> {
        self.view.time_sync_due()
    }

    fn report(self, outcome: &RepOutcome) -> BotReport {
        let on_lane = self.walk.as_ref().is_some_and(|walk| walk.on_lane);
        let track = self
            .walk
            .map_or_else(|| BotTrack::new(NO_START), |walk| walk.track);
        // Undying (T353): the bundles of the bot's whole run, not only those with its place.
        let (bundles_received, bundles_expected) = self.clock.bundles(outcome.held);
        let (crossings_checked, state_changes) = self.state.finish();
        BotReport {
            registered: outcome.status == Some(REGISTRATION_STATUS_AUTHORIZED),
            closed: outcome.closed_by_server,
            crossings: track.crossings,
            on_lane,
            max_gap: self.clock.max_gap(outcome.held),
            worst_off_route_m: track.worst_off_route_m,
            bundles_received,
            bundles_expected,
            sync_delays: self.sync.samples().to_vec(),
            sync_kinds: self.sync.kinds().to_vec(),
            sight_gaps: self.sync.gaps().to_vec(),
            wrong_states: self.sync.wrong_states(),
            crossings_checked,
            state_changes,
            was_dead: self.life.life().was_dead(),
            respawn_requests: self.life.life().requests(),
            lived_again: self.life.life().lived_again(),
            error: None,
        }
    }

    fn failed(error: String) -> BotReport {
        BotReport {
            error: Some(error),
            ..BotReport::default()
        }
    }
}

/// Runs every bot and reads the sim metrics before and after.
pub async fn run_swarm(
    http: &Client,
    settings: Arc<SwarmSettings>,
    ground: WalkGround,
    new_client: NewClient,
    stop: watch::Receiver<bool>,
    report: impl FnMut(String),
) -> SwarmReport {
    let fleet = Arc::new(settings.fleet.clone());
    let probe = Arc::new(SyncProbe::default());
    let new_bot: NewBot<Bot> = Arc::new(move |n| Bot {
        clock: BundleClock::new(),
        last_own: None,
        spread: SpreadTrip::new(&settings.starts, n, settings.spread),
        life: SwarmLife::new(settings.god),
        settings: Arc::clone(&settings),
        n,
        ground: Arc::clone(&ground.0),
        mover: Mover::new(InputDevice::Keys, (Arc::clone(&ground.0), ground.1))
            .with_way_search(settings.way_search),
        view: SyncView::default(),
        walk: None,
        probe: Arc::clone(&probe),
        sync: SyncTrack::default(),
        blocking: false,
        next_toggle: None,
        state: CrossingCheck::default(),
    });
    run_fleet(http, fleet, new_client, new_bot, stop, report).await
}

/// Undying (T382): the lanes a bot may walk lie this far apart, m.
pub const LANE_STEP_M: f32 = 2.0;
/// Undying (T382): a bot this near its lane's end stands there, m.
const LANE_END_REACH_M: f32 = 0.5;

/// The start of a bot that never saw itself: its report has no bundle and fails.
const NO_START: [f32; 2] = [0.0, 0.0];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::test_support::test_fleet;
    use crate::fleet::{METRICS_READ, NO_REFUSED_MOVES, SimTotals, TICKS_FAST};

    const BOTS: usize = 1000;
    const SPREAD_M: f32 = 150.0;
    const SWING_M: f32 = 20.0;
    const SPEED_MPS: f32 = 4.0;
    const DURATION: Duration = Duration::from_secs(120);
    const MIN_CROSSINGS: u32 = 4;
    const ORIGIN: f32 = 1000.0;
    const GROUND_HEIGHT: f32 = 37.5;
    const TICK: Duration = Duration::from_millis(33);
    const LONG_GAP: Duration = Duration::from_millis(400);
    const SYNC_LIMIT: Duration = Duration::from_millis(100);

    fn settings() -> SwarmSettings {
        SwarmSettings {
            fleet: test_fleet(DURATION),
            lane_spread_m: SPREAD_M,
            swing_m: SWING_M,
            speed_mps: SPEED_MPS,
            min_crossings: MIN_CROSSINGS,
            max_bundle_gap: Duration::from_millis(250),
            path_tolerance_m: 1.0,
            starts: vec![[ORIGIN, ORIGIN]],
            block_toggle: Some(Duration::from_secs(2)),
            max_sync_latency: SYNC_LIMIT,
            spread: false,
            god: false,
            way_search: true,
        }
    }

    /// Undying (T359): a bot that logs in dead waits, asks once, and walks once placed again.
    #[test]
    fn a_bot_that_logs_in_dead_asks_to_respawn_and_walks_after() {
        let mut life = SwarmLife::new(false);
        let dead = life.turn(true, false, true, 0, TICK);
        assert_eq!(dead, LifeTurn::default(), "dead: no walk, no request yet");
        let waiting = life.turn(true, false, true, 0, TICK + RESPAWN_WAIT / 2);
        assert!(!waiting.respawn && !waiting.walk);
        let asked = life.turn(true, false, true, 0, TICK + RESPAWN_WAIT);
        assert!(asked.respawn && !asked.walk && !asked.god);
        let still = life.turn(true, false, true, 0, TICK * 2 + RESPAWN_WAIT);
        assert!(!still.respawn && !still.walk, "one request until placed");
        let lived = life.turn(true, true, false, 0, TICK * 3 + RESPAWN_WAIT);
        assert!(lived.walk && lived.restart && !lived.respawn);
        let on = life.turn(true, false, false, 0, TICK * 4 + RESPAWN_WAIT);
        assert!(on.walk && !on.restart, "the restart comes once");
        let life = life.life();
        assert_eq!(
            (life.was_dead(), life.requests(), life.lived_again()),
            (true, 1, 1)
        );
    }

    /// Undying (T359): a 4299 later in the run kills a walking bot the same way.
    #[test]
    fn a_bot_killed_while_walking_respawns_and_a_live_bot_just_walks() {
        let mut life = SwarmLife::new(false);
        let alive = life.turn(true, false, false, 0, TICK);
        assert!(alive.walk && !alive.restart && !alive.respawn);
        assert!(!life.turn(true, false, false, 1, TICK * 2).walk, "its 4299");
        assert!(
            life.turn(true, false, false, 1, TICK * 2 + RESPAWN_WAIT)
                .respawn
        );
        assert!(
            life.turn(true, true, false, 1, TICK * 3 + RESPAWN_WAIT)
                .restart
        );
        assert_eq!(life.life().lived_again(), 1);
        let mut never = SwarmLife::new(false);
        let placed = never.turn(true, true, false, 0, TICK);
        assert!(
            placed.walk && !placed.restart,
            "a correction of a live bot is no restart"
        );
        assert!(!never.life().was_dead());
    }

    /// Undying (T359): with `god`, `!god on` once in the world and again after each respawn.
    #[test]
    fn god_mode_is_asked_once_in_the_world_and_after_each_respawn() {
        let mut life = SwarmLife::new(true);
        assert!(
            !life.turn(false, false, false, 0, TICK).god,
            "not before the entry"
        );
        assert!(life.turn(true, false, false, 0, TICK * 2).god);
        assert!(!life.turn(true, false, false, 0, TICK * 3).god, "once");
        life.turn(true, false, false, 1, TICK * 4);
        assert!(
            life.turn(true, false, false, 1, TICK * 4 + RESPAWN_WAIT)
                .respawn
        );
        assert!(life.turn(true, true, false, 1, TICK * 5 + RESPAWN_WAIT).god);
        assert!(
            !life
                .turn(true, false, false, 1, TICK * 6 + RESPAWN_WAIT)
                .god
        );
        let mut off = SwarmLife::new(false);
        assert!(!off.turn(true, false, false, 0, TICK).god, "off by default");
        assert_eq!(GOD_LINE, "!god on");
    }

    /// Undying (T359): a bot respawned far from its line walks back to its lane, stays on it and
    /// crosses again; the jump itself is no crossing.
    #[test]
    fn a_respawned_bot_walks_back_to_its_line_on_its_route() {
        const RESPAWN_M: f32 = 305.0;
        let mut walk = walk_on(0);
        walk_for(&mut walk, [0.0, 0.0], SPEED_MPS, DURATION);
        assert!(walk.on_lane);
        let far = WorldPosition::from_metres(ORIGIN + RESPAWN_M, ORIGIN, GROUND_HEIGHT + 2.0)
            .expect("finite");
        walk.restart(far);
        assert!(!walk.on_lane, "back to its lane first");
        assert!((walk.height - (GROUND_HEIGHT + 2.0)).abs() < 0.1); // Undying: the height is a rounded u16
        let crossed = walk.track.crossings;
        walk_for(&mut walk, [RESPAWN_M, 0.0], SPEED_MPS, DURATION * 2);
        assert!(walk.on_lane);
        assert!(
            walk.track.worst_off_route_m <= LANE_END_REACH_M,
            "on its lane"
        );
        assert!(walk.track.crossings > crossed, "back at its line");
        let mut jump = BotTrack::new([ORIGIN, ORIGIN]);
        jump.stood_at(Some(&lanes(0)), [ORIGIN - 1.0, ORIGIN]);
        jump.placed();
        jump.stood_at(Some(&lanes(0)), [ORIGIN + 1.0, ORIGIN]);
        assert_eq!(
            jump.crossings, 0,
            "a respawn across the line is no crossing"
        );
    }

    #[test]
    fn the_summary_counts_dead_bots_requests_and_respawns() {
        let mut report = good_report();
        report.bots[0].was_dead = true;
        report.bots[0].respawn_requests = 2;
        report.bots[0].lived_again = 1;
        let line = report.summary();
        assert!(
            line.contains("bots dead at some time 1, respawn requests 2, lived again 1"),
            "{line}"
        );
        assert!(report.passed(&settings()), "a respawn fails no check");
    }

    /// Undying (T353): every bot's numbers, low, median and high, not only the worst.
    #[test]
    fn the_per_bot_line_gives_low_median_and_high() {
        let mut report = good_report();
        let mut slow = good_bot();
        slow.max_gap = Duration::from_millis(900);
        slow.crossings = 9;
        report.bots.push(slow);
        report.bots.push(BotReport {
            error: Some("no login".to_owned()),
            ..BotReport::default()
        });
        let line = report.per_bot();
        assert!(line.contains("(3 started)"), "{line}");
        assert!(line.contains("bundle gap 100 / 100 / 900 ms"), "{line}");
        assert!(line.contains("crossings 4 / 4 / 9"), "{line}");
        assert_eq!(low_median_high(vec![3, 1, 2], Ord::cmp), Some((1, 2, 3)));
        assert_eq!(low_median_high(Vec::<u32>::new(), Ord::cmp), None);
    }

    fn at(x: f32, y: f32) -> WorldPosition {
        WorldPosition::from_metres(x, y, ORIGIN).expect("finite")
    }

    struct Flat;

    impl Ground for Flat {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_HEIGHT)
        }
    }

    fn lanes(n: usize) -> Route {
        let north = lane_of(n, BOTS, SPREAD_M);
        Route::new(vec![[-SWING_M, north], [SWING_M, north]], SPEED_MPS).expect("route")
    }

    /// Undying (T382): a body at `from` (east and north of the start) that walks `speed_mps`
    /// toward the goals of `walk` for `duration`, a tick at a time.
    fn walk_for(walk: &mut Walk, from: [f32; 2], speed_mps: f32, duration: Duration) {
        let mut body = [ORIGIN + from[0], ORIGIN + from[1]];
        let step_m = speed_mps * TICK.as_secs_f32();
        for _ in 0..(duration.as_millis() / TICK.as_millis()) {
            let [east, north] = walk.goal(body);
            let goal = [ORIGIN + east, ORIGIN + north];
            let left = (goal[0] - body[0]).hypot(goal[1] - body[1]);
            let share = if left > step_m { step_m / left } else { 1.0 };
            body = [
                body[0] + (goal[0] - body[0]) * share,
                body[1] + (goal[1] - body[1]) * share,
            ];
            let measured = walk.on_lane.then_some(&walk.lane);
            walk.track.stood_at(measured, body);
        }
    }

    fn walk_on(n: usize) -> Walk {
        Walk::new(
            &settings(),
            lane_of(n, BOTS, SPREAD_M),
            [ORIGIN, ORIGIN],
            at(ORIGIN, ORIGIN),
        )
        .expect("walk")
    }

    #[test]
    fn bot_lanes_cross_the_start_line() {
        let first = lanes(0);
        let last = lanes(BOTS - 1);
        assert_eq!(first.end()[1], -SPREAD_M);
        assert_eq!(last.end()[1], SPREAD_M);
        let mut walk = walk_on(0);
        walk_for(&mut walk, [SWING_M, 3.0], SPEED_MPS, DURATION);
        assert!(walk.on_lane);
        assert!(
            walk.track.crossings >= MIN_CROSSINGS,
            "{}",
            walk.track.crossings
        );
        assert!(walk.track.worst_off_route_m <= LANE_END_REACH_M);
        let mut track = BotTrack::new([ORIGIN, ORIGIN]);
        let steps = (DURATION.as_millis() / TICK.as_millis()) as u32;
        for step in 0..steps {
            track.saw(&first, &[at(ORIGIN, ORIGIN - SPREAD_M)], TICK * step);
        }
        assert!(track.clock().max_gap(TICK * (steps - 1)) <= TICK);
    }

    /// Undying (T382): the bot's goal is its lane's west end until it stands there, however
    /// long that takes, then the other end at each end: a bot slower than the swarm speed (a
    /// slope) and one far away still reach their lane and cross. The old goal ran on a timetable
    /// and left them behind (run 1202-192251: 79 of 80 bots never crossed).
    #[test]
    fn a_bots_goal_waits_for_it_at_its_lane_and_at_each_end() {
        let mut walk = walk_on(0);
        let far = [ORIGIN + 300.0, ORIGIN + 80.0];
        let west = [-SWING_M, -SPREAD_M];
        assert_eq!(walk.goal(far), west);
        assert_eq!(walk.goal(far), west, "the same goal later");
        assert!(!walk.on_lane);
        assert_eq!(
            walk.goal([ORIGIN - SWING_M, ORIGIN - SPREAD_M]),
            [SWING_M, -SPREAD_M]
        );
        assert!(walk.on_lane);
        assert_eq!(walk.goal([ORIGIN, ORIGIN - SPREAD_M]), [SWING_M, -SPREAD_M]);
        assert_eq!(walk.goal([ORIGIN + SWING_M, ORIGIN - SPREAD_M]), west);
        let mut slow = walk_on(BOTS / 2);
        walk_for(&mut slow, [300.0, 80.0], SPEED_MPS / 4.0, DURATION * 5);
        assert!(slow.on_lane, "the far, slow bot got to its lane");
        assert!(
            slow.track.crossings >= MIN_CROSSINGS,
            "{}",
            slow.track.crossings
        );
        assert!(
            slow.track.worst_off_route_m <= LANE_END_REACH_M,
            "on its lane once there"
        );
    }

    /// Undying (T382): only lanes whose floor joins their two ends are walked: over a cliff
    /// north of the start the bots take the lanes south of it; with no walkable lane, the even
    /// spread.
    #[test]
    fn bots_take_the_walkable_lanes() {
        struct Cliff;

        impl Ground for Cliff {
            fn height_at(&self, x: f32, y: f32) -> Option<f32> {
                Some(if x > ORIGIN && y > ORIGIN {
                    GROUND_HEIGHT + 10.0
                } else {
                    GROUND_HEIGHT
                })
            }
        }

        let lanes = walkable_lanes(&Cliff, [ORIGIN, ORIGIN], 10.0, SWING_M);
        assert_eq!(lanes.first(), Some(&-10.0));
        assert_eq!(lanes.last(), Some(&0.0));
        assert_eq!(pick_lane(&lanes, 0, 3, 10.0), -10.0);
        assert_eq!(pick_lane(&lanes, 2, 3, 10.0), 0.0);
        assert_eq!(pick_lane(&lanes, 0, 1, 10.0), lanes[lanes.len() / 2]);
        assert_eq!(
            walkable_lanes(&Flat, [ORIGIN, ORIGIN], 10.0, SWING_M).len(),
            11
        );
        assert_eq!(pick_lane(&[], 2, 3, 10.0), 10.0);
    }

    fn single() -> Route {
        Route::new(vec![[-SWING_M, 0.0], [SWING_M, 0.0]], SPEED_MPS).expect("route")
    }

    #[test]
    fn crossings_count_against_the_start_line_and_gaps_are_counted() {
        let route = single();
        let mut track = BotTrack::new([ORIGIN, ORIGIN]);
        track.saw(&route, &[at(ORIGIN, ORIGIN)], TICK);
        track.saw(
            &route,
            &[at(ORIGIN + 1.0, ORIGIN), at(ORIGIN - 1.0, ORIGIN)],
            TICK * 2,
        );
        track.saw(&route, &[], TICK * 3);
        track.saw(
            &route,
            &[at(ORIGIN + 2.0, ORIGIN + 5.0)],
            TICK * 2 + LONG_GAP,
        );
        assert_eq!(track.crossings, 3);
        assert_eq!(track.clock().max_gap(TICK * 2 + LONG_GAP), LONG_GAP);
        assert!((track.worst_off_route_m - 5.0).abs() < 0.01);
    }

    /// A check and the fault that must fail it alone.
    type Fault = (&'static str, fn(&mut SwarmReport));

    fn good_bot() -> BotReport {
        BotReport {
            registered: true,
            closed: false,
            crossings: MIN_CROSSINGS,
            on_lane: true,
            max_gap: Duration::from_millis(100),
            worst_off_route_m: 0.5,
            bundles_received: 299,
            bundles_expected: 300,
            sync_delays: vec![Duration::from_millis(40), Duration::from_millis(70)],
            sync_kinds: Vec::new(),
            sight_gaps: Vec::new(),
            wrong_states: (0, 0),
            crossings_checked: MIN_CROSSINGS,
            state_changes: Vec::new(),
            was_dead: false,
            respawn_requests: 0,
            lived_again: 0,
            error: None,
        }
    }

    fn good_report() -> SwarmReport {
        SwarmReport {
            bots: vec![good_bot(), good_bot()],
            sims: SimTotals {
                moved: 8.0,
                failed: 0.0,
                handoffs_within_tick: 100.0,
                handoffs: 100.0,
                ticks_within_tick: 999.0,
                ticks: 1000.0,
                refused_moves: 0.0,
                dead_moves: 0.0,
                mob_deaths: 0.0,
            },
            unread_metrics: 0,
        }
    }

    #[test]
    fn the_swarm_checks_fail_on_each_fault() {
        let settings = settings();
        assert!(good_report().passed(&settings));
        let faults: [Fault; 13] = [
            (BOTS_REGISTERED, |report| report.bots[0].registered = false),
            (BOTS_CROSSED, |report| report.bots[1].crossings = 1),
            (BOTS_KEPT_STATE, |report| {
                report.bots[1].state_changes = vec!["crossing 2: health 1000 -> 900".to_owned()];
            }),
            (BOTS_ON_ROUTE, |report| {
                report.bots[0].worst_off_route_m = 3.0
            }),
            (BOTS_CONNECTED, |report| report.bots[0].closed = true),
            (BUNDLES_STEADY, |report| {
                report.bots[1].max_gap = Duration::from_secs(1);
            }),
            (HANDOFFS_DONE, |report| report.sims.failed = 1.0),
            (HANDOFFS_FAST, |report| {
                report.sims.handoffs_within_tick = 90.0
            }),
            (TICKS_FAST, |report| report.sims.ticks_within_tick = 900.0),
            (NO_REFUSED_MOVES, |report| report.sims.refused_moves = 1.0),
            (METRICS_READ, |report| report.unread_metrics = 1),
            (BUNDLES_ARRIVED, |report| {
                report.bots[1].bundles_received = 290
            }),
            (SYNC_FAST, |report| {
                report.bots[0].sync_delays = vec![Duration::from_secs(1); 100];
            }),
        ];
        for (name, fault) in faults {
            let mut report = good_report();
            fault(&mut report);
            let failed: Vec<&str> = report
                .checks(&settings)
                .iter()
                .filter(|check| !check.passed)
                .map(|check| check.name)
                .collect();
            assert_eq!(failed, vec![name]);
        }
        let mut missing = good_report();
        missing.bots.pop();
        assert!(!missing.passed(&settings));
        assert!(!SwarmReport::default().passed(&settings));
        let mut no_metrics = settings;
        no_metrics.fleet.metrics_urls.clear();
        assert!(
            !good_report().passed(&no_metrics),
            "no metrics read is no pass"
        );
    }

    #[test]
    fn bot_errors_are_counted_by_kind() {
        const REFUSED: &str = "no registration response";
        const QUEUE: &str = "login queue timed out";
        let mut report = good_report();
        for error in [REFUSED, QUEUE, REFUSED] {
            report.bots.push(BotReport {
                error: Some(error.to_owned()),
                ..BotReport::default()
            });
        }
        let kinds: Vec<(&str, usize)> = report.error_kinds().into_iter().collect();
        assert_eq!(kinds, vec![(QUEUE, 1), (REFUSED, 2)]);
        assert!(good_report().error_kinds().is_empty());
    }

    #[test]
    fn the_nearest_start_is_the_line() {
        let starts = [[0.0, 0.0], [1000.0, 0.0], [0.0, 1000.0]];
        assert_eq!(
            nearest_start(&starts, at(900.0, 100.0)),
            Some([1000.0, 0.0])
        );
        assert_eq!(nearest_start(&starts, at(10.0, 700.0)), Some([0.0, 1000.0]));
        assert_eq!(nearest_start(&[], at(0.0, 0.0)), None);
    }

    /// Undying (T382): the swarm walk offline over the open world's ground, no server: bots
    /// that appear around a place walk to their lanes of the nearest start and cross. Run by
    /// hand with the game content, before a border test:
    /// `NW_CONTENT_DIR=... NW_SWARM_OFFLINE="x,y,line_x,line_y,bots,seconds,way_search,scatter_m"
    /// cargo test -p nw-testclient --lib swarm_walk_offline -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs the game content (NW_CONTENT_DIR) and NW_SWARM_OFFLINE"]
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "bot counts and seconds"
    )]
    fn swarm_walk_offline() {
        let spec: Vec<f32> = std::env::var("NW_SWARM_OFFLINE")
            .expect("NW_SWARM_OFFLINE")
            .split(',')
            .map(|value| value.trim().parse().expect("number"))
            .collect();
        let [x0, y0, line_x, line_y, bots, seconds, way_search, scatter_m] = spec[..] else {
            panic!("8 numbers");
        };
        let build = nw_content::client_build::load_client_build(std::path::Path::new(
            "config/client-build.toml",
        ))
        .unwrap_or_else(|_| "25810808".to_owned());
        let layout =
            nw_content::layout::ContentLayout::open(nw_content::layout::content_dir(), &build)
                .expect("layout");
        let (ground, sea_level_m) =
            nw_sim_core::player_level_ground(&layout, "newworld_vitaeeterna").expect("ground");
        let ground: Arc<dyn Ground + Send + Sync> = Arc::new(ground);
        let bots = bots as usize;
        let mut settings = settings();
        settings.fleet.bots = bots;
        settings.lane_spread_m = 60.0;
        settings.starts = vec![
            [line_x, line_y - 100.0],
            [line_x, line_y],
            [line_x, line_y + 100.0],
        ];
        let mut without = 0;
        for n in 0..bots {
            let turn = n as f32 * 2.4;
            let reach = scatter_m * (n as f32 / bots as f32).sqrt();
            let (x, y) = (x0 + reach * turn.cos(), y0 + reach * turn.sin());
            let z = ground.height_at(x, y).unwrap_or(sea_level_m);
            let first = WorldPosition::from_metres(x, y, z).expect("finite");
            let start = nearest_start(&settings.starts, first).expect("start");
            let lanes = walkable_lanes(&*ground, start, settings.lane_spread_m, SWING_M);
            let lane = pick_lane(&lanes, n, bots, settings.lane_spread_m);
            let mut walk = Walk::new(&settings, lane, start, first).expect("walk");
            let mut mover = Mover::new(InputDevice::Keys, (Arc::clone(&ground), sea_level_m))
                .with_way_search(way_search > 0.5);
            mover.server_place(Position { x, y, z });
            let mut since = Duration::ZERO;
            let mut on_lane_at = None;
            while since.as_secs_f32() < seconds {
                if let Some(body) = mover.place() {
                    let [east, north] = walk.goal([body.x, body.y]);
                    let (gx, gy) = (start[0] + east, start[1] + north);
                    let gz = ground.height_at(gx, gy).unwrap_or(walk.height);
                    mover.go_to(
                        Position {
                            x: gx,
                            y: gy,
                            z: gz,
                        },
                        0.0,
                    );
                }
                if mover.frame(since).is_some()
                    && let Some(body) = mover.place()
                {
                    let measured = walk.on_lane.then_some(&walk.lane);
                    walk.track.stood_at(measured, [body.x, body.y]);
                    if walk.on_lane && on_lane_at.is_none() {
                        on_lane_at = Some(since.as_secs());
                    }
                }
                since += TICK;
                if way_search > 0.5 {
                    // The way search runs on its own thread, in real time.
                    std::thread::sleep(Duration::from_micros(300));
                }
            }
            let body = mover.place().expect("body");
            if walk.track.crossings == 0 {
                without += 1;
            }
            println!(
                "bot {n}: from ({x:.1}, {y:.1}) lane {lane:.0} of {} walkable, on lane at {on_lane_at:?} s, \
                 crossings {}, worst off lane {:.1} m, ends at ({:.1}, {:.1}, {:.1})",
                lanes.len(),
                walk.track.crossings,
                walk.track.worst_off_route_m,
                body.x,
                body.y,
                body.z,
            );
        }
        println!("bots without a crossing: {without} of {bots}");
    }
}
