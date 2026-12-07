// SPDX-License-Identifier: AGPL-3.0-or-later
//! A mob's way around solids: a search over the level's floors when its straight way is closed.
//!
//! The server has no navigation mesh (no file of the client holds the retail server's), so the
//! search walks a grid of [`CELL_M`] cells around the mob on the floors the mob may stand on: each
//! step between two cells is a [`floor_line`] (the slope, the step height, the walls at knee
//! height, the edges, and [`nw_sim_core::Ground::no_stand`]: the solids, the level designers'
//! navigation marks such as a town gate, deep water). A cell has one place per floor: a bridge
//! and the ground under it are two places. The search is A* with the straight distance as its
//! estimate, held to [`SEARCH_RADIUS_M`] around the mob and [`MAX_EXPANDED`] cells (our
//! engineering limits: a sim runs hundreds of mobs). A caller with more time for one search
//! gives it wider bounds ([`SearchOptions`], [`find_path_with`]).
//!
//! A goal it cannot reach gives the way to the place nearest the goal that it can reach (a
//! partial way): the mob goes there and stands, and its tree decides when to give up (the
//! trees' `Time_Since_Target_Reachable` against their `TargetUnreachableResetTime`).
//!
//! The live sim runs the searches off the tick ([`PathPool`]): a mob asks, stands, and walks the
//! way from the tick its answer comes in.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::sync::atomic::{self, AtomicU64, AtomicUsize};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use nw_sim_core::walk_map::{OffMap, SizedGround};
use nw_sim_core::{Ground, Position};
use rustc_hash::FxHashMap;

use crate::mob_ai::floor_line;

/// The side of a search cell, m (Inferred: a mob's body is about 1 m wide, the default capsule's
/// radius 0.5 m; a gap narrower than that holds no mob).
pub const CELL_M: f32 = 1.0;
/// How far from the mob the search goes, m (our engineering limit).
pub const SEARCH_RADIUS_M: f32 = 48.0;
/// The most cells one search takes from its queue (our engineering limit: a search of a few
/// milliseconds).
pub const MAX_EXPANDED: usize = 2_000;

/// How one search goes: the distance from its start, the cells it takes from its queue, and how
/// its way is pulled straight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchOptions {
    /// How far from the start the search goes, m.
    pub radius_m: f32,
    /// The most cells it takes from its queue.
    pub max_expanded: usize,
    /// The way is pulled straight to a place only by a floor line that ends on that place's
    /// floor (within one floor band of it). Without it a line that ends on another floor over or under
    /// the place pulls too: run 12 (2026-11-30), Windsward, a way from 7340.0 5413.5 z 83.2 to
    /// 7338.0 5410.5 z 78.1, a place under a gallery that the line reached on the gallery at
    /// z 83.3, and a player walking it stood on the gallery at its rail.
    pub same_floor_pulls: bool,
}

/// The options of a mob's search ([`SEARCH_RADIUS_M`], [`MAX_EXPANDED`]; its way pulled as its
/// ways were proven, with [`SearchOptions::same_floor_pulls`] off).
pub const MOB_SEARCH: SearchOptions = SearchOptions {
    radius_m: SEARCH_RADIUS_M,
    max_expanded: MAX_EXPANDED,
    same_floor_pulls: false,
};
/// The height of one floor band of a cell, m (our engineering limit: two floors of one cell are
/// at least a body's height apart).
const FLOOR_BAND_M: f32 = 1.5;
/// A search over the walk map that reaches at most this many places and not its goal started
/// in a pocket of the map (our engineering limit: the place itself and three more 1 m cells;
/// the two live pockets of 2026-11-26 were 1 and about 3 cells). A dozen was too many: a
/// javelin thrower on a ruin platform then left the map from a part of the platform of that
/// size and stood on a brick pile again (real-level test of the platform, 2026-11-26).
const POCKET_PLACES: usize = 4;
/// A goal this near (ground plane) ends the search, with a straight floor line to it.
pub const GOAL_REACH_M: f32 = CELL_M * 1.5;

/// Whether a search with `options` from `from` can end at `to`: it takes no cell farther than
/// its radius from its start and ends within [`GOAL_REACH_M`] of its goal, so a goal farther
/// away gets no whole way, only a partial one after the search took all its cells.
pub fn may_end_at(from: Position, to: Position, options: SearchOptions) -> bool {
    from.horizontal_distance(to) <= options.radius_m + GOAL_REACH_M
}
/// A goal this far above or below a place is on another floor, m.
const GOAL_HEIGHT_M: f32 = FLOOR_BAND_M;
/// The furthest a way is pulled straight in one look, in points (our engineering limit).
const PULL_LOOKAHEAD: usize = 12;
/// The eight neighbours of a cell.
const NEIGHBOURS: [(i32, i32); 8] = [
    (1, 0),
    (-1, 0),
    (0, 1),
    (0, -1),
    (1, 1),
    (1, -1),
    (-1, 1),
    (-1, -1),
];

/// A way a search found.
#[derive(Debug, Clone, PartialEq)]
pub struct PathPlan {
    /// The goal it was searched for.
    pub goal: Position,
    /// Its places after the start, the last at the goal (or nearest to it).
    pub points: Vec<Position>,
    /// The next place to walk to.
    pub next: usize,
    /// It ends at the goal (`false`: at the place nearest to it).
    pub complete: bool,
    /// It was found without the walk map ([`find_path`]): the mob walks it without the map.
    pub off_map: bool,
}

impl PathPlan {
    /// The next place to walk to; `None` once the way is walked.
    pub fn next_point(&self) -> Option<Position> {
        self.points.get(self.next).copied()
    }

    /// The next place is reached.
    pub const fn advance(&mut self) {
        self.next += 1;
    }

    /// The way is walked.
    pub fn walked(&self) -> bool {
        self.next >= self.points.len()
    }
}

/// A cell of the search: its column, row and floor band.
type CellKey = (i32, i32, i32);

thread_local! {
    /// Undying (mob cost): the cells the searches of this thread took from their queues and the
    /// floor lines they ran, since the last [`take_search_work`].
    static SEARCH_WORK: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// Adds `cells` taken and `lines` run to this thread's [`SEARCH_WORK`].
fn count_search_work(cells: usize, lines: usize) {
    SEARCH_WORK.with(|work| {
        let (taken, run) = work.get();
        work.set((
            taken + u64::try_from(cells).unwrap_or(u64::MAX),
            run + u64::try_from(lines).unwrap_or(u64::MAX),
        ));
    });
}

/// Undying (mob cost): the cells taken and floor lines run by this thread's searches since the
/// last call.
pub fn take_search_work() -> (u64, u64) {
    SEARCH_WORK.with(|work| work.replace((0, 0)))
}

/// A place the search reached.
#[derive(Debug, Clone, Copy)]
struct Node {
    at: Position,
    cost: f32,
    parent: Option<usize>,
}

/// A node in the queue by its estimated total.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Queued {
    estimate: f32,
    node: usize,
}

impl Eq for Queued {}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        other.estimate.total_cmp(&self.estimate)
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The way over the floors of `ground` from `from` to `to` for a mob of the slope limit
/// `max_slope_deg`; a partial way to the reachable place nearest `to` when `to` cannot be
/// reached. `None` when no step from `from` gets nearer to `to`. With `off_map` the walk map
/// closes no place ([`OffMap`]: the way home of a mob that the map gives none).
///
/// A mob in a pocket of the walk map (the search over the map reaches at most
/// [`POCKET_PLACES`] places and not the goal) gets the way without the map: the map let it in
/// (a drop from a closed place into an open one), and no step leads out over the map. Live
/// 2026-11-26 01:57:16 to 01:58:09: a sailor of a cave stood on a thin mesh inside a crate's
/// box, 1.2 m from its spawn, with a player 6.5 m away, and its run failed 1,002 times, 19 a
/// second, with no step.
pub fn find_path(
    ground: &dyn Ground,
    from: Position,
    to: Position,
    max_slope_deg: Option<f32>,
    off_map: bool,
) -> Option<PathPlan> {
    find_path_with(ground, from, to, max_slope_deg, off_map, MOB_SEARCH)
}

/// [`find_path`] with `options` in place of a mob's [`MOB_SEARCH`].
pub fn find_path_with(
    ground: &dyn Ground,
    from: Position,
    to: Position,
    max_slope_deg: Option<f32>,
    off_map: bool,
    options: SearchOptions,
) -> Option<PathPlan> {
    find_path_until(ground, from, to, max_slope_deg, off_map, options, &|| false)
}

/// Undying (T389): [`find_path_with`] that stops early once `stop` says so (checked every
/// [`STOP_CHECK_CELLS`] cells): the asker gave the search up. The way of a stopped search is
/// the partial way of the cells it took.
fn find_path_until(
    ground: &dyn Ground,
    from: Position,
    to: Position,
    max_slope_deg: Option<f32>,
    off_map: bool,
    options: SearchOptions,
    stop: &dyn Fn() -> bool,
) -> Option<PathPlan> {
    let plain = OffMap(ground);
    let without_map = || {
        search(&plain, from, to, max_slope_deg, options, stop)
            .0
            .map(|plan| PathPlan {
                off_map: true,
                ..plan
            })
    };
    if off_map {
        return without_map();
    }
    let (plan, places) = search(ground, from, to, max_slope_deg, options, stop);
    if stop() {
        return plan;
    }
    let pocket = places <= POCKET_PLACES && !plan.as_ref().is_some_and(|plan| plan.complete);
    if pocket {
        without_map()
            .map(|way| out_of_the_pocket(ground, way))
            .or(plan)
    } else {
        plan
    }
}

/// The way `way` found without the walk map, cut at its first place on the map past a place the
/// map closes: the mob leaves its pocket by the shortest way over closed places and searches on
/// over the map from there (`steer_along` drops a walked way that is off the map). A way that
/// never comes back onto the map stays whole.
fn out_of_the_pocket(ground: &dyn Ground, way: PathPlan) -> PathPlan {
    let mut crossed = false;
    let out = way.points.iter().position(|point| {
        let closed = ground.closed_by_walk_map(*point);
        let out = crossed && !closed;
        crossed |= closed;
        out
    });
    match out {
        Some(last) if last + 1 < way.points.len() => PathPlan {
            points: way.points[..=last].to_vec(),
            complete: false,
            ..way
        },
        _ => way,
    }
}

/// A position as its exact bits (a key of [`KeptGround`]).
type PlaceBits = [u32; 3];

const fn place_bits(at: Position) -> PlaceBits {
    [at.x.to_bits(), at.y.to_bits(), at.z.to_bits()]
}

/// Undying (mob cost): a ground that keeps the answers of the ground under it for the length of
/// one search, by the exact bits of each question. The ground of a level does not change while
/// a search runs, so each answer is the one the ground gives. Measured in the sim2 lab
/// 2026-12-05 (59 spread bots): every line from a cell asked the floor and the stand of its own
/// start again, eight lines a cell.
struct KeptGround<'a> {
    ground: &'a dyn Ground,
    floors: RefCell<FxHashMap<PlaceBits, Option<f32>>>,
    no_stand: RefCell<FxHashMap<PlaceBits, bool>>,
    closed: RefCell<FxHashMap<PlaceBits, bool>>,
    blocked: RefCell<FxHashMap<(PlaceBits, PlaceBits), bool>>,
}

impl<'a> KeptGround<'a> {
    fn new(ground: &'a dyn Ground) -> Self {
        Self {
            ground,
            floors: RefCell::default(),
            no_stand: RefCell::default(),
            closed: RefCell::default(),
            blocked: RefCell::default(),
        }
    }
}

/// Undying (t-08): the floor and wall answers of a path thread's ground, kept across its
/// searches by the exact bits of each question. A pool thread searches one ground all its life,
/// and every wrapper of it in a search ([`SizedGround`], [`OffMap`]) passes these asks through
/// unchanged, so each kept answer is the one the ground gives. A mob that stands and asks again
/// (a goal it cannot reach) searches the same cells again; on the open world (t-08, 16 goals
/// from each of 24 starts) 65 % of the floor asks had been asked by an earlier search.
/// Off with `UNDYING_PATH_THREAD_CACHE=0`.
#[derive(Default)]
struct ThreadKept {
    floors: FxHashMap<PlaceBits, Option<f32>>,
    blocked: FxHashMap<(PlaceBits, PlaceBits), bool>,
}

/// Undying (t-08): the answers one path thread keeps before it forgets them all (our
/// engineering limit: some 10 MB a thread).
const MAX_THREAD_KEPT: usize = 262_144;

thread_local! {
    /// Undying (t-08): this path thread's kept answers; `None` off a pool thread.
    static THREAD_KEPT: RefCell<Option<ThreadKept>> = const { RefCell::new(None) };
}

/// Undying (t-08): whether path threads keep answers across searches.
fn thread_cache_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("UNDYING_PATH_THREAD_CACHE").map_or(true, |value| value != "0")
    })
}

/// Undying (t-08): the answer `ask` gives, kept on this thread in the map `store` picks.
fn thread_kept<K: std::hash::Hash + Eq, V: Copy>(
    key: K,
    store: fn(&mut ThreadKept) -> &mut FxHashMap<K, V>,
    ask: impl FnOnce() -> V,
) -> V {
    let known = THREAD_KEPT.with(|kept| {
        kept.borrow_mut()
            .as_mut()
            .map(|kept| store(kept).get(&key).copied())
    });
    match known {
        None => ask(),
        Some(Some(value)) => value,
        Some(None) => {
            let value = ask();
            THREAD_KEPT.with(|kept| {
                if let Some(kept) = kept.borrow_mut().as_mut() {
                    if kept.floors.len() + kept.blocked.len() >= MAX_THREAD_KEPT {
                        *kept = ThreadKept::default();
                    }
                    store(kept).insert(key, value);
                }
            });
            value
        }
    }
}

impl Ground for KeptGround<'_> {
    fn height_at(&self, x: f32, y: f32) -> Option<f32> {
        self.ground.height_at(x, y)
    }

    fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
        let key = [x.to_bits(), y.to_bits(), z.to_bits()];
        if let Some(&floor) = self.floors.borrow().get(&key) {
            return floor;
        }
        let floor = thread_kept(key, |kept| &mut kept.floors, || {
            self.ground.floor_at(x, y, z)
        });
        self.floors.borrow_mut().insert(key, floor);
        floor
    }

    fn blocked(&self, from: Position, to: Position) -> bool {
        let key = (place_bits(from), place_bits(to));
        if let Some(&blocked) = self.blocked.borrow().get(&key) {
            return blocked;
        }
        let blocked = thread_kept(key, |kept| &mut kept.blocked, || {
            self.ground.blocked(from, to)
        });
        self.blocked.borrow_mut().insert(key, blocked);
        blocked
    }

    fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
        self.ground.wall(from, to)
    }

    fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
        self.ground.first_solid(from, to)
    }

    fn road_share(&self, x: f32, y: f32) -> f32 {
        self.ground.road_share(x, y)
    }

    fn water_surface(&self, x: f32, y: f32, sea_level_m: f32) -> Option<f32> {
        self.ground.water_surface(x, y, sea_level_m)
    }

    fn water_flags(&self, x: f32, y: f32) -> Option<u32> {
        self.ground.water_flags(x, y)
    }

    fn no_stand(&self, feet: Position) -> bool {
        let key = place_bits(feet);
        if let Some(&no_stand) = self.no_stand.borrow().get(&key) {
            return no_stand;
        }
        let no_stand = self.ground.no_stand(feet);
        self.no_stand.borrow_mut().insert(key, no_stand);
        no_stand
    }

    fn closed_by_walk_map(&self, feet: Position) -> bool {
        let key = place_bits(feet);
        if let Some(&closed) = self.closed.borrow().get(&key) {
            return closed;
        }
        let closed = self.ground.closed_by_walk_map(feet);
        self.closed.borrow_mut().insert(key, closed);
        closed
    }

    fn no_stand_sized(&self, feet: Position, radius_m: f32) -> bool {
        self.ground.no_stand_sized(feet, radius_m)
    }

    fn closed_by_walk_map_sized(&self, feet: Position, radius_m: f32) -> bool {
        self.ground.closed_by_walk_map_sized(feet, radius_m)
    }

    fn walk_radius_m(&self) -> f32 {
        self.ground.walk_radius_m()
    }
}

/// The way of [`find_path_with`] over `ground` as it is, with `options`, and the number of
/// places the search reached.
fn search(
    level: &dyn Ground,
    from: Position,
    to: Position,
    max_slope_deg: Option<f32>,
    options: SearchOptions,
    stop: &dyn Fn() -> bool,
) -> (Option<PathPlan>, usize) {
    // Undying (mob cost): the ground's answers kept for this one search.
    let ground = &KeptGround::new(level);
    // Cells of a search of tens of metres.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "cells of a search of tens of metres"
    )]
    let key_of = |at: Position| -> CellKey {
        (
            ((at.x - from.x) / CELL_M).round() as i32,
            ((at.y - from.y) / CELL_M).round() as i32,
            ((at.z - from.z) / FLOOR_BAND_M).round() as i32,
        )
    };
    // Cells of a search of tens of metres.
    #[allow(
        clippy::cast_precision_loss,
        reason = "cells of a search of tens of metres"
    )]
    let centre_of = |column: i32, row: i32, z: f32| Position {
        x: from.x + column as f32 * CELL_M,
        y: from.y + row as f32 * CELL_M,
        z,
    };
    let estimate = |at: Position| at.horizontal_distance(to);
    let goal_closed_by_map = ground.closed_by_walk_map(to);
    let mut nodes = vec![Node {
        at: from,
        cost: 0.0,
        parent: None,
    }];
    let mut best_at: HashMap<CellKey, usize> = HashMap::from([(key_of(from), 0)]);
    let mut queue = BinaryHeap::from([Queued {
        estimate: estimate(from),
        node: 0,
    }]);
    let mut nearest = 0;
    let mut expanded = 0;
    let mut lines = 0;
    while let Some(Queued { node, .. }) = queue.pop() {
        if expanded >= options.max_expanded {
            break;
        }
        // Undying (T389): a search its asker gave up stops here.
        if expanded % STOP_CHECK_CELLS == STOP_CHECK_CELLS - 1 && stop() {
            break;
        }
        expanded += 1;
        let here = nodes[node];
        if estimate(here.at) < estimate(nodes[nearest].at) {
            nearest = node;
        }
        // A goal that only the walk map closes (a player beside a wall: a mob's body does not
        // fit there) is reached at the place of the map nearest to it: the mob's attacks reach
        // from there (live sim test 2026-11-24: the beach officer dropped a player who stood
        // 10 m away on such a place, the way ended 1 m short of it).
        let near_goal = here.at.horizontal_distance(to) <= GOAL_REACH_M
            && (here.at.z - to.z).abs() <= GOAL_HEIGHT_M;
        if near_goal && goal_closed_by_map {
            count_search_work(expanded, lines);
            let way = plan(ground, &nodes, node, to, true, max_slope_deg, options);
            return (Some(way), nodes.len());
        }
        lines += usize::from(near_goal);
        if near_goal && let Some(end) = floor_line(ground, here.at, to, max_slope_deg) {
            count_search_work(expanded, lines);
            nodes.push(Node {
                at: end,
                cost: here.cost + here.at.horizontal_distance(end),
                parent: Some(node),
            });
            let way = plan(
                ground,
                &nodes,
                nodes.len() - 1,
                to,
                true,
                max_slope_deg,
                options,
            );
            return (Some(way), nodes.len());
        }
        let (column, row, _) = key_of(here.at);
        for (step_column, step_row) in NEIGHBOURS {
            let cell = centre_of(column + step_column, row + step_row, here.at.z);
            if cell.horizontal_distance(from) > options.radius_m {
                continue;
            }
            lines += 1;
            let Some(end) = floor_line(ground, here.at, cell, max_slope_deg) else {
                continue;
            };
            let cost = here.cost + here.at.horizontal_distance(end) + (end.z - here.at.z).abs();
            let key = key_of(end);
            if best_at
                .get(&key)
                .is_some_and(|&known| nodes[known].cost <= cost)
            {
                continue;
            }
            nodes.push(Node {
                at: end,
                cost,
                parent: Some(node),
            });
            let index = nodes.len() - 1;
            best_at.insert(key, index);
            queue.push(Queued {
                estimate: cost + estimate(end),
                node: index,
            });
        }
    }
    count_search_work(expanded, lines);
    let way = (estimate(nodes[nearest].at) + CELL_M < estimate(from))
        .then(|| plan(ground, &nodes, nearest, to, false, max_slope_deg, options));
    (way, nodes.len())
}

/// The way to node `last`, pulled straight where a floor line allows it (one that ends on the
/// floor of the place it skips to, with [`SearchOptions::same_floor_pulls`]).
fn plan(
    ground: &dyn Ground,
    nodes: &[Node],
    last: usize,
    goal: Position,
    complete: bool,
    max_slope_deg: Option<f32>,
    options: SearchOptions,
) -> PathPlan {
    let mut chain = Vec::new();
    let mut next = Some(last);
    while let Some(index) = next {
        chain.push(nodes[index].at);
        next = nodes[index].parent;
    }
    chain.reverse();
    let mut points = Vec::new();
    let mut at = 0;
    while at + 1 < chain.len() {
        let furthest = (at + 2..chain.len().min(at + 1 + PULL_LOOKAHEAD))
            .rev()
            .find(|&ahead| {
                floor_line(ground, chain[at], chain[ahead], max_slope_deg).is_some_and(|end| {
                    !options.same_floor_pulls || (end.z - chain[ahead].z).abs() <= GOAL_HEIGHT_M
                })
            })
            .unwrap_or(at + 1);
        points.push(chain[furthest]);
        at = furthest;
    }
    PathPlan {
        goal,
        points,
        next: 0,
        complete,
        off_map: false,
    }
}

/// The name of a thread of a [`PathPool`].
const PATH_THREAD_NAME: &str = "path-search";
/// The cores a [`PathPool`] leaves to the tick and to the network tasks, and the most threads it
/// takes (our engineering limits). Measured on the game VM 2026-11-28: a pool of 8 threads on 8
/// cores took 91 % of the sim's CPU time, and the tick, which needs less than one core, ran late
/// 807 times in 28 minutes.
const SPARE_CORES: usize = 2;
const MAX_POOL_THREADS: usize = 4;
/// Undying (T380): the most asks waiting in a pool per thread; one more is refused at once. A
/// search took about 100 ms on average on the open world (load run of 108 players, 2026-12-02:
/// 541.6 s over 1,554 searches), so a thread answers about 10 such asks in an ask's
/// life of 1 s: an ask queued deeper than 8 waited out its life and was dropped unsearched
/// (4,020 of 5,574 asks in that run) while its mob stood waiting for it.
pub(crate) const MAX_QUEUED_PER_THREAD: usize = 8;
/// Metric: way searches off the tick, by result.
pub const METRIC_PATH_SEARCHES: &str = "sim_path_searches_total";
/// Metric: the time the way searches off the tick took, in microseconds.
pub const METRIC_PATH_SEARCH_MICROS: &str = "sim_path_search_microseconds_total";
/// Undying (mob cost): the time of the searches by result, in microseconds.
pub const METRIC_PATH_SEARCH_RESULT_MICROS: &str = "sim_path_search_result_microseconds_total";
/// Undying (mob cost): the cells the searches took from their queues, by result.
pub const METRIC_PATH_SEARCH_CELLS: &str = "sim_path_search_cells_total";
/// Undying (mob cost): the floor lines the searches ran.
pub const METRIC_PATH_SEARCH_LINES: &str = "sim_path_search_floor_lines_total";
/// Undying (mob cost): the time asks waited in the queue, in microseconds.
pub const METRIC_PATH_ASK_WAIT_MICROS: &str = "sim_path_ask_wait_microseconds_total";
/// Undying (mob cost): the log target of each ask and answer (`debug`): a measure, off unless
/// the log filter names it.
pub const PATH_ASK_LOG: &str = "sim::path_asks";
const RESULT_LABEL: &str = "result";
/// The search found a whole way; a part of a way or none; its ask was too old to search; the
/// pool was full and refused the ask.
const RESULT_FOUND: &str = "found";
const RESULT_NONE: &str = "none";
const RESULT_STALE: &str = "stale";
const RESULT_REFUSED: &str = "refused";
/// Undying (T389): its asker gave the ask up ([`PathPool::give_up_through`]) before or while it
/// was searched; no answer is sent.
const RESULT_GIVEN_UP: &str = "given_up";
/// Undying (T389): a search checks whether its ask was given up once every this many cells
/// (a cell is one or more floor lines, some microseconds each).
const STOP_CHECK_CELLS: usize = 256;

/// The threads of a [`PathPool`] on a machine whose tick may use `cores` threads: all but
/// [`SPARE_CORES`], at least one and at most [`MAX_POOL_THREADS`].
pub fn pool_threads(cores: usize) -> usize {
    cores.saturating_sub(SPARE_CORES).clamp(1, MAX_POOL_THREADS)
}

/// A way search a mob asked off the tick.
#[derive(Debug, Clone, Copy)]
struct PathJob {
    mob: u64,
    id: u64,
    from: Position,
    to: Position,
    max_slope_deg: Option<f32>,
    /// The body radius of the mob's walk map ([`SizedGround`]).
    radius_m: f32,
    off_map: bool,
    /// When it was asked, or last brought up to date ([`PathPool::refresh`]): its life counts
    /// from here.
    asked: Instant,
    /// Undying (path asks): when it was first asked (the wait measure).
    first_asked: Instant,
}

/// Undying (path asks): where an ask of a [`PathPool`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskState {
    /// It waits for a thread.
    Queued,
    /// A thread searches it: its answer comes.
    Running,
    /// It was answered, dropped as too old or given up, or never taken.
    Gone,
}

/// Undying (path asks): the asks of a [`PathPool`] that wait for a thread, and those its
/// threads search, behind one lock.
#[derive(Debug, Default)]
struct Waiting {
    jobs: VecDeque<PathJob>,
    running: Vec<u64>,
    /// The pool is gone: its threads end.
    closed: bool,
}

/// Undying (path asks): the queue a pool and its threads share.
#[derive(Debug, Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    ready: Condvar,
}

impl Queue {
    /// The waiting asks; a lock poisoned by a panicked search still holds them.
    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The answer to ask `id` of mob `mob`: the way [`find_path_with`] found.
#[derive(Debug, Clone, PartialEq)]
pub struct PathAnswer {
    /// The mob's entity.
    pub mob: u64,
    /// The ask ([`PathPool::ask`]).
    pub id: u64,
    /// The way.
    pub plan: Option<PathPlan>,
}

/// Way searches off the tick, on threads of their own over the mobs' ground. A search that finds
/// no way walks all its [`MAX_EXPANDED`] cells; on the tick, one such search held every mob of
/// the sim up to 325 ms (open world, load run of 110 players, 2026-11-15). An ask older than the
/// pool's life is dropped unsearched: its mob gave it up and asks again. A pool searches with
/// its [`SearchOptions`] ([`MOB_SEARCH`] for the mobs, [`Self::new`]).
///
/// Undying (path asks): an ask that waits can be brought up to date by its asker
/// ([`Self::refresh`]: the mob's new place and goal, its life from now) in its place in the
/// queue, and the asker can see where its ask is ([`Self::state`]), so that a mob waits for an
/// ask a thread searches and does not ask again beside an ask that waits.
pub struct PathPool {
    queue: Arc<Queue>,
    answers: Mutex<mpsc::Receiver<PathAnswer>>,
    next_id: AtomicU64,
    /// The asks sent and not yet taken by a thread.
    queued: Arc<AtomicUsize>,
    /// The most asks that may wait ([`MAX_QUEUED_PER_THREAD`] for each thread).
    max_queued: usize,
    /// Undying (T389): the asks with an id below this are given up ([`Self::give_up_through`]):
    /// none is searched any more, and a running search of one stops.
    given_up_below: Arc<AtomicU64>,
}

impl Drop for PathPool {
    // Undying (T389): a pool that goes (its bot left) stops the search its threads run, and its
    // threads end.
    fn drop(&mut self) {
        self.given_up_below
            .store(u64::MAX, atomic::Ordering::Release);
        self.queue.lock().closed = true;
        self.queue.ready.notify_all();
    }
}

impl PathPool {
    /// A pool of `threads` threads (at least one) over `ground`, its asks living `life`, that
    /// searches as [`find_path`] does ([`MOB_SEARCH`]).
    ///
    /// # Errors
    ///
    /// The system refused a thread.
    pub fn new(
        ground: Arc<dyn Ground + Send + Sync>,
        threads: usize,
        life: Duration,
    ) -> std::io::Result<Self> {
        Self::with_options(ground, threads, life, MOB_SEARCH)
    }

    /// [`Self::new`] with searches of `options` ([`find_path_with`]).
    ///
    /// # Errors
    ///
    /// The system refused a thread.
    pub fn with_options(
        ground: Arc<dyn Ground + Send + Sync>,
        threads: usize,
        life: Duration,
        options: SearchOptions,
    ) -> std::io::Result<Self> {
        let (done, answers) = mpsc::channel();
        let queue = Arc::new(Queue::default());
        let queued = Arc::new(AtomicUsize::new(0));
        let given_up_below = Arc::new(AtomicU64::new(0));
        let threads = threads.max(1);
        for _ in 0..threads {
            let (queue, done, ground) = (Arc::clone(&queue), done.clone(), Arc::clone(&ground));
            let queued = Arc::clone(&queued);
            let given_up_below = Arc::clone(&given_up_below);
            std::thread::Builder::new()
                .name(PATH_THREAD_NAME.to_owned())
                .spawn(move || {
                    crate::tail_trace::pin(crate::tail_trace::Role::Path);
                    if thread_cache_on() {
                        THREAD_KEPT.with(|kept| *kept.borrow_mut() = Some(ThreadKept::default()));
                    }
                    search_jobs(
                        &queue,
                        &queued,
                        &done,
                        &*ground,
                        life,
                        options,
                        &given_up_below,
                    );
                })?;
        }
        Ok(Self {
            queue,
            answers: Mutex::new(answers),
            next_id: AtomicU64::new(0),
            queued,
            max_queued: threads * MAX_QUEUED_PER_THREAD,
            given_up_below,
        })
    }

    /// Undying (T389): gives up every ask up to and including `id`: a waiting one is not
    /// searched, a running search stops within [`STOP_CHECK_CELLS`] cells, and neither sends
    /// an answer. For a pool whose asks are given up in the order they were made (a bot's own
    /// pool, one asker); the mobs' pool never gives up.
    pub fn give_up_through(&self, id: u64) {
        self.given_up_below
            .fetch_max(id.saturating_add(1), atomic::Ordering::AcqRel);
    }

    /// Undying (path asks): whether an ask now would be taken (fewer than the most asks wait).
    pub fn has_room(&self) -> bool {
        self.queued.load(atomic::Ordering::Acquire) < self.max_queued
    }

    /// Asks the way of mob `mob` from `from` to `to` for its slope limit `max_slope_deg` on the
    /// walk map of body radius `radius_m`, without the walk map when `off_map`
    /// ([`find_path_with`]);
    /// the ask's id, which its answer carries ([`Self::answers`]). `None` when the pool is full
    /// ([`MAX_QUEUED_PER_THREAD`]): the ask gets no answer, as one too old to search.
    pub fn ask(
        &self,
        mob: u64,
        from: Position,
        to: Position,
        max_slope_deg: Option<f32>,
        radius_m: f32,
        off_map: bool,
    ) -> Option<u64> {
        let mut waiting = self.queue.lock();
        if waiting.jobs.len() >= self.max_queued {
            metrics::counter!(METRIC_PATH_SEARCHES, RESULT_LABEL => RESULT_REFUSED).increment(1);
            return None;
        }
        let id = self.next_id.fetch_add(1, atomic::Ordering::Relaxed);
        let asked = Instant::now();
        waiting.jobs.push_back(PathJob {
            mob,
            id,
            from,
            to,
            max_slope_deg,
            radius_m,
            off_map,
            asked,
            first_asked: asked,
        });
        self.queued
            .store(waiting.jobs.len(), atomic::Ordering::Release);
        if waiting.closed {
            // Every thread ended: the mob gets no answer and asks again.
            tracing::warn!(mob, "no path search thread is left");
        }
        drop(waiting);
        self.queue.ready.notify_one();
        Some(id)
    }

    /// Undying (path asks): where ask `id` is.
    pub fn state(&self, id: u64) -> AskState {
        let waiting = self.queue.lock();
        if waiting.jobs.iter().any(|job| job.id == id) {
            AskState::Queued
        } else if waiting.running.contains(&id) {
            AskState::Running
        } else {
            AskState::Gone
        }
    }

    /// Undying (path asks): brings ask `id`, while it waits for a thread, up to date: the way
    /// from `from` to `to` for `max_slope_deg`, `radius_m` and `off_map` as [`Self::ask`] takes
    /// them, its life from now, in its place in the queue. Whether it still waited (`false`: a
    /// thread took it, or it is gone).
    pub fn refresh(
        &self,
        id: u64,
        from: Position,
        to: Position,
        max_slope_deg: Option<f32>,
        radius_m: f32,
        off_map: bool,
    ) -> bool {
        let mut waiting = self.queue.lock();
        let Some(job) = waiting.jobs.iter_mut().find(|job| job.id == id) else {
            return false;
        };
        job.from = from;
        job.to = to;
        job.max_slope_deg = max_slope_deg;
        job.radius_m = radius_m;
        job.off_map = off_map;
        job.asked = Instant::now();
        true
    }

    /// Undying: asks taken since the start and asks waiting for a thread (`!stats`).
    pub fn load(&self) -> (u64, usize) {
        (
            self.next_id.load(atomic::Ordering::Relaxed),
            self.queued.load(atomic::Ordering::Relaxed),
        )
    }

    /// The answers that came in since the last call.
    pub fn answers(&self) -> Vec<PathAnswer> {
        self.answers
            .lock()
            .map(|answers| answers.try_iter().collect())
            .unwrap_or_default()
    }
}

/// A thread of a [`PathPool`]: it searches the asks of `queue` over `ground` with `options` and
/// sends their answers to `done`, until the pool is gone.
fn search_jobs(
    queue: &Queue,
    queued: &AtomicUsize,
    done: &mpsc::Sender<PathAnswer>,
    ground: &dyn Ground,
    life: Duration,
    options: SearchOptions,
    given_up_below: &AtomicU64,
) {
    let given_up = |id: u64| id < given_up_below.load(atomic::Ordering::Acquire);
    loop {
        let job = {
            let mut waiting = queue.lock();
            loop {
                if waiting.closed {
                    return;
                }
                if let Some(job) = waiting.jobs.pop_front() {
                    queued.store(waiting.jobs.len(), atomic::Ordering::Release);
                    waiting.running.push(job.id);
                    break job;
                }
                waiting = queue
                    .ready
                    .wait(waiting)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let finished = || queue.lock().running.retain(|id| *id != job.id);
        let waited = job.asked.elapsed();
        let wait_us = u64::try_from(job.first_asked.elapsed().as_micros()).unwrap_or(u64::MAX);
        metrics::counter!(METRIC_PATH_ASK_WAIT_MICROS).increment(wait_us);
        if waited > life {
            metrics::counter!(METRIC_PATH_SEARCHES, RESULT_LABEL => RESULT_STALE).increment(1);
            finished();
            continue;
        }
        if given_up(job.id) {
            metrics::counter!(METRIC_PATH_SEARCHES, RESULT_LABEL => RESULT_GIVEN_UP).increment(1);
            finished();
            continue;
        }
        let started = Instant::now();
        take_search_work();
        let plan = find_path_until(
            &SizedGround::new(ground, job.radius_m),
            job.from,
            job.to,
            job.max_slope_deg,
            job.off_map,
            options,
            &|| given_up(job.id),
        );
        if given_up(job.id) {
            metrics::counter!(METRIC_PATH_SEARCHES, RESULT_LABEL => RESULT_GIVEN_UP).increment(1);
            finished();
            continue;
        }
        let result = if plan.as_ref().is_some_and(|plan| plan.complete) {
            RESULT_FOUND
        } else {
            RESULT_NONE
        };
        metrics::counter!(METRIC_PATH_SEARCHES, RESULT_LABEL => result).increment(1);
        let micros = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        metrics::counter!(METRIC_PATH_SEARCH_MICROS).increment(micros);
        metrics::counter!(METRIC_PATH_SEARCH_RESULT_MICROS, RESULT_LABEL => result)
            .increment(micros);
        let (cells, lines) = take_search_work();
        metrics::counter!(METRIC_PATH_SEARCH_CELLS, RESULT_LABEL => result).increment(cells);
        metrics::counter!(METRIC_PATH_SEARCH_LINES).increment(lines);
        tracing::debug!(
            target: PATH_ASK_LOG,
            mob = job.mob,
            id = job.id,
            result,
            partial = plan.is_some(),
            cells,
            lines,
            micros,
            wait_us,
            distance_m = job.from.horizontal_distance(job.to),
            "path answer"
        );
        let answer = PathAnswer {
            mob: job.mob,
            id: job.id,
            plan,
        };
        // The answer is sent before the ask leaves the running ones, so that an asker that finds
        // its ask gone finds its answer too.
        let sent = done.send(answer);
        finished();
        if sent.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use nw_sim_core::walk_map::MOB_BODY;

    use super::*;

    const GROUND_Z: f32 = 10.0;

    fn at(x: f32, y: f32) -> Position {
        Position { x, y, z: GROUND_Z }
    }

    /// Flat ground with walls: a mob may not stand inside any of `walls` (x and y ranges).
    struct Walls(Vec<([f32; 2], [f32; 2])>);

    impl Ground for Walls {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn no_stand(&self, feet: Position) -> bool {
            self.0
                .iter()
                .any(|(x, y)| (x[0]..=x[1]).contains(&feet.x) && (y[0]..=y[1]).contains(&feet.y))
        }
    }

    #[test]
    fn a_pool_leaves_cores_to_the_tick_and_takes_few_threads() {
        assert_eq!(pool_threads(1), 1, "at least one thread");
        assert_eq!(pool_threads(SPARE_CORES), 1);
        assert_eq!(pool_threads(SPARE_CORES + 3), 3);
        assert_eq!(pool_threads(8), MAX_POOL_THREADS, "the game VM's 8 cores");
        assert_eq!(pool_threads(64), MAX_POOL_THREADS);
    }

    /// Two walls across the straight way, with gaps at opposite ends: no one turn passes.
    fn two_walls() -> Walls {
        Walls(vec![
            ([4.0, 5.0], [-20.0, 6.0]),
            ([9.0, 10.0], [-6.0, 20.0]),
        ])
    }

    /// Flat ground whose walk map closes a ring around the origin, the middle open.
    struct MapRing;

    impl MapRing {
        const FROM_M: f32 = 1.0;
        const TO_M: f32 = 3.0;

        fn closed(feet: Position) -> bool {
            (Self::FROM_M..=Self::TO_M).contains(&feet.horizontal_distance(at(0.0, 0.0)))
        }
    }

    impl Ground for MapRing {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn no_stand(&self, feet: Position) -> bool {
            Self::closed(feet)
        }

        fn closed_by_walk_map(&self, feet: Position) -> bool {
            Self::closed(feet)
        }
    }

    #[test]
    fn a_search_from_a_pocket_of_the_walk_map_gives_the_way_without_the_map() {
        let plan = find_path(&MapRing, at(0.0, 0.0), at(10.0, 0.0), None, false).expect("a way");
        assert!(plan.complete && plan.off_map, "{plan:?}");
        // A wall of solids is no pocket of the map: the search stays on the map.
        let around = find_path(&two_walls(), at(0.0, 0.0), at(14.0, 0.0), None, false)
            .expect("a way around");
        assert!(!around.off_map);
    }

    fn walk_is_free(ground: &dyn Ground, from: Position, plan: &PathPlan) -> bool {
        let mut last = from;
        plan.points.iter().all(|point| {
            let free = floor_line(ground, last, *point, None).is_some();
            last = *point;
            free
        })
    }

    #[test]
    fn a_way_goes_around_two_walls_that_no_one_turn_passes() {
        let ground = two_walls();
        let (from, to) = (at(0.0, 0.0), at(14.0, 0.0));
        assert!(
            floor_line(&ground, from, to, None).is_none(),
            "the straight way is closed"
        );
        let plan = find_path(&ground, from, to, None, false).expect("a way");
        assert!(plan.complete);
        let end = *plan.points.last().expect("points");
        assert!(end.horizontal_distance(to) < 0.1, "{end:?}");
        assert!(walk_is_free(&ground, from, &plan));
        assert!(
            plan.points.len() < 12,
            "pulled straight: {}",
            plan.points.len()
        );
    }

    #[test]
    fn a_closed_goal_gives_the_way_to_the_place_nearest_it() {
        // A box of walls around the goal; its west wall is the nearest to the goal.
        let ground = Walls(vec![
            ([18.0, 19.0], [-6.0, 6.0]),
            ([25.0, 26.0], [-6.0, 6.0]),
            ([18.0, 26.0], [5.0, 6.0]),
            ([18.0, 26.0], [-6.0, -5.0]),
        ]);
        let (from, to) = (at(0.0, 0.0), at(22.0, 0.0));
        let plan = find_path(&ground, from, to, None, false).expect("a partial way");
        assert!(!plan.complete);
        let end = *plan.points.last().expect("points");
        assert!(end.x < 18.0 && end.x > 15.5, "stands at the wall: {end:?}");
        assert!(walk_is_free(&ground, from, &plan));
    }

    #[test]
    fn no_step_nearer_gives_no_way_and_a_walked_way_ends() {
        let ground = Walls(vec![([-2.0, 2.0], [-2.0, 2.0])]);
        // The mob stands in a closed place it may walk out of: the goal is behind it.
        let shut = Walls(vec![([0.5, 100.0], [-100.0, 100.0])]);
        assert!(find_path(&shut, at(0.0, 0.0), at(10.0, 0.0), None, false).is_none());
        let mut plan = find_path(&ground, at(-6.0, 0.0), at(6.0, 0.0), None, false).expect("a way");
        while plan.next_point().is_some() {
            plan.advance();
        }
        assert!(plan.walked());
    }

    /// How long a test waits for the answers of a pool, at most.
    const ANSWER_WAIT: Duration = Duration::from_secs(10);
    /// How often a test looks for the answers of a pool.
    const ANSWER_POLL: Duration = Duration::from_millis(5);

    /// The first `count` answers of `pool`, waited for up to [`ANSWER_WAIT`].
    fn answers_of(pool: &PathPool, count: usize) -> Vec<PathAnswer> {
        let until = Instant::now() + ANSWER_WAIT;
        let mut answers = Vec::new();
        while answers.len() < count && Instant::now() < until {
            answers.extend(pool.answers());
            std::thread::sleep(ANSWER_POLL);
        }
        answers
    }

    #[test]
    fn a_pool_gives_each_ask_the_way_of_a_search_on_the_tick() {
        const MOB: u64 = 9;
        const THREADS: usize = 2;
        let pool = PathPool::new(Arc::new(two_walls()), THREADS, ANSWER_WAIT).expect("a pool");
        let asks = [(at(0.0, 0.0), at(14.0, 0.0)), (at(-6.0, 0.0), at(6.0, 0.0))];
        let ids: Vec<u64> = asks
            .iter()
            .map(|&(from, to)| pool.ask(MOB, from, to, None, MOB_BODY.radius_m, false))
            .collect::<Option<_>>()
            .expect("the pool takes every ask");
        let mut answers = answers_of(&pool, asks.len());
        answers.sort_by_key(|answer| answer.id);
        assert_eq!(answers.len(), asks.len(), "every ask is answered");
        for ((answer, id), (from, to)) in answers.iter().zip(ids).zip(asks) {
            assert_eq!((answer.mob, answer.id), (MOB, id));
            assert_eq!(answer.plan, find_path(&two_walls(), from, to, None, false));
        }
    }

    /// Ground with a deck [`Deck::RISE_M`] over it (x and y within [`Deck::SIDE_M`] of the
    /// origin): a body on the deck stands on it, one under it on the ground.
    struct Deck;

    impl Deck {
        const RISE_M: f32 = 2.5;
        const SIDE_M: f32 = 6.0;
        /// How far over its feet a body finds a floor (the level ground's search, Inferred for
        /// the test).
        const SEARCH_ABOVE_M: f32 = 1.3;
    }

    impl Ground for Deck {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
            let deck = GROUND_Z + Deck::RISE_M;
            let over = x.abs() <= Deck::SIDE_M && y.abs() <= Deck::SIDE_M;
            Some(if over && deck <= z + Deck::SEARCH_ABOVE_M {
                deck
            } else {
                GROUND_Z
            })
        }
    }

    /// The options of a search whose way is pulled straight on its own floors.
    const SAME_FLOOR: SearchOptions = SearchOptions {
        same_floor_pulls: true,
        ..MOB_SEARCH
    };

    #[test]
    fn a_same_floor_way_reaches_each_place_on_its_floor() {
        let from = Position {
            z: GROUND_Z + Deck::RISE_M,
            ..at(1.0, 1.0)
        };
        let to = at(3.0, 3.0);
        let plan = find_path_with(&Deck, from, to, None, false, SAME_FLOOR).expect("a way");
        assert!(plan.complete, "{plan:?}");
        let mut last = from;
        for point in &plan.points {
            let end = floor_line(&Deck, last, *point, None).expect("a free leg");
            assert!(
                (end.z - point.z).abs() <= GOAL_HEIGHT_M,
                "the leg from {last:?} ends at {end:?}, on another floor than {point:?}"
            );
            last = *point;
        }
    }

    #[test]
    fn a_pool_with_options_answers_as_its_search() {
        let pool =
            PathPool::with_options(Arc::new(Deck), 1, ANSWER_WAIT, SAME_FLOOR).expect("a pool");
        let from = Position {
            z: GROUND_Z + Deck::RISE_M,
            ..at(1.0, 1.0)
        };
        let to = at(3.0, 3.0);
        let id = pool
            .ask(1, from, to, None, MOB_BODY.radius_m, false)
            .expect("an ask");
        let answers = answers_of(&pool, 1);
        assert_eq!(answers.len(), 1, "the ask is answered");
        assert_eq!(answers[0].id, id);
        assert_eq!(
            answers[0].plan,
            find_path_with(&Deck, from, to, None, false, SAME_FLOOR)
        );
    }

    #[test]
    fn a_goal_beyond_the_search_radius_gets_no_whole_way() {
        let from = at(0.0, 0.0);
        let edge = SEARCH_RADIUS_M + GOAL_REACH_M;
        assert!(may_end_at(from, at(edge, 0.0), MOB_SEARCH));
        assert!(!may_end_at(from, at(edge + 0.1, 0.0), MOB_SEARCH));
        // Open flat ground: the far goal gets only a partial way, the near one a whole way.
        let open = Walls(Vec::new());
        let far = find_path(&open, from, at(edge + CELL_M, 0.0), None, false).expect("a part");
        assert!(!far.complete, "{far:?}");
        let near = find_path(&open, from, at(edge - CELL_M, 0.0), None, false).expect("a way");
        assert!(near.complete, "{near:?}");
    }

    /// A ground whose every answer waits until [`Gate::open`] is set, so that a pool's
    /// threads hold their first asks.
    struct Gate(std::sync::atomic::AtomicBool);

    impl Ground for Gate {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            while !self.0.load(atomic::Ordering::Acquire) {
                std::thread::sleep(ANSWER_POLL);
            }
            Some(GROUND_Z)
        }
    }

    #[test]
    fn a_full_pool_refuses_an_ask_at_once_and_takes_asks_again_as_it_empties() {
        const THREADS: usize = 1;
        let gate = Arc::new(Gate(std::sync::atomic::AtomicBool::new(false)));
        let pool = PathPool::new(
            Arc::clone(&gate) as Arc<dyn Ground + Send + Sync>,
            THREADS,
            ANSWER_WAIT,
        )
        .expect("a pool");
        let ask = || {
            pool.ask(
                1,
                at(0.0, 0.0),
                at(3.0, 0.0),
                None,
                MOB_BODY.radius_m,
                false,
            )
        };
        // The thread takes one ask and waits at the gate; the rest wait in the queue.
        let first = ask().expect("the first ask");
        let until = Instant::now() + ANSWER_WAIT;
        while pool.queued.load(atomic::Ordering::Acquire) > 0 && Instant::now() < until {
            std::thread::sleep(ANSWER_POLL);
        }
        let queued: Vec<u64> = (0..THREADS * MAX_QUEUED_PER_THREAD)
            .map(|_| ask().expect("a queued ask"))
            .collect();
        assert_eq!(ask(), None, "the full pool refuses the next ask");
        gate.0.store(true, atomic::Ordering::Release);
        let answers = answers_of(&pool, queued.len() + 1);
        let mut ids: Vec<u64> = answers.iter().map(|answer| answer.id).collect();
        ids.sort_unstable();
        let mut asked = vec![first];
        asked.extend(queued);
        assert_eq!(ids, asked, "every ask it took is answered");
        assert!(ask().is_some(), "the empty pool takes asks again");
    }

    #[test]
    fn a_waiting_ask_is_brought_up_to_date_in_its_place_and_its_state_is_known() {
        let gate = Arc::new(Gate(std::sync::atomic::AtomicBool::new(false)));
        let pool = PathPool::new(
            Arc::clone(&gate) as Arc<dyn Ground + Send + Sync>,
            1,
            ANSWER_WAIT,
        )
        .expect("a pool");
        let ask = |to: Position| {
            pool.ask(1, at(0.0, 0.0), to, None, MOB_BODY.radius_m, false)
                .expect("an ask")
        };
        let first = ask(at(3.0, 0.0));
        let until = Instant::now() + ANSWER_WAIT;
        while pool.state(first) != AskState::Running && Instant::now() < until {
            std::thread::sleep(ANSWER_POLL);
        }
        assert_eq!(pool.state(first), AskState::Running, "the thread holds it");
        let second = ask(at(4.0, 0.0));
        assert_eq!(pool.state(second), AskState::Queued);
        let (from, to) = (at(1.0, 0.0), at(5.0, 0.0));
        assert!(pool.refresh(second, from, to, None, MOB_BODY.radius_m, false));
        assert!(
            !pool.refresh(first, from, to, None, MOB_BODY.radius_m, false),
            "a running ask is not changed"
        );
        gate.0.store(true, atomic::Ordering::Release);
        let mut answers = answers_of(&pool, 2);
        answers.sort_by_key(|answer| answer.id);
        assert_eq!(
            answers.iter().map(|answer| answer.id).collect::<Vec<_>>(),
            vec![first, second]
        );
        assert_eq!(
            answers[1].plan,
            find_path(&*gate, from, to, None, false),
            "the way of the ask as it was brought up to date"
        );
        assert_eq!(pool.state(first), AskState::Gone);
        assert_eq!(pool.state(second), AskState::Gone);
        assert!(pool.has_room());
    }

    #[test]
    fn a_pool_drops_an_ask_older_than_its_life() {
        let pool = PathPool::new(Arc::new(two_walls()), 1, Duration::ZERO).expect("a pool");
        pool.ask(
            1,
            at(0.0, 0.0),
            at(14.0, 0.0),
            None,
            MOB_BODY.radius_m,
            false,
        );
        std::thread::sleep(ANSWER_POLL * 20);
        assert_eq!(pool.answers(), Vec::new(), "no answer to an old ask");
    }

    /// Undying (T389): open flat ground that counts its height reads and takes 20 us for each,
    /// so that a wide search runs for many seconds; a closed box holds the place x 300.
    struct SlowGround(AtomicUsize);

    impl Ground for SlowGround {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            self.0.fetch_add(1, atomic::Ordering::Relaxed);
            std::thread::sleep(Duration::from_micros(20));
            Some(GROUND_Z)
        }

        fn no_stand(&self, feet: Position) -> bool {
            (295.0..=305.0).contains(&feet.x) && (-5.0..=5.0).contains(&feet.y)
        }
    }

    #[test]
    fn a_given_up_search_stops_sends_no_answer_and_frees_its_thread() {
        const WIDE: SearchOptions = SearchOptions {
            radius_m: 400.0,
            max_expanded: 1_000_000,
            same_floor_pulls: true,
        };
        let ground = Arc::new(SlowGround(AtomicUsize::new(0)));
        let pool = PathPool::with_options(
            Arc::clone(&ground) as Arc<dyn Ground + Send + Sync>,
            1,
            ANSWER_WAIT * 6,
            WIDE,
        )
        .expect("a pool");
        let ask = |to: Position| pool.ask(1, at(0.0, 0.0), to, None, MOB_BODY.radius_m, false);
        let boxed = ask(at(300.0, 0.0)).expect("the first ask");
        // The search runs: the ground is read.
        let until = Instant::now() + ANSWER_WAIT;
        while ground.0.load(atomic::Ordering::Relaxed) == 0 && Instant::now() < until {
            std::thread::sleep(ANSWER_POLL);
        }
        let near = ask(at(3.0, 0.0)).expect("the second ask");
        let queued = ask(at(4.0, 0.0)).expect("the third ask");
        pool.give_up_through(boxed);
        let started = Instant::now();
        let answers = answers_of(&pool, 2);
        let ids: Vec<u64> = answers.iter().map(|answer| answer.id).collect();
        assert_eq!(ids, vec![near, queued], "no answer to the given-up ask");
        assert!(
            started.elapsed() < ANSWER_WAIT,
            "the thread was freed: {:?}",
            started.elapsed()
        );
        // Giving up an older id later does not take back a newer give-up.
        pool.give_up_through(0);
        let last = ask(at(2.0, 0.0)).expect("a fourth ask");
        assert_eq!(answers_of(&pool, 1)[0].id, last);
    }

    #[test]
    fn a_search_that_is_never_stopped_is_the_search_with_options() {
        let walls = two_walls();
        let (from, to) = (at(0.0, 0.0), at(14.0, 0.0));
        assert_eq!(
            find_path_until(&walls, from, to, None, false, MOB_SEARCH, &|| false),
            find_path(&walls, from, to, None, false)
        );
    }

    /// Undying (t-08): [`two_walls`] whose floor and wall asks are counted.
    struct CountedWalls(Walls, Arc<AtomicUsize>);

    impl Ground for CountedWalls {
        fn height_at(&self, x: f32, y: f32) -> Option<f32> {
            self.0.height_at(x, y)
        }

        fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
            self.1.fetch_add(1, atomic::Ordering::Relaxed);
            self.0.floor_at(x, y, z)
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            self.1.fetch_add(1, atomic::Ordering::Relaxed);
            self.0.blocked(from, to)
        }

        fn no_stand(&self, feet: Position) -> bool {
            self.0.no_stand(feet)
        }
    }

    /// Undying (t-08): a pool thread keeps the floor and wall answers of its ground across its
    /// searches: the same ask again gives the same way without asking the ground again. A search
    /// off a pool thread keeps nothing past itself, as before.
    #[test]
    fn a_pool_thread_keeps_floor_and_wall_answers_across_its_searches() {
        let (from, to) = (at(0.0, 0.0), at(14.0, 0.0));
        let asks = Arc::new(AtomicUsize::new(0));
        let ground = CountedWalls(two_walls(), Arc::clone(&asks));
        let mut direct = Vec::new();
        for _ in 0..2 {
            let before = asks.load(atomic::Ordering::Relaxed);
            let plan = find_path(&ground, from, to, None, false);
            assert_eq!(plan, find_path(&two_walls(), from, to, None, false));
            direct.push(asks.load(atomic::Ordering::Relaxed) - before);
        }
        assert!(direct[0] > 0 && direct[0] == direct[1], "{direct:?}");
        let pool = PathPool::new(Arc::new(ground), 1, ANSWER_WAIT).expect("a pool");
        let mut pooled = Vec::new();
        for _ in 0..2 {
            let before = asks.load(atomic::Ordering::Relaxed);
            pool.ask(1, from, to, None, MOB_BODY.radius_m, false)
                .expect("room");
            let answers = answers_of(&pool, 1);
            assert_eq!(answers.len(), 1);
            assert_eq!(answers[0].plan, find_path(&two_walls(), from, to, None, false));
            pooled.push(asks.load(atomic::Ordering::Relaxed) - before);
        }
        if thread_cache_on() {
            assert_eq!(pooled, vec![direct[0], 0]);
        } else {
            assert_eq!(pooled, direct);
        }
    }

    /// Undying (t-08): a thread's kept answers are forgotten at their limit.
    #[test]
    fn a_thread_forgets_its_kept_answers_at_their_limit() {
        THREAD_KEPT.with(|kept| *kept.borrow_mut() = Some(ThreadKept::default()));
        let limit = u32::try_from(MAX_THREAD_KEPT).expect("a limit");
        for index in 0..=limit {
            thread_kept([index, 0, 0], |kept| &mut kept.floors, || Some(1.0));
        }
        let again = thread_kept([limit, 0, 0], |kept| &mut kept.floors, || Some(2.0));
        let kept = THREAD_KEPT.with(|kept| kept.borrow_mut().take().map(|kept| kept.floors.len()));
        assert_eq!((kept, again), (Some(1), Some(1.0)));
    }
}
