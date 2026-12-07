// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (loop3): the loop thread's world parts on the real open world, players spread over
//! the map (each beside its own mob spawns) or piled in one town. A measure, run with
//! `cargo test -p sim --release --lib --features local-data loop_thread_parts_real -- --ignored
//! --nocapture` and `NW_CONTENT_DIR` set.

use std::sync::Arc;
use std::time::Instant;

use nw_messages::{InputPosition, InputRecord};
use nw_sim_core::Ground;
use nw_sim_core::walk_map::{MOB_BODY, WalkMapGround};

use super::tests::{admit_at, connection, slot};
use super::{Admit, Body, Point, Position, SimWorld, Vitals, WorldIds};

/// Ticks measured per size, after the warm ticks.
const TICKS: u64 = 300;
const WARM_TICKS: u64 = 30;
/// Start of the test clock, ms.
const NOW: u64 = 1_000_000;
/// Least distance between two spread players, m: more than an interest radius.
const SPREAD_GAP_M: f32 = 160.0;
/// How far from its mob spawn a spread player stands, m.
const BESIDE_SPAWN_M: f32 = 6.0;
/// The town of the piles (Monarch's Bluffs) and the pile spacing, m.
const TOWN: [f32; 2] = [7380.0, 3700.0];
const PILE_SPACING_M: f32 = 2.0;
/// The cell size of the live director config, m.
const CELL_M: f32 = 2048.0;

/// The level once, for every world of the measure.
pub(super) struct RealLevel {
    config: crate::config::SimConfig,
    level: crate::run::LoadedLevel,
}

impl RealLevel {
    pub(super) fn load() -> Self {
        // The config names its side files from the repository root.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::env::set_current_dir(&root).expect("repository root");
        let config =
            crate::config::load_sim_config(std::path::Path::new("config/sim.toml")).expect("sim config");
        let level = crate::run::load_level(&config, &nw_content::layout::content_dir())
            .expect("the open world");
        Self { config, level }
    }

    /// A fresh world of the level as the server builds it, on `threads` tick threads.
    pub(super) fn world(&self, threads: usize, max_players: u32) -> SimWorld {
        self.world_searching(threads, max_players, true, WorldIds::random(0).expect("ids"))
    }

    /// [`Self::world`] of `ids`, its way searches off the tick when `off_tick` (else in it: the
    /// same answers on every run).
    pub(super) fn world_searching(
        &self,
        threads: usize,
        max_players: u32,
        off_tick: bool,
        ids: WorldIds,
    ) -> SimWorld {
        let (mut settings, combat, spawn_ai) =
            crate::run::world_parts(&self.config, &self.level).expect("world parts");
        settings.tick_threads = threads;
        settings.max_players = max_players;
        let mut world = SimWorld::new(
            settings,
            ids,
            self.level.ground.clone(),
            slot("sim-a"),
            combat,
            Arc::clone(&self.level.content),
        );
        world.set_mob_ai(spawn_ai);
        world.set_mob_ground(Arc::new(WalkMapGround::new(
            Arc::clone(&self.level.mob_ground),
            MOB_BODY,
            self.config.mob_walk_map,
        )));
        if off_tick {
            world.search_paths_off_tick().expect("path threads");
        }
        world.set_design(&self.level.design);
        // This sim owns every cell, so the mobs live.
        let bounds = world.settings.bounds;
        let grid = nw_sim_core::CellGrid::new(bounds.max_x, bounds.max_y, CELL_M).expect("grid");
        let owners = nw_sim_core::CellOwners::columns(grid, &[0]);
        let table = nw_bus::CellTable {
            version: 1,
            cell_size_m: CELL_M,
            columns: grid.columns(),
            rows: grid.rows(),
            sims: vec![slot("sim-a")],
            owners: owners.cells().to_vec(),
            layer: world.settings.layer,
        };
        world.set_table(&table).expect("table");
        world
    }

    /// Undying (move1): a world of the level with no mobs, on one tick thread, owning every
    /// cell, for the movement replay (`move_replay`).
    pub(super) fn quiet_world(&self) -> SimWorld {
        let (mut settings, mut combat, _) =
            crate::run::world_parts(&self.config, &self.level).expect("world parts");
        settings.tick_threads = 1;
        combat.spawns = Arc::from(Vec::new());
        let mut world = SimWorld::new(
            settings,
            WorldIds::random(0).expect("ids"),
            self.level.ground.clone(),
            slot("sim-a"),
            combat,
            Arc::clone(&self.level.content),
        );
        world.set_design(&self.level.design);
        let bounds = world.settings.bounds;
        let grid = nw_sim_core::CellGrid::new(bounds.max_x, bounds.max_y, CELL_M).expect("grid");
        let owners = nw_sim_core::CellOwners::columns(grid, &[0]);
        let table = nw_bus::CellTable {
            version: 1,
            cell_size_m: CELL_M,
            columns: grid.columns(),
            rows: grid.rows(),
            sims: vec![slot("sim-a")],
            owners: owners.cells().to_vec(),
            layer: world.settings.layer,
        };
        world.set_table(&table).expect("table");
        world
    }

    /// `count` places beside mob spawns, at least [`SPREAD_GAP_M`] apart, in spawn order.
    pub(super) fn spread(&self, world: &SimWorld, count: usize) -> Vec<Position> {
        let mut places: Vec<Position> = Vec::new();
        for spawn in world.combat.spawns.iter() {
            if places.len() == count {
                break;
            }
            let [x, y, z] = spawn.position;
            let (x, y) = (x + BESIDE_SPAWN_M, y);
            if places
                .iter()
                .any(|other| (other.x - x).hypot(other.y - y) < SPREAD_GAP_M)
            {
                continue;
            }
            let Some(floor) = self.level.ground.floor_at(x, y, z + 2.0) else {
                continue;
            };
            places.push(Position { x, y, z: floor });
        }
        places
    }

    /// `count` places in a pile in the town.
    pub(super) fn pile(&self, count: usize) -> Vec<Position> {
        (0..count)
            .map(|index| {
                #[allow(clippy::cast_precision_loss, reason = "a few hundred players")]
                let (x, y) = (
                    TOWN[0] + (index % 15) as f32 * PILE_SPACING_M,
                    TOWN[1] + (index / 15) as f32 * PILE_SPACING_M,
                );
                let z = self.level.ground.floor_at(x, y, 200.0).unwrap_or(100.0);
                Position { x, y, z }
            })
            .collect()
    }
}

/// Puts a player at each of `places` (numbers from 1) and ends their spawn protection.
pub(super) fn admit_all(world: &mut SimWorld, places: &[Position]) {
    admit_each(world, &arrivals(places));
}

/// The arrivals of a player at each of `places`, numbers from 1.
fn arrivals(places: &[Position]) -> Vec<Admit> {
    (1_u64..)
        .zip(places)
        .map(|(number, at)| Admit {
            position: Point {
                x: at.x,
                y: at.y,
                z: at.z,
            },
            ..admit_at(number, at.x, true)
        })
        .collect()
}

/// Admits each of `admits` and ends their spawn protection.
fn admit_each(world: &mut SimWorld, admits: &[Admit]) {
    for admit in admits {
        world.admit(admit, NOW, super::tests::SERVER_TIME).expect("admit");
        let entity = world.player_by_number(admit.entity).expect("player");
        world.world.get_mut::<Vitals>(entity).expect("vitals").spawned = true;
    }
    world.take_messages();
}

/// A standing input record of the player at `at`, its camera 4 m behind.
fn standing(counter: u16, at: Position) -> InputRecord {
    let camera = InputPosition::from_metres(at.x, at.y - 4.0, at.z + 1.8).expect("camera");
    InputRecord::frame(
        counter,
        1.0 / 30.0,
        [0.0, 0.2],
        camera,
        nw_messages::FrameMove::Keys(nw_messages::MoveKeys::default()),
    )
}

/// Milliseconds of each loop part: inputs, ghosts, mobs, gameplay, cards, bundles, half tick.
pub(super) const PARTS: [&str; 7] = [
    "inputs", "ghosts", "mobs", "gameplay", "cards", "bundles", "half",
];

/// Sums of the parts of the ticks of `world`, split by `variant(step)` (false, true).
pub(super) fn run(
    world: &mut SimWorld,
    players: u64,
    mut variant: impl FnMut(&mut SimWorld, bool),
) -> [[f64; 7]; 2] {
    let mut sums = [[0.0_f64; 7]; 2];
    for step in 0..TICKS + WARM_TICKS {
        let now = NOW + step * 33;
        let server = super::tests::SERVER_TIME + step * 33;
        let new = step % 2 == 1;
        variant(world, new);
        let out = world.tick(now, server).expect("tick");
        let started = Instant::now();
        for number in 1..=players {
            let who = connection(number);
            let Some(entity) = world.by_connection.get(&who).copied() else {
                continue;
            };
            let at = world.world.get::<Body>(entity).expect("body").motion.position();
            let counter = u16::try_from(step % 60_000 + 1).expect("counter");
            let _ = world.move_from_input(&who, &[standing(counter, at)], now + 8);
        }
        let inputs = started.elapsed().as_secs_f64();
        let started = Instant::now();
        let _ = world.states_now(now + 16, server + 16).expect("half");
        let half = started.elapsed().as_secs_f64();
        if step < WARM_TICKS {
            continue;
        }
        let parts = out.parts;
        let row = &mut sums[usize::from(new)];
        for (part, seconds) in [
            inputs,
            parts.ghosts,
            parts.mobs,
            parts.gameplay,
            parts.cards,
            parts.bundles,
            half,
        ]
        .into_iter()
        .enumerate()
        {
            row[part] += seconds;
        }
    }
    sums
}

/// One line of mean ms per tick of each part, and the share of one core at 30 Hz.
#[allow(clippy::cast_precision_loss, reason = "a measure")]
pub(super) fn line(sums: &[f64; 7]) -> String {
    let count = (TICKS / 2) as f64;
    let ms: Vec<f64> = sums.iter().map(|sum| sum * 1000.0 / count).collect();
    let total: f64 = ms.iter().sum();
    let parts: Vec<String> = PARTS
        .iter()
        .zip(&ms)
        .map(|(name, ms)| format!("{name} {ms:.2}"))
        .collect();
    format!(
        "{}; total {total:.2} ms, {:.1} % of a core",
        parts.join(", "),
        total * 30.0 / 10.0
    )
}

/// The loop parts of spread and piled players on the real open world, A/B by step: the
/// variant of `LOOP_AB` (none: both halves run the same code).
#[test]
#[ignore = "a measure on the real level: it prints, it checks nothing"]
#[allow(clippy::print_stdout, reason = "a measure")]
fn loop_thread_parts_real_open_world() {
    let threads: usize = std::env::var("LOOP_MEASURE_THREADS")
        .ok()
        .and_then(|threads| threads.parse().ok())
        .unwrap_or(4);
    let only: Option<String> = std::env::var("LOOP_MEASURE_ONLY").ok();
    let loaded = Instant::now();
    let level = RealLevel::load();
    println!("level loaded in {:?}", loaded.elapsed());
    let runs: [(&str, u64); 6] = [
        ("spread", 50),
        ("spread", 100),
        ("spread", 150),
        ("pile", 100),
        ("pile", 150),
        ("pile", 200),
    ];
    for (kind, players) in runs {
        if only.as_deref().is_some_and(|only| only != kind) {
            continue;
        }
        let max = u32::try_from(players + 1).expect("players");
        let mut world = level.world(threads, max);
        let count = usize::try_from(players).expect("players");
        let places = if kind == "spread" {
            level.spread(&world, count)
        } else {
            level.pile(count)
        };
        assert_eq!(places.len(), count, "places for {players} {kind}");
        admit_all(&mut world, &places);
        let sums = run(&mut world, players, ab_variant);
        println!("{kind} {players}, {threads} threads, A: {}", line(&sums[0]));
        println!("{kind} {players}, {threads} threads, B: {}", line(&sums[1]));
        println!("   mobs by state at the end: {:?}", world.mob_counts());
    }
}

/// The A/B switch of the measure: `new` is the B half.
fn ab_variant(world: &mut SimWorld, new: bool) {
    let _ = (world, new);
}

/// Undying (loop3): the bytes of every message of 100 players spread beside their mobs, the mob
/// cards' read part on 4 threads and on the loop thread alone: the same in every tick before two
/// runs on the loop thread alone part (the real world is not the same from run to run after
/// about a second: maps of the std hash iterate in another order).
#[test]
#[ignore = "the real level: a minute"]
fn the_real_mob_cards_on_threads_are_the_cards_of_one_thread() {
    const PLAYERS: usize = 100;
    const TICKS: u64 = 40;
    let level = RealLevel::load();
    // One set of world ids, one holder of the raw ids and one set of arrivals for both runs.
    let ids = WorldIds::random(0).expect("ids");
    let holder = super::IdHolder::new();
    let mut admits = None;
    let mut run = |chunk_min: usize| {
        let mut world = level.world_searching(4, 101, false, ids.clone());
        world.card_chunk_min = chunk_min;
        world.raw_ids = holder;
        let admits = admits.get_or_insert_with(|| arrivals(&level.spread(&world, PLAYERS)));
        admit_each(&mut world, admits);
        let messages: Vec<_> = (0..TICKS)
            .map(|step| {
                world
                    .tick(NOW + step * 33, super::tests::SERVER_TIME + step * 33)
                    .expect("tick")
                    .messages
            })
            .collect();
        (messages, world.mob_health_shown.len())
    };
    let one = run(usize::MAX);
    assert!(one.1 > 500, "mobs shown: {}", one.1);
    let control = run(usize::MAX);
    let alike = one
        .0
        .iter()
        .zip(&control.0)
        .take_while(|(a, b)| a == b)
        .count();
    assert!(alike >= 20, "two runs alike for {alike} ticks only");
    let threads = run(1);
    for tick in 0..alike {
        assert_eq!(threads.0[tick], one.0[tick], "tick {tick} of {alike}");
    }
}
