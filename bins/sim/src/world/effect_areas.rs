// SPDX-License-Identifier: AGPL-3.0-or-later
//! The status effect areas of the level and of the open spell areas' slices
//! ([`nw_world::effect_areas`]; findings `2026-11-13-catacomb-erosion.md` section C10): the
//! `ApplyBlight`, `ApplyCurse`, `Env_SulfurPool_DoT` and `Fatigue` volumes of the level's chunks
//! and the Fulgoris gas and spew pools. Each gives its effects to the living players in its
//! volume; the affliction runtime ([`super::afflictions`]) then ticks their meters.
//!
//! **Observed** (`CATACOMBS6`, the gas of `AI_Fulgoris_Blight_Self_Destruct_Catacombs`, initial
//! and reapplication delays 0.5 s, `m_removeOnExit` off): the player's `AI_Fulgoris_Gas` came
//! again about every 0.5 s while it stood in the gas (applications 1 to 9 from 1310.975 s, each
//! one back to a 19.8 s rest), its blight ticks kept their 1 s beat (+5.0 a second from
//! 1310.842 s), and it held the effect after it left until its 20 s ran out (a new application 1
//! at 1336.306 s).
//!
//! **Observed** (client `FUN_143fe6ca0`, the server facet's entry handler, and `FUN_143ff3af0`,
//! its `RemoveStatusEffects`): an entry waits the area's initial delay, then the area removes its
//! `m_removeStatusEffects` from the character once and gives its effects; only the effects come
//! again. **Observed** (`99a_msq_05_unblockfountain`, the Everfall curse patches): a player in
//! several overlapping areas holds one `ApplyCurseL1` whose wire count is the number of
//! applications not taken back, and leaving one area lowers it without ending the effect
//! ([`super::status_effects::StatusEffects::withdraw`]).
//!
//! The areas an encounter stage spawns ([`nw_world::effect_areas::StageAreas`]) stand while
//! the part of the server that runs the stage keeps them open
//! ([`SimWorld::open_stage_areas`], [`SimWorld::close_stage_areas`]: the invasion's defense
//! stage, [`super::invasions`]); they apply as no one, as the level areas do, and their closing
//! takes back what they gave, as a spell area's end does.
//!
//! The areas of an encounter's slice and of the slices its stages spawn
//! ([`nw_world::effect_areas::EffectAreas::slices`], in the slice's own space) stand where the
//! dungeon script places their slice, turned with it, from [`SimWorld::open_slice_areas`] to
//! [`SimWorld::close_slice_areas`] ([`super::dungeon_script`]: the darkness hazards of the
//! corrupted breaches and of the Myrkgard events); they apply as no one too.
//!
//! **Inferred**: an area without a reapplication delay gives its effects once per entry; a
//! player that leaves an area with `m_removeOnExit` (every level area found), dies in it, or
//! stays in it when its spell ends, loses the applications that area gave; the level areas
//! apply as no one (source 0); a spell's
//! slice areas are not turned with the spell (the ones found are spheres, which a turn does not
//! change).

use std::sync::Arc;

use bevy_ecs::entity::Entity;
use nw_formats::objectstream::lowercase_crc32;
use nw_sim_core::Position;
use nw_world::collision::Affine;
use nw_world::effect_areas::{AreaRules, EffectArea, PreparedArea};

/// The world origin: the place of the level and stage areas, whose volumes are in the world.
const ORIGIN: Position = Position {
    x: 0.0,
    y: 0.0,
    z: 0.0,
};

use super::{Body, Player, SimWorld, Vitals};

/// The potency of an area's effects.
const AREA_POTENCY: f64 = 1.0;
/// The source of a level area's effects: no character.
const LEVEL_AREA_SOURCE: u64 = 0;
/// The next application of a character in an area that gives its effects once per entry.
const NEVER_MS: u64 = u64::MAX;

/// A character in an area, when the area next gives it its effects (server ms), and how many
/// applications it gave since the entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Inside<T> {
    who: T,
    next_ms: u64,
    given: u8,
}

/// What one step of an area does.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AreaStep<T> {
    /// The characters whose first application since their entry comes now: the area removes
    /// its `removes` from them, then gives them its effects.
    entered: Vec<T>,
    /// The characters it gives its effects again.
    again: Vec<T>,
    /// The characters that lose its effects (they left an area with `m_removeOnExit`), each
    /// with the applications the area gave it.
    lost: Vec<(T, u8)>,
}

/// An open spell area whose slice has effect areas.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpellKey {
    source: u64,
    spell: String,
    starts_ms: u64,
}

/// The open areas of an encounter stage, in the world, and the players in each.
#[derive(Debug, Clone)]
struct OpenStage {
    /// The stage's name.
    stage: String,
    areas: Vec<EffectArea>,
    /// Undying (T389): each area prepared once ([`EffectArea::prepare`]).
    prepared: Vec<PreparedArea>,
    runs: Vec<Vec<Inside<Entity>>>,
}

/// The open areas of a slice the dungeon script placed, in the world, and the players in each.
#[derive(Debug, Clone)]
struct OpenSlice {
    /// Its handle ([`SimWorld::open_slice_areas`]).
    handle: u64,
    areas: Vec<EffectArea>,
    /// Undying (T389): each area prepared once ([`EffectArea::prepare`]).
    prepared: Vec<PreparedArea>,
    runs: Vec<Vec<Inside<Entity>>>,
}

/// The players in each effect area.
#[derive(Debug, Clone, Default)]
pub(super) struct EffectAreaRuns {
    /// By level area, in the file's order.
    level: Vec<Vec<Inside<Entity>>>,
    /// Undying (T389): each level area prepared once ([`EffectArea::prepare`]), in the same order,
    /// and the content they were prepared from (a new content prepares them again).
    /// Undying (loop3): with them, the grid of their boxes ([`AreaGrid`]).
    level_prepared: Option<(
        Arc<crate::player_content::PlayerContent>,
        Vec<PreparedArea>,
        AreaGrid,
    )>,
    /// By open spell area, then by area of its slice.
    spells: Vec<(SpellKey, Vec<Vec<Inside<Entity>>>)>,
    /// The open stage areas, in the order they opened.
    stages: Vec<OpenStage>,
    /// The open areas of placed slices, in the order they opened.
    slices: Vec<OpenSlice>,
    /// The handles given so far.
    handles: u64,
}

/// Undying (loop3): the side of a cell of the level areas' grid, m.
const GRID_CELL_M: f32 = 64.0;
/// Undying (loop3): an area whose box covers more cells than this is tested for every player.
const GRID_MAX_CELLS: i64 = 1024;

/// Undying (loop3): the level areas by the grid cells their boxes cover, so that a player is
/// tested only against the areas of its cell (a box test of every level area for every player
/// each tick was the largest gameplay step with spread players). Areas over more than
/// [`GRID_MAX_CELLS`] cells are tested for every player.
#[derive(Debug, Clone, Default)]
pub(super) struct AreaGrid {
    /// The areas of each cell, in area order.
    cells: rustc_hash::FxHashMap<(i64, i64), Vec<u32>>,
    /// The wide areas, in area order.
    wide: Vec<u32>,
}

/// The grid cell row or column of `value` (a NaN goes to 0; its box holds no point).
#[allow(clippy::cast_possible_truncation, reason = "saturates; a far box is a wide one")]
fn grid_cell(value: f32) -> i64 {
    (value / GRID_CELL_M).floor() as i64
}

impl AreaGrid {
    /// The grid of `areas`, by their boxes.
    fn build(areas: &[&EffectArea]) -> Self {
        let mut grid = Self::default();
        for (index, area) in (0_u32..).zip(areas) {
            let bounds = area.bounds();
            let (min, max) = (bounds.min(), bounds.max());
            let (x0, x1) = (grid_cell(min[0]), grid_cell(max[0]));
            let (y0, y1) = (grid_cell(min[1]), grid_cell(max[1]));
            let cells = (x1.saturating_sub(x0).saturating_add(1))
                .saturating_mul(y1.saturating_sub(y0).saturating_add(1));
            if !(1..=GRID_MAX_CELLS).contains(&cells) {
                grid.wide.push(index);
                continue;
            }
            for x in x0..=x1 {
                for y in y0..=y1 {
                    grid.cells.entry((x, y)).or_default().push(index);
                }
            }
        }
        grid
    }

    /// Each player of `players` inside each area of `areas` (prepared as `prepared`), as
    /// (area, player) in area order, then in the order of `players`: the same as testing every
    /// area against every player.
    fn present<T: Copy>(
        &self,
        players: &[(T, Position)],
        areas: &[&EffectArea],
        prepared: &[PreparedArea],
    ) -> Vec<(u32, T)> {
        let mut present = Vec::new();
        for (who, at) in players {
            let point = [at.x, at.y, at.z];
            let cell = self
                .cells
                .get(&(grid_cell(at.x), grid_cell(at.y)))
                .map_or(&[][..], Vec::as_slice);
            for &index in self.wide.iter().chain(cell) {
                let slot = index as usize;
                if areas[slot].holds_prepared(&prepared[slot], point) {
                    present.push((index, *who));
                }
            }
        }
        // Stable: each area keeps the players' order.
        present.sort_by_key(|(index, _)| *index);
        present
    }
}

/// The world place of a slice standing at `at`, turned `yaw_deg` counter-clockwise about the up
/// axis.
fn yaw_place(at: [f32; 3], yaw_deg: f32) -> Affine {
    let (sin, cos) = yaw_deg.to_radians().sin_cos();
    let [x, y, z] = at;
    [[cos, -sin, 0.0, x], [sin, cos, 0.0, y], [0.0, 0.0, 1.0, z]]
}

/// One step of an area with `rules` at `now_ms`, whose volume holds `present` now (module
/// text).
fn step<T: Copy + PartialEq>(
    inside: &mut Vec<Inside<T>>,
    present: &[T],
    rules: AreaRules,
    now_ms: u64,
) -> AreaStep<T> {
    let left: Vec<(T, u8)> = inside
        .iter()
        .filter(|held| !present.contains(&held.who))
        .map(|held| (held.who, held.given))
        .collect();
    inside.retain(|held| present.contains(&held.who));
    for who in present {
        if !inside.iter().any(|held| held.who == *who) {
            inside.push(Inside {
                who: *who,
                next_ms: now_ms.saturating_add(rules.initial_delay_ms),
                given: 0,
            });
        }
    }
    let mut entered = Vec::new();
    let mut again = Vec::new();
    for held in inside.iter_mut().filter(|held| now_ms >= held.next_ms) {
        if held.given == 0 {
            entered.push(held.who);
        } else {
            again.push(held.who);
        }
        held.given = held.given.saturating_add(1);
        held.next_ms = if rules.reapply_ms == 0 {
            NEVER_MS
        } else {
            now_ms.saturating_add(rules.reapply_ms)
        };
    }
    AreaStep {
        entered,
        again,
        lost: if rules.remove_on_exit {
            left
        } else {
            Vec::new()
        },
    }
}

impl SimWorld {
    /// One step of every effect area at the server time: the level's areas, and the areas of
    /// the slices of the open spell areas (module text).
    pub(super) fn tick_effect_areas(&mut self) {
        let content = Arc::clone(&self.content);
        let areas = &content.effect_areas;
        if areas.is_empty() {
            return;
        }
        let now_ms = self.server_ms;
        let players: Vec<(Entity, Position)> = self
            .world
            .query::<(Entity, &Player, &Body, &Vitals)>()
            .iter(&self.world)
            .filter(|(_, _, _, vitals)| !vitals.health.is_dead())
            .map(|(entity, _, body, _)| (entity, body.motion.position()))
            .collect();
        // The box first: a load run with 110 players spent a seventh of the sim's time in the
        // mesh test of every level area for every player (profile, 2026-11-15).
        // Undying (T389): the box and the inverse place of an area come prepared (once at its
        // opening, or once for the level areas), not again for every tick.
        let within = |area: &EffectArea, prepared: &PreparedArea, centre: Position| -> Vec<Entity> {
            players
                .iter()
                .map(|(entity, at)| (entity, [at.x - centre.x, at.y - centre.y, at.z - centre.z]))
                .filter(|(_, point)| area.holds_prepared(prepared, *point))
                .map(|(entity, _)| *entity)
                .collect()
        };
        let level: Vec<&EffectArea> = areas.levels.values().flatten().collect();
        self.effect_area_runs.level.resize(level.len(), Vec::new());
        let (prepared, grid) = match self.effect_area_runs.level_prepared.take() {
            Some((from, prepared, grid)) if Arc::ptr_eq(&from, &content) => (prepared, grid),
            _ => (
                level.iter().map(|area| area.prepare()).collect(),
                AreaGrid::build(&level),
            ),
        };
        // Undying (loop3): the players of each area from the grid; an area with no one inside
        // now and before steps to nothing, so it is skipped.
        let found = grid.present(&players, &level, &prepared);
        let mut next = 0;
        for (index, area) in level.into_iter().enumerate() {
            let first = next;
            while found.get(next).is_some_and(|(at, _)| *at as usize == index) {
                next += 1;
            }
            let present: Vec<Entity> = found[first..next].iter().map(|(_, who)| *who).collect();
            if present.is_empty() && self.effect_area_runs.level[index].is_empty() {
                continue;
            }
            let done = step(
                &mut self.effect_area_runs.level[index],
                &present,
                area.rules,
                now_ms,
            );
            self.run_effect_area(area, LEVEL_AREA_SOURCE, &done, now_ms);
        }
        self.effect_area_runs.level_prepared = Some((Arc::clone(&content), prepared, grid));
        let mut stages = std::mem::take(&mut self.effect_area_runs.stages);
        for open in &mut stages {
            for ((area, prepared), run) in open.areas.iter().zip(&open.prepared).zip(&mut open.runs) {
                let present = within(area, prepared, ORIGIN);
                let done = step(run, &present, area.rules, now_ms);
                self.run_effect_area(area, LEVEL_AREA_SOURCE, &done, now_ms);
            }
        }
        self.effect_area_runs.stages = stages;
        let mut slices = std::mem::take(&mut self.effect_area_runs.slices);
        for open in &mut slices {
            for ((area, prepared), run) in open.areas.iter().zip(&open.prepared).zip(&mut open.runs) {
                let present = within(area, prepared, ORIGIN);
                let done = step(run, &present, area.rules, now_ms);
                self.run_effect_area(area, LEVEL_AREA_SOURCE, &done, now_ms);
            }
        }
        self.effect_area_runs.slices = slices;
        let open: Vec<(SpellKey, Position)> = self
            .spell_areas
            .iter()
            .filter_map(|spell_area| spell_area.open_slice(now_ms))
            .filter(|(_, spell, _, _)| !areas.of_spell(spell).is_empty())
            .map(|(source, spell, starts_ms, centre)| {
                (
                    SpellKey {
                        source,
                        spell: spell.to_owned(),
                        starts_ms,
                    },
                    centre,
                )
            })
            .collect();
        let (kept, ended): (Vec<_>, Vec<_>) = std::mem::take(&mut self.effect_area_runs.spells)
            .into_iter()
            .partition(|(key, _)| open.iter().any(|(open, _)| open == key));
        self.effect_area_runs.spells = kept;
        for (key, runs) in ended {
            for (area, run) in areas.of_spell(&key.spell).iter().zip(runs) {
                self.close_effect_area(area, key.source, &run, now_ms);
            }
        }
        for (key, centre) in open {
            let slice_areas = areas.of_spell(&key.spell);
            let index = match self
                .effect_area_runs
                .spells
                .iter()
                .position(|(known, _)| *known == key)
            {
                Some(index) => index,
                None => {
                    self.effect_area_runs
                        .spells
                        .push((key.clone(), vec![Vec::new(); slice_areas.len()]));
                    self.effect_area_runs.spells.len() - 1
                }
            };
            for (slot, area) in slice_areas.iter().enumerate() {
                let present = within(area, &area.prepare(), centre);
                let done = step(
                    &mut self.effect_area_runs.spells[index].1[slot],
                    &present,
                    area.rules,
                    now_ms,
                );
                self.run_effect_area(area, key.source, &done, now_ms);
            }
        }
    }

    /// Opens the areas that the stages named `stage` spawn and that stand where `within` holds
    /// (module text); they give their effects from the next step on. A stage that is open
    /// already stays as it is.
    pub(super) fn open_stage_areas(&mut self, stage: &str, within: impl Fn([f32; 3]) -> bool) {
        if self
            .effect_area_runs
            .stages
            .iter()
            .any(|open| open.stage.eq_ignore_ascii_case(stage))
        {
            return;
        }
        let areas: Vec<EffectArea> = self
            .content
            .effect_areas
            .of_stage(stage)
            .filter(|area| within(area.centre()))
            .cloned()
            .collect();
        if areas.is_empty() {
            return;
        }
        tracing::info!(stage, areas = areas.len(), "stage areas open");
        self.effect_area_runs.stages.push(OpenStage {
            stage: stage.to_owned(),
            runs: vec![Vec::new(); areas.len()],
            prepared: areas.iter().map(EffectArea::prepare).collect(),
            areas,
        });
    }

    /// Closes the open areas of the stages named `stage`: the players in one with
    /// `m_removeOnExit` give back the applications it gave them.
    pub(super) fn close_stage_areas(&mut self, stage: &str) {
        let (closed, open): (Vec<_>, Vec<_>) = std::mem::take(&mut self.effect_area_runs.stages)
            .into_iter()
            .partition(|open| open.stage.eq_ignore_ascii_case(stage));
        self.effect_area_runs.stages = open;
        let now_ms = self.server_ms;
        for closed in closed {
            for (area, run) in closed.areas.iter().zip(&closed.runs) {
                self.close_effect_area(area, LEVEL_AREA_SOURCE, run, now_ms);
            }
        }
    }

    /// Opens the areas of slice `slice` standing at `at`, turned `yaw_deg` (module text); they
    /// give their effects from the next step on. Their handle, or `None` for a slice without
    /// areas.
    pub(super) fn open_slice_areas(
        &mut self,
        slice: &str,
        at: [f32; 3],
        yaw_deg: f32,
    ) -> Option<u64> {
        let place = yaw_place(at, yaw_deg);
        let areas: Vec<EffectArea> = self
            .content
            .effect_areas
            .of_slice(slice)
            .iter()
            .map(|area| area.placed(&place))
            .collect();
        if areas.is_empty() {
            return None;
        }
        let runs = &mut self.effect_area_runs;
        runs.handles += 1;
        let handle = runs.handles;
        tracing::debug!(slice, areas = areas.len(), handle, "slice areas open");
        runs.slices.push(OpenSlice {
            handle,
            runs: vec![Vec::new(); areas.len()],
            prepared: areas.iter().map(EffectArea::prepare).collect(),
            areas,
        });
        Some(handle)
    }

    /// Closes the areas of handle `handle`: the players in one with `m_removeOnExit` give back
    /// the applications it gave them.
    pub(super) fn close_slice_areas(&mut self, handle: u64) {
        let (closed, open): (Vec<_>, Vec<_>) = std::mem::take(&mut self.effect_area_runs.slices)
            .into_iter()
            .partition(|open| open.handle == handle);
        self.effect_area_runs.slices = open;
        let now_ms = self.server_ms;
        for closed in closed {
            for (area, run) in closed.areas.iter().zip(&closed.runs) {
                self.close_effect_area(area, LEVEL_AREA_SOURCE, run, now_ms);
            }
        }
    }

    /// `area`, whose effects come from `source`, closes at `now_ms` with the players `run` in
    /// it: with `m_removeOnExit` they give back the applications it gave them.
    fn close_effect_area(
        &mut self,
        area: &EffectArea,
        source: u64,
        run: &[Inside<Entity>],
        now_ms: u64,
    ) {
        if !area.rules.remove_on_exit {
            return;
        }
        let done = AreaStep {
            entered: Vec::new(),
            again: Vec::new(),
            lost: run.iter().map(|held| (held.who, held.given)).collect(),
        };
        self.run_effect_area(area, source, &done, now_ms);
    }

    /// Runs step `done` of `area`, whose effects come from `source`, at server ms `now_ms`:
    /// the entered players lose its `removes` and get its effects, the others of `again` get
    /// its effects, and the lost players give back the applications it gave them.
    fn run_effect_area(
        &mut self,
        area: &EffectArea,
        source: u64,
        done: &AreaStep<Entity>,
        now_ms: u64,
    ) {
        let content = Arc::clone(&self.content);
        for entity in &done.entered {
            if let Some(mut player) = self.world.get_mut::<Player>(*entity) {
                for effect in &area.removes {
                    player.status_effects.remove(lowercase_crc32(effect));
                }
            }
        }
        for entity in done.entered.iter().chain(&done.again) {
            if let Some(mut player) = self.world.get_mut::<Player>(*entity) {
                for effect in &area.effects {
                    player.status_effects.add_by_id(
                        &content.status_effects,
                        effect,
                        AREA_POTENCY,
                        source,
                        now_ms,
                    );
                }
            }
        }
        for (entity, given) in done.lost.iter().filter(|(_, given)| *given > 0) {
            if let Some(mut player) = self.world.get_mut::<Player>(*entity) {
                for effect in &area.effects {
                    player
                        .status_effects
                        .withdraw(lowercase_crc32(effect), *given);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Fulgoris gas's rules: 0.5 s before the first application and between two.
    const GAS: AreaRules = AreaRules {
        remove_on_exit: false,
        initial_delay_ms: 500,
        reapply_ms: 500,
    };
    /// A level area's rules (`14ac14_props` `CorruptionComponent`).
    const CORRUPTION: AreaRules = AreaRules {
        remove_on_exit: true,
        initial_delay_ms: 0,
        reapply_ms: 0,
    };
    const PLAYER: u64 = 7;

    /// A step that gives the entered `entered`, again `again` and takes from `lost`.
    fn done(entered: &[u64], again: &[u64], lost: &[(u64, u8)]) -> AreaStep<u64> {
        AreaStep {
            entered: entered.to_vec(),
            again: again.to_vec(),
            lost: lost.to_vec(),
        }
    }

    /// Undying (loop3): the grid gives every area the same players, in the same order, as the
    /// test of every area against every player: spheres and boxes of all sizes, on and across
    /// cell edges, one over the whole level, and players on the edges.
    #[test]
    fn the_area_grid_finds_the_same_players_as_the_full_scan() {
        use nw_world::collision::Geometry;
        use nw_world::dungeon_scripts::Detector;
        let mut seed = 0x2545_f491_u32;
        let mut next = move |span: f32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            #[allow(clippy::cast_precision_loss, reason = "a test spread")]
            let unit = seed as f32 / u32::MAX as f32;
            (unit - 0.5) * span
        };
        let place = |x: f32, y: f32, z: f32| [[1.0, 0.0, 0.0, x], [0.0, 1.0, 0.0, y], [0.0, 0.0, 1.0, z]];
        let area = |shape: Geometry, at: [f32; 3]| EffectArea {
            effects: Vec::new(),
            removes: Vec::new(),
            volume: Detector {
                shape,
                place: place(at[0], at[1], at[2]),
            },
            rules: CORRUPTION,
        };
        let mut areas = Vec::new();
        for index in 0..300 {
            let at = [next(1200.0), next(1200.0), next(20.0)];
            let size = if index % 50 == 0 { 300.0 } else { 1.0 + next(60.0).abs() };
            areas.push(if index % 2 == 0 {
                area(Geometry::Sphere { radius: size }, at)
            } else {
                area(
                    Geometry::Box {
                        half_extents: [size, size * 0.5, 10.0],
                    },
                    at,
                )
            });
        }
        areas.push(area(Geometry::Sphere { radius: 100_000.0 }, [0.0; 3]));
        areas.push(area(Geometry::Sphere { radius: 32.0 }, [64.0, 64.0, 0.0]));
        areas.push(area(
            Geometry::Box {
                half_extents: [32.0, 32.0, 5.0],
            },
            [32.0, -32.0, 0.0],
        ));
        let level: Vec<&EffectArea> = areas.iter().collect();
        let prepared: Vec<PreparedArea> = level.iter().map(|area| area.prepare()).collect();
        let grid = AreaGrid::build(&level);
        let mut players: Vec<(u64, Position)> = (0..2000)
            .map(|number| {
                (
                    number,
                    Position {
                        x: next(1400.0),
                        y: next(1400.0),
                        z: next(10.0),
                    },
                )
            })
            .collect();
        for (number, (x, y)) in (5000..).zip([(64.0, 64.0), (0.0, 0.0), (64.0, 32.0), (96.0, 64.0), (0.0, -64.0), (-0.0, 64.0)]) {
            players.push((number, Position { x, y, z: 0.0 }));
        }
        let scan: Vec<(u32, u64)> = (0_u32..)
            .zip(level.iter().zip(&prepared))
            .flat_map(|(index, (area, ready))| {
                players
                    .iter()
                    .filter(|(_, at)| area.holds_prepared(ready, [at.x, at.y, at.z]))
                    .map(move |(number, _)| (index, *number))
            })
            .collect();
        assert!(scan.len() > 2000, "players in areas: {}", scan.len());
        assert!(!grid.wide.is_empty() && !grid.cells.is_empty());
        assert_eq!(grid.present(&players, &level, &prepared), scan);
    }

    #[test]
    fn a_gas_gives_its_effect_after_its_delay_and_again_every_half_second_while_held() {
        let mut inside = Vec::new();
        assert_eq!(step(&mut inside, &[PLAYER], GAS, 0), done(&[], &[], &[]));
        assert_eq!(step(&mut inside, &[PLAYER], GAS, 400), done(&[], &[], &[]));
        assert_eq!(
            step(&mut inside, &[PLAYER], GAS, 500),
            done(&[PLAYER], &[], &[]),
            "the first application removes the area's removes"
        );
        assert_eq!(step(&mut inside, &[PLAYER], GAS, 900), done(&[], &[], &[]));
        assert_eq!(
            step(&mut inside, &[PLAYER], GAS, 1_000),
            done(&[], &[PLAYER], &[]),
            "a reapplication only gives the effects"
        );
        assert_eq!(
            step(&mut inside, &[], GAS, 1_100),
            done(&[], &[], &[]),
            "the gas's effect stays after the player leaves"
        );
        assert!(inside.is_empty());
    }

    #[test]
    fn a_level_area_gives_its_effects_once_per_entry_and_takes_them_back_at_the_exit() {
        let mut inside = Vec::new();
        assert_eq!(
            step(&mut inside, &[PLAYER], CORRUPTION, 0),
            done(&[PLAYER], &[], &[])
        );
        assert_eq!(
            step(&mut inside, &[PLAYER], CORRUPTION, 5_000),
            done(&[], &[], &[])
        );
        assert_eq!(
            step(&mut inside, &[], CORRUPTION, 6_000),
            done(&[], &[], &[(PLAYER, 1)]),
            "the exit takes back the one application"
        );
        assert_eq!(
            step(&mut inside, &[PLAYER], CORRUPTION, 7_000),
            done(&[PLAYER], &[], &[]),
            "a new entry gives them again"
        );
    }

    /// A world with one player and the status effect `ApplyCurseL4`; the file holds one
    /// `Setup` stage area around the whole test world (Observed: the corruption area's rules,
    /// remove on exit, delays 0).
    fn invasion_world() -> (SimWorld, Entity) {
        use nw_world::collision::{Geometry, IDENTITY_AFFINE};
        use nw_world::dungeon_scripts::Detector;
        use nw_world::effect_areas::StageAreas;

        use crate::world::afflictions::tests::effect_row;
        use crate::world::tests::{NOW, SERVER_TIME, admit_at, world_with_spawns};
        /// A sphere around the whole test world, metres.
        const WIDE_M: f32 = 100_000.0;
        let mut world = world_with_spawns(Vec::new());
        let content = Arc::make_mut(&mut world.content);
        content.status_effects =
            nw_content::status_effects::StatusEffectRules::from_tables(&nw_content::Tables {
                status_effect_data: vec![nw_content::table::Table {
                    source_path: String::new(),
                    unique_id: String::new(),
                    rows: vec![effect_row(CORRUPTION_EFFECT, -1.0)],
                }],
                ..nw_content::Tables::default()
            });
        content.effect_areas.stages.insert(
            String::new(),
            vec![StageAreas {
                stage: SETUP.to_owned(),
                areas: vec![EffectArea {
                    effects: vec![CORRUPTION_EFFECT.to_owned()],
                    removes: Vec::new(),
                    volume: Detector {
                        shape: Geometry::Sphere { radius: WIDE_M },
                        place: IDENTITY_AFFINE,
                    },
                    rules: CORRUPTION,
                }],
            }],
        );
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(PLAYER).expect("player");
        (world, entity)
    }

    const SETUP: &str = "Setup";
    const CORRUPTION_EFFECT: &str = "ApplyCurseL4";

    fn applications(world: &SimWorld, entity: Entity) -> Option<u8> {
        world.world.get::<Player>(entity).and_then(|player| {
            player
                .status_effects
                .applications(lowercase_crc32(CORRUPTION_EFFECT))
        })
    }

    #[test]
    fn a_stage_area_gives_its_effect_while_open_and_takes_it_back_when_it_closes() {
        let (mut world, entity) = invasion_world();
        world.tick_effect_areas();
        assert_eq!(
            applications(&world, entity),
            None,
            "a stage area waits for its stage"
        );
        world.open_stage_areas(SETUP, |_| true);
        world.tick_effect_areas();
        assert_eq!(applications(&world, entity), Some(1));
        world.open_stage_areas(SETUP, |_| true);
        world.tick_effect_areas();
        assert_eq!(
            applications(&world, entity),
            Some(1),
            "an open stage opens once"
        );
        world.close_stage_areas("setup");
        assert_eq!(
            applications(&world, entity),
            None,
            "the closing takes it back"
        );
        world.tick_effect_areas();
        assert_eq!(applications(&world, entity), None);
    }

    #[test]
    fn a_stage_area_outside_the_fort_does_not_open() {
        let (mut world, entity) = invasion_world();
        world.open_stage_areas(SETUP, |_| false);
        world.tick_effect_areas();
        assert_eq!(applications(&world, entity), None);
        world.open_stage_areas("Stage_1", |_| true);
        world.tick_effect_areas();
        assert_eq!(
            applications(&world, entity),
            None,
            "only the named stage opens"
        );
    }

    /// The Myrkgard portal's hazard (`ApplyCurseL4`, remove on exit, delays 0) in its slice's
    /// space: a sphere 10 m east of the slice's origin. The portal at 1000 m east, turned a
    /// quarter, puts it 10 m north of the portal.
    #[test]
    fn a_placed_slices_area_stands_turned_with_it_and_its_close_takes_it_back() {
        use nw_world::collision::{Geometry, IDENTITY_AFFINE};
        use nw_world::dungeon_scripts::Detector;
        const HAZARD: &str =
            "slices/darkness/events/pois/enc_darkness_major_portal_sm_01.dynamicslice";
        const PORTAL: [f32; 3] = [1_000.0, 0.0, 0.0];
        const QUARTER_DEG: f32 = 90.0;
        const RADIUS_M: f32 = 3.0;
        let (mut world, entity) = invasion_world();
        let mut place = IDENTITY_AFFINE;
        place[0][3] = 10.0;
        Arc::make_mut(&mut world.content)
            .effect_areas
            .slices
            .insert(
                HAZARD.to_owned(),
                vec![EffectArea {
                    effects: vec![CORRUPTION_EFFECT.to_owned()],
                    removes: Vec::new(),
                    volume: Detector {
                        shape: Geometry::Sphere { radius: RADIUS_M },
                        place,
                    },
                    rules: CORRUPTION,
                }],
            );
        assert_eq!(
            world.open_slice_areas("slices/other.dynamicslice", PORTAL, 0.0),
            None
        );
        let handle = world
            .open_slice_areas(HAZARD, PORTAL, QUARTER_DEG)
            .expect("areas");
        let set_at = |world: &mut SimWorld, at: [f32; 3]| {
            use crate::world::tests::NOW;
            let [x, y, z] = at;
            let limits = world.settings.limits;
            world.world.get_mut::<Body>(entity).expect("body").motion =
                crate::world::Motion::new(Position { x, y, z }, NOW, &limits);
        };
        set_at(&mut world, [1_000.0, 10.0, 0.0]);
        world.tick_effect_areas();
        assert_eq!(
            applications(&world, entity),
            Some(1),
            "north of the turned portal"
        );
        set_at(&mut world, [1_010.0, 0.0, 0.0]);
        world.tick_effect_areas();
        assert_eq!(applications(&world, entity), None, "east is outside it");
        set_at(&mut world, [1_000.0, 10.0, 0.0]);
        world.tick_effect_areas();
        assert_eq!(applications(&world, entity), Some(1));
        world.close_slice_areas(handle);
        assert_eq!(
            applications(&world, entity),
            None,
            "the close takes it back"
        );
        world.tick_effect_areas();
        assert_eq!(applications(&world, entity), None);
    }

    #[test]
    fn an_exit_before_the_first_application_takes_back_nothing() {
        let delayed = AreaRules {
            initial_delay_ms: 500,
            ..CORRUPTION
        };
        let mut inside = Vec::new();
        assert_eq!(
            step(&mut inside, &[PLAYER], delayed, 0),
            done(&[], &[], &[])
        );
        assert_eq!(
            step(&mut inside, &[], delayed, 100),
            done(&[], &[], &[(PLAYER, 0)])
        );
    }
}
