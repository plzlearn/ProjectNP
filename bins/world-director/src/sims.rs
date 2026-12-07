// SPDX-License-Identifier: AGPL-3.0-or-later
//! The live `sim` processes and the cell assignment (M5 spec sections 3.6, 3.7, 4.2 and 9), with
//! no I/O.
//!
//! The assignment depends only on the live sims, sorted by id, so a restarted director that has
//! heard every sim builds the same table again.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use nw_bus::{
    BusId, CellTable, InstanceBeat, RunningInstance, SimHeartbeat, SimSlot, heartbeat_silence,
};
use nw_sim_core::{CellGrid, CellOwners, Position};
use serde::Deserialize;

/// The beat count of a sim's first beat of a generation, and of a sim that is not live.
const FIRST_BEAT: u64 = 1;
const NO_BEATS: u64 = 0;

struct Live {
    generation: u64,
    /// The level it runs.
    level: String,
    players: u32,
    max_players: u32,
    /// Admits since the last heartbeat, which its player count does not hold yet.
    pending: u32,
    last_seen: Instant,
    /// The beats of this generation so far, the newest included.
    beats: u64,
    /// `Some` for a sim with the instance role, with the instance it runs.
    instance: Option<InstanceBeat>,
    /// Undying (T060): its layer.
    layer: u16,
}

/// The sims that beat in time.
///
/// When every sim is silent at once, the director most likely lost its own NATS link: it keeps
/// every sim, and after the beats come back it waits one more silence window before it drops
/// the sims that are still silent (M5 spec section 12, "Director down").
pub struct SimRegistry {
    silence: Duration,
    sims: BTreeMap<BusId, Live>,
    hold_until: Option<Instant>,
}

impl SimRegistry {
    /// A sim is gone after `misses` missed heartbeats of `interval`.
    pub fn new(interval: Duration, misses: u32) -> Self {
        Self {
            silence: heartbeat_silence(interval, misses),
            sims: BTreeMap::new(),
            hold_until: None,
        }
    }

    /// Whether at least one sim is known and none beat inside the silence window at `now`.
    pub fn all_silent(&self, now: Instant) -> bool {
        !self.sims.is_empty() && self.sims.values().all(|live| self.is_silent(live, now))
    }

    fn is_silent(&self, live: &Live, now: Instant) -> bool {
        now.saturating_duration_since(live.last_seen) > self.silence
    }

    /// A heartbeat at `now`. Returns `true` when the set of live sims changed: a new sim or a
    /// new generation of a known one.
    pub fn beat(&mut self, beat: &SimHeartbeat, now: Instant) -> bool {
        let beats = self
            .sims
            .get(&beat.id)
            .filter(|known| known.generation == beat.started_at_ms)
            .map_or(FIRST_BEAT, |known| known.beats.saturating_add(1));
        let live = Live {
            generation: beat.started_at_ms,
            level: beat.level.clone(),
            players: beat.players,
            max_players: beat.max_players,
            pending: 0,
            last_seen: now,
            beats,
            instance: beat.instance.clone(),
            layer: beat.layer,
        };
        let before = self.sims.insert(beat.id.clone(), live);
        before.is_none_or(|known| known.generation != beat.started_at_ms)
    }

    /// Removes the sims silent for longer than the limit at `now`, and returns them. While every
    /// sim is silent, and for one window after that, nobody is removed.
    pub fn drop_silent(&mut self, now: Instant) -> Vec<BusId> {
        if self.all_silent(now) {
            self.hold_until = Some(now + self.silence);
        }
        if self.hold_until.is_some_and(|until| now <= until) {
            return Vec::new();
        }
        self.hold_until = None;
        let silent: Vec<BusId> = self
            .sims
            .iter()
            .filter(|(_, live)| self.is_silent(live, now))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &silent {
            self.sims.remove(id);
        }
        silent
    }

    /// The live open-map sims of `level`, by id: the instance sims of an instanced open-world
    /// area run the same level and own no cells.
    pub fn slots(&self, level: &str) -> Vec<SimSlot> {
        self.slots_where(|live| live.level == level && live.instance.is_none())
    }

    /// Undying (T060): the live open-map sims of `level` in `layer`, by id: the sims that share
    /// that layer's cells.
    pub fn layer_slots(&self, level: &str, layer: u16) -> Vec<SimSlot> {
        self.slots_where(|live| is_area(live, level) && live.layer == layer)
    }

    /// Undying (T060): every other live sim than the open-map sims of `level` in `layer` (other
    /// layers, levels and instances), by id: they follow in that layer's table without cells.
    pub fn not_layer_slots(&self, level: &str, layer: u16) -> Vec<SimSlot> {
        self.slots_where(|live| !(is_area(live, level) && live.layer == layer))
    }

    /// Undying (T060): the layers of the live open-map sims of `level`, with the first layer
    /// always in (a world with no open-map sim still has its table).
    pub fn layers(&self, level: &str) -> std::collections::BTreeSet<u16> {
        let mut layers: std::collections::BTreeSet<u16> = self
            .sims
            .values()
            .filter(|live| is_area(live, level))
            .map(|live| live.layer)
            .collect();
        layers.insert(nw_bus::FIRST_LAYER);
        layers
    }

    /// Undying (T060): each live open-map sim of `level` with its layer and load (admits in
    /// flight counted), for the placement of a join.
    pub fn area_loads(&self, level: &str) -> Vec<crate::layers::AreaLoad> {
        self.sims
            .iter()
            .filter(|(_, live)| is_area(live, level))
            .map(|(id, live)| crate::layers::AreaLoad {
                sim: slot_of(id, live),
                layer: live.layer,
                taken: live.players.saturating_add(live.pending),
                max: live.max_players,
            })
            .collect()
    }

    /// The live sims that own no cells of `level` (the tutorial and instance sims), by id.
    pub fn other_slots(&self, level: &str) -> Vec<SimSlot> {
        self.slots_where(|live| live.level != level || live.instance.is_some())
    }

    /// The live instance sims of `level` that run no instance, by id.
    pub fn free_instance_sims(&self, level: &str) -> Vec<SimSlot> {
        self.slots_where(|live| {
            live.level == level
                && live
                    .instance
                    .as_ref()
                    .is_some_and(|instance| instance.running.is_none())
        })
    }

    /// The live instance sims of `level` (free or running), by id.
    pub fn instance_sims(&self, level: &str) -> Vec<SimSlot> {
        self.slots_where(|live| live.level == level && live.instance.is_some())
    }

    /// Every live instance sim with the instance it runs, by id.
    pub fn running_instances(&self) -> Vec<(SimSlot, Option<RunningInstance>)> {
        self.sims
            .iter()
            .filter_map(|(id, live)| {
                let beat = live.instance.as_ref()?;
                Some((slot_of(id, live), beat.running.clone()))
            })
            .collect()
    }

    /// The beats of the live sim `slot` so far (of its generation); 0 for a sim not live. A beat
    /// that came later has a higher count, so a report of a count holds what the sim sent then.
    pub fn beats(&self, slot: &SimSlot) -> u64 {
        self.sims
            .get(&slot.id)
            .filter(|live| live.generation == slot.generation)
            .map_or(NO_BEATS, |live| live.beats)
    }

    /// The level of the live sim `id`.
    pub fn level_of(&self, id: &BusId) -> Option<String> {
        self.sims.get(id).map(|live| live.level.clone())
    }

    /// The live sim `id` of generation `generation`.
    pub fn is_live(&self, slot: &SimSlot) -> bool {
        self.sims
            .get(&slot.id)
            .is_some_and(|live| live.generation == slot.generation)
    }

    fn slots_where(&self, keep: impl Fn(&Live) -> bool) -> Vec<SimSlot> {
        self.sims
            .iter()
            .filter(|(_, live)| keep(live))
            .map(|(id, live)| slot_of(id, live))
            .collect()
    }

    /// The live sim of `level` with the most free player slots (admits in flight counted), the
    /// first by id on a tie; `None` when no sim of `level` has a free slot.
    pub fn least_loaded(&self, level: &str) -> Option<SimSlot> {
        self.sims
            .iter()
            .filter(|(_, live)| live.level == level && free_of(live) > 0)
            .min_by_key(|(_, live)| std::cmp::Reverse(free_of(live)))
            .map(|(id, live)| slot_of(id, live))
    }

    /// Undying (T084): the ids of the live sims of every level.
    pub fn ids(&self) -> Vec<BusId> {
        self.sims.keys().cloned().collect()
    }

    /// Live sims of every level.
    pub fn count(&self) -> usize {
        self.sims.len()
    }

    /// Players in the world.
    pub fn players(&self) -> u32 {
        self.sims
            .values()
            .fold(0, |sum, live| sum.saturating_add(live.players))
    }

    /// `sim` took a player after its last heartbeat (M5 load spec section 8 item 3).
    pub fn admitted(&mut self, sim: &BusId) {
        if let Some(live) = self.sims.get_mut(sim) {
            live.pending = live.pending.saturating_add(1);
        }
    }

    /// Players the live sims can still take, admits in flight counted; a sim above its own limit
    /// counts as full. Instance sims take no logins, so their slots do not count.
    pub fn free_slots(&self) -> u32 {
        self.sims
            .values()
            .filter(|live| live.instance.is_none())
            .fold(0, |sum, live| sum.saturating_add(free_of(live)))
    }
}

/// An open-map sim of `level`: an instance sim of that level owns no cells.
fn is_area(live: &Live, level: &str) -> bool {
    live.level == level && live.instance.is_none()
}

fn slot_of(id: &BusId, live: &Live) -> SimSlot {
    SimSlot {
        id: id.clone(),
        generation: live.generation,
    }
}

/// Players `live` can still take, admits in flight counted; above its own limit it is full.
fn free_of(live: &Live) -> u32 {
    let taken = live.players.saturating_add(live.pending);
    live.max_players.saturating_sub(taken)
}

/// Undying: the most sims an area map can name, one digit each.
pub const MAX_MAP_SIMS: usize = 9;

/// Undying: an area map (`area_maps`): the owner of each cell drawn by hand, for one count of
/// open-map sims in a layer. For that count it wins over `stripe_borders_m`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AreaMap {
    /// The count of open-map sims in a layer that uses this map.
    pub sims: usize,
    /// Edge of one map cell, in metres: `cell_size_m` or a whole multiple of it.
    pub cell_m: f32,
    /// One string per row, north row first, one digit per cell west to east. Digit n is the
    /// n-th sim of the layer sorted by id (1 = the first).
    pub rows: Vec<String>,
}

impl AreaMap {
    /// Why the map cannot be used with cells of `cell_size_m`, whatever the level.
    pub fn problem(&self, cell_size_m: f32) -> Option<String> {
        if !(1..=MAX_MAP_SIMS).contains(&self.sims) {
            return Some(format!("sims must be 1 to {MAX_MAP_SIMS}"));
        }
        if self.scale(cell_size_m).is_none() {
            return Some(format!(
                "cell_m {} must be cell_size_m ({cell_size_m}) or a whole multiple of it",
                self.cell_m
            ));
        }
        let width = self.width();
        if width == 0 {
            return Some("rows must hold at least one cell".to_owned());
        }
        let mut used = [false; MAX_MAP_SIMS];
        for (index, row) in self.rows.iter().enumerate() {
            let line = index + 1;
            if row.chars().count() != width {
                return Some(format!(
                    "row {line} (from the north) has {} cells, row 1 has {width}",
                    row.chars().count()
                ));
            }
            for cell in row.chars() {
                match digit_of(cell) {
                    Some(sim) if (1..=self.sims).contains(&sim) => used[sim - 1] = true,
                    _ => {
                        return Some(format!(
                            "row {line} (from the north): '{cell}' is not a sim of 1 to {}",
                            self.sims
                        ));
                    }
                }
            }
        }
        (1..=self.sims)
            .find(|sim| !used[sim - 1])
            .map(|sim| format!("sim {sim} has no cell"))
    }

    /// Why the map does not cover `grid` exactly; `None` when it does.
    pub fn misfit(&self, grid: &CellGrid) -> Option<String> {
        let Some(scale) = self.scale(grid.cell_size_m()) else {
            return Some(format!(
                "cell_m {} is not a whole multiple of the cell size {}",
                self.cell_m,
                grid.cell_size_m()
            ));
        };
        let needed = |cells: u32| cells.div_ceil(scale) as usize;
        let (columns, rows) = (needed(grid.columns()), needed(grid.rows()));
        (self.width() != columns || self.rows.len() != rows).then(|| {
            format!(
                "is {} x {} cells of {} m, the level needs {columns} x {rows}",
                self.width(),
                self.rows.len(),
                self.cell_m
            )
        })
    }

    /// The owner of every cell of `grid` (0 for digit 1), row by row from the south; `None`
    /// for a map with a problem or one that does not fit `grid`.
    pub fn owners(&self, grid: &CellGrid) -> Option<Vec<Option<u16>>> {
        if self.problem(grid.cell_size_m()).is_some() || self.misfit(grid).is_some() {
            return None;
        }
        let scale = self.scale(grid.cell_size_m())?;
        // South row first, as the cell table.
        let digits: Vec<Vec<u16>> = self
            .rows
            .iter()
            .rev()
            .map(|row| {
                row.chars()
                    .filter_map(digit_of)
                    .filter_map(|sim| u16::try_from(sim - 1).ok())
                    .collect()
            })
            .collect();
        let mut cells = Vec::with_capacity(grid.cell_count());
        for row in 0..grid.rows() {
            for column in 0..grid.columns() {
                let owner = digits
                    .get((row / scale) as usize)
                    .and_then(|line| line.get((column / scale) as usize))
                    .copied();
                cells.push(Some(owner?));
            }
        }
        Some(cells)
    }

    fn width(&self) -> usize {
        self.rows.first().map_or(0, |row| row.chars().count())
    }

    /// Grid cells per map cell along one edge.
    fn scale(&self, cell_size_m: f32) -> Option<u32> {
        let ratio = self.cell_m / cell_size_m;
        let whole = ratio.round();
        (ratio.is_finite() && whole >= 1.0 && (ratio - whole).abs() < 1e-3)
            .then_some(whole as u32)
    }
}

/// The sim number of a map digit, 1 to 9.
fn digit_of(cell: char) -> Option<usize> {
    cell.to_digit(10)
        .and_then(|digit| usize::try_from(digit).ok())
        .filter(|sim| *sim >= 1)
}

/// The cells of the open map shared over the live sims.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    version: u64,
    sims: Vec<SimSlot>,
    owners: CellOwners<u16>,
    /// Undying (T060): the layer whose sims own the cells.
    layer: u16,
    /// Undying: an area map set the cells (else stripes).
    area_map: bool,
}

impl Assignment {
    /// The column stripes of `grid` over `sims`, in their order. More sims than a cell table
    /// can name (65,536) are left out. The sims of other levels (`other_levels`) own no cells;
    /// they follow in the table, so that gateways count their players as routed.
    pub fn new(
        version: u64,
        grid: CellGrid,
        sims: Vec<SimSlot>,
        other_levels: Vec<SimSlot>,
    ) -> Self {
        Self::with_borders(version, grid, sims, other_levels, &[])
    }

    /// Undying: as [`Self::new`], with the stripes of `sims` ending at the x values of the
    /// entry of `borders_m` that has one border less than there are sims (`stripe_borders_m`);
    /// with no such entry, or one that does not fit the grid, the stripes are even.
    pub fn with_borders(
        version: u64,
        grid: CellGrid,
        sims: Vec<SimSlot>,
        other_levels: Vec<SimSlot>,
        borders_m: &[Vec<f32>],
    ) -> Self {
        Self::with_cut(version, grid, sims, other_levels, borders_m, &[])
    }

    /// Undying: as [`Self::with_borders`], but the entry of `maps` for this count of sims, when
    /// there is one that fits the grid, sets every cell: digit n goes to the n-th of `sims`.
    pub fn with_cut(
        version: u64,
        grid: CellGrid,
        mut sims: Vec<SimSlot>,
        other_levels: Vec<SimSlot>,
        borders_m: &[Vec<f32>],
        maps: &[AreaMap],
    ) -> Self {
        sims.truncate(usize::from(u16::MAX) + 1);
        let indexes: Vec<u16> = (0..=u16::MAX).take(sims.len()).collect();
        let mapped = maps
            .iter()
            .find(|map| map.sims == sims.len())
            .and_then(|map| map.owners(&grid))
            .and_then(|cells| CellOwners::from_cells(grid, cells));
        let area_map = mapped.is_some();
        let owners = mapped.unwrap_or_else(|| {
            let borders = borders_m
                .iter()
                .find(|borders| !borders.is_empty() && borders.len() + 1 == sims.len());
            match borders {
                Some(borders) => CellOwners::columns_at(grid, &indexes, borders),
                None => CellOwners::columns(grid, &indexes),
            }
        });
        sims.extend(other_levels);
        Self {
            version,
            owners,
            sims,
            layer: nw_bus::FIRST_LAYER,
            area_map,
        }
    }

    /// Undying (T060): the same cells for the sims of `layer`.
    #[must_use]
    pub fn in_layer(mut self, layer: u16) -> Self {
        self.layer = layer;
        self
    }

    /// Undying (T060): the layer whose sims own the cells.
    pub fn layer(&self) -> u16 {
        self.layer
    }

    /// The sim that owns the cell at `position`.
    pub fn owner_at(&self, position: Position) -> Option<&SimSlot> {
        let index = self.owners.owner_at(position)?;
        self.sims.get(usize::from(index))
    }

    /// Whether `position` is on the map: inside the cell grid of the level.
    pub fn covers(&self, position: Position) -> bool {
        self.owners.grid().cell_of(position.x, position.y).is_some()
    }

    /// The table that sims and gateways get.
    pub fn table(&self) -> CellTable {
        let grid = self.owners.grid();
        CellTable {
            version: self.version,
            cell_size_m: grid.cell_size_m(),
            columns: grid.columns(),
            rows: grid.rows(),
            sims: self.sims.clone(),
            owners: self.owners.cells().to_vec(),
            layer: self.layer,
        }
    }

    /// Undying: whether an area map set the cells.
    pub fn is_area_map(&self) -> bool {
        self.area_map
    }

    /// Undying: each sim with cells, with its cell count and the box around its cells
    /// (`[min_x, min_y, max_x, max_y]`), for the log of an area map.
    pub fn areas(&self) -> Vec<(SimSlot, usize, [f32; 4])> {
        let grid = self.owners.grid();
        let (columns, size, bounds) = (grid.columns() as usize, grid.cell_size_m(), grid.bounds());
        self.sims
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let me = u16::try_from(index).ok()?;
                let mut count = 0;
                let (mut low, mut high) = ((usize::MAX, usize::MAX), (0, 0));
                for (cell, owner) in self.owners.cells().iter().enumerate() {
                    if *owner != Some(me) {
                        continue;
                    }
                    let (column, row) = (cell % columns, cell / columns);
                    count += 1;
                    low = (low.0.min(column), low.1.min(row));
                    high = (high.0.max(column), high.1.max(row));
                }
                let edge = |line: usize, most: f32| (line as f32 * size).min(most);
                (count > 0).then(|| {
                    let area = [
                        edge(low.0, bounds.max_x),
                        edge(low.1, bounds.max_y),
                        edge(high.0 + 1, bounds.max_x),
                        edge(high.1 + 1, bounds.max_y),
                    ];
                    (slot.clone(), count, area)
                })
            })
            .collect()
    }

    /// Each sim with the x range of its columns, for the log.
    pub fn x_ranges(&self) -> Vec<(SimSlot, f32, f32)> {
        let grid = self.owners.grid();
        let width = grid.bounds().max_x;
        let first_row = &self.owners.cells()[..grid.columns() as usize];
        self.sims
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let mine = |owner: &Option<u16>| *owner == u16::try_from(index).ok();
                let first = first_row.iter().position(mine)?;
                let last = first_row.iter().rposition(mine)?;
                let edge = |column: usize| (column as f32 * grid.cell_size_m()).min(width);
                Some((slot.clone(), edge(first), edge(last + 1)))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use nw_bus::{BusId, SimHeartbeat, SimSlot};
    use nw_sim_core::{CellGrid, Position};

    use super::*;

    const INTERVAL: Duration = Duration::from_secs(1);
    const MISSES: u32 = 3;
    const STARTED_AT_MS: u64 = 100;
    const MAX_PLAYERS: u32 = 2000;
    const LEVEL_M: f32 = 14_336.0;
    const LEVEL: &str = "newworld_vitaeeterna";
    const CELL_M: f32 = 2048.0;
    const VERSION: u64 = 4;

    fn id(name: &str) -> BusId {
        BusId::try_from(name.to_owned()).expect("id")
    }

    fn beat(name: &str, started_at_ms: u64, players: u32) -> SimHeartbeat {
        SimHeartbeat {
            id: id(name),
            started_at_ms,
            players,
            max_players: MAX_PLAYERS,
            level: LEVEL.to_owned(),
            instance: None,
            layer: 1,
        }
    }

    fn slot(name: &str) -> SimSlot {
        SimSlot {
            id: id(name),
            generation: STARTED_AT_MS,
        }
    }

    fn grid() -> CellGrid {
        CellGrid::new(LEVEL_M, LEVEL_M, CELL_M).expect("grid")
    }

    #[test]
    fn a_new_or_restarted_sim_changes_the_set() {
        let now = Instant::now();
        let mut sims = SimRegistry::new(INTERVAL, MISSES);
        assert!(sims.beat(&beat("sim-2", STARTED_AT_MS, 0), now));
        assert!(!sims.beat(&beat("sim-2", STARTED_AT_MS, 5), now));
        assert!(sims.beat(&beat("sim-1", STARTED_AT_MS, 0), now));
        assert_eq!(sims.slots(LEVEL), vec![slot("sim-1"), slot("sim-2")]);
        assert!(sims.beat(&beat("sim-1", STARTED_AT_MS + 1, 0), now));
        assert_eq!(sims.slots(LEVEL)[0].generation, STARTED_AT_MS + 1);
    }

    #[test]
    fn a_silent_sim_is_dropped() {
        let start = Instant::now();
        let mut sims = SimRegistry::new(INTERVAL, MISSES);
        sims.beat(&beat("sim-1", STARTED_AT_MS, 0), start);
        sims.beat(&beat("sim-2", STARTED_AT_MS, 0), start);
        let limit = INTERVAL * MISSES;
        sims.beat(&beat("sim-2", STARTED_AT_MS, 0), start + limit);
        assert!(sims.drop_silent(start + limit).is_empty());
        assert_eq!(
            sims.drop_silent(start + limit + INTERVAL),
            vec![id("sim-1")]
        );
        assert_eq!(sims.slots(LEVEL), vec![slot("sim-2")]);
    }

    #[test]
    fn all_sims_silent_at_once_keeps_them() {
        let start = Instant::now();
        let mut sims = SimRegistry::new(INTERVAL, MISSES);
        sims.beat(&beat("sim-1", STARTED_AT_MS, 0), start);
        sims.beat(&beat("sim-2", STARTED_AT_MS, 0), start);
        let limit = INTERVAL * MISSES;
        let quiet = start + limit + INTERVAL;
        assert!(sims.all_silent(quiet));
        assert!(
            sims.drop_silent(quiet).is_empty(),
            "the director lost its link"
        );
        assert_eq!(sims.slots(LEVEL).len(), 2);
        // Beats come back from one sim only; the other is dropped one window later.
        let back = quiet + INTERVAL;
        sims.beat(&beat("sim-1", STARTED_AT_MS, 0), back);
        assert!(!sims.all_silent(back));
        assert!(
            sims.drop_silent(back).is_empty(),
            "a window to hear every sim"
        );
        sims.beat(&beat("sim-1", STARTED_AT_MS, 0), quiet + limit);
        assert_eq!(
            sims.drop_silent(quiet + limit + INTERVAL),
            vec![id("sim-2")]
        );
        assert!(!SimRegistry::new(INTERVAL, MISSES).all_silent(start));
    }

    #[test]
    fn free_slots_are_capacity_minus_players() {
        let now = Instant::now();
        let mut sims = SimRegistry::new(INTERVAL, MISSES);
        assert_eq!(sims.free_slots(), 0);
        sims.beat(&beat("sim-1", STARTED_AT_MS, 10), now);
        sims.beat(&beat("sim-2", STARTED_AT_MS, 30), now);
        assert_eq!(sims.players(), 40);
        assert_eq!(sims.free_slots(), 2 * MAX_PLAYERS - 40);
        let mut over = beat("sim-1", STARTED_AT_MS, MAX_PLAYERS + 10);
        over.max_players = MAX_PLAYERS;
        sims.beat(&over, now);
        assert_eq!(sims.free_slots(), MAX_PLAYERS - 30);
    }

    #[test]
    fn free_slots_count_admits_in_flight() {
        let now = Instant::now();
        let mut sims = SimRegistry::new(INTERVAL, MISSES);
        sims.beat(&beat("sim-1", STARTED_AT_MS, 10), now);
        sims.admitted(&id("sim-1"));
        sims.admitted(&id("sim-1"));
        sims.admitted(&id("sim-9"));
        assert_eq!(sims.free_slots(), MAX_PLAYERS - 12);
        sims.beat(&beat("sim-1", STARTED_AT_MS, 12), now);
        assert_eq!(
            sims.free_slots(),
            MAX_PLAYERS - 12,
            "the heartbeat counts them now"
        );
    }

    /// Undying: the entry of `stripe_borders_m` for the count of live sims sets the stripes;
    /// another count of sims gets the even stripes.
    #[test]
    fn the_assignment_takes_the_borders_of_its_count_of_sims() {
        let borders = vec![vec![8192.0], vec![4096.0, 8192.0, 10_240.0]];
        let at = |x: f32| Position {
            x,
            y: 9000.0,
            z: 0.0,
        };
        let sims = |count: usize| -> Vec<SimSlot> {
            ["sim-1", "sim-2", "sim-3", "sim-4"][..count]
                .iter()
                .map(|name| slot(name))
                .collect()
        };
        let two = Assignment::with_borders(VERSION, grid(), sims(2), vec![slot("tut-1")], &borders);
        assert_eq!(two.owner_at(at(8000.0)), Some(&slot("sim-1")));
        assert_eq!(two.owner_at(at(8300.0)), Some(&slot("sim-2")));
        let ranges: Vec<(f32, f32)> = two.x_ranges().iter().map(|(_, from, to)| (*from, *to)).collect();
        assert_eq!(ranges, vec![(0.0, 8192.0), (8192.0, LEVEL_M)]);
        assert_eq!(two.table().sims.len(), 3, "the tutorial sim follows, with no cell");
        let four = Assignment::with_borders(VERSION, grid(), sims(4), Vec::new(), &borders);
        let ranges: Vec<(f32, f32)> = four.x_ranges().iter().map(|(_, from, to)| (*from, *to)).collect();
        assert_eq!(
            ranges,
            vec![(0.0, 4096.0), (4096.0, 8192.0), (8192.0, 10_240.0), (10_240.0, LEVEL_M)]
        );
        // Three sims (one of four stopped): no entry, the even stripes.
        let three = Assignment::with_borders(VERSION, grid(), sims(3), Vec::new(), &borders);
        assert_eq!(three, Assignment::new(VERSION, grid(), sims(3), Vec::new()));
        // One sim owns everything, with or without borders.
        let one = Assignment::with_borders(VERSION, grid(), sims(1), Vec::new(), &borders);
        assert_eq!(one, Assignment::new(VERSION, grid(), sims(1), Vec::new()));
    }

    #[test]
    fn the_assignment_routes_by_column_and_becomes_a_table() {
        let assignment = Assignment::new(
            VERSION,
            grid(),
            vec![slot("sim-1"), slot("sim-2")],
            Vec::new(),
        );
        let west = Position {
            x: 10.0,
            y: 9000.0,
            z: 0.0,
        };
        let east = Position {
            x: LEVEL_M - 10.0,
            ..west
        };
        assert_eq!(assignment.owner_at(west), Some(&slot("sim-1")));
        assert_eq!(assignment.owner_at(east), Some(&slot("sim-2")));
        assert_eq!(assignment.owner_at(Position { x: -1.0, ..west }), None);
        assert!(assignment.covers(west));
        assert!(!assignment.covers(Position { x: -1.0, ..west }));
        assert!(
            !Assignment::new(VERSION, grid(), Vec::new(), Vec::new()).covers(Position {
                x: LEVEL_M + 1.0,
                ..west
            })
        );
        let table = assignment.table();
        assert_eq!(table.version, VERSION);
        assert_eq!((table.columns, table.rows), (7, 7));
        assert_eq!(table.cell_size_m, CELL_M);
        assert_eq!(table.sims, vec![slot("sim-1"), slot("sim-2")]);
        assert_eq!(table.owners.len(), 49);
        assert_eq!(table.owners[0], Some(0));
        assert_eq!(table.owners[6], Some(1));
        assert_eq!(
            assignment.x_ranges(),
            vec![
                (slot("sim-1"), 0.0, 3.0 * CELL_M),
                (slot("sim-2"), 3.0 * CELL_M, LEVEL_M)
            ]
        );
        let empty = Assignment::new(VERSION, grid(), Vec::new(), Vec::new());
        assert_eq!(empty.owner_at(west), None);
        assert!(empty.x_ranges().is_empty());
    }

    #[test]
    fn the_map_goes_to_open_sims_and_new_players_to_the_freest_tutorial_sim() {
        let mut sims = SimRegistry::new(INTERVAL, MISSES);
        let now = Instant::now();
        sims.beat(&beat("sim-1", STARTED_AT_MS, 0), now);
        let tutorial = |name: &str, players: u32| SimHeartbeat {
            level: nw_sim_core::TUTORIAL_FOLDER.to_owned(),
            ..beat(name, STARTED_AT_MS, players)
        };
        sims.beat(&tutorial("tut-1", 5), now);
        sims.beat(&tutorial("tut-2", 2), now);
        assert_eq!(sims.slots(LEVEL), vec![slot("sim-1")]);
        assert_eq!(sims.count(), 3);
        assert_eq!(
            sims.least_loaded(nw_sim_core::TUTORIAL_FOLDER),
            Some(slot("tut-2")),
            "the tutorial sim with the most free slots"
        );
        assert_eq!(sims.least_loaded("no_such_level"), None);
        assert_eq!(sims.other_slots(LEVEL), vec![slot("tut-1"), slot("tut-2")]);
    }

    #[test]
    fn sims_of_other_levels_are_in_the_table_without_cells() {
        let assignment = Assignment::new(VERSION, grid(), vec![slot("sim-1")], vec![slot("tut-1")]);
        let table = assignment.table();
        assert_eq!(table.sims, vec![slot("sim-1"), slot("tut-1")]);
        assert!(table.owners.iter().all(|owner| *owner == Some(0)));
        assert_eq!(
            assignment.x_ranges(),
            vec![(slot("sim-1"), 0.0, LEVEL_M)],
            "the tutorial sim has no columns"
        );
    }

    /// Undying: the settled 5-area map of `reports/area-cut.json` (`cell_cut.settled.cells_512`),
    /// north row first.
    const SETTLED: [&str; 28] = [
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111111133333355555555",
        "1111111111222223333355555555",
        "1111111111222222333355555555",
        "1111111111222222333355555555",
        "1111111111222222333355555555",
        "1111111111222222333355555555",
        "1111111111222222333355555555",
        "1111111111222222333355555555",
        "1111111111222222333355555555",
        "1111111111222222333355555555",
        "1111111111222222444444555555",
        "1111111112222224444444555555",
        "1111111112222224444444555555",
        "1111112222222224444444555555",
        "1111122222222224444444555555",
        "2222222222222224444444455555",
        "2222222222222224444444444444",
    ];

    fn five() -> Vec<SimSlot> {
        ["sim-1", "sim-2", "sim-3", "sim-4", "sim-5"]
            .iter()
            .map(|name| slot(name))
            .collect()
    }

    fn settled() -> AreaMap {
        AreaMap {
            sims: 5,
            cell_m: 512.0,
            rows: SETTLED.iter().map(|row| (*row).to_owned()).collect(),
        }
    }

    fn grid_of(cell_m: f32) -> CellGrid {
        CellGrid::new(LEVEL_M, LEVEL_M, cell_m).expect("grid")
    }

    fn ground(x: f32, y: f32) -> Position {
        Position { x, y, z: 0.0 }
    }

    /// Undying: a map with a wrong size, a digit outside the sim count or a sim with no cell is
    /// refused.
    #[test]
    fn area_maps_are_checked() {
        assert_eq!(settled().problem(512.0), None);
        assert_eq!(settled().misfit(&grid_of(512.0)), None);
        assert_eq!(settled().problem(256.0), None, "two grid cells per map cell");
        assert_eq!(settled().misfit(&grid_of(256.0)), None);
        assert!(settled().problem(2048.0).is_some(), "512 is no multiple of 2048");
        assert!(settled().problem(300.0).is_some());
        let map = |sims: usize, rows: &[&str]| AreaMap {
            sims,
            cell_m: 2048.0,
            rows: rows.iter().map(|row| (*row).to_owned()).collect(),
        };
        assert_eq!(map(2, &["12", "21"]).problem(2048.0), None);
        let refused = [
            map(2, &[]),
            map(2, &[""]),
            map(2, &["12", "2"]),
            map(2, &["13", "21"]),
            map(2, &["10", "21"]),
            map(2, &["1x", "21"]),
            map(3, &["12", "21"]),
            map(2, &["11", "11"]),
            map(0, &["1"]),
            map(10, &["1"]),
        ];
        for bad in refused {
            assert!(bad.problem(2048.0).is_some(), "{bad:?}");
            assert_eq!(bad.owners(&grid()), None, "{bad:?}");
        }
        // The level is 7 x 7 cells of 2048 m: a 2 x 2 map does not fit.
        let small = map(2, &["12", "21"]);
        assert!(small.misfit(&grid()).is_some());
        assert_eq!(small.owners(&grid()), None);
        assert!(settled().misfit(&grid()).is_some(), "28 x 28 of 512 m on a 2048 m grid");
        let mut short = settled();
        short.rows.pop();
        assert!(short.misfit(&grid_of(512.0)).is_some());
    }

    /// Undying: the settled map puts each town in the area the study gives it.
    #[test]
    fn the_settled_map_gives_each_town_its_area() {
        for cell_m in [512.0, 256.0] {
            let assignment = Assignment::with_cut(
                VERSION,
                grid_of(cell_m),
                five(),
                vec![slot("tut-1")],
                &[vec![8192.0, 9000.0, 10_000.0, 11_000.0]],
                &[settled()],
            );
            assert!(assignment.is_area_map());
            let towns = [
                ("Elysian Wilds", 4810.0, 6829.0, "sim-1"),
                ("Brimstone Sands", 6386.9, 8440.3, "sim-1"),
                ("Monarch's Bluffs", 7348.9, 3740.3, "sim-2"),
                ("Ebonscale Reach", 7292.6, 5374.0, "sim-2"),
                ("Everfall", 8930.8, 4223.8, "sim-3"),
                ("Brightwood", 9585.2, 6356.0, "sim-3"),
                ("Windsward", 9349.6, 2702.2, "sim-4"),
                ("Cutlass Keys", 7929.2, 1927.6, "sim-4"),
                ("Reekwater", 10_990.9, 3304.2, "sim-4"),
                ("Edengrove", 10_921.0, 7922.8, "sim-5"),
                ("Mourningdale", 13_177.8, 6974.6, "sim-5"),
            ];
            for (town, x, y, sim) in towns {
                assert_eq!(assignment.owner_at(ground(x, y)), Some(&slot(sim)), "{town}");
            }
            // Edges: north-west sim 1, south-west sim 2, south-east sim 4, east sim 5.
            assert_eq!(assignment.owner_at(ground(10.0, LEVEL_M - 10.0)), Some(&slot("sim-1")));
            assert_eq!(assignment.owner_at(ground(10.0, 10.0)), Some(&slot("sim-2")));
            assert_eq!(assignment.owner_at(ground(LEVEL_M - 10.0, 10.0)), Some(&slot("sim-4")));
            assert_eq!(assignment.owner_at(ground(LEVEL_M - 10.0, 7000.0)), Some(&slot("sim-5")));
            let table = assignment.table();
            assert_eq!(table.sims.len(), 6, "the tutorial sim follows, with no cell");
            assert!(table.owners.iter().all(|owner| owner.is_some_and(|index| index < 5)));
            let counts: Vec<usize> = assignment.areas().iter().map(|area| area.1).collect();
            let scale = (512.0 / cell_m) as usize;
            let per_map_cell = scale * scale;
            assert_eq!(
                counts,
                [297, 120, 109, 55, 203].map(|cells| cells * per_map_cell).to_vec()
            );
        }
    }

    /// Undying: a player of sim 4 at the step at y 3584 goes to sim 3 north of it, and sim 3
    /// ghosts its players to sim 4 there: the sims read the cells, not stripes.
    #[test]
    fn handoffs_and_ghosts_follow_the_map() {
        let assignment =
            Assignment::with_cut(VERSION, grid_of(512.0), five(), Vec::new(), &[], &[settled()]);
        let (sim3, sim4) = (2, 3);
        let margin = 20.0;
        let north = ground(9000.0, 3584.0 + 100.0);
        assert_eq!(assignment.owners.handoff_target(sim4, north, margin), Some(sim3));
        assert_eq!(assignment.owners.handoff_target(sim3, north, margin), None);
        let near_step = ground(9000.0, 3584.0 + 10.0);
        assert_eq!(
            assignment.owners.handoff_target(sim4, near_step, margin),
            None,
            "inside the margin"
        );
        let others = assignment.owners.others_within(sim3, near_step, 50.0);
        assert!(others.contains(&sim4));
    }

    /// Undying: no map for the count of sims (one of five stopped): stripes as before.
    #[test]
    fn without_a_map_for_the_count_the_stripes_stay() {
        let borders = vec![vec![8192.0], vec![4096.0, 8192.0, 10_240.0]];
        let maps = [settled()];
        let four = &five()[..4];
        let cut = Assignment::with_cut(
            VERSION,
            grid_of(512.0),
            four.to_vec(),
            Vec::new(),
            &borders,
            &maps,
        );
        assert!(!cut.is_area_map());
        assert_eq!(
            cut,
            Assignment::with_borders(VERSION, grid_of(512.0), four.to_vec(), Vec::new(), &borders)
        );
        let three = Assignment::with_cut(
            VERSION,
            grid_of(512.0),
            five()[..3].to_vec(),
            Vec::new(),
            &borders,
            &maps,
        );
        assert_eq!(three, Assignment::new(VERSION, grid_of(512.0), five()[..3].to_vec(), Vec::new()));
        // A map that does not fit the grid is not used.
        let unfit = Assignment::with_cut(VERSION, grid(), five(), Vec::new(), &[], &maps);
        assert!(!unfit.is_area_map());
        assert_eq!(unfit, Assignment::new(VERSION, grid(), five(), Vec::new()));
    }

    const DUNGEON: &str = "nw_dungeon_windsward_00";

    #[test]
    fn each_beat_of_a_generation_counts_and_a_new_generation_counts_again() {
        let mut sims = SimRegistry::new(Duration::from_secs(1), 3);
        let now = Instant::now();
        let first = instance_beat("inst-1", None);
        let slot = SimSlot {
            id: first.id.clone(),
            generation: first.started_at_ms,
        };
        assert_eq!(sims.beats(&slot), NO_BEATS, "not live yet");
        sims.beat(&first, now);
        sims.beat(&first, now);
        assert_eq!(sims.beats(&slot), FIRST_BEAT + 1);
        let restarted = SimHeartbeat {
            started_at_ms: first.started_at_ms + 1,
            ..first.clone()
        };
        sims.beat(&restarted, now);
        assert_eq!(sims.beats(&slot), NO_BEATS, "the old generation is gone");
        let slot = SimSlot {
            generation: restarted.started_at_ms,
            ..slot
        };
        assert_eq!(sims.beats(&slot), FIRST_BEAT);
    }

    fn instance_beat(name: &str, running: Option<RunningInstance>) -> SimHeartbeat {
        SimHeartbeat {
            level: DUNGEON.to_owned(),
            instance: Some(InstanceBeat { running }),
            ..beat(name, STARTED_AT_MS, 0)
        }
    }

    fn running(instance: u128) -> RunningInstance {
        RunningInstance {
            instance: uuid::Uuid::from_u128(instance),
            game_mode: "DungeonAmrine".to_owned(),
            members: Vec::new(),
            players: 1,
            empty_for_ms: None,
            open_for_ms: 0,
            phase: 1,
            capacity: 5,
            ends_at_ms: None,
            war: None,
        }
    }

    #[test]
    fn instance_sims_own_no_cells_take_no_logins_and_report_their_instance() {
        let now = Instant::now();
        let mut sims = SimRegistry::new(INTERVAL, MISSES);
        sims.beat(&beat("sim-1", STARTED_AT_MS, 0), now);
        sims.beat(&instance_beat("inst-1", None), now);
        sims.beat(&instance_beat("inst-2", Some(running(7))), now);
        // An instanced open-world area runs the open map's level on an instance sim.
        sims.beat(
            &SimHeartbeat {
                level: LEVEL.to_owned(),
                ..instance_beat("inst-3", None)
            },
            now,
        );
        assert_eq!(sims.slots(LEVEL), vec![slot("sim-1")]);
        assert_eq!(
            sims.other_slots(LEVEL),
            vec![slot("inst-1"), slot("inst-2"), slot("inst-3")]
        );
        assert_eq!(sims.free_instance_sims(DUNGEON), vec![slot("inst-1")]);
        assert_eq!(sims.free_instance_sims(LEVEL), vec![slot("inst-3")]);
        assert_eq!(sims.instance_sims(DUNGEON).len(), 2);
        assert_eq!(
            sims.free_slots(),
            MAX_PLAYERS,
            "only the open-map sim takes logins"
        );
        let reported = sims.running_instances();
        assert_eq!(reported.len(), 3);
        assert!(reported.contains(&(slot("inst-2"), Some(running(7)))));
        assert!(sims.is_live(&slot("inst-1")));
        assert!(!sims.is_live(&SimSlot {
            generation: STARTED_AT_MS + 1,
            ..slot("inst-1")
        }));
    }
}
