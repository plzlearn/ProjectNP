// SPDX-License-Identifier: AGPL-3.0-or-later
//! The mob walk map: where a mob body may stand (the walk map plan, phase 1).
//!
//! The retail server walked its mobs on a navigation mesh that no file of the client holds
//! (findings `2026-11-24-walk-map-phase0.md`). This module is the rule of our own map: one place
//! is on the map when a body of the mob's size stands there on the level's ground. The rule
//! reads only [`Ground`], so the sim and the tool that checks the map against retail mob places
//! (`mapcheck`, the tools repository's `walk-map/`) use the same code.
//!
//! The sim's mobs walk on [`WalkMapGround`]: their ground with the map as one more reason why a
//! mob may not stand at a place ([`Ground::no_stand`]). The sim's floor checks already refuse a
//! step from a place where a mob may stand to one where it may not, and let a mob that stands in
//! such a place walk out, so the map needs no other rule of its own there. The layer is off
//! unless the sim's configuration turns it on.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::movement::{Ground, Position};
use crate::walk_map_file::WalkMapFile;

/// The distance between the points of the ground that the rule looks at around the feet (our
/// engineering limit: half of the common body radius of 0.5 m).
pub const RING_STEP_M: f32 = 0.25;
/// A body stands on a floor this near its feet (our engineering limit: the measure's own limit
/// for "on our floor").
pub const ON_FLOOR_M: f32 = 0.3;
/// The line of a body's side is this far over the step height, so that a ledge the mob may step
/// up is no wall for it (our engineering limit).
const OVER_STEP_M: f32 = 0.05;

/// The body of the sim's mob map: the values measured from retail mobs on our floor (findings
/// `2026-11-24-walk-map-phase0.md`): the radius of section 7 (with 0.25 m the map holds 99.33 to
/// 99.87 % of the places of moving retail mobs in 51 open world and 3 expedition captures; with
/// the slices' `m_agentRadius` of 0.5 m three of five sets are under 99 %), the step of section 4
/// (755,544 retail moves: 1,095 rise 0.25 to 0.30 m, 101 rise 0.30 to 0.35 m) and the slope of
/// section 7 (moving samples per 5 degrees: 797 at 45 to 50, then 237 and 74). The height is
/// Inferred (a standing humanoid): the retail builder's value is Unknown.
pub const MOB_BODY: Body = Body {
    radius_m: 0.25,
    height_m: 1.6,
    step_m: 0.3,
    max_slope_deg: 50.0,
};
/// The side of a cell of the map that [`WalkMapGround`] keeps (the rule's own grid step).
pub const CELL_M: f32 = RING_STEP_M;
/// The height of one layer of kept cells: a bridge and the ground under it are two layers (our
/// engineering limit: under the body height).
pub const LAYER_M: f32 = 1.0;
/// Undying (walk map file): the most floors [`cell_floor`] looks through, top down, for the
/// floor of a layer (our engineering limit: a layer's band holds one or two floors).
const MAX_LAYER_PROBES: usize = 4;
/// Undying (walk map file): how far under a floor found the next look of [`cell_floor`] starts,
/// m (our engineering limit: two floors this near are one).
const PROBE_GAP_M: f32 = 0.05;

/// The walk map's body radius of each mob kind that retail shows wider than [`MOB_BODY`]'s
/// (`walk_map_kinds.tsv`: the kind's creature slice asset, its moving retail places, the share
/// of them on the map per radius, its radius). Measured 2026-11-29 by `mapcheck` over 1,220 retail
/// ledgers (findings `2026-11-24-walk-map-phase0.md`, section 14): 379 kinds with 300 or more
/// moving places, 177 of them wider (113 at 0.5 m, 36 at 0.75 m, 28 at 1 m). Live 2026-11-29
/// 21:44:13: a `Withered_Beetle` stood 0.4 m from the Preiddeu Farms gate wall, seen half in
/// it; retail beetles of its kind keep 0.5 m (99.51 % of 4,283 moving places on the map of 0.5 m).
const KIND_TABLE: &str = include_str!("walk_map_kinds.tsv");
/// The columns of a [`KIND_TABLE`] line: the asset and the radius.
const KIND_ASSET_COLUMN: usize = 0;
const KIND_RADIUS_COLUMN: usize = 3;
/// A comment line of [`KIND_TABLE`] starts so.
const KIND_COMMENT: char = '#';
/// The bytes of a creature slice asset.
const ASSET_LEN: usize = 16;
/// Hex digits per byte.
const HEX_DIGITS: usize = 2;
/// The base of a hex digit.
const HEX_RADIX: u32 = 16;

/// The kinds of [`KIND_TABLE`], read once.
fn kind_radii() -> &'static HashMap<[u8; ASSET_LEN], f32> {
    static KINDS: std::sync::OnceLock<HashMap<[u8; ASSET_LEN], f32>> = std::sync::OnceLock::new();
    KINDS.get_or_init(|| {
        KIND_TABLE
            .lines()
            .filter(|line| !line.starts_with(KIND_COMMENT) && !line.trim().is_empty())
            .filter_map(|line| {
                let columns: Vec<&str> = line.split('\t').collect();
                let asset = asset_of(columns.get(KIND_ASSET_COLUMN)?)?;
                let radius = columns.get(KIND_RADIUS_COLUMN)?.parse().ok()?;
                Some((asset, radius))
            })
            .collect()
    })
}

/// The asset of 32 hex digits `hex`.
fn asset_of(hex: &str) -> Option<[u8; ASSET_LEN]> {
    if hex.len() != ASSET_LEN * HEX_DIGITS {
        return None;
    }
    let mut asset = [0; ASSET_LEN];
    for (index, byte) in asset.iter_mut().enumerate() {
        let digits = hex.get(index * HEX_DIGITS..(index + 1) * HEX_DIGITS)?;
        *byte = u8::from_str_radix(digits, HEX_RADIX).ok()?;
    }
    Some(asset)
}

/// The walk map's body radius of a mob of creature slice asset `asset`, m: its kind's measured
/// radius ([`KIND_TABLE`]), else [`MOB_BODY`]'s.
pub fn kind_radius_m(asset: &[u8; ASSET_LEN]) -> f32 {
    kind_radii()
        .get(asset)
        .copied()
        .unwrap_or(MOB_BODY.radius_m)
}

/// The size and the limits of the body that a map is for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Body {
    /// Its radius: no solid and no ledge is this near its middle.
    pub radius_m: f32,
    /// Its height: no solid is over its feet up to here.
    pub height_m: f32,
    /// The highest ledge it steps up or down without a fall.
    pub step_m: f32,
    /// The steepest floor it stands on, degrees.
    pub max_slope_deg: f32,
}

/// The points of the ground around the feet that the rule looks at: every point of a grid of
/// [`RING_STEP_M`] within `radius_m`, without the middle, nearest first; each as its grid cell
/// (east, north).
fn ring(radius_m: f32) -> Vec<(i32, i32)> {
    // A handful of grid steps.
    #[allow(clippy::cast_possible_truncation, reason = "a handful of grid steps")]
    let reach = (radius_m / RING_STEP_M).floor() as i32;
    let mut cells: Vec<(i32, i32)> = (-reach..=reach)
        .flat_map(|row| (-reach..=reach).map(move |column| (column, row)))
        .filter(|cell| *cell != (0, 0) && offset_m(*cell).2 <= radius_m)
        .collect();
    cells.sort_by(|left, right| offset_m(*left).2.total_cmp(&offset_m(*right).2));
    cells
}

/// A grid cell's offset from the feet, east and north, and its distance, m.
#[allow(clippy::cast_precision_loss, reason = "a handful of grid steps")]
fn offset_m(cell: (i32, i32)) -> (f32, f32, f32) {
    let (dx, dy) = (cell.0 as f32 * RING_STEP_M, cell.1 as f32 * RING_STEP_M);
    (dx, dy, dx.hypot(dy))
}

/// Why a place is not on the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Refusal {
    /// No floor is within [`ON_FLOOR_M`] of the feet.
    NoFloor,
    /// The feet are where a mob may not stand ([`Ground::no_stand`]).
    Closed,
    /// A solid is over the feet below the body's height.
    LowRoof,
    /// The ground has no floor at a point within the body's radius.
    NoFloorBeside,
    /// The floor at a point within the body's radius is higher or lower than a step and the
    /// slope allow: a ledge, a drop or a floor too steep.
    Ledge,
    /// A point within the body's radius is where a mob may not stand.
    ClosedBeside,
    /// A solid stands between the body's middle and a point within its radius.
    Wall,
}

/// Whether a body of the size `body` stands with its feet at `feet`: `Ok` with the floor's
/// height, or the first reason why not.
///
/// The rule, in this order:
/// 1. a floor is within [`ON_FLOOR_M`] of the feet, and the place is not closed for a mob;
/// 2. no solid is over the feet from the step height to the body's height;
/// 3. at each point of [`ring`]: the ground has a floor; from the floor of the grid point one
///    step nearer the feet, that floor is no more than a step up or down, or the slope's rise
///    over that step when it is more; the point is not closed for a mob; and no solid stands on
///    the lines from the body's middle to the point at the step height and at the body's height
///    (both lines follow the floor, so a slope is no wall).
pub fn stands(ground: &dyn Ground, feet: Position, body: &Body) -> Result<f32, Refusal> {
    match stands_to(ground, feet, body)? {
        (floor, None) => Ok(floor),
        (_, Some((_, refusal))) => Err(refusal),
    }
}

/// Undying (walk map file): [`stands`] for a body of `body` and every narrower one at once: `Err`
/// with a refusal at the middle (one for every radius), else the floor and the first point of
/// the ring that refuses, as its distance from the feet and its reason. The ring of a radius is
/// the ring of a wider one up to that radius, in the same order, so a body of radius `r` stands
/// when no point refuses or the first that does is farther than `r`.
pub fn stands_to(
    ground: &dyn Ground,
    feet: Position,
    body: &Body,
) -> Result<(f32, Option<(f32, Refusal)>), Refusal> {
    let floor = ground
        .floor_at(feet.x, feet.y, feet.z)
        .filter(|floor| (feet.z - floor).abs() <= ON_FLOOR_M)
        .ok_or(Refusal::NoFloor)?;
    let middle = Position { z: floor, ..feet };
    if ground.no_stand(middle) {
        return Err(Refusal::Closed);
    }
    let at_height = |place: Position, height: f32| Position {
        z: place.z + height,
        ..place
    };
    let side_low = body.step_m + OVER_STEP_M;
    if ground
        .first_solid(
            at_height(middle, side_low),
            at_height(middle, body.height_m),
        )
        .is_some()
    {
        return Err(Refusal::LowRoof);
    }
    let rise_per_m = body.max_slope_deg.to_radians().tan();
    let mut floors: Vec<((i32, i32), f32)> = vec![((0, 0), floor)];
    for cell in ring(body.radius_m) {
        let (dx, dy, distance) = offset_m(cell);
        let refused = |refusal| Ok((floor, Some((distance, refusal))));
        let (x, y) = (feet.x + dx, feet.y + dy);
        let nearer = (cell.0 - cell.0.signum(), cell.1 - cell.1.signum());
        let from = floors
            .iter()
            .find(|(known, _)| *known == nearer)
            .map_or(floor, |(_, height)| *height);
        let Some(beside) = ground.floor_at(x, y, from + body.step_m) else {
            return refused(Refusal::NoFloorBeside);
        };
        let hop_m = offset_m((cell.0 - nearer.0, cell.1 - nearer.1)).2;
        if (beside - from).abs() > body.step_m.max(rise_per_m * hop_m) {
            return refused(Refusal::Ledge);
        }
        let point = Position { x, y, z: beside };
        if ground.no_stand(point) {
            return refused(Refusal::ClosedBeside);
        }
        for height in [side_low, body.height_m] {
            if ground
                .first_solid(at_height(middle, height), at_height(point, height))
                .is_some()
            {
                return refused(Refusal::Wall);
            }
        }
        floors.push((cell, beside));
    }
    Ok((floor, None))
}

/// Undying (walk map file): the cell of the map of a body of radius `radius_m` whose feet are at
/// `feet`: its column, row and height layer, and the radius, mm.
pub fn cell_key(feet: Position, radius_m: f32) -> CellKey {
    // Cells of a level of some kilometres.
    #[allow(
        clippy::cast_possible_truncation,
        reason = "cells of a level of some kilometres"
    )]
    (
        (feet.x / CELL_M).floor() as i32,
        (feet.y / CELL_M).floor() as i32,
        (feet.z / LAYER_M).round() as i32,
        radius_mm(radius_m),
    )
}

/// Undying (walk map file): a body radius as the map keys it, mm.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a radius of a few metres"
)]
pub fn radius_mm(radius_m: f32) -> u32 {
    (radius_m * MM_PER_M).round() as u32
}

/// Undying (walk map file): the middle of the cell of `column` and `row` (east, north), m.
#[allow(clippy::cast_precision_loss, reason = "a cell of a level")]
pub fn cell_middle(column: i32, row: i32) -> (f32, f32) {
    (
        (column as f32 + HALF_CELL) * CELL_M,
        (row as f32 + HALF_CELL) * CELL_M,
    )
}

/// The middle of a cell, in cells from its corner.
const HALF_CELL: f32 = 0.5;

/// Undying (walk map file): the floor at (`x`, `y`) that the map judges for height layer
/// `layer`: of the floors within half a layer and [`ON_FLOOR_M`] of the layer's height (the
/// floors a body of that layer may stand on), the nearest to that height, the higher of two as
/// near. They are found top down ([`Ground::floor_at`] gives the highest floor up to
/// `FLOOR_SEARCH_ABOVE_M` over the feet), at most [`MAX_LAYER_PROBES`] of them. `None` when no
/// floor is in that band.
///
/// The old map judged a cell at the feet of its first ask, so its answer hung on which mob asked
/// first; this floor is the same for every ask of the layer, so the map's answers can be built
/// ahead of time ([`crate::walk_map_file`]) and equal the live ones bit for bit.
pub fn cell_floor(ground: &dyn Ground, x: f32, y: f32, layer: i32) -> Option<f32> {
    // A layer of a level of some kilometres.
    #[allow(clippy::cast_precision_loss, reason = "a layer of a level")]
    let centre = layer as f32 * LAYER_M;
    let reach = LAYER_M * HALF_CELL + ON_FLOOR_M;
    let (low, high) = (centre - reach, centre + reach);
    let mut probe = high - FLOOR_SEARCH_ABOVE_M;
    let mut best: Option<f32> = None;
    for _ in 0..MAX_LAYER_PROBES {
        let Some(floor) = ground.floor_at(x, y, probe) else {
            break;
        };
        if floor < low {
            break;
        }
        if floor <= high && best.is_none_or(|known| (floor - centre).abs() < (known - centre).abs())
        {
            best = Some(floor);
        }
        let next = floor - PROBE_GAP_M - FLOOR_SEARCH_ABOVE_M;
        if next >= probe {
            break;
        }
        probe = next;
    }
    best
}

/// Undying (walk map file): how high over the feet [`Ground::floor_at`] finds a floor, m (the
/// level ground's `FLOOR_SEARCH_ABOVE_M`).
const FLOOR_SEARCH_ABOVE_M: f32 = nw_world::collision_index::FLOOR_SEARCH_ABOVE_M;

/// Undying (walk map file): the map's answer for a body of `body` with its feet on `floor` at the
/// middle (`x`, `y`) of a cell ([`stands`]).
pub fn judge_on_floor(ground: &dyn Ground, x: f32, y: f32, floor: f32, body: &Body) -> CellAnswer {
    match stands(ground, Position { x, y, z: floor }, body) {
        Ok(_) => CellAnswer::Open,
        Err(Refusal::NoFloor) => CellAnswer::AtFeet,
        Err(_) => CellAnswer::Closed,
    }
}

/// Undying (walk map file): [`judge_on_floor`] for a body of `body` at each radius of `radii_m`
/// (none wider than `body`'s), in one walk of the widest ring ([`stands_to`]).
pub fn judge_on_floor_radii(
    ground: &dyn Ground,
    x: f32,
    y: f32,
    floor: f32,
    body: &Body,
    radii_m: &[f32],
) -> Vec<CellAnswer> {
    let walked = stands_to(ground, Position { x, y, z: floor }, body);
    radii_m
        .iter()
        .map(|&radius_m| match walked {
            Ok((_, None)) => CellAnswer::Open,
            Ok((_, Some((distance, _)))) if distance > radius_m => CellAnswer::Open,
            Ok(_) => CellAnswer::Closed,
            Err(Refusal::NoFloor) => CellAnswer::AtFeet,
            Err(_) => CellAnswer::Closed,
        })
        .collect()
}

/// Undying (walk map file): the map's answer for the cell of `column` and `row` at height layer
/// `layer` for a body of `body`: the rule at the cell's middle, on the layer's floor there
/// ([`cell_floor`]); [`CellAnswer::AtFeet`] without one. The live map and the built file both
/// judge by this.
pub fn judge_cell(
    ground: &dyn Ground,
    column: i32,
    row: i32,
    layer: i32,
    body: &Body,
) -> CellAnswer {
    let (x, y) = cell_middle(column, row);
    cell_floor(ground, x, y, layer).map_or(CellAnswer::AtFeet, |floor| {
        judge_on_floor(ground, x, y, floor, body)
    })
}

/// Undying (walk map file): the map's asks answered by a built file since the start.
static FROM_FILE: AtomicU64 = AtomicU64::new(0);

/// Undying (walk map file): the map's asks answered by a built file since the start.
pub fn walk_map_file_hits() -> u64 {
    FROM_FILE.load(Ordering::Relaxed)
}

/// A ground with the walk map of `body` as one more reason why a mob may not stand at a place.
///
/// The map is made cell by cell as the mobs ask ([`CELL_M`] cells, one answer for each cell and
/// height layer): the rule runs at the cell's middle. A place with no floor near the feet is not
/// judged by the map (a mob in the air or on a deck over the height map keeps the sim's own
/// rules). A cell whose middle has no floor near the feet while the feet have one is cut by an
/// edge, and the rule runs at the feet of each ask there ([`CellAnswer::AtFeet`]): live
/// 2026-11-29 21:41:36 to 21:43:28, a pig of the Preiddeu Farms pen stood with its middle at the
/// face of the pen's fence (7612.58, 2959.02), a place the rule refuses (a ledge within its
/// radius), because the middle of its cell is on the fence's top, 1.07 m higher, where the rule
/// gave no answer and the cell was kept open.
#[derive(Debug)]
pub struct WalkMapGround<G> {
    ground: G,
    body: Body,
    enabled: bool,
    cells: KeptCells,
    /// Undying (walk map file): the map's answers built ahead of time for this level; a cell it
    /// does not hold is judged live.
    file: Option<Arc<WalkMapFile>>,
    /// Undying (tail1): cells over a tick's judge budget, for the judge thread.
    deferred: Mutex<Deferred>,
    /// Undying (tail1): a judge thread runs for this map, so the tick may defer cells.
    judged_off_tick: AtomicBool,
}

/// Undying (tail1): cells waiting for the judge thread, each once, with its body radius.
#[derive(Debug, Default)]
struct Deferred {
    cells: Vec<(CellKey, f32)>,
    waiting: HashSet<CellKey>,
}

/// Undying (tail1): the most cells waiting for the judge thread (our engineering limit; a cell
/// over it is asked again later).
const MAX_DEFERRED: usize = 100_000;
/// Undying (tail1): the judge thread's sleep when no cell waits.
const JUDGE_IDLE: Duration = Duration::from_millis(5);
/// Undying (tail1): the cells the judge thread takes at once.
const JUDGE_BATCH: usize = 256;

thread_local! {
    /// Undying (tail1): this thread's judge budget in the tick and the time it spent, ns.
    static TICK_BUDGET: Cell<Option<(u64, u64)>> = const { Cell::new(None) };
}

/// Undying (tail1): cells the tick left to the judge thread since the start.
static DEFERRED: AtomicU64 = AtomicU64::new(0);

/// Undying (tail1): cells the tick left to the judge thread since the start.
pub fn walk_map_deferred() -> u64 {
    DEFERRED.load(Ordering::Relaxed)
}

/// Undying (tail1): while it lives, this thread judges cells for at most `budget`; a map with a
/// judge thread then answers as its ground alone and leaves the cell to that thread. Live
/// 2026-12-05: a mob tick of up to 250 ms on the loop thread was mostly cell judging.
#[derive(Debug)]
pub struct TickBudget(Option<(u64, u64)>);

impl TickBudget {
    /// Starts a budget on this thread (`None`: no limit).
    pub fn start(budget: Option<Duration>) -> Self {
        let budget = budget.map(|b| (u64::try_from(b.as_nanos()).unwrap_or(u64::MAX), 0));
        Self(TICK_BUDGET.with(|cell| cell.replace(budget)))
    }
}

impl Drop for TickBudget {
    fn drop(&mut self) {
        TICK_BUDGET.with(|cell| cell.set(self.0));
    }
}

fn over_budget() -> bool {
    TICK_BUDGET.with(|cell| cell.get().is_some_and(|(budget, spent)| spent >= budget))
}

fn spend_budget(nanos: u64) {
    TICK_BUDGET.with(|cell| {
        if let Some((budget, spent)) = cell.get() {
            cell.set(Some((budget, spent.saturating_add(nanos))));
        }
    });
}

/// Undying (mob cost): the walk map's work since the start, over every map of the process: cells
/// asked, cells judged (not kept), the nanoseconds of those judgements, and how often a map
/// forgot its kept cells.
static ASKED: AtomicU64 = AtomicU64::new(0);
static JUDGED: AtomicU64 = AtomicU64::new(0);
static JUDGED_NANOS: AtomicU64 = AtomicU64::new(0);
static FORGOT: AtomicU64 = AtomicU64::new(0);
/// Undying (mob cost): asks of cells whose rule runs at the feet each time.
static AT_FEET: AtomicU64 = AtomicU64::new(0);

/// Undying (mob cost): the walk map's work since the start: (cells asked, cells judged,
/// nanoseconds judging, times a map forgot its cells, asks judged at the feet).
pub fn walk_map_work() -> (u64, u64, u64, u64, u64) {
    (
        ASKED.load(Ordering::Relaxed),
        JUDGED.load(Ordering::Relaxed),
        JUDGED_NANOS.load(Ordering::Relaxed),
        FORGOT.load(Ordering::Relaxed),
        AT_FEET.load(Ordering::Relaxed),
    )
}

/// A kept cell: its column, row and height layer, and the body radius it was judged for, mm.
pub type CellKey = (i32, i32, i32, u32);

/// Undying (mob cost): the side of a tile of kept cells, in cells (4 m).
pub(crate) const TILE_CELLS: i32 = 16;
/// The bytes of a tile: two bits for each of its cells.
pub(crate) const TILE_BYTES: usize = (TILE_CELLS * TILE_CELLS / 4) as usize;
/// The parts of the kept cells, each behind its own lock, so that the tick threads and the way
/// search threads seldom wait on one another (our engineering limit).
const KEPT_PARTS: usize = 16;
/// The most tiles one part keeps before it forgets them (our engineering limit: with
/// [`KEPT_PARTS`] parts, 64 million cells, 16 km² of one layer and body radius, in about 30 MB;
/// the old map forgot all at 4 million cells and in spread play built them again and again).
const MAX_TILES_PER_PART: usize = 16_384;

/// A tile: its column, row, height layer and body radius (as [`CellKey`]).
type TileKey = (i32, i32, i32, u32);

/// Undying (mob cost): the kept answers of a walk map, two bits a cell in tiles of
/// [`TILE_CELLS`] by [`TILE_CELLS`] cells, in [`KEPT_PARTS`] parts by the tile.
#[derive(Debug)]
struct KeptCells {
    parts: Vec<RwLock<HashMap<TileKey, [u8; TILE_BYTES]>>>,
}

impl KeptCells {
    fn new() -> Self {
        Self {
            parts: (0..KEPT_PARTS)
                .map(|_| RwLock::new(HashMap::new()))
                .collect(),
        }
    }

    /// The tile of `cell`, its part and the place of the cell's bits in the tile.
    fn place(
        &self,
        cell: CellKey,
    ) -> (TileKey, &RwLock<HashMap<TileKey, [u8; TILE_BYTES]>>, usize) {
        let tile = (
            cell.0.div_euclid(TILE_CELLS),
            cell.1.div_euclid(TILE_CELLS),
            cell.2,
            cell.3,
        );
        let (column, row) = (cell.0.rem_euclid(TILE_CELLS), cell.1.rem_euclid(TILE_CELLS));
        // A small mix of the tile key to pick a part.
        #[allow(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "a hash of the key"
        )]
        let part = (tile.0.wrapping_mul(73_856_093)
            ^ tile.1.wrapping_mul(19_349_663)
            ^ tile.2.wrapping_mul(83_492_791)
            ^ (tile.3 as i32)) as u32 as usize
            % KEPT_PARTS;
        #[allow(clippy::cast_sign_loss, reason = "within a tile")]
        let index = (row * TILE_CELLS + column) as usize;
        (tile, &self.parts[part], index)
    }

    fn get(&self, cell: CellKey) -> Option<CellAnswer> {
        let (tile, part, index) = self.place(cell);
        let bits = (part.read().ok()?.get(&tile)?[index / 4] >> ((index % 4) * 2)) & 0b11;
        CellAnswer::from_bits(bits)
    }

    fn insert(&self, cell: CellKey, answer: CellAnswer) {
        let (tile, part, index) = self.place(cell);
        if let Ok(mut tiles) = part.write() {
            if tiles.len() >= MAX_TILES_PER_PART && !tiles.contains_key(&tile) {
                tiles.clear();
                FORGOT.fetch_add(1, Ordering::Relaxed);
            }
            let bits = &mut tiles.entry(tile).or_insert([0; TILE_BYTES])[index / 4];
            let shift = (index % 4) * 2;
            *bits = (*bits & !(0b11 << shift)) | (answer.bits() << shift);
        }
    }
}

/// Millimetres in a metre (a body radius in a cell key).
const MM_PER_M: f32 = 1_000.0;

/// The kept answer of the map for one cell and height layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CellAnswer {
    /// A body stands at the cell's middle, or nothing stands under it at all.
    Open,
    /// The rule refuses the cell's middle.
    Closed,
    /// The cell's middle has no floor near the feet: the rule runs at the feet of each ask.
    AtFeet,
}

impl CellAnswer {
    /// Its two bits in a tile (0: not kept).
    pub const fn bits(self) -> u8 {
        match self {
            Self::Open => 1,
            Self::Closed => 2,
            Self::AtFeet => 3,
        }
    }

    /// The answer of two bits of a tile (`None` for 0: not kept).
    pub const fn from_bits(bits: u8) -> Option<Self> {
        match bits {
            1 => Some(Self::Open),
            2 => Some(Self::Closed),
            3 => Some(Self::AtFeet),
            _ => None,
        }
    }
}

impl<G: Ground> WalkMapGround<G> {
    /// `ground` with the map of `body`; with `enabled` false it answers as `ground` alone.
    pub fn new(ground: G, body: Body, enabled: bool) -> Self {
        Self {
            ground,
            body,
            enabled,
            cells: KeptCells::new(),
            file: None,
            deferred: Mutex::new(Deferred::default()),
            judged_off_tick: AtomicBool::new(false),
        }
    }

    /// Undying (walk map file): the same map with the answers of `file`, built ahead of time
    /// for this ground and body ([`crate::walk_map_file`]).
    #[must_use]
    pub fn with_file(self, file: Arc<WalkMapFile>) -> Self {
        Self {
            file: Some(file),
            ..self
        }
    }

    /// Undying (walk map file): the file of built answers it uses.
    pub fn file(&self) -> Option<&WalkMapFile> {
        self.file.as_deref()
    }

    /// The ground without the map.
    pub const fn ground(&self) -> &G {
        &self.ground
    }

    /// Judges `cell` for `body` and keeps the answer; returns it and the nanoseconds it took.
    fn judge(&self, cell: CellKey, body: &Body) -> (CellAnswer, u64) {
        let started = Instant::now();
        let answer = judge_cell(&self.ground, cell.0, cell.1, cell.2, body);
        self.cells.insert(cell, answer);
        let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        JUDGED.fetch_add(1, Ordering::Relaxed);
        JUDGED_NANOS.fetch_add(nanos, Ordering::Relaxed);
        (answer, nanos)
    }

    /// Undying (tail1): leaves `cell` to the judge thread.
    fn defer(&self, cell: CellKey, radius_m: f32) {
        DEFERRED.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut deferred) = self.deferred.lock()
            && deferred.cells.len() < MAX_DEFERRED
            && deferred.waiting.insert(cell)
        {
            deferred.cells.push((cell, radius_m));
        }
    }

    /// Undying (tail1): up to `most` deferred cells, oldest first.
    fn take_deferred(&self, most: usize) -> Vec<(CellKey, f32)> {
        let Ok(mut deferred) = self.deferred.lock() else {
            return Vec::new();
        };
        let most = most.min(deferred.cells.len());
        let taken: Vec<_> = deferred.cells.drain(..most).collect();
        for (cell, _) in &taken {
            deferred.waiting.remove(cell);
        }
        taken
    }

    /// Whether the map closes the cell of `feet` for a body of radius `radius_m` (`false` where
    /// it does not judge).
    fn closed_by_the_map(&self, feet: Position, radius_m: f32) -> bool {
        let body = Body {
            radius_m,
            ..self.body
        };
        let cell = cell_key(feet, radius_m);
        ASKED.fetch_add(1, Ordering::Relaxed);
        // Undying (walk map file): a built answer first, then a kept one, else the rule.
        let built = self.file.as_ref().and_then(|file| file.get(cell));
        if built.is_some() {
            FROM_FILE.fetch_add(1, Ordering::Relaxed);
        }
        let answer = match built.or_else(|| self.cells.get(cell)) {
            Some(answer) => answer,
            None if self.judged_off_tick.load(Ordering::Relaxed) && over_budget() => {
                // Undying (tail1): over the tick's budget: the ground's own rules this time.
                self.defer(cell, radius_m);
                return false;
            }
            None => {
                let (answer, nanos) = self.judge(cell, &body);
                spend_budget(nanos);
                answer
            }
        };
        match answer {
            CellAnswer::Open => false,
            CellAnswer::Closed => true,
            CellAnswer::AtFeet => {
                AT_FEET.fetch_add(1, Ordering::Relaxed);
                !matches!(
                    stands(&self.ground, feet, &body),
                    Ok(_) | Err(Refusal::NoFloor)
                )
            }
        }
    }
}

impl<G: Ground + Send + Sync + 'static> WalkMapGround<G> {
    /// Undying (tail1): starts the thread that judges the cells a tick left over its budget
    /// ([`TickBudget`]). It ends when the map is dropped.
    ///
    /// # Errors
    ///
    /// The system refused a thread; the tick then judges every cell itself.
    pub fn judge_off_tick(map: &Arc<Self>) -> std::io::Result<()> {
        let weak: Weak<Self> = Arc::downgrade(map);
        std::thread::Builder::new()
            .name("walk-judge".to_owned())
            .spawn(move || {
                while let Some(map) = weak.upgrade() {
                    let cells = map.take_deferred(JUDGE_BATCH);
                    if cells.is_empty() {
                        drop(map);
                        std::thread::sleep(JUDGE_IDLE);
                        continue;
                    }
                    for (cell, radius_m) in cells {
                        if map.cells.get(cell).is_none() {
                            let body = Body {
                                radius_m,
                                ..map.body
                            };
                            map.judge(cell, &body);
                        }
                    }
                }
            })?;
        map.judged_off_tick.store(true, Ordering::Relaxed);
        Ok(())
    }
}

impl<G: Ground> Ground for WalkMapGround<G> {
    fn height_at(&self, x: f32, y: f32) -> Option<f32> {
        self.ground.height_at(x, y)
    }

    fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
        self.ground.floor_at(x, y, z)
    }

    fn blocked(&self, from: Position, to: Position) -> bool {
        self.ground.blocked(from, to)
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
        self.no_stand_sized(feet, self.body.radius_m)
    }

    fn closed_by_walk_map(&self, feet: Position) -> bool {
        self.closed_by_walk_map_sized(feet, self.body.radius_m)
    }

    fn no_stand_sized(&self, feet: Position, radius_m: f32) -> bool {
        self.ground.no_stand(feet) || (self.enabled && self.closed_by_the_map(feet, radius_m))
    }

    fn closed_by_walk_map_sized(&self, feet: Position, radius_m: f32) -> bool {
        self.enabled && !self.ground.no_stand(feet) && self.closed_by_the_map(feet, radius_m)
    }

    fn walk_radius_m(&self) -> f32 {
        self.body.radius_m
    }
}

/// A ground without the walk map's answers: the solids, the navigation marks and the water of
/// the ground under it still close a place, the map's cells do not. A mob on its way home that
/// finds no way over the map walks this ground (live 2026-11-26 00:17:08: a sailor of a beach
/// camp stood in a cell of the map with no open cell beside it and reset every 3.5 s for
/// minutes without a step home; the same search without the map gave a way of 4 points).
#[derive(Clone, Copy)]
pub struct OffMap<'a>(pub &'a dyn Ground);

impl std::fmt::Debug for OffMap<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("OffMap")
    }
}

impl Ground for OffMap<'_> {
    fn height_at(&self, x: f32, y: f32) -> Option<f32> {
        self.0.height_at(x, y)
    }

    fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
        self.0.floor_at(x, y, z)
    }

    fn blocked(&self, from: Position, to: Position) -> bool {
        self.0.blocked(from, to)
    }

    fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
        self.0.wall(from, to)
    }

    fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
        self.0.first_solid(from, to)
    }

    fn road_share(&self, x: f32, y: f32) -> f32 {
        self.0.road_share(x, y)
    }

    fn water_surface(&self, x: f32, y: f32, sea_level_m: f32) -> Option<f32> {
        self.0.water_surface(x, y, sea_level_m)
    }

    fn water_flags(&self, x: f32, y: f32) -> Option<u32> {
        self.0.water_flags(x, y)
    }

    fn no_stand(&self, feet: Position) -> bool {
        self.0.no_stand(feet) && !self.0.closed_by_walk_map(feet)
    }

    fn no_stand_sized(&self, feet: Position, radius_m: f32) -> bool {
        self.0.no_stand_sized(feet, radius_m) && !self.0.closed_by_walk_map_sized(feet, radius_m)
    }
}

/// A ground as a mob of one body radius has it: the walk map of `radius_m`
/// ([`Ground::no_stand_sized`], [`kind_radius_m`]). Every other answer is the ground's own.
#[derive(Debug, Clone, Copy)]
pub struct SizedGround<'a, G: ?Sized> {
    ground: &'a G,
    radius_m: f32,
}

impl<'a, G: Ground + ?Sized> SizedGround<'a, G> {
    /// `ground` for a body of radius `radius_m`.
    pub const fn new(ground: &'a G, radius_m: f32) -> Self {
        Self { ground, radius_m }
    }
}

impl<G: Ground + ?Sized> Ground for SizedGround<'_, G> {
    fn height_at(&self, x: f32, y: f32) -> Option<f32> {
        self.ground.height_at(x, y)
    }

    fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
        self.ground.floor_at(x, y, z)
    }

    fn blocked(&self, from: Position, to: Position) -> bool {
        self.ground.blocked(from, to)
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
        self.ground.no_stand_sized(feet, self.radius_m)
    }

    fn closed_by_walk_map(&self, feet: Position) -> bool {
        self.ground.closed_by_walk_map_sized(feet, self.radius_m)
    }

    fn no_stand_sized(&self, feet: Position, radius_m: f32) -> bool {
        self.ground.no_stand_sized(feet, radius_m)
    }

    fn closed_by_walk_map_sized(&self, feet: Position, radius_m: f32) -> bool {
        self.ground.closed_by_walk_map_sized(feet, radius_m)
    }

    fn walk_radius_m(&self) -> f32 {
        self.radius_m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GROUND_Z: f32 = 10.0;
    const BODY: Body = Body {
        radius_m: 0.5,
        height_m: 1.8,
        step_m: 0.3,
        max_slope_deg: 50.0,
    };
    const HERE: Position = Position {
        x: 100.0,
        y: 100.0,
        z: GROUND_Z,
    };

    /// Flat ground with a block from `EDGE_EAST_M` east of [`HERE`] on: its top is `rise` m up.
    struct Block {
        rise: f32,
    }

    const EDGE_EAST_M: f32 = 2.0;

    impl Ground for Block {
        fn height_at(&self, x: f32, _: f32) -> Option<f32> {
            Some(if x - HERE.x >= EDGE_EAST_M {
                GROUND_Z + self.rise
            } else {
                GROUND_Z
            })
        }
    }

    fn east(metres: f32) -> Position {
        Position {
            x: HERE.x + metres,
            ..HERE
        }
    }

    #[test]
    fn the_ring_holds_the_grid_points_within_the_radius() {
        let cells = ring(BODY.radius_m);
        assert_eq!(cells.len(), 12, "{cells:?}");
        assert!(cells.iter().all(|cell| offset_m(*cell).2 <= BODY.radius_m));
        assert_eq!(offset_m(cells[0]).2, RING_STEP_M, "nearest first");
        assert!(ring(0.2).is_empty(), "a body thinner than the grid");
    }

    #[test]
    fn a_body_stands_on_open_ground_and_not_within_its_radius_of_a_block() {
        const BRICKS_M: f32 = 0.9;
        let bricks = Block { rise: BRICKS_M };
        assert_eq!(stands(&bricks, HERE, &BODY), Ok(GROUND_Z));
        assert_eq!(
            stands(&bricks, east(EDGE_EAST_M - 0.6), &BODY),
            Ok(GROUND_Z),
            "more than its radius from the block"
        );
        assert_eq!(
            stands(&bricks, east(EDGE_EAST_M - 0.4), &BODY),
            Err(Refusal::Ledge),
            "the block is within its radius"
        );
    }

    #[test]
    fn a_step_and_a_slope_are_no_ledge() {
        let step = Block { rise: 0.25 };
        assert_eq!(stands(&step, east(EDGE_EAST_M - 0.1), &BODY), Ok(GROUND_Z));
        assert_eq!(
            stands(&step, east(EDGE_EAST_M + 0.1), &BODY).map(|floor| floor - GROUND_Z),
            Ok(0.25),
            "it stands on the step too"
        );
    }

    #[test]
    fn the_map_layer_closes_the_places_beside_a_block_only_when_it_is_on() {
        const BRICKS_M: f32 = 0.9;
        let beside = east(EDGE_EAST_M - 0.2);
        let on = WalkMapGround::new(Block { rise: BRICKS_M }, MOB_BODY, true);
        assert!(!on.no_stand(HERE), "open ground");
        assert!(on.no_stand(beside), "the block is within the body's radius");
        assert!(on.no_stand(beside), "the kept answer");
        assert!(on.closed_by_walk_map(beside));
        assert!(!on.closed_by_walk_map(HERE));
        let in_the_air = Position {
            z: GROUND_Z + 5.0,
            ..beside
        };
        assert!(
            !on.no_stand(in_the_air),
            "no floor near: the map does not judge"
        );
        let off = WalkMapGround::new(Block { rise: BRICKS_M }, MOB_BODY, false);
        assert!(!off.no_stand(beside), "off: the ground alone answers");
        assert!(!off.closed_by_walk_map(beside));
        assert_eq!(on.floor_at(HERE.x, HERE.y, HERE.z), Some(GROUND_Z));
    }

    #[test]
    fn a_cell_over_the_tick_budget_waits_for_the_judge_thread() {
        const BRICKS_M: f32 = 0.9;
        let beside = east(EDGE_EAST_M - 0.2);
        let map = Arc::new(WalkMapGround::new(Block { rise: BRICKS_M }, MOB_BODY, true));
        {
            let _budget = TickBudget::start(Some(Duration::ZERO));
            assert!(map.no_stand(beside), "no judge thread: the tick judges");
        }
        let other = Position {
            y: HERE.y + 50.0,
            ..beside
        };
        WalkMapGround::judge_off_tick(&map).expect("a thread");
        {
            let _budget = TickBudget::start(Some(Duration::ZERO));
            assert!(map.no_stand(beside), "a kept answer needs no budget");
            assert!(!map.no_stand(other), "over the budget: the ground alone");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while map.cells.get(cell_key(other, MOB_BODY.radius_m)).is_none() {
            assert!(Instant::now() < deadline, "the judge thread judged the cell");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _budget = TickBudget::start(Some(Duration::ZERO));
        assert!(map.no_stand(other), "judged off the tick");
    }

    #[test]
    fn a_cell_cut_by_an_edge_is_judged_at_the_feet() {
        // Live 2026-11-29 21:41:36: a pig stood with its middle at the face of a fence whose top
        // is 1.07 m over the pen's floor; the middle of its cell was on that top.
        const FENCE_M: f32 = 1.07;
        /// The fence's face, 0.1 m into the cell from 102.0 to 102.25 m east.
        const FACE_EAST_M: f32 = 2.1;
        /// The pig's middle, this far in front of the face.
        const IN_FRONT_M: f32 = 0.08;
        /// Open ground, well before the fence.
        const BEFORE_M: f32 = 0.6;
        /// A body this high over the pen's floor is in the air.
        const IN_THE_AIR_M: f32 = 3.0;
        struct Fence;
        impl Ground for Fence {
            fn height_at(&self, x: f32, _: f32) -> Option<f32> {
                Some(if x - HERE.x >= FACE_EAST_M {
                    GROUND_Z + FENCE_M
                } else {
                    GROUND_Z
                })
            }
        }
        let at_the_face = east(FACE_EAST_M - IN_FRONT_M);
        assert_eq!(
            stands(&Fence, at_the_face, &MOB_BODY),
            Err(Refusal::Ledge),
            "the rule refuses the feet"
        );
        let map = WalkMapGround::new(Fence, MOB_BODY, true);
        assert!(map.closed_by_walk_map(at_the_face), "the map closes them");
        assert!(map.closed_by_walk_map(at_the_face), "with the kept answer");
        assert!(!map.closed_by_walk_map(east(FACE_EAST_M - BEFORE_M)));
        let in_the_air = Position {
            z: GROUND_Z + IN_THE_AIR_M,
            ..at_the_face
        };
        assert!(
            !map.closed_by_walk_map(in_the_air),
            "no floor near the feet: the map does not judge"
        );
    }

    #[test]
    fn a_wider_body_keeps_farther_from_a_block() {
        const BRICKS_M: f32 = 0.9;
        /// Between the default radius and the next ring step from the block.
        const GAP_M: f32 = 0.4;
        const WIDE_M: f32 = 0.5;
        let map = WalkMapGround::new(Block { rise: BRICKS_M }, MOB_BODY, true);
        let near = east(EDGE_EAST_M - GAP_M);
        assert!(!map.closed_by_walk_map(near), "the default body fits");
        assert!(!SizedGround::new(&map, MOB_BODY.radius_m).no_stand(near));
        let wide = SizedGround::new(&map, WIDE_M);
        assert!(wide.no_stand(near) && wide.closed_by_walk_map(near));
        assert!(
            !wide.closed_by_walk_map(HERE),
            "open ground for the wide body too"
        );
        assert!(
            !map.closed_by_walk_map(near),
            "each size keeps its own answer"
        );
        assert!(
            !SizedGround::new(&Block { rise: BRICKS_M }, WIDE_M).no_stand(near),
            "a ground without a map knows no size"
        );
    }

    #[test]
    fn the_kind_table_reads_and_a_kind_without_a_measure_takes_the_default_radius() {
        /// The kinds of the table file (its lines but the comments).
        const KINDS: usize = 177;
        /// The withered beetle's slice and its measured radius.
        const BEETLE: &str = "513a1940e64c55d08f707dd04ffd9773";
        const BEETLE_M: f32 = 0.5;
        assert_eq!(kind_radius_m(&[0; ASSET_LEN]), MOB_BODY.radius_m);
        assert_eq!(kind_radii().len(), KINDS);
        assert!(
            kind_radii()
                .values()
                .all(|radius| *radius > MOB_BODY.radius_m),
            "only the wider kinds are listed"
        );
        assert_eq!(
            kind_radius_m(&asset_of(BEETLE).expect("an asset")),
            BEETLE_M
        );
        assert_eq!(asset_of("0"), None);
    }

    #[test]
    fn a_place_in_the_air_or_closed_for_mobs_is_not_on_the_map() {
        struct Closed;
        impl Ground for Closed {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(GROUND_Z)
            }
            fn no_stand(&self, feet: Position) -> bool {
                feet.x - HERE.x >= EDGE_EAST_M
            }
        }
        let in_the_air = Position {
            z: GROUND_Z + 1.0,
            ..HERE
        };
        assert_eq!(
            stands(&Block { rise: 0.0 }, in_the_air, &BODY),
            Err(Refusal::NoFloor)
        );
        assert_eq!(
            stands(&Closed, east(EDGE_EAST_M + 1.0), &BODY),
            Err(Refusal::Closed)
        );
        assert_eq!(
            stands(&Closed, east(EDGE_EAST_M - 0.3), &BODY),
            Err(Refusal::ClosedBeside)
        );
    }
}
