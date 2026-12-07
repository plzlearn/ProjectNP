// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: what The Depths' level script (`restlessshores01dungeon`, game mode
//! `DungeonRestlessShores01`) does beyond its encounters' own data. That logic is server
//! script the client does not have; each rule here is Observed in, or Inferred from, the retail
//! runs `EXP-The-Depths` (2026-10-25, one player's view; "EXP" below) and the June group run
//! (`HiveNormaleTheDepths` and `the_depths_group_run_tank_pov`, one run seen by two players;
//! "June" below, Hive times).
//!
//! - Encounters that wait for a trigger ([`DepthsFlow::waits`]), where the sim started every
//!   encounter with the instance: the obelisk guards start at the azoth switch's use (EXP
//!   89.785 s, June 241.459 s); the two `Door_04` guards when a player comes into
//!   `AreaDoor_04c` (EXP 274.9 s: the player crossed its 10 m sphere at 274.9 s, the guards
//!   started at 274.955 s); the 24 core room encounters at the first arrival there (EXP
//!   319.8 s, June 816.6 s); the corrupted core at the shrine's use (EXP 684.38 s, June
//!   1633.59 s); the 14 torch encounters by the ring ([`Ring`]).
//! - The core room runs twice: at the return after the priest every core encounter starts
//!   again from its first stage (EXP 645.2 s, `CoreHeavy_01` done at 352.3 s and again at
//!   677.0 s; June 1483.2 s), and the return teleporter unlocks (EXP 645.249 s).
//! - The exit teleporter of the first visit unlocks when the core encounters of
//!   [`CORE_KEYS`] are done (Inferred: EXP 356.041 s at `CoreSwordsman_00`'s end, June 897.62 s
//!   at `CoreHeavy_02`'s; these 12 were done before the unlock in both runs, the others not).
//! - The torch ring ([`Ring`]).
//! - The teleporters ([`TELEPORTERS`]): each puts its user on the arrival marker of its area
//!   (Observed: the own places of all three views land on the markers' centres, e.g. EXP
//!   319.775 s at (985.50, 1183.50, 201.51), `AreaCoreRoomTP00`).
//! - The level events of the expedition's tasks ([`SEARCH_THORPE`] and the others).

use nw_content::dungeon_gates::{GateAction, GateRule, LevelRules, Trigger};
use nw_messages::HEALTHY_GATHERABLE;
use nw_sim_core::Position;
use nw_world::dungeon_scripts::{Detector, LevelScript};

use super::dungeon_script::DungeonRun;
use super::gates::ScriptEvent;
use super::{Placement, SimWorld};

/// The end of The Depths' level script slice path.
const DEPTHS_SCRIPT: &str = "restlessshores01dungeon.dynamicslice";
/// The encounter name of the flow's own gate events ([`ScriptEvent::StageStarted`]).
const FLOW: &str = "DepthsFlow";

/// The obelisk guards, started by the azoth switch.
const OBELISK: &str = "EncounterObelisk_00";
/// The `Door_04` guards, started by `AreaDoor_04c`.
const DOOR_04_GUARDS: [&str; 2] = ["EncounterDoor_04a", "EncounterDoor_04b"];
/// The start of the core room encounters' names (not the corrupted core).
const CORE_PREFIX: &str = "EncounterCore";
/// The corrupted core, started by the shrine.
const CORRUPTED_CORE: &str = "EncounterCorruptedCore_00";
/// The start of the torch encounters' names.
const TORCHES_PREFIX: &str = "EncounterTorches_";
/// Archdeacon Azamela's encounter.
const PRIEST: &str = "EncounterMiniboss_00";
/// The tendril before `Door_04`.
const TENDRIL: &str = "EncounterTendril_00";
/// The core encounters that end the first visit (module text).
const CORE_KEYS: [&str; 12] = [
    "EncounterCoreMine_01",
    "EncounterCoreMine_02",
    "EncounterCoreMine_03",
    "EncounterCoreMine_05",
    "EncounterCoreSwarmers_02",
    "EncounterCoreAcolyte_00",
    "EncounterCoreAcolyte_02",
    "EncounterCoreHeavy_01",
    "EncounterCoreHeavy_02",
    "EncounterCoreAxeman_00",
    "EncounterCoreBowman_00",
    "EncounterCoreSwordsman_00",
];

/// The azoth switch.
const SWITCH_AZOTH: &str = "InteractSwitch_00";
/// The corrupted shrine of the core room.
const SWITCH_SHRINE: &str = "InteractCorruptShrine_00";
/// The door after the tendril (June 484.900 s: opened by a player's use).
const SWITCH_DOOR_04: &str = "InteractDoor_04";
/// The area that starts the `Door_04` guards.
const AREA_DOOR_04C: &str = "AreaDoor_04c";
/// The ring's area.
const AREA_TORCHES: &str = "AreaTorches_00";
/// The marker of the return to the core room.
const AREA_CORE_RETURN: &str = "AreaCoreRoomTP01";

/// The middle of the core room's floor (the middle of its encounters).
const CORE_CENTRE: [f32; 3] = [985.0, 1211.0, 201.75];
/// How far from [`CORE_CENTRE`] a player is in the core room, horizontally, m (Inferred: its
/// encounters stand within 33 m of it; the nearest other floor, the hall of `Teleport_00`, is
/// 147 m away).
const CORE_REACH_M: f32 = 40.0;
/// How far above or under [`CORE_CENTRE`] a player is in the core room, m.
const CORE_HEIGHT_M: f32 = 8.0;
/// How near the return marker a player arrives, m (the marker is a 1 m box).
const MARKER_REACH_M: f32 = 3.0;

/// The ring's first torch encounter after its start, ms (Inferred: EXP 11.2 s, June about 7 s).
const RING_FIRST_MS: u64 = 9_000;
/// The ring's next torch encounter, ms (Inferred: EXP 10 starts in 42 s, 383.1 to 425.2 s).
const RING_EVERY_MS: u64 = 4_700;
/// The ring's glyphs; the last one ends it.
const RING_GLYPHS: usize = 8;
/// The start of the ring glyphs' gate names (`ObjRingGlyph_00` to `_07`).
const RING_GLYPH_PREFIX: &str = "ObjRingGlyph_";
/// The flow stage of the ring's start.
const RING_START: &str = "RingStart";
/// The start of the flow stage that lights a glyph (`Glyph 0` to `Glyph 7`).
const GLYPH_STAGE: &str = "Glyph ";

/// A player used the `Door_04` switch, or the tendril ended: task 7 ("search for Thorpe")
/// starts (EXP 246.83 s at the tendril's end, June 484.935 s at the door's use).
pub(super) const SEARCH_THORPE: &str = "SearchThorpe";
/// The first visit of the core room ended: task 10 (EXP 356.04 s, June 897.62 s).
pub(super) const CORE_CLEARED: &str = "CoreCleared";
/// The ring's last glyph lit: task 12 (EXP 428.906 s, June 1044.5 s).
pub(super) const RING_DONE: &str = "RingDone";
/// A player came back to the core room after the priest: task 17 (EXP 645.2 s).
pub(super) const CORE_RETURN: &str = "CoreReturn";

/// The teleporters: (gate, arrival marker area). Observed (own places): `Teleport_00` (the hall,
/// 977, 1064) to `AreaCoreRoomTP00` (EXP 319.775 s, June 816.59 s); `Teleport_01` (core room,
/// 987, 1246) to `AreaR3TP2Exit` (366.425 s, 989.59 s); `Teleport_02` (after the priest, 838,
/// 1357) to `AreaCoreRoomTP01` (645.231 s, 1483.13 s); `Teleport_03` (core room, 986, 1211) to
/// `AreaR6TP00a` (700.395 s, 1648.18 s). Inferred: `TeleportReturn_02` to
/// `AreaHallTP02Return` (no run used it).
const TELEPORTERS: [(&str, &str); 5] = [
    ("InteractTeleport_00", "AreaCoreRoomTP00"),
    ("InteractTeleport_01", "AreaR3TP2Exit"),
    ("InteractTeleport_02", "AreaCoreRoomTP01"),
    ("InteractTeleport_03", "AreaR6TP00a"),
    ("InteractTeleportReturn_02", "AreaHallTP02Return"),
];

/// Whether `script_slice` is The Depths' level script.
pub(super) fn is_depths(script_slice: &str) -> bool {
    script_slice.ends_with(DEPTHS_SCRIPT)
}

/// The torch ring. Observed: a player's step into `AreaTorches_00` (a 6.5 m sphere at the ring's
/// middle) opens `Door_04f` and `Door_04g` (EXP 371.924 s, the player 6.5 m from the middle at
/// 371.8 s; June 997.65 s with the tank's step in); torch encounters start one after another
/// in a random order, one of them twice in June; the 8 glyphs light one by one, about 5.1 s
/// apart (EXP 392.24 to 428.91 s, June 1005.84 to 1044.50 s); at the last one `Door_09` opens and
/// `Door_05` unlocks, while torch encounters still run (EXP 428.906 s). Inferred: each torch
/// encounter's end lights the next glyph (EXP: the eight ends were each within 2.8 s of their
/// glyph, in order; June's glyphs came about 4 s before the ends).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Ring {
    /// No player came in yet.
    #[default]
    Idle,
    /// It runs: the next torch encounter's time and the glyphs lit.
    Running { next_ms: u64, lit: usize },
    /// Its last glyph lit.
    Done,
}

/// The Depths' own flow, beside its run's encounters (module text).
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct DepthsFlow {
    /// The encounters that wait for their trigger, by index.
    waiting: Vec<bool>,
    obelisk: Vec<usize>,
    door_04: Vec<usize>,
    core: Vec<usize>,
    core_keys: Vec<usize>,
    corrupted: Vec<usize>,
    torches: Vec<usize>,
    priest: Option<usize>,
    tendril: Option<usize>,
    door_04c_area: Option<Detector>,
    torches_area: Option<Detector>,
    /// The return marker's place.
    core_return_at: Option<[f32; 3]>,
    /// The core room visits begun: 0, 1 (from the first arrival) or 2 (from the return).
    core_visits: u8,
    /// A living player was in the core room at the last step.
    in_core: bool,
    core_cleared: bool,
    search_thorpe: bool,
    /// Whether each torch encounter was done at the last step.
    torch_done: Vec<bool>,
    ring: Ring,
    /// The gate switches used since the last step.
    switches: Vec<String>,
    /// Its gate events not taken yet.
    gate_events: Vec<ScriptEvent>,
    /// Its level events not taken yet.
    level_events: Vec<&'static str>,
}

/// The translation of `area`'s volume.
fn centre(area: &Detector) -> [f32; 3] {
    [area.place[0][3], area.place[1][3], area.place[2][3]]
}

/// The flow stage that lights glyph `glyph`.
fn glyph_stage(glyph: usize) -> String {
    format!("{GLYPH_STAGE}{glyph}")
}

/// A rule that sets its gate to `state` (with `timeline`) at the flow stage `stage`.
fn flow_rule(stage: &str, state: u8, timeline: Option<&str>) -> GateRule {
    GateRule {
        when: Trigger::StageStarted {
            encounter: FLOW.to_owned(),
            stage: stage.to_owned(),
        },
        then: GateAction::Set {
            state,
            timeline: timeline.map(str::to_owned),
        },
    }
}

/// The Depths' mined gate rules `mined`, fixed where the miner tied a change to an unrelated
/// event of the same tick (Observed in both runs unless said):
/// - the shrine's change at `CoreSwordsman_02`'s cleanup goes (it took 8 only at its own use:
///   EXP 684.38 s, June 1633.59 s);
/// - the ring glyphs, `Door_09` and `Door_05`'s unlock follow the ring ([`Ring`]), not the
///   torch encounters or `Door_09`'s use; `Door_04f` and `Door_04g` open at its start;
/// - the first core teleporter unlocks at the first visit's end ([`CORE_KEYS`]); the return
///   teleporter at the return (EXP 645.249 s), not at core stage starts of the first visit.
pub(super) fn gate_rules(mined: &LevelRules) -> LevelRules {
    const OPEN: u8 = 8;
    const UNLOCKED: u8 = 4;
    const TIMELINE_OPEN: &str = "Timeline_Open";
    let mut rules = mined.clone();
    for set in &mut rules.gates {
        let glyph = set
            .gate
            .strip_prefix(RING_GLYPH_PREFIX)
            .and_then(|number| number.parse::<usize>().ok());
        if let Some(glyph) = glyph {
            set.rules = vec![flow_rule(&glyph_stage(glyph), UNLOCKED, None)];
            continue;
        }
        match set.gate.as_str() {
            "InteractCorruptShrine_00" => set.rules.retain(|rule| {
                !matches!(&rule.when, Trigger::StageStarted { encounter, .. }
                    if encounter.starts_with(CORE_PREFIX))
            }),
            "InteractDoor_09" => set.rules = vec![flow_rule(RING_DONE, OPEN, Some(TIMELINE_OPEN))],
            "InteractDoor_05" => {
                set.rules
                    .retain(|rule| matches!(rule.when, Trigger::SwitchUsed { .. }));
                set.rules.push(flow_rule(RING_DONE, UNLOCKED, None));
            }
            "InteractDoor_04f" | "InteractDoor_04g" => {
                set.rules
                    .push(flow_rule(RING_START, OPEN, Some(TIMELINE_OPEN)));
            }
            "InteractTeleport_01" => set.rules = vec![flow_rule(CORE_CLEARED, UNLOCKED, None)],
            "InteractTeleportReturn_02" => {
                set.rules = vec![flow_rule(CORE_RETURN, UNLOCKED, None)];
            }
            _ => {}
        }
    }
    rules
}

impl DepthsFlow {
    /// The flow of `script` when it is The Depths' level script.
    pub(super) fn of(script: &LevelScript) -> Option<Self> {
        if !is_depths(&script.script_slice) {
            return None;
        }
        let named = |name: &str| -> Vec<usize> {
            script
                .encounters
                .iter()
                .position(|encounter| encounter.name == name)
                .into_iter()
                .collect()
        };
        let starting = |prefix: &str| -> Vec<usize> {
            (0..script.encounters.len())
                .filter(|index| script.encounters[*index].name.starts_with(prefix))
                .collect()
        };
        let obelisk = named(OBELISK);
        let door_04: Vec<usize> = DOOR_04_GUARDS.iter().flat_map(|name| named(name)).collect();
        let core = starting(CORE_PREFIX);
        let core_keys: Vec<usize> = CORE_KEYS.iter().flat_map(|name| named(name)).collect();
        let corrupted = named(CORRUPTED_CORE);
        let torches = starting(TORCHES_PREFIX);
        let mut waiting = vec![false; script.encounters.len()];
        for index in obelisk
            .iter()
            .chain(&door_04)
            .chain(&core)
            .chain(&corrupted)
            .chain(&torches)
        {
            waiting[*index] = true;
        }
        Some(Self {
            waiting,
            torch_done: vec![false; torches.len()],
            obelisk,
            door_04,
            core,
            core_keys,
            corrupted,
            torches,
            priest: named(PRIEST).first().copied(),
            tendril: named(TENDRIL).first().copied(),
            door_04c_area: script.trigger_area(AREA_DOOR_04C).cloned(),
            torches_area: script.trigger_area(AREA_TORCHES).cloned(),
            core_return_at: script.trigger_area(AREA_CORE_RETURN).map(centre),
            ..Self::default()
        })
    }

    /// Whether encounter `index` waits for its trigger.
    pub(super) fn waits(&self, index: usize) -> bool {
        self.waiting.get(index).copied().unwrap_or_default()
    }

    /// Whether encounter `index` is one the flow releases: it starts at its release (and at
    /// a rerun), not on a player's approach (EXP: the obelisk guards started at the switch's
    /// use 104 m away; all 24 core encounters at the arrival, some 57 m away).
    pub(super) fn starts_at_release(&self, index: usize) -> bool {
        [&self.obelisk, &self.door_04, &self.core, &self.corrupted, &self.torches]
            .iter()
            .any(|set| set.contains(&index))
    }

    /// Players used the gate switches `names` since the last step.
    pub(super) fn note_switches(&mut self, names: &[String]) {
        self.switches.extend(names.iter().cloned());
    }

    /// Its gate events and level events since the last take.
    pub(super) fn take_events(&mut self) -> (Vec<ScriptEvent>, Vec<&'static str>) {
        (
            std::mem::take(&mut self.gate_events),
            std::mem::take(&mut self.level_events),
        )
    }

    fn release(&mut self, indices: &[usize]) {
        for index in indices {
            if let Some(waits) = self.waiting.get_mut(*index) {
                *waits = false;
            }
        }
    }

    fn flow_event(&mut self, stage: String) {
        self.gate_events
            .push(ScriptEvent::StageStarted(FLOW.to_owned(), stage));
    }

    /// One step at `now_ms` with `run`'s encounters as they stand and the living players
    /// `living`; `pick` gives a random number below its argument. The encounters to start again
    /// from their first stage (the sim resets them).
    pub(super) fn step(
        &mut self,
        run: &DungeonRun,
        living: &[Position],
        now_ms: u64,
        pick: &mut dyn FnMut(u32) -> u32,
    ) -> Vec<usize> {
        let switches = std::mem::take(&mut self.switches);
        let used = |name: &str| switches.iter().any(|switch| switch == name);
        let in_area = |area: Option<&Detector>| {
            area.is_some_and(|area| {
                living
                    .iter()
                    .any(|player| area.contains([player.x, player.y, player.z]))
            })
        };
        if used(SWITCH_AZOTH) {
            let obelisk = self.obelisk.clone();
            self.release(&obelisk);
        }
        if in_area(self.door_04c_area.as_ref()) {
            let guards = self.door_04.clone();
            self.release(&guards);
        }
        let tendril_done = self.tendril.is_some_and(|index| run.encounter_done(index));
        if !self.search_thorpe && (used(SWITCH_DOOR_04) || tendril_done) {
            self.search_thorpe = true;
            self.level_events.push(SEARCH_THORPE);
        }
        let reruns = self.core_room(run, living);
        if used(SWITCH_SHRINE) && self.core_visits >= 2 {
            let corrupted = self.corrupted.clone();
            self.release(&corrupted);
        }
        let ring_entered = in_area(self.torches_area.as_ref());
        let torches = self.ring(run, ring_entered, now_ms, pick);
        reruns.into_iter().chain(torches).collect()
    }

    /// The core room's visits: the encounters to start again.
    fn core_room(&mut self, run: &DungeonRun, living: &[Position]) -> Vec<usize> {
        let in_core = living.iter().any(|player| {
            (player.x - CORE_CENTRE[0]).hypot(player.y - CORE_CENTRE[1]) <= CORE_REACH_M
                && (player.z - CORE_CENTRE[2]).abs() <= CORE_HEIGHT_M
        });
        let arrived = in_core && !self.in_core;
        self.in_core = in_core;
        let mut reruns = Vec::new();
        match self.core_visits {
            0 if arrived => {
                self.core_visits = 1;
                let core = self.core.clone();
                self.release(&core);
            }
            1 => {
                let priest_done = self.priest.is_some_and(|index| run.encounter_done(index));
                // A player who stayed in the room does not count: the return lands on its
                // marker.
                let at_return = self.core_return_at.is_some_and(|at| {
                    living.iter().any(|player| {
                        (player.x - at[0]).hypot(player.y - at[1]) <= MARKER_REACH_M
                            && (player.z - at[2]).abs() <= CORE_HEIGHT_M
                    })
                });
                if priest_done && (arrived || at_return) {
                    self.core_visits = 2;
                    reruns.clone_from(&self.core);
                    self.flow_event(CORE_RETURN.to_owned());
                    self.level_events.push(CORE_RETURN);
                }
            }
            _ => {}
        }
        if self.core_visits == 1
            && !self.core_cleared
            && !self.core_keys.is_empty()
            && self
                .core_keys
                .iter()
                .all(|index| run.encounter_done(*index))
        {
            self.core_cleared = true;
            self.flow_event(CORE_CLEARED.to_owned());
            self.level_events.push(CORE_CLEARED);
        }
        reruns
    }

    /// The ring's step ([`Ring`]): the torch encounters to start again.
    fn ring(
        &mut self,
        run: &DungeonRun,
        entered: bool,
        now_ms: u64,
        pick: &mut dyn FnMut(u32) -> u32,
    ) -> Vec<usize> {
        let mut reruns = Vec::new();
        match self.ring {
            Ring::Idle if entered => {
                self.ring = Ring::Running {
                    next_ms: now_ms.saturating_add(RING_FIRST_MS),
                    lit: 0,
                };
                self.flow_event(RING_START.to_owned());
            }
            Ring::Running { next_ms, mut lit } => {
                for slot in 0..self.torches.len() {
                    let done = run.encounter_done(self.torches[slot]);
                    if done && !self.torch_done[slot] && lit < RING_GLYPHS {
                        self.flow_event(glyph_stage(lit));
                        lit += 1;
                    }
                    self.torch_done[slot] = done;
                }
                if lit >= RING_GLYPHS {
                    self.ring = Ring::Done;
                    self.flow_event(RING_DONE.to_owned());
                    self.level_events.push(RING_DONE);
                    return reruns;
                }
                let mut next_ms = next_ms;
                if now_ms >= next_ms {
                    next_ms = now_ms.saturating_add(RING_EVERY_MS);
                    // One that does not run now: one still waiting, or one done (June ran
                    // `Torches_Hammer_00` twice).
                    let free: Vec<usize> = (0..self.torches.len())
                        .filter(|slot| {
                            let index = self.torches[*slot];
                            self.waits(index) || run.encounter_done(index)
                        })
                        .collect();
                    let count = u32::try_from(free.len()).unwrap_or(u32::MAX);
                    if count > 0 {
                        let chosen = usize::try_from(pick(count)).unwrap_or_default();
                        let slot = free[chosen.min(free.len() - 1)];
                        let index = self.torches[slot];
                        if self.waits(index) {
                            self.release(&[index]);
                        } else {
                            self.torch_done[slot] = false;
                            reruns.push(index);
                        }
                    }
                }
                self.ring = Ring::Running { next_ms, lit };
            }
            Ring::Idle | Ring::Done => {}
        }
        reruns
    }
}

impl SimWorld {
    /// A player's gather of gate `object` ended: when it is one of The Depths' teleporters
    /// ([`TELEPORTERS`]), the player `number` goes to its arrival marker if it is unlocked
    /// (gatherable 4), and true (its use is no switch use: retail showed no change of a
    /// teleporter at a use).
    pub(super) fn depths_teleport(&mut self, number: u64, object: u64, now_ms: u64) -> bool {
        let Some(script) = self
            .dungeon_run
            .as_ref()
            .map(DungeonRun::script)
            .filter(|script| is_depths(&script.script_slice))
        else {
            return false;
        };
        let Some((name, area, state)) = self
            .dungeon_gates
            .as_ref()
            .and_then(|gates| gates.name_and_state(object))
            .and_then(|(name, state)| {
                TELEPORTERS
                    .iter()
                    .find(|(gate, _)| *gate == name)
                    .map(|(gate, area)| (*gate, *area, state))
            })
        else {
            return false;
        };
        let Some(to) = script.trigger_area(area).map(centre) else {
            return true;
        };
        if state != Some(HEALTHY_GATHERABLE) {
            tracing::debug!(player = number, gate = name, ?state, "a locked teleporter");
            return true;
        }
        let Some(entity) = self.player_by_number(number) else {
            return true;
        };
        let z = self.teleport_drop_start(nw_bus::Point {
            x: to[0],
            y: to[1],
            z: to[2],
        });
        tracing::info!(player = number, gate = name, area, "depths teleporter");
        self.place_player(
            entity,
            Position {
                x: to[0],
                y: to[1],
                z,
            },
            None,
            Placement::Drop,
            now_ms,
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use nw_content::dungeon_gates::{DungeonGates, GateRules};
    use nw_content::layout::repo_layout;
    use nw_world::dungeon_scripts::{DungeonScripts, TargetMob};
    use nw_world::records::PatrolPath;
    use nw_world::slice_data::GUID_LEN;
    use uuid::Uuid;

    use super::super::dungeon_script::{ScriptHost, ScriptView};
    use super::super::encounter_roots::{STATUS_IN_PROGRESS, STATUS_NOT_STARTED};
    use super::super::gates::{EncounterWatch, LevelGates};
    use super::*;

    const MODE: &str = "DungeonRestlessShores01";
    const TICK_MS: u64 = 250;
    const ENTRANCE: [f32; 3] = [993.3, 1006.4, 149.0];
    const PYLON: [f32; 3] = [996.0, 839.4, 146.1];
    const DOOR_04C: [f32; 3] = [925.75, 1064.0, 165.6];
    const CORE_TP00: [f32; 3] = [985.5, 1183.5, 201.5];
    const CORE_MIDDLE: [f32; 3] = [985.0, 1211.0, 201.75];
    const RING: [f32; 3] = [735.2, 1145.1, 157.75];
    const PRIEST_ROOM: [f32; 3] = [838.2, 1238.6, 183.4];
    const CORE_TP01: [f32; 3] = [1008.5, 1210.75, 201.5];
    const CLOSED: u8 = 4;
    const OPEN: u8 = 8;
    const LOCKED: u8 = 128;
    /// The reach of a room's fight, m (the rooms are 100 m and more apart).
    const ROOM_M: f32 = 60.0;

    /// Mobs by entity with their health and spawn place; the rolls `pick` gives.
    #[derive(Default)]
    struct Host {
        next: u64,
        health: HashMap<u64, u32>,
        places: HashMap<u64, [f32; 3]>,
        rolls: std::collections::VecDeque<u32>,
    }

    impl ScriptHost for Host {
        fn spawn(&mut self, _: &TargetMob, at: [f32; 3], _: Option<&PatrolPath>) -> Option<u64> {
            self.next += 1;
            self.health.insert(self.next, 100);
            self.places.insert(self.next, at);
            Some(self.next)
        }
        fn spawn_object(&mut self, _: (&str, Option<[u8; GUID_LEN]>), _: [f32; 3], _: f32) -> Option<u64> {
            None
        }
        fn remove(&mut self, entity: u64) {
            self.health.remove(&entity);
        }
        fn afflict(&mut self, _: ([f32; 3], f32), _: &[String], _: (u64, u64), _: &[u64]) -> Vec<u64> {
            Vec::new()
        }
        fn end_effects(&mut self, _: &[u64], _: &[String], _: u64, _: u64) {}
        fn health(&self, entity: u64) -> Option<u32> {
            self.health.get(&entity).copied()
        }
        fn boss_phase(&self, _: u64) -> Option<u32> {
            None
        }
        fn pick(&mut self, below: u32) -> u32 {
            self.rolls.pop_front().unwrap_or_default() % below.max(1)
        }
    }

    impl Host {
        /// Kills the mobs that spawned within [`ROOM_M`] of `at` (the room's fight).
        fn kill_near(&mut self, at: [f32; 3]) {
            for (mob, health) in &mut self.health {
                if self.places.get(mob).is_some_and(|place| {
                    (place[0] - at[0]).hypot(place[1] - at[1]) <= ROOM_M
                }) {
                    *health = 0;
                }
            }
        }
    }

    /// The Depths' run, its gates (slot keys: index + 1) and what they showed, as the sim ticks
    /// them ([`SimWorld::tick_dungeon_script`]).
    struct Walk {
        run: DungeonRun,
        gates: LevelGates,
        watch: EncounterWatch,
        host: Host,
        now: u64,
        names: Vec<String>,
        /// Each gate change seen: (time, gate, gatherable).
        changes: Vec<(u64, String, u8)>,
        level_events: Vec<(u64, &'static str)>,
        flow_events: Vec<(u64, String)>,
    }

    impl Walk {
        fn new() -> Self {
            let layout = repo_layout();
            let scripts = DungeonScripts::load(&layout).expect("dungeon scripts file");
            let script = scripts.game_mode(MODE).expect("the depths").clone();
            let levels = DungeonGates::load(&layout).expect("gates file");
            let level = levels.of_mode(MODE).expect("the depths' gates").clone();
            let mined = GateRules::load(&layout).expect("gate rules file");
            let rules = gate_rules(mined.of_level(&level.script_slice).expect("mined rules"));
            let (mut gates, _) = LevelGates::new(&level, Some(&rules), 1);
            for index in 0..level.gates.len() {
                gates.set_number(index, Some(u64::try_from(index).expect("index") + 1));
            }
            // As the sim runs an expedition's script (dng-amrine: start on approach).
            let mut run = DungeonRun::new(Uuid::nil(), script);
            run.start_on_approach();
            Self {
                run,
                gates,
                watch: EncounterWatch::default(),
                host: Host::default(),
                now: 1_000,
                names: level.gates.iter().map(|gate| gate.name.clone()).collect(),
                changes: Vec::new(),
                level_events: Vec::new(),
                flow_events: Vec::new(),
            }
        }

        fn index(&self, name: &str) -> usize {
            self.run
                .script()
                .encounters
                .iter()
                .position(|encounter| encounter.name == name)
                .unwrap_or_else(|| panic!("{name}"))
        }

        fn manager(&self, name: &str) -> u32 {
            self.run.client_status(self.index(name)).expect("status").0
        }

        fn gate(&self, name: &str) -> Option<u8> {
            let number = self.names.iter().position(|gate| gate == name).expect("gate") + 1;
            self.gates
                .name_and_state(u64::try_from(number).expect("number"))
                .and_then(|(_, state)| state)
        }

        fn use_switch(&mut self, name: &str) {
            let number = self.names.iter().position(|gate| gate == name).expect("gate") + 1;
            self.gates.switch_used(u64::try_from(number).expect("number"));
        }

        /// One tick with the player at `at`.
        fn tick(&mut self, at: [f32; 3]) {
            self.run.note_switches(self.gates.switches_pending());
            let view = ScriptView {
                living: vec![Position { x: at[0], y: at[1], z: at[2] }],
                everyone: vec![Position { x: at[0], y: at[1], z: at[2] }],
                present: true,
                ..ScriptView::default()
            };
            self.run.tick(&mut self.host, &view, &[], self.now);
            let (flow, level) = self.run.take_depths_events();
            for event in &flow {
                if let ScriptEvent::StageStarted(_, stage) = event {
                    self.flow_events.push((self.now, stage.clone()));
                }
            }
            self.level_events
                .extend(level.into_iter().map(|name| (self.now, name)));
            let mut events = self.watch.events(&self.run);
            events.extend(flow);
            let before: Vec<Option<u8>> = self.names.iter().map(|name| self.gate(name)).collect();
            self.gates.step(&events, self.now);
            for (index, was) in before.into_iter().enumerate() {
                let state = self.gate(&self.names[index].clone());
                if state != was && let Some(state) = state {
                    self.changes.push((self.now, self.names[index].clone(), state));
                }
            }
            self.now += TICK_MS;
        }

        /// Ticks at `at` killing every mob until `done` holds, at most `limit_ms`.
        fn fight(&mut self, at: [f32; 3], limit_ms: u64, done: impl Fn(&Self) -> bool) {
            let end = self.now + limit_ms;
            while !done(self) {
                let open: Vec<&str> = CORE_KEYS
                    .iter()
                    .copied()
                    .filter(|name| !self.run.encounter_done(self.index(name)))
                    .collect();
                assert!(self.now < end, "not done by {} ms (core keys left {open:?})", self.now);
                self.host.kill_near(at);
                self.tick(at);
            }
        }

        fn level_event(&self, name: &str) -> bool {
            self.level_events.iter().any(|(_, event)| *event == name)
        }
    }

    /// The retail order of The Depths, step by step (module text): what waits, what each
    /// trigger starts, what the gates show, and the level events of the tasks.
    #[test]
    fn the_depths_runs_in_its_retail_order() {
        let mut walk = Walk::new();
        walk.tick(ENTRANCE);
        walk.tick(ENTRANCE);
        for name in [
            OBELISK,
            "EncounterDoor_04a",
            "EncounterCoreHeavy_01",
            CORRUPTED_CORE,
            "EncounterTorches_Hammer_00",
        ] {
            assert_eq!(walk.manager(name), STATUS_NOT_STARTED, "{name} waits");
        }
        for name in ["EncounterPylon_00", "EncounterBear_00", "EncounterBoss_00"] {
            assert_eq!(walk.manager(name), STATUS_NOT_STARTED, "{name} starts on approach");
        }
        walk.tick(PYLON);
        walk.tick(PYLON);
        assert_eq!(walk.manager("EncounterPylon_00"), STATUS_IN_PROGRESS, "approached");
        assert_eq!(walk.gate(SWITCH_AZOTH), Some(CLOSED), "the azoth switch can be used");
        assert_eq!(walk.gate("InteractObelisk_00"), Some(LOCKED));
        assert_eq!(walk.gate("InteractCoreGate_00"), Some(CLOSED));
        assert_eq!(walk.gate(SWITCH_SHRINE), Some(CLOSED));
        assert_eq!(walk.gate("InteractTeleportReturn_02"), Some(LOCKED));
        assert!(walk.level_events.is_empty());

        // EXP 89.785 s: the switch starts the obelisk guards and unlocks the artifact.
        walk.use_switch(SWITCH_AZOTH);
        walk.tick(ENTRANCE);
        walk.tick(ENTRANCE);
        assert_eq!(walk.manager(OBELISK), STATUS_IN_PROGRESS);
        assert_eq!(walk.gate(SWITCH_AZOTH), Some(OPEN));
        assert_eq!(walk.gate("InteractObelisk_00"), Some(CLOSED));

        // EXP 274.9 s: `AreaDoor_04c` starts the guards and opens their doors.
        walk.tick(DOOR_04C);
        walk.tick(DOOR_04C);
        assert_eq!(walk.manager("EncounterDoor_04a"), STATUS_IN_PROGRESS);
        assert_eq!(walk.manager("EncounterDoor_04b"), STATUS_IN_PROGRESS);
        assert_eq!(walk.gate("InteractDoor_04a"), Some(OPEN));
        assert_eq!(walk.gate("InteractDoor_04b"), Some(OPEN));

        // June 484.9 s: the door after the tendril, used, ends "search for Thorpe".
        walk.use_switch(SWITCH_DOOR_04);
        walk.tick(DOOR_04C);
        assert!(walk.level_event(SEARCH_THORPE));

        // EXP 319.8 s: the core room starts at the arrival; its exit unlocks at the first
        // visit's end, the return teleporter does not.
        walk.tick(CORE_TP00);
        assert_eq!(walk.manager("EncounterCoreHeavy_01"), STATUS_IN_PROGRESS);
        assert_eq!(walk.gate("InteractTeleport_01"), Some(LOCKED));
        walk.fight(CORE_MIDDLE, 300_000, |walk| walk.level_event(CORE_CLEARED));
        walk.tick(CORE_MIDDLE);
        assert_eq!(walk.gate("InteractTeleport_01"), Some(CLOSED));
        assert_eq!(walk.gate("InteractTeleportReturn_02"), Some(LOCKED));
        assert_eq!(walk.manager(CORRUPTED_CORE), STATUS_NOT_STARTED);
        // A shrine use before the priest starts nothing (Inferred).
        walk.use_switch(SWITCH_SHRINE);
        walk.tick(CORE_TP00);
        assert_eq!(walk.manager(CORRUPTED_CORE), STATUS_NOT_STARTED);

        // EXP 371.9 to 428.9 s: the ring.
        walk.tick(RING);
        let ring_start = walk.now - TICK_MS;
        assert_eq!(walk.gate("InteractDoor_04f"), Some(OPEN));
        assert_eq!(walk.gate("InteractDoor_04g"), Some(OPEN));
        assert_eq!(walk.gate("InteractDoor_09"), Some(CLOSED));
        assert_eq!(walk.gate("InteractDoor_05"), Some(LOCKED));
        walk.fight(RING, 600_000, |walk| walk.level_event(RING_DONE));
        let glyphs: Vec<String> = walk
            .changes
            .iter()
            .filter(|(at, gate, state)| {
                *at >= ring_start && gate.starts_with(RING_GLYPH_PREFIX) && *state == CLOSED
            })
            .map(|(_, gate, _)| gate.clone())
            .collect();
        let order: Vec<String> = (0..RING_GLYPHS)
            .map(|glyph| format!("{RING_GLYPH_PREFIX}{glyph:02}"))
            .collect();
        assert_eq!(glyphs, order, "the glyphs light in order");
        let first_torch = walk
            .flow_events
            .iter()
            .find(|(_, stage)| stage.starts_with(GLYPH_STAGE))
            .map(|(at, _)| *at)
            .expect("a glyph");
        assert!(first_torch >= ring_start + RING_FIRST_MS, "no torch before 9 s");
        assert_eq!(walk.gate("InteractDoor_09"), Some(OPEN));
        assert_eq!(walk.gate("InteractDoor_05"), Some(CLOSED), "unlocked");

        assert_eq!(walk.gate("InteractCorruptedWall_00"), Some(CLOSED), "before the priest");
        assert_eq!(walk.gate("InteractDoor_08"), Some(CLOSED), "the bear stands");
        // EXP 444.5 to 612.9 s: Door_05, the bridge switch, the priest.
        walk.use_switch("InteractDoor_05");
        walk.tick(PRIEST_ROOM);
        assert_eq!(walk.gate("InteractDoor_05"), Some(OPEN));
        assert_eq!(walk.gate("InteractSwitch_01"), Some(CLOSED));
        let priest = walk.index(PRIEST);
        walk.fight(PRIEST_ROOM, 600_000, |walk| walk.run.encounter_done(priest));
        walk.tick(PRIEST_ROOM);
        assert_eq!(walk.gate("InteractCorruptedWall_00"), Some(OPEN));

        // EXP 645.2 s: the return runs the core room again and unlocks the way back.
        let heavy = walk.index("EncounterCoreHeavy_01");
        assert!(walk.run.encounter_done(heavy), "done in the first visit");
        walk.tick(CORE_TP01);
        walk.tick(CORE_TP01);
        assert_eq!(walk.manager("EncounterCoreHeavy_01"), STATUS_IN_PROGRESS, "again");
        assert!(walk.level_event(CORE_RETURN));
        assert_eq!(walk.gate("InteractTeleportReturn_02"), Some(CLOSED));
        assert_eq!(walk.gate("InteractTeleport_03"), Some(LOCKED));

        // EXP 684.38 s: the shrine starts the corrupted core and opens its gates; its end
        // unlocks the way to Thorpe (693.1 s).
        walk.use_switch(SWITCH_SHRINE);
        walk.tick(CORE_TP01);
        walk.tick(CORE_TP01);
        assert_eq!(walk.manager(CORRUPTED_CORE), STATUS_IN_PROGRESS);
        assert_eq!(walk.gate("InteractCoreGate_00"), Some(OPEN));
        assert_eq!(walk.gate(SWITCH_SHRINE), Some(OPEN));
        let core = walk.index(CORRUPTED_CORE);
        walk.fight(CORE_MIDDLE, 120_000, |walk| walk.run.encounter_done(core));
        walk.tick(CORE_TP01);
        assert_eq!(walk.gate("InteractTeleport_03"), Some(CLOSED));
        let order: Vec<&str> = walk.level_events.iter().map(|(_, name)| *name).collect();
        assert_eq!(order, [SEARCH_THORPE, CORE_CLEARED, RING_DONE, CORE_RETURN]);
    }

    /// The mined rules the flow replaces are gone, and the others stay.
    #[test]
    fn the_fixed_rules_keep_the_rest() {
        let layout = repo_layout();
        let mined = GateRules::load(&layout).expect("gate rules file");
        let mined = mined
            .levels
            .iter()
            .find(|level| is_depths(&level.script_slice))
            .expect("the depths' rules");
        let fixed = gate_rules(mined);
        let rules_of = |rules: &LevelRules, gate: &str| {
            rules.of_gate(gate).map(|set| set.rules.clone()).unwrap_or_default()
        };
        for gate in ["InteractDoor_Thorpe", "InteractDoorPriest_00", "InteractCoreGate_00"] {
            assert_eq!(rules_of(&fixed, gate), rules_of(mined, gate), "{gate} stays");
        }
        assert_eq!(rules_of(&fixed, SWITCH_SHRINE).len(), 1, "only its own core's start");
        assert_eq!(
            rules_of(&fixed, "InteractDoor_09"),
            [flow_rule(RING_DONE, 8, Some("Timeline_Open"))]
        );
        assert_eq!(fixed.gates.len(), mined.gates.len());
    }
}
