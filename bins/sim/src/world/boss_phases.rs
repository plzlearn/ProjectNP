// SPDX-License-Identifier: AGPL-3.0-or-later
//! The boss phases that the retail server sets (`Javelin::BossPhaseComponentReplicatedState`
//! `m_bossPhase`) for the encounter bosses whose phase no tree of ours sets. The phase goes on the
//! boss's card ([`SimWorld::boss_phases`]) and is what an encounter's `BossPhase` objective waits
//! for ([`super::dungeon_script::ScriptHost::boss_phase`]).
//!
//! The table [`RULES`] is from the retail cards (class 403 member, phase u32 at raw bytes 5..9)
//! of the open world recordings, with the boss's health share at the change. A mutated run's
//! shares are of the base max health (140 / 200 / 320 %): divided by its scale they give the same
//! thresholds, so the table holds the base shares. Most bosses go 0 -> 1 at their engage (full
//! health) and 1 -> 2 a fixed time later (spread under 0.1 s between runs, matching the intro end
//! events of [`super::linked_bosses`] where we have them: Loth 7.002 s, the mammoth 2.667 s), then
//! take a phase at each health threshold; some take one at their death. A threshold is the
//! highest share seen at that change (a hit lands after the line is crossed), rounded up to
//! 0.1 %. Changes whose shares or times disagree between runs are left out (see the report
//! `bosses-mutations.md`). Inferred: engage is the boss's first target.
//!
//! - Valoth, Tempest High Priest (`Damned_Cultist_Named_03`, encounter
//!   `WorldEvent_SpawnGroup_Chaplain_Encounter`): phase 1 below 95 % of his health, phase 3 at
//!   his death. His `Sub-Phase_00 - Fight Boss to 50` waits for phase 1, and only then his
//!   `Sub-Phase_01 - Spawn Swarmer Portals` opens the portals of his swarmers. Observed: in the
//!   retail fight of 2026-11-30 (`own/Valoth Retail Fight`) phase 1 came 22 ms after the hit that
//!   took him from 2248.7 to 2191.6 of 2340 (96.1 % to 93.7 %, unix 1796043242.080 s), and his
//!   first portal 72 ms after that hit; in `12-9_demonstorm2` it came with the first hit, 2340 to
//!   2155.4 (92.1 %, 1790516556.715 s); his slice holds 95.0 beside its `Boss_Phase` entries
//!   (Inferred: the threshold, the one round value in the observed range). In both fights he kept
//!   fighting and took every hit in phase 1 (no invulnerability, no vanish: his tree's phase 1
//!   branch reads the tree fact `Boss_Phase`, which this phase does not set), and his card showed
//!   phase 3 at his death (1796043272.301 s, 1790516579.728 s). No phase 2 came.
//!
//! Cost: one pass over the encounter mobs per tick (as before), a CRC of each rule's id per
//! lookup and one map entry per engaged boss.

use nw_formats::objectstream::lowercase_crc32;

use super::SimWorld;

/// The phase rule of one boss.
struct BossPhaseRule {
    /// The boss's vitals id.
    vitals_id: &'static str,
    /// The time from its engage (phase 1) to phase 2, when it has those phases.
    engage_ms: Option<u64>,
    /// Each phase and the share of the max health at or below which it starts.
    below_share: &'static [(f64, u32)],
    /// The phase its death sets.
    death_phase: Option<u32>,
}

/// Valoth's phase 1 (module text).
const VALOTH_PHASE_1: (f64, u32) = (0.95, 1);
/// Valoth's phase at his death (module text).
const VALOTH_DEATH_PHASE: u32 = 3;
/// The phase of an engaged boss.
const ENGAGED_PHASE: u32 = 1;
/// The phase an engaged boss takes after its rule's `engage_ms`.
const AFTER_ENGAGE_PHASE: u32 = 2;

/// A rule with an engage.
const fn engaged(
    vitals_id: &'static str,
    engage_ms: u64,
    below_share: &'static [(f64, u32)],
    death_phase: Option<u32>,
) -> BossPhaseRule {
    BossPhaseRule {
        vitals_id,
        engage_ms: Some(engage_ms),
        below_share,
        death_phase,
    }
}

/// The bosses whose phases follow their engage and health. Each row: the runs (cards) and
/// ledgers it was seen in, the 1 -> 2 times, the shares at each change (base shares).
const RULES: [BossPhaseRule; 32] = [
    BossPhaseRule {
        vitals_id: "Damned_Cultist_Named_03",
        engage_ms: None,
        below_share: &[VALOTH_PHASE_1],
        death_phase: Some(VALOTH_DEATH_PHASE),
    },
    // Amrine, the shackled ghost: no engage phase; 1 at 74.1-80.0, 2 at 48.2-60.1, 3 at
    // 36.3-40.5 % (6 runs, 5 ledgers; Inferred: the thresholds 80 / 60 / 40 with late hits).
    BossPhaseRule {
        vitals_id: "Ghost_Shackled_Named_ELITE_RW",
        engage_ms: None,
        below_share: &[(0.80, 1), (0.601, 2), (0.405, 3)],
        death_phase: None,
    },
    // Starstone, the heavy guardian: 1 -> 2 21.70 s in 2 of 3 runs (38.54 s in the third), 3 at
    // its death (2 of 2).
    engaged(
        "AncientGuardian_Heavy_Boss_Named_DG_Everfall_00",
        21_700,
        &[],
        Some(3),
    ),
    // Depths, the priest: 2.43 s (3 of 3); 3 at 58.9-59.7, 4 at 18.4-21.6 % (3 ledgers).
    engaged(
        "Damned_Priest_Miniboss_RestlessShores",
        2_430,
        &[(0.597, 3), (0.216, 4)],
        None,
    ),
    // Depths, the commander: 14.55-14.57 s; 3 at 13.0-13.5 % (3 ledgers).
    engaged(
        "Damned_LongSwordsman_Commander_Named_DG_Restless_00",
        14_560,
        &[(0.135, 3)],
        None,
    ),
    // Dynasty, the Empress: 14.06-14.07 s; 3 at 64.8-66.9 % (3 ledgers); 4 left out (55.2 and
    // 64.2 %); 5 at her death (2 ledgers).
    engaged("Dynasty_Empress", 14_070, &[(0.669, 3)], Some(5)),
    // Dynasty, Isabella: 18.53 s (3 of 3); 3 and 4 at 80.0, 5 at 60.0 (3 ledgers), 6 at 60.0 %
    // (2 ledgers).
    engaged(
        "Isabella_DG_Ebonscale_00",
        18_530,
        &[(0.80, 3), (0.80, 4), (0.60, 5), (0.60, 6)],
        None,
    ),
    // Genesis, the earth Naga: 7.10 s (7 runs, 4 ledgers); no later phase seen.
    engaged("Naga_AngryEarth", 7_100, &[], None),
    // Genesis, the bog monster: 14.83-14.92 s; 3 at 65.5-66.7, 4 at 33.7-35.1 % (3 ledgers).
    engaged("Bog_Monster", 14_880, &[(0.667, 3), (0.351, 4)], None),
    // Lazarus, the Naga: 7.46-8.27 s (4 ledgers); 3 at 29.4-33.3 % (4 ledgers).
    engaged("Naga_AncientGuardian", 8_000, &[(0.333, 3)], None),
    // Lazarus, the torso: 24.00 s (4 ledgers); 3 at 65.6-68.2, 4 at 31.4-33.1 % (3 ledgers).
    engaged("Torso_Boss", 24_000, &[(0.682, 3), (0.331, 4)], None),
    // Tempest, the corrupted Naga: 6.07-6.10 s; 3 at 74.6-75.6, 4 at 48.6-50.3, 5 at 22.7-25.4 %
    // (7 runs, 5 ledgers).
    engaged(
        "Naga_Corrupted",
        6_080,
        &[(0.756, 3), (0.503, 4), (0.254, 5)],
        None,
    ),
    // Tempest, the spriggan: no engage phase; 1 at 65.1-66.1 %, 2 at its death (7 runs, 5
    // ledgers).
    BossPhaseRule {
        vitals_id: "Spriggan_Corrupted_Named_DG_ShatterMtn_00",
        engage_ms: None,
        below_share: &[(0.661, 1)],
        death_phase: Some(2),
    },
    // Tempest, Isabella's first form: 7.57-7.67 s; 3 at 79.6-82.0 % (7 runs, 5 ledgers).
    engaged(
        "Isabella_DG_ShatterMtn_Phase0_00",
        7_620,
        &[(0.82, 3)],
        None,
    ),
    // Tempest, her second form (spawns at 80 %): 5.63-5.70 s; 3 at 49.9-50.3 %, 4 at her death
    // (7 runs, 5 ledgers).
    engaged(
        "Isabella_DG_ShatterMtn_Phase1_00",
        5_670,
        &[(0.503, 3)],
        Some(4),
    ),
    // Tempest, her last form: 19.99-20.03 s (16 runs); 3 at 69.8-70.4, 5 at 39.7-40.3 % (5
    // ledgers); 4 (55.3-65.0) and 6 (29.5-37.2) left out; 8 at her death (4 of 5 ledgers).
    engaged(
        "Isabella_DG_ShatterMtn_Phase2_00",
        20_000,
        &[(0.704, 3), (0.403, 5)],
        Some(8),
    ),
    // Barnacles, the siren: 3.03-3.07 s; 3 at 99.4-99.9 left out; 4 at 80.0-80.1, 5 at
    // 39.6-40.2 % (2 ledgers).
    engaged("Dryad_Siren", 3_050, &[(0.801, 4), (0.402, 5)], None),
    // Barnacles, the admiral: 8.94-8.97 s; 3 at 79.5-80.0, 4 at 50.0-50.1, 5 at 19.8-19.9 %
    // (2 ledgers).
    engaged(
        "Undead_Admiral_Brute_DG_Cutlass_00",
        8_950,
        &[(0.80, 3), (0.501, 4), (0.199, 5)],
        None,
    ),
    // Ennead, the scarab: 7.20 s (3 runs, 2 ledgers); 3 at 79.7-80.4, 4 at 39.6-40.0 %.
    engaged(
        "Anubian_Lotus_Scarab_Boss",
        7_200,
        &[(0.804, 3), (0.40, 4)],
        None,
    ),
    // Ennead, Crassus: 6.67 s (2 ledgers); 3 at 69.5-69.8, 4 at 38.7-40.0 %.
    engaged(
        "Legion_GeneralCrassus",
        6_670,
        &[(0.698, 3), (0.40, 4)],
        None,
    ),
    // Empyrean, the fire champion: 5.07-5.09 s (10 runs, 3 ledgers); 3 at 80.0-80.1, 4 at
    // 49.8-50.1 %.
    engaged(
        "Evil_Knight_Fire_Champion_DG_GreatCleave_01",
        5_070,
        &[(0.802, 3), (0.501, 4)],
        None,
    ),
    // Empyrean, the fire Naga: 5.43-5.49 s (7 runs, 3 ledgers); 3 at 60.1-60.7 %, 4 at its death.
    engaged("Naga_Fire", 5_460, &[(0.607, 3)], Some(4)),
    // Savage Divide, the gorilla: 5.03 and 5.80 s; 3 at 19.9-20.1 % (2 ledgers).
    engaged("Gorilla_Boss_DG_FirstLight_01", 5_400, &[(0.201, 3)], None),
    // Savage Divide, the mammoth: 2.69-2.70 s; 3 at its death (2 ledgers).
    engaged("FL_Mammoth_Boss_DG_FirstLight_01", 2_700, &[], Some(3)),
    // Glacial Tarn, Loth: 6.99-7.06 s (10 runs, 4 ledgers); 3 at 90.0-90.6, 4 at 68.6-70.9, 5 at
    // 38.7-40.6, 6 at 0.7-1.0 %.
    engaged(
        "Evil_Knight_Heavy_CommanderLoth_Boss",
        7_030,
        &[(0.906, 3), (0.709, 4), (0.406, 5), (0.01, 6)],
        None,
    ),
    // Glacial Tarn, the ice torso: 6.95-7.08 s (10 runs, 4 ledgers); 3 (5.5-13.2 s after 2) left
    // out; 4 at 80.0, 5 at 60.0, 6 at 40.0 % (its health stops at each line).
    engaged(
        "Torso_Boss_Ice",
        7_020,
        &[(0.80, 4), (0.60, 5), (0.40, 6)],
        None,
    ),
    // Gorgon raid, the broodmother: 8.87-8.90 s (7 runs, 3 ledgers); 3 at 80.0-80.2, 4 at
    // 40.0-40.2 %.
    engaged(
        "Hercyne_Broodmother",
        8_900,
        &[(0.802, 3), (0.402, 4)],
        None,
    ),
    // Gorgon raid, Echidna: 7.30 s (7 runs, 3 ledgers); 3 at 50.0 %.
    engaged("Hercyne_Echidna", 7_300, &[(0.50, 3)], None),
    // Gorgon raid, Typhon: 8.20-8.24 s (7 runs, 3 ledgers); 3 at 70.0, 4 at 30.0-30.1 %; 5 at
    // his death seen once (left out).
    engaged("Hercyne_Typhon", 8_230, &[(0.70, 3), (0.301, 4)], None),
    // Isle of Night, Thorpe: 10.83-10.84 s (4 runs, 3 ledgers); 3 at 70.0-70.1, 4 at 40.0 %, 5 at
    // his death.
    engaged("IoN_Lost_Thorpe", 10_830, &[(0.701, 3), (0.40, 4)], Some(5)),
    // Isle of Night, the jesters: 7.60 s (5 runs, 3 ledgers); 3 at 70.0-70.2, 4 at 29.9-32.6, 5
    // at 10.0-10.1 %, 6 at their death (2 ledgers).
    engaged(
        "Lost_Twin_Jesters",
        7_600,
        &[(0.702, 3), (0.326, 4), (0.101, 5)],
        Some(6),
    ),
    // The corrupted leviathan: 12.20-12.25 s (6 runs, 5 ledgers); 3 at 39.2-40.0 % in 4 of 5
    // ledgers (50.0 % in the fifth), 4 at its death (5 ledgers).
    engaged("Corrupted_Leviathan", 12_220, &[(0.40, 3)], Some(4)),
];

/// The phase rule of the boss of vitals id `vitals` (CRC-32 of the lowercase id).
fn rule_of(vitals: u32) -> Option<&'static BossPhaseRule> {
    RULES
        .iter()
        .find(|rule| lowercase_crc32(rule.vitals_id) == vitals)
}

/// The phase a boss of rule `rule` is in at `share` of its max health (0 is its death), when it
/// left phase 0.
fn phase_at(rule: &BossPhaseRule, share: f64) -> Option<u32> {
    if share <= 0.0 {
        if let Some(phase) = rule.death_phase {
            return Some(phase);
        }
    }
    rule.below_share
        .iter()
        .filter(|(below, _)| share <= *below)
        .map(|(_, phase)| *phase)
        .max()
}

/// The phase a boss of rule `rule` is in `engaged_for_ms` after its engage (`None`: not
/// engaged) at `share` of its max health.
fn phase_now(rule: &BossPhaseRule, engaged_for_ms: Option<u64>, share: f64) -> Option<u32> {
    let engage = rule.engage_ms.and_then(|after_ms| {
        let for_ms = engaged_for_ms?;
        Some(if for_ms >= after_ms {
            AFTER_ENGAGE_PHASE
        } else {
            ENGAGED_PHASE
        })
    });
    engage.max(phase_at(rule, share))
}

impl SimWorld {
    /// The phases of the encounter bosses of this sim's open world and instance that have a phase
    /// rule: each takes the phase of its engage and health now, and never goes back to a lower
    /// one.
    pub(super) fn tick_boss_phases(&mut self, now_ms: u64) {
        let mobs: Vec<u64> = self
            .world_events
            .iter()
            .chain(self.dungeon_run.iter())
            .flat_map(super::dungeon_script::DungeonRun::mobs)
            .collect();
        for mob in mobs {
            let Some(rule) = self.mobs.vitals_of(mob).and_then(rule_of) else {
                continue;
            };
            if self.mobs.health(mob).is_none() {
                continue;
            }
            if rule.engage_ms.is_some()
                && !self.boss_engaged_ms.contains_key(&mob)
                && self.mobs.target(mob).is_some()
            {
                self.boss_engaged_ms.insert(mob, now_ms);
            }
            let engaged_for_ms = self
                .boss_engaged_ms
                .get(&mob)
                .map(|since_ms| now_ms.saturating_sub(*since_ms));
            let Some(phase) = phase_now(rule, engaged_for_ms, self.health_share(mob)) else {
                continue;
            };
            if self
                .boss_phases
                .get(&mob)
                .is_none_or(|known| *known < phase)
            {
                tracing::info!(mob, phase, vitals = rule.vitals_id, "boss phase");
                self.boss_phases.insert(mob, phase);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nw_content::combat::{CombatData, CombatRows, MobType};
    use nw_world::dungeon_scripts::{
        DungeonScripts, Encounter, LevelScript, OPEN_WORLD_LEVEL, ObjectiveSpec, Spawn, Stage,
        StageObjective, Target, TargetMob, TargetSlice,
    };

    use super::*;
    use crate::combat::test_support::{TEST_LEVEL, TEST_MOB, test_source};
    use crate::combat::tests::test_combat;
    use crate::world::tests::{
        MANY, MAX_PLAYERS, NOW, SERVER_TIME, admit_at, settings, table, world_with_combat,
    };

    const VALOTH_ID: &str = "Damned_Cultist_Named_03";

    fn target(vitals_id: &str) -> Target {
        Target {
            name: vitals_id.to_owned(),
            slices: vec![TargetSlice {
                path: format!(
                    "slices/characters/{}.dynamicslice",
                    vitals_id.to_lowercase()
                ),
                percent: 100,
                mob: Some(TargetMob {
                    vitals_id: vitals_id.to_owned(),
                    category_id: String::new(),
                    level: TEST_LEVEL,
                }),
                ..TargetSlice::default()
            }],
        }
    }

    /// A world whose open world encounter spawns Valoth, waits for his boss phase 1 as his
    /// `Sub-Phase_00 - Fight Boss to 50` does, then spawns an add as his portals stage does: the
    /// phase follows his health, the card's phase and the encounter see it.
    #[test]
    fn valoth_s_health_sets_his_phase_and_his_encounter_goes_on_at_phase_one() {
        const PLAYER: u64 = 1;
        const STEP_MS: u64 = 500;
        const VALOTH_TARGET: usize = 0;
        const ADD_TARGET: usize = 1;
        let mut source = test_source();
        source
            .base_types
            .push((VALOTH_ID.to_owned(), MobType::PLAIN));
        let mut combat = test_combat();
        combat.data = Arc::new(CombatData::build(source, &CombatRows::default()).expect("rows"));
        let mut world = world_with_combat(settings(MANY, MAX_PLAYERS), combat);
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(PLAYER, 100.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(PLAYER).expect("player");
        let at = world
            .world
            .get::<crate::world::Body>(entity)
            .expect("body")
            .motion
            .position();
        let stage = |name: &str, target: usize, kind: ObjectiveSpec| Stage {
            name: name.to_owned(),
            spawns: vec![Spawn {
                target,
                count: 1,
                ..Spawn::default()
            }],
            objectives: vec![StageObjective {
                time_limit_s: 0,
                succeed_on_timeout: false,
                failure: false,
                kind,
            }],
            ..Stage::default()
        };
        let encounter = Encounter {
            name: "WorldEvent_SpawnGroup_Chaplain_Encounter".to_owned(),
            position: [at.x, at.y, at.z],
            auto_activate: true,
            top_stages: vec![0, 1],
            stages: vec![
                stage(
                    "Sub-Phase_00 - Fight Boss to 50",
                    VALOTH_TARGET,
                    ObjectiveSpec::BossPhase {
                        target: Some(VALOTH_TARGET),
                        phase: VALOTH_PHASE_1.1,
                    },
                ),
                stage(
                    "Sub-Phase_01 - Spawn Swarmer Portals",
                    ADD_TARGET,
                    ObjectiveSpec::SliceDestroyed {
                        target: Some(VALOTH_TARGET),
                        required: 1,
                    },
                ),
            ],
            targets: vec![target(VALOTH_ID), target(TEST_MOB)],
            ..Encounter::default()
        };
        world.settings.world_events = true;
        world.content = Arc::new(crate::player_content::PlayerContent {
            dungeon_scripts: DungeonScripts {
                game_modes: [(
                    OPEN_WORLD_LEVEL.to_owned(),
                    LevelScript {
                        level: OPEN_WORLD_LEVEL.to_owned(),
                        encounters: vec![encounter],
                        ..LevelScript::default()
                    },
                )]
                .into_iter()
                .collect(),
            },
            ..(*world.content).clone()
        });
        let mut now = NOW;
        let mut run_for = |world: &mut SimWorld, steps: u64| {
            for _ in 0..steps {
                now += STEP_MS;
                world.tick(now, SERVER_TIME + now).expect("tick");
            }
            now
        };
        let of_kind = |world: &SimWorld, vitals_id: &str| -> Vec<u64> {
            world
                .world_events
                .iter()
                .flat_map(super::super::dungeon_script::DungeonRun::mobs)
                .filter(|mob| world.mobs.vitals_of(*mob) == Some(lowercase_crc32(vitals_id)))
                .collect()
        };
        run_for(&mut world, 3);
        let valoth = of_kind(&world, VALOTH_ID);
        assert_eq!(valoth.len(), 1, "Valoth stands");
        let valoth = valoth[0];
        let max = world.mobs.get_mut(valoth).expect("Valoth").health.max();
        let take_to = |world: &mut SimWorld, share: f64| {
            let mob = world.mobs.get_mut(valoth).expect("Valoth");
            // A share of a few hundred points.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "points"
            )]
            let wanted = (f64::from(max) * share) as u32;
            let current = mob.health.current();
            mob.health.take(current - wanted);
        };
        take_to(&mut world, 0.96);
        run_for(&mut world, 2);
        assert_eq!(world.boss_phases.get(&valoth), None, "96 %: phase 0");
        assert!(of_kind(&world, TEST_MOB).is_empty(), "no add in phase 0");
        take_to(&mut world, 0.94);
        run_for(&mut world, 3);
        assert_eq!(world.boss_phases.get(&valoth), Some(&VALOTH_PHASE_1.1));
        assert_eq!(
            of_kind(&world, TEST_MOB).len(),
            1,
            "the phase 1 stage spawned its add"
        );
        take_to(&mut world, 0.0);
        let killed_at = run_for(&mut world, 0);
        world.mobs.died(valoth, killed_at);
        run_for(&mut world, 1);
        assert_eq!(world.boss_phases.get(&valoth), Some(&VALOTH_DEATH_PHASE));
    }

    #[test]
    fn valoth_enters_phase_one_below_ninety_five_percent_and_three_at_his_death() {
        let valoth = rule_of(lowercase_crc32("damned_cultist_named_03")).expect("Valoth's rule");
        // The retail health of his two fights, of 2340 (module text).
        let share = |health: f64| health / 2340.0;
        assert_eq!(phase_at(valoth, 1.0), None, "a fresh boss");
        assert_eq!(
            phase_at(valoth, share(2248.7)),
            None,
            "the first hit of the own fight"
        );
        assert_eq!(phase_at(valoth, share(2191.6)), Some(1), "its second hit");
        assert_eq!(
            phase_at(valoth, share(2155.4)),
            Some(1),
            "the quest fight's first hit"
        );
        assert_eq!(phase_at(valoth, share(43.7)), Some(1));
        assert_eq!(phase_at(valoth, 0.0), Some(VALOTH_DEATH_PHASE));
        assert!(rule_of(lowercase_crc32("damned_cultist_named_02")).is_none());
    }

    fn rule(vitals_id: &str) -> &'static BossPhaseRule {
        rule_of(lowercase_crc32(vitals_id)).expect("a rule")
    }

    #[test]
    fn every_rule_is_unique_and_its_thresholds_fall_with_its_phases() {
        for (index, rule) in RULES.iter().enumerate() {
            assert!(
                RULES[..index]
                    .iter()
                    .all(|other| !other.vitals_id.eq_ignore_ascii_case(rule.vitals_id)),
                "{} twice",
                rule.vitals_id
            );
            for pair in rule.below_share.windows(2) {
                assert!(
                    pair[0].0 >= pair[1].0 && pair[0].1 < pair[1].1,
                    "{}",
                    rule.vitals_id
                );
            }
            if rule.engage_ms.is_some() {
                assert!(
                    rule.below_share
                        .iter()
                        .all(|(_, phase)| *phase > AFTER_ENGAGE_PHASE),
                    "{}",
                    rule.vitals_id
                );
            }
        }
    }

    /// Commander Loth (`Glacial-964a...` and three more ledgers): 1 at the engage, 2 7.03 s later,
    /// then 90 / 70 / 40 / 1 %.
    #[test]
    fn loth_takes_his_retail_phases() {
        let loth = rule("Evil_Knight_Heavy_CommanderLoth_Boss");
        assert_eq!(phase_now(loth, None, 1.0), None, "before his engage");
        assert_eq!(phase_now(loth, Some(0), 1.0), Some(1));
        assert_eq!(phase_now(loth, Some(7_000), 0.996), Some(1));
        assert_eq!(phase_now(loth, Some(7_030), 0.996), Some(2));
        assert_eq!(phase_now(loth, Some(60_000), 0.906), Some(3));
        assert_eq!(phase_now(loth, Some(60_000), 0.686), Some(4));
        assert_eq!(phase_now(loth, Some(60_000), 0.387), Some(5));
        assert_eq!(phase_now(loth, Some(60_000), 0.007), Some(6));
    }

    /// The ice torso's health stops at 80.0 % exactly (1,760,184 of 2,200,230): that is its
    /// phase 4.
    #[test]
    fn a_share_on_the_line_takes_the_phase() {
        let torso = rule("Torso_Boss_Ice");
        assert_eq!(
            phase_now(torso, Some(30_000), 1_760_184.0 / 2_200_230.0),
            Some(4)
        );
        assert_eq!(phase_now(torso, Some(30_000), 0.801), Some(2));
    }

    /// Tempest's last Isabella: 20.0 s, 70 / 40 %, 8 at her death; a mutated run (320 %) at
    /// 223.2 of 320 is 69.75 % of the base.
    #[test]
    fn isabella_s_last_form_and_her_death() {
        let isabella = rule("Isabella_DG_ShatterMtn_Phase2_00");
        assert_eq!(phase_now(isabella, Some(19_990), 1.0), Some(1));
        assert_eq!(phase_now(isabella, Some(20_000), 1.0), Some(2));
        assert_eq!(phase_now(isabella, Some(40_000), 2.232 / 3.2), Some(3));
        assert_eq!(phase_now(isabella, Some(40_000), 0.40), Some(5));
        assert_eq!(phase_now(isabella, Some(40_000), 0.0), Some(8));
    }

    /// The bosses with no engage phase take theirs from their health alone.
    #[test]
    fn the_shackled_ghost_and_the_spriggan_follow_their_health_alone() {
        let ghost = rule("Ghost_Shackled_Named_ELITE_RW");
        assert_eq!(phase_now(ghost, Some(10_000), 1.0), None);
        assert_eq!(phase_now(ghost, None, 0.741), Some(1));
        assert_eq!(phase_now(ghost, None, 0.482), Some(2));
        assert_eq!(
            phase_now(ghost, None, 0.0),
            Some(3),
            "no death phase: its last"
        );
        let spriggan = rule("Spriggan_Corrupted_Named_DG_ShatterMtn_00");
        assert_eq!(phase_now(spriggan, None, 0.66), Some(1));
        assert_eq!(phase_now(spriggan, None, 0.0), Some(2));
    }
}
