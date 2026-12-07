// SPDX-License-Identifier: AGPL-3.0-or-later
//! Mob AI from the game's own data (behavior-tree study 2026-09-18, sections 3 and 5): each mob
//! of a creature slice whose tree Server.pak has runs that tree (`nw_ai::Brain`), with the slice's
//! config values, vision, navigation configs and CAGE grid from the AI data file
//! (`mobs/ai-data.bin`, `content-tool ai-data`). This module holds the shared data, the design
//! files' overrides of a spawn, and one mob's mind: what it perceives, what the engine keys of
//! its tree read, and how its tree's commands move and animate it.
//!
//! Marks: **Observed** (read in the data or the capture), **Inferred** (follows from them, not
//! seen run), **Unknown** (not found).
//!
//! What the engine keys are (the writers in the client are Unknown, study section 3.1):
//! - `Has_Target`, `Target_Pos`: the mob's target (see [`TreeMind::perceive`]).
//! - `Target_Dist`: horizontal metres (Inferred: the boar's 3 m and 7 m bands fit the retail
//!   attack starts at 1.69 to 5.30 m; `content-tool` `ai_replay`).
//! - `Target_Angle`: signed degrees from the facing to the target, positive on the mob's left
//!   (the trace rule; Inferred from the Turn sub-tree's `< -30 Or > 30`).
//! - `Target_Visible`: the target is within the combat vision distance (Inferred: the retail
//!   boar turned to a player at 77 to 107 degrees, so its combat cone of 180 degrees to each
//!   side does not hide the target in a fight; trace finding a). It does not end the chase
//!   (see [`MindState::perceive`]).
//! - `Target_Reachable`, `Target_Directly_Reachable`: the straight line to the target stands on
//!   floor within the slice's `m_maxSlope` (Inferred: the server has no navigation mesh, see
//!   [`floor_line`]).
//! - `Time_Since_Target_Reachable`: seconds since the target was last reachable, or since the
//!   mob took it (Inferred from the name and `TargetUnreachableResetTime` 5 s: a mob gets that
//!   long to reach a new target before `UnreachableTargetLeash` sends it home).
//! - `Target_Score`: [`HELD_TARGET_SCORE`] while it has a target.
//! - `Target_Vitals_State`, `Vitals_State`: 4 while alive (Inferred: the trees name the test
//!   `$Target_Vitals_State Equal 4` "HasAliveTarget", 154 times; a dead player is no target).
//! - `Health_Percent`: 0 to 100 (Observed: the trees compare it with 5 to 100, and 33.33 and
//!   66.67 for thirds).
//! - `Spawn_Pos`, `Last_Damage_Pos`, `Full_Body_Reaction`, `Waypoint_Pos`, `Waypoint_Duration`.
//! - `Passive`: the slice's `Is_Passive` (Inferred: the boar's `IsPassive?` branch reads
//!   `Passive`, its slice sets `Is_Passive`).
//! - Every other engine key is not set: its value is Unknown, and the trees then read their
//!   fallback or the slice config (for example `Leash_Time_Limit`: the cvar values are Unknown,
//!   so the leash takes the branch without a time limit).

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nw_ai::brain::{
    Brain, Command, Destination, MAX_PLANS_PER_TICK, MotionOutcome, Runtime, Slot, World,
};
use nw_ai::data::{
    AiData, Archetype, CageAction, FacingMode, FragmentVariant, MobCage, NO_FACING_RAD, NavConfig,
    ProcWindow, SliceTriggerRef,
};
use nw_ai::keys::EngineKey;
use nw_ai::node::{
    ActionTarget, EntityQueryParams, NodeId, NodeKind, PositionType, SelectPositionParams,
    TagOperation, TrackerParams,
};
use nw_ai::rng::Rng48;
use nw_ai::value::{Blackboard, KeyId, NameId, Param, Value};
use nw_content::combat::{MobGuard, PLAIN_SCALE};
use nw_content::container::ContainerError;
use nw_content::layout::ContentLayout;
use nw_content::mob_prefabs::ASSET_ID_LEN;
use nw_content::status_effects::Control;
use nw_sim_core::character::{PLAYER_RADIUS_M, STEP_UP_M};
use nw_sim_core::steering::StrafeFacing;
use nw_sim_core::walk_map::{MOB_BODY, OffMap, RING_STEP_M, SizedGround};
use nw_sim_core::{Ground, Mover, Position, Seen, Steering, Threat, yaw_gap, yaw_toward};
use nw_world::WorldFile;
use nw_world::records::{AiBehaviour, AiProfile, PathMode, PatrolPath};
use serde::Deserialize;

use crate::mob_homing::{self, Body, HOMING_CLIP, HomingClip, HomingRun, PARAM_TRUE, RootRun};
use crate::mob_path::{
    AskState, GOAL_REACH_M, MOB_SEARCH, PathAnswer, PathPlan, PathPool, find_path, may_end_at,
};
use crate::mobs::MobReach;

/// Undying (mob cost): the time and the number of the tick's ground checks of the mobs' minds
/// (the straight reach check and the move), summed over the tick threads.
pub mod tick_ground {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    /// Nanoseconds and calls of one kind of check.
    pub struct Work {
        nanos: AtomicU64,
        calls: AtomicU64,
    }

    /// The straight reach checks (`reaches`).
    pub static REACH: Work = Work {
        nanos: AtomicU64::new(0),
        calls: AtomicU64::new(0),
    };
    /// The moves (`floor_move`).
    pub static MOVE: Work = Work {
        nanos: AtomicU64::new(0),
        calls: AtomicU64::new(0),
    };

    /// Counts one check of `work` that started at `started`.
    pub fn count(work: &Work, started: Instant) {
        let nanos = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        work.nanos.fetch_add(nanos, Ordering::Relaxed);
        work.calls.fetch_add(1, Ordering::Relaxed);
    }

    /// The nanoseconds and calls of `work` since the last call.
    pub fn take(work: &Work) -> (u64, u64) {
        (
            work.nanos.swap(0, Ordering::Relaxed),
            work.calls.swap(0, Ordering::Relaxed),
        )
    }
}

/// A moving mob keeps its own height when the level's ground lies more than this far below it
/// (our engineering limit): it stands on a floor the height map does not hold, such as the
/// tutorial ship's deck high above the sea bed (live 2026-09-12: the sailor dropped under the
/// ship and vanished).
pub const MAX_STEP_DOWN_M: f32 = 3.0;
/// A mob that sees notices a player this near at any bearing: the perception profile's
/// `m_radiusOfImmediateVicinity` (Inferred value, mobs note 2026-10-31: three beach sailors
/// alerted 0.3 to 0.65 s after the player stood 3.2 to 3.8 m away beside or behind them, two of
/// them at -113 and -115 deg, out of their cone of 90 deg to each side; the client default is
/// 2.5 m and the server profile is Unknown).
pub(crate) const IMMEDIATE_VICINITY_M: f32 = 3.8;
/// A mob that sees hears a player who runs this near, at any bearing (Inferred value: the
/// perception profile's `m_radiusOfHearing` is in no file we hold). Retail, 8 ledgers of the
/// starting zone, alert starts with the player at 50 to 110 deg off the mob's facing and
/// moving at 2 m/s or more: 38, at a median of 6.06 m; the mobs note of 2026-10-31: two
/// sailors alerted with a player running in from behind at 5.9 and 7.2 m, and a player who
/// stood for up to 2 s at 4.9 to 6.6 m behind them caused no alert. Live 2026-11-26 01:49: a
/// grenadier did not notice a player who came to 5.2 m behind it.
const HEARING_M: f32 = 6.0;
/// Undying (mob behaviour from recordings): a player in the ambient cone becomes the target only
/// after it stayed in the cone this long, ms. Retail standing hostile mobs, 8 families: the alert
/// came a median 1.085 s after the player entered the cone (n=346, p25 0.73, p75 1.72 s;
/// `reports/recordings/mob-behaviour.md`). An idle mob looks every 333 ms, so the hold is the
/// median less half a look.
pub(crate) const SIGHT_HOLD_MS: u64 = 920;
/// The same within [`IMMEDIATE_VICINITY_M`]: median 0.55 s (n=149, p25 0.42, p75 0.70 s).
pub(crate) const VICINITY_HOLD_MS: u64 = 380;
/// The same for prey (a mob whose trees flee): cone median 0.65 s (n=274, turkey, elk,
/// reindeer; p25 0.43, p75 0.85 s).
pub(crate) const PREY_SIGHT_HOLD_MS: u64 = 490;
/// Prey within the vicinity: median 0.45 s (n=63, p25 0.35, p75 0.53 s).
pub(crate) const PREY_VICINITY_HOLD_MS: u64 = 290;
/// A player this fast is heard, m/s (Inferred: above a walk, below the run of 5 m/s; the retail
/// alerts above were counted from 2 m/s).
const HEARD_SPEED_MPS: f32 = 2.0;
/// The least time between two looks at how far a player moved, ms (our engineering limit: a
/// speed over a shorter time is a single input step).
const HEARING_SAMPLE_MS: u64 = 500;
/// A target this near is reachable whatever the floor check between the two says: the mob
/// stands at it. Live 2026-11-22 (sim 15:33:03-15:33:10): the encounter dryad of `1434_0103`
/// fought the bot 0.28 to 1.76 m away while its floor check said unreachable, and
/// `UnreachableTargetLeash` (`Time_Since_Target_Reachable` > 6) took it home 6.7 s after its
/// last reachable answer; the player rule (memory "mob chase fallback") is never to drop a close
/// player. Design choice: the immediate vicinity ([`IMMEDIATE_VICINITY_M`]).
const CLOSE_TARGET_M: f32 = IMMEDIATE_VICINITY_M;
/// Undying (T390): a close target is reachable whatever the floor check says only when it stands
/// no more than this above or below the mob: the server's height of a body on a slope or a rim
/// can be off by a metre (the swing judge's step slack). Build 0018: a wolf bit a bot 2.75 m
/// above it on a ledge again and again and never went home.
const CLOSE_TARGET_RISE_M: f32 = 1.0;
/// Longest time one AI step may move a mob, so a stalled tick never makes it jump (our
/// engineering limit).
const MAX_STEP_MS: u64 = 1_000;
/// A smaller step of a root motion is no move (our engineering limit).
const ROOT_STEP_EPSILON_M: f32 = 1e-4;
/// The step of a floor check along a line (our engineering limit: half a body).
const FLOOR_STEP_M: f32 = 0.5;
/// Undying (T152): a mob that lands within this of its home, horizontally, lands at its home
/// ([`TreeMind::settle_home`]; our engineering limit: a landing is straight down).
const SETTLE_HOME_M: f32 = 0.01;
/// How far over closed cells of the walk map a line goes to an open place for a body of the
/// map's own radius (our engineering limit: one step of a floor check, two of the map's cells);
/// a wider body goes twice its extra radius further ([`ring_reach_m`]).
const RING_REACH_M: f32 = FLOOR_STEP_M;
/// A body this near the floor under it stands on that floor (our engineering limit: a floor
/// check's step).
const ON_FLOOR_M: f32 = 0.5;
/// The most a mob's feet rise in one floor check step (Observed: the highest rise of a retail
/// mob between two of its places was 0.58 m over the beach captures; ours climbed 1.36 m in
/// 0.21 m onto a solid, live 2026-10-29 18:29:39.797, mob ground height note).
const MAX_STEP_RISE_M: f32 = 0.6;
/// The turns, nearest first, a mob tries when its straight way meets a wall, a climb or an edge:
/// it walks around the solid (Inferred: retail mobs follow the level's navigation mesh around
/// rocks and crates; ours has none, live 2026-10-29: Janszoon stood blocked by a rock 2 m from
/// his spawn and never reached the player).
const DETOUR_TURNS_DEG: [f64; 6] = [30.0, -30.0, 60.0, -60.0, 90.0, -90.0];
/// The longest first leg of a way around a solid (our engineering limit: about a rock's size).
const DETOUR_LEG_M: f32 = 4.0;
/// A reach check's answer holds while the mob and its target each stay this near where it ran
/// (our engineering limit: the check's own floor step). Live 2026-11-01: with a check on every
/// step, half of the mob time of a sim of 366 players went to the checks (mob part 11.1 ms, 5.5
/// ms without them).
const REACH_RECHECK_M: f32 = FLOOR_STEP_M;
/// A reach answer that took a way search holds while the mob and its target stay this near
/// where it ran (our engineering limit: a search costs as much as hundreds of checks).
const PATH_RECHECK_M: f32 = 3.0;
/// The least time between two way searches of one mob, ms (our engineering limit).
const PATH_RETRY_MS: u64 = 1_000;
/// Each way search in a row that finds no whole way to about the same goal doubles the wait of
/// its mob before the next one, at most this many times (our engineering limit: 8 s at the
/// most, so a mob still finds a way soon after one opens). Measured on the game VM 2026-11-28:
/// 287 mobs that could not walk home asked once a second each, a search with no way walks all
/// its cells, and the searches held 7.9 of 8 cores with no player online.
const PATH_BACKOFF_DOUBLINGS: u32 = 3;
/// A mob with a goal that stays within [`STALL_REACH_M`] of one place this long has stalled, ms
/// (our engineering limit: twice the way search's retry time).
const STALL_MS: u64 = 2_000;
/// How far a moving mob gets in [`STALL_MS`] at the least, m (our engineering limit: a floor
/// step; the slowest walk of the slices, 1 m/s, covers four in that time).
const STALL_REACH_M: f32 = FLOOR_STEP_M;
/// How long an ask of a way search off the tick lives ([`PathPool`]): its mob asks again after
/// [`PATH_RETRY_MS`].
pub const PATH_ASK_LIFE: std::time::Duration = std::time::Duration::from_millis(PATH_RETRY_MS);
/// Undying (T380): after a reach search to a target's place found no whole way, the mob asks no
/// reach search to within [`PATH_RECHECK_M`] of that place for this long, ms; the target is out
/// of its reach. Long enough to span one give-up cycle (`TargetUnreachableResetTime` 5 s, the
/// leash home, the next pick of the same target), so a mob that keeps picking a player it cannot
/// reach searches once a cycle and not three times. Load run 2026-12-02 (108 bots in god mode
/// over the open world): 1,554 searches at about 100 ms each, half of them with no whole way.
const UNREACHABLE_HOLD_MS: u64 = 15_000;
/// A way serves a goal this near the goal it was searched for, m (our engineering limit: about a
/// navigation config's pick around its target).
pub const PATH_GOAL_SLACK_M: f32 = 3.0;
/// A place of a way is reached this near, m (our engineering limit: half a floor step; the way
/// was checked from that place, so a place left farther away can put a corner of a solid on the
/// line to the next one).
pub const WAYPOINT_REACHED_M: f32 = FLOOR_STEP_M * HALF;
/// A mob in a fight keeps a place of its way out each this far, for its way home when no search
/// finds one, m (our engineering limit).
const TRAIL_STEP_M: f32 = 2.0;
/// The most places of a trail; a longer trail keeps every second place (our engineering limit).
const TRAIL_MAX: usize = 256;
/// The slice config param that gives the engine key `Difficulty_Tier` (Inferred: Janszoon's
/// slice, `corrupted_sailor_starterbeach_named_00`, sets `DifficultyTier` 1 and no
/// `Difficulty_Tier`; his great axeman trees attack only at a tier, and tier 1 picks the
/// `Damned_GreatAxeman_Medium_AttackTree`, which holds the two attacks he used in the retail
/// newchar run, `Attack_Close_2H_Axe_04` and `Attack_Far_2H_Axe_01`. Without it he only strafed,
/// live 2026-10-29).
const DIFFICULTY_TIER_PARAM: &str = "DifficultyTier";
/// The tree fact that turns on `DistanceLeash` (with `Leash_Opt_Out` 0). Neither the client's
/// engine key table nor a slice sets it; the server engine does (Inferred: every retail reset of
/// the beach and Steal the Boat captures plays `DistanceLeash`'s `Combat_Fidget` then
/// `Reset_Move`, the dynasty mobs 61 to 73 m from where they started, past their
/// `CombatLeashDistance`). A mob starts with it true unless its slice config sets it. Without it
/// no tree mob ever walked home (live 2026-10-29: Janszoon stood 51 m from his spawn, past his
/// 45 m leash).
const DOES_LEASH_KEY: &str = "DoesLeash";
/// The slice config param that gives the engine key `Leash_Opt_Out` (a dungeon mob's opt-out of
/// the leash); 0 without one.
const LEASH_OPT_OUT_PARAM: &str = "Leash_Opt_Out";
/// `Target_Vitals_State` and `Vitals_State` of a living entity (see the module notes).
const ALIVE_VITALS_STATE: i64 = 4;
/// The vitals state filter of an `EntityQueryCondition` that filters nothing (Inferred: "Check
/// For Players" holds it in `MatchingVitalsState` and in `NotMatchingVitalsState` at once).
const NO_VITALS_STATE_FILTER: i64 = 6;
/// The largest `Radius` of an `EntityQueryCondition` (Observed: the client logs "Invalid (> 200)
/// radius specified in EntityQueryCondition").
const ENTITY_QUERY_MAX_RADIUS_M: f32 = 200.0;
/// `Health_Percent` is 0 to 100 (module notes).
const PERCENT: f32 = 100.0;
const MS_PER_S: f32 = 1_000.0;
const MS_PER_S_F64: f64 = 1_000.0;
const HALF: f32 = 0.5;
const FULL_TURN_DEG: f64 = 360.0;
/// `SelectPositionParams.Direction` (study section 1.4: `AnchorToOrigin` 1, `OriginOrientation`
/// 2 Observed; `OriginToAnchor` 0 Inferred).
const ANCHOR_TO_ORIGIN: i64 = 1;
const ORIGIN_ORIENTATION: i64 = 2;
/// The grid aliases of the actions the engine starts (Observed: `<AliasMap>` of the creature
/// grids, `Reaction` and `Death`).
const REACTION_ALIAS: &str = "Reaction";
const DEATH_ALIAS: &str = "Death";
/// The procedural clip of a fragment marker and its name param (`npc_damned_anims.adb`:
/// `<Procedural type="CAGE-Named"><ProceduralParams><Name value="DisableBlock"/>`).
const NAMED_CLIP: &str = "CAGE-Named";
const NAMED_CLIP_NAME: &str = "Name";
/// The reaction action of a broken guard (`baseai_reaction.actionlist` and the creature
/// reaction lists: fragment `BrokenGuard` or `r_BlockBroken`, tags `Alerted` and `BlockBroken`).
const BROKEN_GUARD_ACTION: &str = "BrokenGuard";
/// How long a broken guard's reaction lasts when its fragment's length is Unknown (Inferred:
/// about a hit reaction's length).
const BROKEN_GUARD_MS: u64 = 1_000;
/// The stagger of a mob whose grit took its last stamina (`baseai_stagger.actionlist` and the
/// other `*_stagger` lists: fragment `r_Stagger`, started by the server).
const STAGGER_ACTION: &str = "Reaction_Staggered";
/// The status effect a mob's slice gives it to have the stagger (`m_initialStatusEffects`; the
/// list: "Add this into your character's initial status effects to enable the Stagger
/// mechanic on them").
const ENABLE_STAGGER_EFFECT: &str = "AI_Enable_Stagger";
/// The markers that keep the stagger from starting (`DisableStagger`: "Fully disables Stagger
/// during specific fragments"; `DisableStaggerReaction`: grit stays on, the stagger waits for
/// the next hit after the marker).
const DISABLE_STAGGER_MARKERS: [&str; 2] = ["DisableStagger", "DisableStaggerReaction"];
/// The effect the stagger holds while it plays (`ModifyStatusEffects` of `Reaction_Staggered`:
/// applied on enter, removed on exit; `StaminaRate` -100 holds the regen, and its
/// `OnEndStatusEffect` `AI_Staggered_StaggerDamageResist` follows).
const STAGGER_TRACKER_EFFECT: &str = "AI_Staggered_Tracker";
/// How long before its fragment's end the stagger ends and its `ResetStamina` fills the
/// stamina: its deactivation `IfFragmentDone ExitOffsetSeconds="0.1"` (Observed: the ledgers'
/// child 44 was full 5.80 s after the zero state on the dynasty, corruption and sand heavies,
/// whose `r_Stagger` lasts 6.0 s, and 5.13 s after it on the Motherwell stag, 5.33 s; the other
/// 0.1 s lie within the state delay, `zero44` 2026-11-13).
const STAGGER_EXIT_OFFSET_MS: u64 = 100;
/// Milliseconds per second of a fragment length.
const MS_PER_SECOND_F32: f32 = 1_000.0;
/// The procedural clips of a fragment and their parameters (Observed in `npc_boar_anims.adb`).
const DAMAGE_CLIP: &str = "CAGE-Damage";
const DAMAGE_ROW_PARAM: &str = "DamageTableRow";
// Undying (T390): the clip parameters that name one hit of an action and that turn a clip
// on the mob itself ([`MindState::open_windows`]).
const DAMAGE_KEY_PARAM: &str = "DamageKey";
const DAMAGE_SELF_PARAM: &str = "DamageSelf";
// Undying (mob behaviour 4): the tag of the weapon database's entries for the off-hand weapon
// ([`MindState::open_windows`]).
const OFFHAND_TAG: &str = "Offhand";
const SHAPE_RADIUS_PARAM: &str = "MeleeAttackShapeRadius";
const SHAPE_HALF_HEIGHT_PARAM: &str = "MeleeAttackCapsuleHalfHeight";
// Undying (T390): where a damage clip's shape sits: on the joint `JointName`, `OffsetX` metres
// to its right and `OffsetY` ahead. On the root (`Xform`) that place is known without the
// creature's skeleton ([`root_place`]).
const JOINT_PARAM: &str = "JointName";
const OFFSET_X_PARAM: &str = "OffsetX";
const OFFSET_Y_PARAM: &str = "OffsetY";
const ROOT_JOINT: &str = "Xform";
// Undying (T390): a box shape (`MeleeAttackShapeCastType`) has no radius: its full sizes are
// `MeleeAttackBoxDimensionsX` (right) and `Y` (ahead) ([`root_box`]).
const SHAPE_CAST_PARAM: &str = "MeleeAttackShapeCastType";
const BOX_CAST: &str = "MeleeAttackShapeCastTypeBox";
const BOX_X_PARAM: &str = "MeleeAttackBoxDimensionsX";
const BOX_Y_PARAM: &str = "MeleeAttackBoxDimensionsY";
/// Undying (T390): the joints a box sits on that are the creature's root or its place (an empty
/// `JointName` too), as written in the damage clips of boxes (`Xform` 1080, empty 317,
/// `origin_jnt` 36, `bind_xform` 32, `xform` 23, `master_root` 12 of 1529). The aim joints
/// (`aim_direction`: the Void Gauntlet scream's box 2.5 m ahead; `reference_aim`: the
/// mindthieves' box 1 m ahead) sit on the root and look ahead (Inferred from their offsets).
const BOX_ROOT_JOINTS: [&str; 8] = [
    "Xform",
    "xform",
    "bind_xform",
    "origin_jnt",
    "master_root",
    "aim_direction",
    "reference_aim",
    "",
];
/// A ranged attack clip and its parameters (Observed: Janszoon's `Officer_AnchorToss` in
/// `npc_damned_anims.adb`).
const RANGED_CLIP: &str = "CAGE-RangedAttack";
const RANGED_ATTACK_PARAM: &str = "RangedAttackName";
const SLICE_OVERRIDE_PARAM: &str = "SliceOverride";
/// Undying (T147): a ranged clip that names no `SliceOverride` fires the ammo of its `AmmoSlot`
/// when `UseAmmo` is true, else its weapon item's own projectile.
const USE_AMMO_PARAM: &str = "UseAmmo";
const AMMO_SLOT_PARAM: &str = "AmmoSlot";
const LEAD_TARGET_PARAM: &str = "AILeadTarget";
const LEAD_MAX_ANGLE_PARAM: &str = "AILeadTargetMaxAngle";
/// A spell clip and its parameters (Observed: 2,667 `CAGE-CastSpell` clips of the creature
/// databases, every one with `SpellName`, `AIAimAtTarget` and `ProjectileSpeed`).
const CAST_CLIP: &str = "CAGE-CastSpell";
const SPELL_NAME_PARAM: &str = "SpellName";
const AIM_AT_TARGET_PARAM: &str = "AIAimAtTarget";
const PROJECTILE_SPEED_PARAM: &str = "ProjectileSpeed";
/// The navigation config of a run (Observed: the boar's `Run` nodes name `RunToTarget`; retail
/// boar runs reached 6.96 m/s, its maximum 7.0).
const RUN_CONFIG: &str = "RunToTarget";
/// The navigation config of a run close to the target (Observed: the slices' second run config).
const CLOSE_RUN_CONFIG: &str = "RunToTargetCloseQuarters";
/// Undying (mob behaviour 2): the share of a run config's `m_linearAcceleration` that a retail
/// run speeds up at. Observed (`content-tool ai-trace` of the open-world ledgers, runs from rest
/// with the own player farther than 8 m; slope of the median speed over the first 300 ms):
/// config 30 m/s²: dryad_archer 16.0 (n=24), wildlife_rat_plaguerat 15.0 (n=119), ghost 15.3
/// (n=30), ancientguardian_reaver 16.1 (n=31); config 40: wolf and wolf_grey 19.1 (n=11);
/// config 45: spider_melee 18.9 (n=52, first 500 ms). Inferred: half.
const RUN_ACCELERATION_SHARE: f32 = 0.5;
/// The navigation config of a flight (Observed: the prey trees' `FleeFromTarget`,
/// `FleeAnyTowardHome`, `FleeAnyDirection` and `FleeFromDamage` name `Flee`; no slice has a
/// navigation config of that kind). A flight without a picked point runs from its target
/// ([`MotionKind::Away`]).
const FLEE_CONFIG: &str = "Flee";
/// How far ahead of a fleeing mob it steers, straight away from what it flees (our engineering
/// limit: the first leg of a way around a solid).
const FLEE_AHEAD_M: f32 = DETOUR_LEG_M;
/// `Target_Score` of the target a mob holds. The targeting profile's curves are Unknown (study
/// section 3.2), so the score itself is Unknown; Inferred: a mob holds only a target it picked,
/// whose score is above 0, and 1 is the top of a utility. Only the prey and goat trees read
/// the key (Observed: `Target_Score > 0` and `>= 0.05`, four times each). Without it no prey
/// fled and no goat fought: the live goat `sheep_churro_8` (archetype 748) held a player 35 s
/// with no move (sim log 2026-11-12 14:32:52 to 14:33:27): its `HighTargetScore` (node 18123)
/// failed, so the tree fell to its ambient wander.
const HELD_TARGET_SCORE: f32 = 1.0;
/// The status effects of a leash reset (Observed: `ResetToHome` and `DistanceLeash` apply
/// `ResetAI` or `ResetAINoHeal` while the mob walks home).
const RESET_EFFECT: &str = "ResetAI";
const RESET_NO_HEAL_EFFECT: &str = "ResetAINoHeal";
/// Slice config keys the design overrides set (Observed names in the slices and the trees).
const IS_PASSIVE_KEY: &str = "Is_Passive";
const ENABLE_WANDER_KEY: &str = "Enable_Wander";
const WANDER_MAX_KEY: &str = "WanderDistanceMax";
const AMBIENT_LEASH_KEY: &str = "AmbientLeashDistance";
/// The combat leash (Observed: DistanceLeash reads it).
pub(crate) const COMBAT_LEASH_KEY: &str = "CombatLeashDistance";
/// The attack cooldown of the base trees (Observed: `AttackCooldown` in boar_base and the
/// legion and damned trees).
const ATTACK_COOLDOWN: &str = "AttackCooldown";
/// The networked tag of the players (Observed: 12 `TargetTagFilter`s of the Server.pak trees
/// name it; Inferred: every player carries it, so a filter of it takes the players the mob sees).
const PLAYER_TAG: &str = "Player";

/// `[mob_ai]`: how often a mob's tree runs, by what it does and how near the nearest player is
/// (trace finding c, `local-data/scratch-work/btree/trace/findings.txt`: the retail ALC state
/// rate, Inferred equal to the AI tick rate; the cvars `javelin-server.ai-update-rate-*` hold the
/// retail values, which are Unknown).
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiRates {
    /// A mob with a target, at every distance (retail 33 to 34 ms).
    pub combat_interval_ms: u64,
    /// A moving mob without a target: near, middle and far (retail 98, 218 and 333 ms).
    pub moving_interval_ms: [u64; 3],
    /// Where the middle and far bands of a moving mob start (retail 20 m and 40 m).
    pub moving_range_m: [f32; 2],
    /// A mob that stands without a target, at every distance (retail 333 ms).
    pub idle_interval_ms: u64,
    /// Undying: how long a player stays in a mob's cone before it is the target
    /// ([`SIGHT_HOLD_MS`]).
    #[serde(default = "sight_hold_ms")]
    pub sight_hold_ms: u64,
    /// Undying: the same within the immediate vicinity ([`VICINITY_HOLD_MS`]).
    #[serde(default = "vicinity_hold_ms")]
    pub vicinity_hold_ms: u64,
    /// Undying: [`Self::sight_hold_ms`] of prey ([`PREY_SIGHT_HOLD_MS`]).
    #[serde(default = "prey_sight_hold_ms")]
    pub prey_sight_hold_ms: u64,
    /// Undying: [`Self::vicinity_hold_ms`] of prey ([`PREY_VICINITY_HOLD_MS`]).
    #[serde(default = "prey_vicinity_hold_ms")]
    pub prey_vicinity_hold_ms: u64,
    /// Undying (think rate): the shortest time between the steps of a mob without a target and
    /// with no player within the wake radius plus [`Self::unseen_margin_m`] (no client shows
    /// it, and it sees no one). 0 keeps the rates above.
    #[serde(default = "unseen_interval_ms")]
    pub unseen_interval_ms: u64,
    /// Undying (think rate): how far beyond the wake radius a player keeps a mob at the rates
    /// above ([`UNSEEN_MARGIN_M`]).
    #[serde(default = "unseen_margin_m")]
    pub unseen_margin_m: f32,
}

/// Undying (think rate): [`AiRates::unseen_interval_ms`]. No retail number: no recording holds
/// a mob no client shows; at most [`MAX_STEP_MS`], so its walk is not cut short.
pub const UNSEEN_INTERVAL_MS: u64 = 1_000;
/// Undying (think rate): [`AiRates::unseen_margin_m`]: a run of 20 m/s (faster than any walk,
/// run or mount) for one [`UNSEEN_INTERVAL_MS`], and twice the wake rescan step.
pub const UNSEEN_MARGIN_M: f32 = 20.0;

const fn unseen_interval_ms() -> u64 {
    UNSEEN_INTERVAL_MS
}

const fn unseen_margin_m() -> f32 {
    UNSEEN_MARGIN_M
}

const fn prey_sight_hold_ms() -> u64 {
    PREY_SIGHT_HOLD_MS
}

const fn prey_vicinity_hold_ms() -> u64 {
    PREY_VICINITY_HOLD_MS
}

const fn sight_hold_ms() -> u64 {
    SIGHT_HOLD_MS
}

const fn vicinity_hold_ms() -> u64 {
    VICINITY_HOLD_MS
}

/// The retail rates of trace finding c.
pub const RETAIL_AI_RATES: AiRates = AiRates {
    combat_interval_ms: 33,
    moving_interval_ms: [98, 218, 333],
    moving_range_m: [20.0, 40.0],
    idle_interval_ms: 333,
    sight_hold_ms: SIGHT_HOLD_MS,
    vicinity_hold_ms: VICINITY_HOLD_MS,
    prey_sight_hold_ms: PREY_SIGHT_HOLD_MS,
    prey_vicinity_hold_ms: PREY_VICINITY_HOLD_MS,
    unseen_interval_ms: UNSEEN_INTERVAL_MS,
    unseen_margin_m: UNSEEN_MARGIN_M,
};

impl Default for AiRates {
    fn default() -> Self {
        RETAIL_AI_RATES
    }
}

/// What a mob does, for its tick rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// It has a target.
    Combat,
    /// It moves without a target.
    Moving,
    /// It stands without a target.
    Idle,
}

impl AiRates {
    /// These rates with no notice hold: for tests of what a mob does once it has its target.
    #[cfg(any(test, feature = "test-util"))]
    pub const fn without_notice_hold(self) -> Self {
        Self {
            sight_hold_ms: 0,
            vicinity_hold_ms: 0,
            prey_sight_hold_ms: 0,
            prey_vicinity_hold_ms: 0,
            ..self
        }
    }

    /// Whether every interval is above 0 and the bands rise.
    pub fn is_valid(&self) -> bool {
        self.combat_interval_ms > 0
            && self.idle_interval_ms > 0
            && self.moving_interval_ms.iter().all(|ms| *ms > 0)
            && self.moving_range_m[0].is_finite()
            && self.moving_range_m[0] > 0.0
            && self.moving_range_m[1].is_finite()
            && self.moving_range_m[1] > self.moving_range_m[0]
            && self.unseen_interval_ms <= MAX_STEP_MS
            && self.unseen_margin_m.is_finite()
            && self.unseen_margin_m >= 0.0
    }

    /// Undying (think rate): [`Self::interval_ms`] of a mob that is `alone` (no player within
    /// the wake radius plus [`Self::unseen_margin_m`]): never shorter than
    /// [`Self::unseen_interval_ms`] then, unless it fights.
    pub fn interval_alone_ms(&self, activity: Activity, nearest_m: f32, alone: bool) -> u64 {
        let interval = self.interval_ms(activity, nearest_m);
        if alone && activity != Activity::Combat {
            interval.max(self.unseen_interval_ms)
        } else {
            interval
        }
    }

    /// The time to the next tick of a mob doing `activity` with the nearest player
    /// `nearest_m` away.
    pub fn interval_ms(&self, activity: Activity, nearest_m: f32) -> u64 {
        match activity {
            Activity::Combat => self.combat_interval_ms,
            Activity::Idle => self.idle_interval_ms,
            Activity::Moving => {
                let band = self
                    .moving_range_m
                    .iter()
                    .take_while(|start| nearest_m >= **start)
                    .count();
                self.moving_interval_ms[band]
            }
        }
    }
}

/// The names the sim looks for in the data, resolved once.
#[derive(Debug, Clone, Copy, Default)]
struct Names {
    reaction: Option<NameId>,
    death: Option<NameId>,
    named_clip: Option<NameId>,
    named_clip_name: Option<NameId>,
    broken_guard: Option<NameId>,
    stagger: Option<NameId>,
    enable_stagger: Option<NameId>,
    disable_stagger: [Option<NameId>; 2],
    stagger_tracker: Option<NameId>,
    damage_clip: Option<NameId>,
    homing_clip: Option<NameId>,
    damage_row: Option<NameId>,
    damage_key: Option<NameId>,
    damage_self: Option<NameId>,
    offhand_tag: Option<NameId>,
    shape_radius: Option<NameId>,
    shape_half_height: Option<NameId>,
    joint: Option<NameId>,
    shape_cast: Option<NameId>,
    box_x: Option<NameId>,
    box_y: Option<NameId>,
    offset_x: Option<NameId>,
    offset_y: Option<NameId>,
    ranged_clip: Option<NameId>,
    ranged_attack: Option<NameId>,
    slice_override: Option<NameId>,
    use_ammo: Option<NameId>,
    ammo_slot: Option<NameId>,
    lead_target: Option<NameId>,
    lead_max_angle: Option<NameId>,
    cast_clip: Option<NameId>,
    spell_name: Option<NameId>,
    aim_at_target: Option<NameId>,
    projectile_speed: Option<NameId>,
    run_config: Option<NameId>,
    close_run_config: Option<NameId>,
    flee_config: Option<NameId>,
    reset: Option<NameId>,
    reset_no_heal: Option<NameId>,
    attack_cooldown: Option<NameId>,
    is_passive: Option<KeyId>,
    enable_wander: Option<KeyId>,
    wander_max: Option<KeyId>,
    ambient_leash: Option<KeyId>,
    combat_leash: Option<KeyId>,
}

/// The slice asset of each vitals id's most seen look (the mob prefab table's).
pub type LookAssets = HashMap<u32, [u8; ASSET_ID_LEN]>;
/// The vitals id of each creature slice asset of the mob prefab table: what a tree's
/// `ExecuteSpawn` of that slice spawns.
pub type SliceVitals = HashMap<[u8; ASSET_ID_LEN], u32>;

/// The shared AI of a sim: the data, its runtime, the tick rates, and the slice of each vitals
/// id's look.
#[derive(Debug)]
pub struct MobAi {
    runtime: Runtime,
    names: Names,
    rates: AiRates,
    looks: LookAssets,
    slice_vitals: SliceVitals,
    /// The creature slice assets whose retail cards stand ([`MobAi::with_standing`]).
    standing: HashSet<[u8; ASSET_ID_LEN]>,
    /// For each archetype, whether the data gives its chase distance: its slice's
    /// `CombatLeashDistance`, or a literal of its trees' conditions on that key
    /// ([`chase_from_data`]).
    chase_data: Vec<bool>,
    /// Undying: for each archetype, whether its trees flee ([`flees_in_data`]).
    prey: Vec<bool>,
    /// For each archetype, the body radius of its walk map: the smallest of its creature slices'
    /// ([`nw_sim_core::walk_map::kind_radius_m`]).
    body_radii: Vec<f32>,
    /// Undying (mob behaviour 3): for each archetype, the radius of its body's capsule: the
    /// smallest of its creature slices' ([`MobAi::with_collider_radii`]).
    collider_radii: Vec<f32>,
    /// Undying: for each archetype, its retail stand-off (0 for none): the smallest of its
    /// creature slices' that have one ([`MobAi::with_standoffs`]).
    standoffs: Vec<f32>,
}

/// The radius of a creature's capsule when its slice gives none, m (Observed: the
/// `AICharacterCollider` capsule of the skeleton crawler, swarmer, ghost and fiend slices, and
/// their trees' `AgentRadius`).
const DEFAULT_COLLIDER_M: f32 = 0.5;

/// Undying (mob behaviour 3): the gap between a mob's capsule of radius `radius_m` and a player's
/// whose centres stand `distance_m` apart: retail's `Target_Dist` (Observed: crawler and swarmer
/// slashes, gated `Target_Dist < 1`, start at centre distances under 1.91 m in 237 of 361 cases
/// and under 1 m in 17; their lunges, gated `< 5`, start at 5 m or more in 54 of 104).
fn capsule_gap_m(distance_m: f32, radius_m: f32) -> f32 {
    (distance_m - radius_m - PLAYER_RADIUS_M).max(0.0)
}

/// Undying (mob behaviour 5): where a mob's step from `from` to `to` ends when its capsule meets
/// its target's at `target` (centres `contact_m` apart): a step that would end nearer than that
/// and nearer than before stops on the line from the target at the nearer of `contact_m` and the
/// start, and goes no further in; `None` for a step the body does not stop.
///
/// Observed: retail mobs do not walk, lunge or root into the player. With the player standing
/// still (2,801 combat samples within 4 m, 2026-12-04) the centres stood under the radius sum
/// less 0.1 m in 1 of 475 crawler samples (37 ledgers), 0 of 104 fiend, 1 of 163 boar, 1 of 197
/// wolf, 3 of 261 Angry Earth, 6 of 337 spider, 20 of 797 ghost and 25 of 467 swarmer samples;
/// the crawler's lunges came no nearer than p10 0.91 and p50 1.10 m (39 lunges, 22 ledgers; sum
/// 0.91 m). Over 699 sailor attack starts (13 ledgers, 2026-11-26) the least distance was p5 0.79
/// and p10 0.82 m (sum 0.82 m).
fn held_by_body(from: Position, to: Position, target: Position, contact_m: f32) -> Option<Position> {
    let after = to.horizontal_distance(target);
    let before = from.horizontal_distance(target);
    // Whether it ends on its own side of the target.
    let ahead = (to.x - target.x) * (from.x - target.x) + (to.y - target.y) * (from.y - target.y);
    let (step_x, step_y) = (to.x - from.x, to.y - from.y);
    let length2 = step_x * step_x + step_y * step_y;
    let share = if length2 > 0.0 {
        (((target.x - from.x) * step_x + (target.y - from.y) * step_y) / length2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let nearest = (from.x + step_x * share - target.x).hypot(from.y + step_y * share - target.y);
    if nearest >= contact_m || nearest >= before || (after >= contact_m && ahead > 0.0) {
        return None;
    }
    let keep = before.min(contact_m);
    // The side it stands on: the step's end, or its start when the end is the target's centre
    // or beyond it.
    let side = if after > ROOT_STEP_EPSILON_M && ahead > 0.0 {
        to
    } else {
        from
    };
    let (east, north) = (side.x - target.x, side.y - target.y);
    let length = east.hypot(north);
    if length <= ROOT_STEP_EPSILON_M {
        return Some(from);
    }
    Some(Position {
        x: target.x + east / length * keep,
        y: target.y + north / length * keep,
        z: to.z,
    })
}

/// The centre distance at which a mob of `archetype` stops before a player ([`held_by_body`]):
/// where the capsules touch, or its retail stand-off when that is farther ([`STANDOFF_CM`]).
fn contact_m(ai: &MobAi, archetype: u32) -> f32 {
    (ai.collider_radius_m(archetype) + PLAYER_RADIUS_M).max(ai.standoff_m(archetype))
}

/// Undying (leftovers 2026-12-04): the nearest a creature of each slice (file name) stands to
/// a player when it starts an attack, cm: the p10 of its retail attack starts with the player
/// still (under 0.3 m/s, height gap under 1.5 m, centres under 4 m, not after a move, lunge,
/// charge, leap or pounce; AI traces of the 1,217 ledgers, `mob5-scratch/scan5.pkl`), for each
/// slice with 20 or more starts in 4 or more ledgers whose p10 is 3 cm or more past the capsule
/// sum; bosses left out. Retail mobs stop that short of the body: the crawler's p10 is 1.02 m
/// against a sum of 0.91 (106 starts, 25 ledgers), the Angry Earth reaver's 1.25 against 1.11
/// (74, 22). Measured n (ledgers) after each row.
const STANDOFF_CM: &[(&str, u16)] = &[
    ("ancientguardian_javelineer", 122),       // 29 (13)
    ("ancientguardian_reaver", 125),           // 74 (22)
    ("ancientguardian_spearman", 115),         // 44 (17)
    ("anubianguardian_spearman", 127),         // 20 (9)
    ("barbary_lion", 141),                     // 49 (10)
    ("chameleon", 176),                        // 49 (5)
    ("corrupted_dynasty_spearman", 95),        // 20 (10)
    ("corruption_swarmer", 101),               // 84 (24)
    ("damned_2h_spearman_female", 101),        // 23 (11)
    ("damned_axeman", 100),                    // 37 (13)
    ("damned_axeman_female", 104),             // 37 (9)
    ("damned_commander_thorpe", 124),          // 35 (10)
    ("damned_cultist", 125),                   // 22 (12)
    ("damned_swordsman", 115),                 // 29 (16)
    ("damned_swordsman_female", 114),          // 24 (8)
    ("damned_villager_pickaxe", 95),           // 62 (11)
    ("damned_villager_shovel", 95),            // 32 (11)
    ("elk_motherwell_stag", 131),              // 32 (5)
    ("ghost", 96),                             // 77 (28)
    ("gorilla_melee", 190),                    // 51 (9)
    ("inquisitor_flamekeeper", 117),           // 22 (7)
    ("megaflora_razorlotus", 161),             // 57 (5)
    ("naga_fire", 129),                        // 24 (5)
    ("risen", 96),                             // 26 (12)
    ("risen_corruption_entity", 105),          // 40 (20)
    ("sand_elemental_soldier", 108),           // 55 (8)
    ("skeleton_1h_sword", 94),                 // 42 (14)
    ("skeleton_2h_sword_hard_southhall", 111), // 21 (5)
    ("skeleton_ancient_mage_minion", 151),     // 20 (4)
    ("skeleton_club_hard_southhall", 111),     // 38 (5)
    ("skeleton_crawler", 102),                 // 106 (25)
    ("skeleton_spear", 97),                    // 32 (11)
    ("spider_melee", 145),                     // 94 (13)
    ("spider_ranged", 144),                    // 21 (6)
    ("undead_javelineer", 110),                // 41 (12)
    ("undead_officer", 95),                    // 46 (17)
    ("upyr_thrall_grunt", 161),                // 40 (6)
    ("werebear_rabid", 175),                   // 26 (5)
    ("wereraven_nohover", 117),                // 24 (4)
    ("wildlife_rat_plaguerat", 110),           // 113 (13)
    ("wolf_black", 150),                       // 31 (14)
];
/// Centimetres per metre.
const CM_PER_M: f32 = 100.0;

/// The retail stand-off of creature slice `slice` (its path), m ([`STANDOFF_CM`]).
pub fn standoff_m(slice: &str) -> Option<f32> {
    let name = slice.rsplit('/').next()?;
    let name = name.strip_suffix(".dynamicslice").unwrap_or(name);
    STANDOFF_CM
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name))
        .map(|(_, cm)| f32::from(*cm) / CM_PER_M)
}

impl MobAi {
    /// The AI of `data` with tick rates `rates`; a mob of a vitals id shows the slice `looks`
    /// gives, unless its spawn names its own.
    pub fn new(data: impl Into<Arc<AiData>>, rates: AiRates, looks: LookAssets) -> Self {
        let runtime = Runtime::new(data);
        let name = |text: &str| runtime.name_id(text);
        let key = |text: &str| runtime.data().key(text);
        let names = Names {
            reaction: name(REACTION_ALIAS),
            death: name(DEATH_ALIAS),
            named_clip: name(NAMED_CLIP),
            named_clip_name: name(NAMED_CLIP_NAME),
            broken_guard: name(BROKEN_GUARD_ACTION),
            stagger: name(STAGGER_ACTION),
            enable_stagger: name(ENABLE_STAGGER_EFFECT),
            disable_stagger: DISABLE_STAGGER_MARKERS.map(name),
            stagger_tracker: name(STAGGER_TRACKER_EFFECT),
            damage_clip: name(DAMAGE_CLIP),
            homing_clip: name(HOMING_CLIP),
            damage_row: name(DAMAGE_ROW_PARAM),
            damage_key: name(DAMAGE_KEY_PARAM),
            damage_self: name(DAMAGE_SELF_PARAM),
            offhand_tag: name(OFFHAND_TAG),
            shape_radius: name(SHAPE_RADIUS_PARAM),
            shape_half_height: name(SHAPE_HALF_HEIGHT_PARAM),
            joint: name(JOINT_PARAM),
            shape_cast: name(SHAPE_CAST_PARAM),
            box_x: name(BOX_X_PARAM),
            box_y: name(BOX_Y_PARAM),
            offset_x: name(OFFSET_X_PARAM),
            offset_y: name(OFFSET_Y_PARAM),
            ranged_clip: name(RANGED_CLIP),
            ranged_attack: name(RANGED_ATTACK_PARAM),
            slice_override: name(SLICE_OVERRIDE_PARAM),
            use_ammo: name(USE_AMMO_PARAM),
            ammo_slot: name(AMMO_SLOT_PARAM),
            lead_target: name(LEAD_TARGET_PARAM),
            lead_max_angle: name(LEAD_MAX_ANGLE_PARAM),
            cast_clip: name(CAST_CLIP),
            spell_name: name(SPELL_NAME_PARAM),
            aim_at_target: name(AIM_AT_TARGET_PARAM),
            projectile_speed: name(PROJECTILE_SPEED_PARAM),
            run_config: name(RUN_CONFIG),
            close_run_config: name(CLOSE_RUN_CONFIG),
            flee_config: name(FLEE_CONFIG),
            reset: name(RESET_EFFECT),
            reset_no_heal: name(RESET_NO_HEAL_EFFECT),
            attack_cooldown: name(ATTACK_COOLDOWN),
            is_passive: key(IS_PASSIVE_KEY),
            enable_wander: key(ENABLE_WANDER_KEY),
            wander_max: key(WANDER_MAX_KEY),
            ambient_leash: key(AMBIENT_LEASH_KEY),
            combat_leash: key(COMBAT_LEASH_KEY),
        };
        let chase_data = runtime
            .data()
            .archetypes
            .iter()
            .map(|arch| chase_from_data(runtime.data(), arch, names.combat_leash))
            .collect();
        let prey = runtime
            .data()
            .archetypes
            .iter()
            .map(|arch| flees_in_data(runtime.data(), arch, names.flee_config))
            .collect();
        let archetypes = runtime.data().archetypes.len();
        let mut body_radii: Vec<Option<f32>> = vec![None; archetypes];
        for creature in &runtime.data().creatures {
            if let Some(radius) = body_radii.get_mut(creature.archetype as usize) {
                let kind = nw_sim_core::walk_map::kind_radius_m(&creature.asset);
                *radius = Some(radius.map_or(kind, |known| known.min(kind)));
            }
        }
        Self {
            runtime,
            names,
            rates,
            looks,
            slice_vitals: SliceVitals::new(),
            standing: HashSet::new(),
            chase_data,
            prey,
            body_radii: body_radii
                .into_iter()
                .map(|radius| radius.unwrap_or(MOB_BODY.radius_m))
                .collect(),
            collider_radii: vec![DEFAULT_COLLIDER_M; archetypes],
            standoffs: vec![0.0; archetypes],
        }
    }

    /// Undying: the notice holds of a mob of archetype `archetype` (sight, vicinity), ms.
    fn notice_holds(&self, archetype: u32) -> (u64, u64) {
        if self.prey.get(archetype as usize).copied().unwrap_or(false) {
            (
                self.rates.prey_sight_hold_ms,
                self.rates.prey_vicinity_hold_ms,
            )
        } else {
            (self.rates.sight_hold_ms, self.rates.vicinity_hold_ms)
        }
    }

    /// The body radius of the walk map of a mob of archetype `archetype`, m.
    pub fn body_radius_m(&self, archetype: u32) -> f32 {
        self.body_radii
            .get(archetype as usize)
            .copied()
            .unwrap_or(MOB_BODY.radius_m)
    }

    /// How far a mob of archetype `archetype` and vitals `CreatureType` `creature_type` chases
    /// from its spawn when the data gives no value ([`chase_fallback_m`]); `None` when its slice
    /// or its trees give one.
    pub fn chase_fallback(&self, archetype: u32, creature_type: Option<&str>) -> Option<f32> {
        (!self
            .chase_data
            .get(archetype as usize)
            .copied()
            .unwrap_or(false))
        .then(|| chase_fallback_m(creature_type))
    }

    /// The AI whose trees' `ExecuteSpawn` nodes spawn the creatures of `slice_vitals`.
    #[must_use]
    pub fn with_slice_vitals(mut self, slice_vitals: SliceVitals) -> Self {
        self.slice_vitals = slice_vitals;
        self
    }

    /// The AI whose mobs shown with a slice asset of `standing` run no tree: retail sends such a
    /// mob with no ALC state, its place in its position state alone, so it neither moves nor
    /// plays an action (mob prefab table: none of the 287 standing prefabs has an ALC state;
    /// 4 ever sent a second place). Retail's hits by some of them (a hazard's, a cannon's) come
    /// from their objects, not from a creature tree.
    #[must_use]
    pub fn with_standing(mut self, standing: impl IntoIterator<Item = [u8; ASSET_ID_LEN]>) -> Self {
        self.standing = standing.into_iter().collect();
        self
    }

    /// Undying (mob behaviour 3): the capsule radius of each creature slice asset (the creature
    /// animation table's `collider_radius_mm`); an archetype takes the smallest of its slices'.
    #[must_use]
    pub fn with_collider_radii(
        mut self,
        radii: impl IntoIterator<Item = ([u8; ASSET_ID_LEN], f32)>,
    ) -> Self {
        let mut known: Vec<Option<f32>> = vec![None; self.collider_radii.len()];
        for (asset, radius) in radii {
            if let Some(archetype) = self.archetype_of(&asset)
                && let Some(slot) = known.get_mut(archetype as usize)
            {
                *slot = Some(slot.map_or(radius, |held| held.min(radius)));
            }
        }
        for (slot, radius) in self.collider_radii.iter_mut().zip(known) {
            if let Some(radius) = radius {
                *slot = radius;
            }
        }
        self
    }

    /// Undying: the retail stand-off of each creature slice asset that has one ([`standoff_m`]);
    /// an archetype takes the smallest of its slices'.
    #[must_use]
    pub fn with_standoffs(
        mut self,
        standoffs: impl IntoIterator<Item = ([u8; ASSET_ID_LEN], f32)>,
    ) -> Self {
        for (asset, standoff) in standoffs {
            if let Some(archetype) = self.archetype_of(&asset)
                && let Some(slot) = self.standoffs.get_mut(archetype as usize)
            {
                *slot = if *slot > 0.0 { slot.min(standoff) } else { standoff };
            }
        }
        self
    }

    /// The retail stand-off of a mob of archetype `archetype`, m; 0 for none
    /// ([`MobAi::with_standoffs`]).
    pub fn standoff_m(&self, archetype: u32) -> f32 {
        self.standoffs.get(archetype as usize).copied().unwrap_or(0.0)
    }

    /// The capsule radius of a mob of archetype `archetype`, m ([`MobAi::with_collider_radii`]).
    pub fn collider_radius_m(&self, archetype: u32) -> f32 {
        self.collider_radii
            .get(archetype as usize)
            .copied()
            .unwrap_or(DEFAULT_COLLIDER_M)
    }

    /// The vitals id of creature slice asset `asset`: what a summon of that slice spawns.
    pub fn summoned_vitals(&self, asset: &[u8; ASSET_ID_LEN]) -> Option<u32> {
        self.slice_vitals.get(asset).copied()
    }

    /// The AI data file of `layout` with the waypoint task names `tasks` (the level's and the
    /// scripts': [`with_task_names`]), tick rates `rates` and the looks `looks`.
    ///
    /// # Errors
    ///
    /// Returns [`ContainerError`] when the file is missing, from another build or bad.
    pub fn load<'a>(
        layout: &ContentLayout,
        tasks: impl IntoIterator<Item = &'a str>,
        rates: AiRates,
        looks: LookAssets,
    ) -> Result<Self, ContainerError> {
        let data = with_task_names(AiData::load(layout)?, tasks);
        Ok(Self::new(data, rates, looks))
    }

    /// No data: every mob is without a tree.
    pub fn empty() -> Self {
        Self::new(AiData::default(), AiRates::default(), LookAssets::new())
    }

    /// The archetype of a mob of `vitals_id` shown with slice asset `asset`, else with its
    /// vitals id's look; `None` for a look that stands ([`MobAi::with_standing`]).
    pub fn archetype_for(&self, vitals_id: u32, asset: Option<[u8; ASSET_ID_LEN]>) -> Option<u32> {
        let asset = asset.or_else(|| self.looks.get(&vitals_id).copied())?;
        if self.standing.contains(&asset) {
            return None;
        }
        self.archetype_of(&asset)
    }

    /// The data.
    pub fn data(&self) -> &AiData {
        self.runtime.data()
    }

    /// The tick rates.
    pub const fn rates(&self) -> &AiRates {
        &self.rates
    }

    /// The archetype index of the creature slice asset `asset`.
    pub fn archetype_of(&self, asset: &[u8; ASSET_ID_LEN]) -> Option<u32> {
        let data = self.data();
        let index = data
            .creatures
            .binary_search_by(|creature| creature.asset.cmp(asset))
            .ok()?;
        Some(data.creatures[index].archetype)
    }

    /// Whether archetype `archetype` has a tree Server.pak holds.
    pub fn has_tree(&self, archetype: u32) -> bool {
        self.arch(archetype)
            .is_some_and(|arch| arch.trees.iter().any(|tree| tree.tree.is_some()))
    }

    /// Archetype `archetype`.
    pub fn arch(&self, archetype: u32) -> Option<&Archetype> {
        self.data().archetypes.get(archetype as usize)
    }

    /// An action of archetype `archetype`'s grid that plays fragment `fragment` and that
    /// `numbered` accepts, the first by name: the action a mob shows in place of one that the
    /// client has no number for (`SimWorld`'s mob poses). Inferred: the client plays the
    /// fragment, and the action's number only names the entry; the knife mob whose run went
    /// to the unnumbered `Move_Combat_Blocking` shows `Move_Combat` by this rule, as retail
    /// (`Playthrough_Part_01`, interest 52, record ms 1792338599733: `355/182/45`).
    pub fn action_of_fragment(
        &self,
        archetype: u32,
        fragment: &str,
        numbered: impl Fn(&str) -> bool,
    ) -> Option<&str> {
        let data = self.data();
        let grid = data.grids.get(self.arch(archetype)?.grid? as usize)?;
        grid.actions
            .iter()
            .filter_map(|(name, index)| {
                Some((data.name(*name), data.cage_actions.get(*index as usize)?))
            })
            .find(|(name, action)| data.name(action.fragment) == fragment && numbered(name))
            .map(|(name, _)| name)
    }

    /// The config value of `key` of archetype `archetype` as a number.
    pub fn config_number(&self, archetype: u32, key: &str) -> Option<f64> {
        let key = self.data().key(key)?;
        self.arch(archetype)?.config_value(key)?.as_number()
    }

    /// The action of archetype `archetype`'s grid named `name`.
    fn named(&self, archetype: u32, name: Option<NameId>) -> Option<u32> {
        let data = self.data();
        data.grids
            .get(self.arch(archetype)?.grid? as usize)?
            .named(name?)
    }

    /// The actions of archetype `archetype`'s grid that the engine starts by their condition.
    fn engine_started(&self, archetype: u32) -> Vec<u32> {
        let data = self.data();
        self.arch(archetype)
            .and_then(|arch| data.grids.get(arch.grid? as usize))
            .map_or_else(Vec::new, |grid| {
                grid.actions
                    .iter()
                    .map(|(_, action)| *action)
                    .filter(|action| {
                        data.cage_actions
                            .get(*action as usize)
                            .is_some_and(|cage| cage.activation.is_some())
                    })
                    .collect()
            })
    }

    /// The action of archetype `archetype`'s grid whose alias is `alias`.
    fn aliased(&self, archetype: u32, alias: Option<NameId>) -> Option<u32> {
        let data = self.data();
        let alias = alias?;
        let grid = data.grids.get(self.arch(archetype)?.grid? as usize)?;
        grid.actions
            .iter()
            .find(|(name, _)| grid.alias(*name) == Some(alias))
            .map(|(_, action)| *action)
    }

    /// The CAGE action `action`.
    pub fn cage_action(&self, action: u32) -> Option<&CageAction> {
        self.data().cage_actions.get(action as usize)
    }

    /// The text of name `id`.
    pub fn name(&self, id: NameId) -> &str {
        self.data().name(id)
    }
}

/// How a patrol goes on after its last point.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RouteMode {
    /// Back to the first point.
    #[default]
    Loop,
    /// Back along the points, then forward again.
    BackAndForth,
    /// It stays at the last point.
    Once,
}

/// The waypoints a patrolling mob walks (admin studio spec section 6.4): the `Waypoint_Pos` and
/// `Waypoint_Duration` its tree's Patrol sub-tree reads, advanced by its `SelectWaypointAction`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Route {
    /// The points, in order.
    pub points: Vec<Position>,
    /// The wait at each point (missing: no wait).
    pub waits_ms: Vec<u64>,
    /// What comes after the last point.
    pub mode: RouteMode,
    /// The task at each point (missing: none).
    pub tasks: Vec<Option<RouteTask>>,
}

/// What a mob does at a point of its route: a spawner waypoint's `AIWaypointComponent`
/// ([`nw_world::records::WaypointTask`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RouteTask {
    /// `Waypoint_Task`: the fragment it plays there.
    pub task: NameId,
    /// `Waypoint_Duration_Min` and `Waypoint_Duration_Max`, seconds (negative: none).
    pub duration_s: [f32; 2],
    /// `Waypoint_Align`.
    pub align: bool,
}

impl RouteTask {
    /// The `Waypoint_Duration` of one visit for the random draw `unit` in `[0, 1)`: uniform
    /// between the minimum and the maximum (Inferred: the engine's rule is Unknown; retail boars
    /// grazed for times between them), the minimum as it is when that is not above 0 (the
    /// Patrol sub-tree then plays the task once, `POI_Waypoint`).
    fn duration_s(&self, unit: f32) -> f32 {
        let [min, max] = self.duration_s;
        if min <= 0.0 {
            min
        } else {
            min + unit * (max - min).max(0.0)
        }
    }
}

/// Where a mob is on its route.
#[derive(Debug, Clone, PartialEq)]
struct RouteWalk {
    route: Arc<Route>,
    next: usize,
    backwards: bool,
    /// The `Waypoint_Duration` of this visit of a point with a task.
    task_s: f32,
}

impl RouteWalk {
    fn point(&self) -> Option<Position> {
        self.route.points.get(self.next).copied()
    }

    fn task(&self) -> Option<&RouteTask> {
        self.route.tasks.get(self.next)?.as_ref()
    }

    fn wait_s(&self) -> f32 {
        if self.task().is_some() {
            return self.task_s;
        }
        // A wait of minutes at most.
        #[allow(clippy::cast_precision_loss, reason = "a wait of minutes")]
        let ms = self.route.waits_ms.get(self.next).copied().unwrap_or(0) as f32;
        ms / MS_PER_S
    }

    /// Draws the duration of the visit of its point from `unit`.
    fn visit(&mut self, unit: f32) {
        self.task_s = self.task().map_or(0.0, |task| task.duration_s(unit));
    }

    /// Goes on to the point after `next`, as the mode says.
    fn advance(&mut self) {
        let last = self.route.points.len().saturating_sub(1);
        match self.route.mode {
            RouteMode::Loop => self.next = if self.next >= last { 0 } else { self.next + 1 },
            RouteMode::Once => self.next = (self.next + 1).min(last),
            RouteMode::BackAndForth => {
                if last == 0 {
                    return;
                }
                if (self.backwards && self.next == 0) || (!self.backwards && self.next >= last) {
                    self.backwards = !self.backwards;
                }
                self.next = if self.backwards {
                    self.next - 1
                } else {
                    self.next + 1
                };
            }
        }
    }
}

/// What a design file changes of a spawn (admin studio spec section 6.5): the slice config
/// values it overrides (they become the mob's own blackboard values), its attack cooldown, its
/// run speed, its sight, its route and its respawn time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnAi {
    /// Blackboard values over the slice's.
    pub facts: Vec<(KeyId, Value)>,
    /// The attack cooldown, seconds.
    pub attack_cooldown_s: Option<f64>,
    /// The top speed of its run (`RunToTarget`).
    pub run_speed_mps: Option<f32>,
    /// The distance of its ambient vision.
    pub sight_m: Option<f32>,
    /// The route it patrols.
    pub route: Option<Arc<Route>>,
    /// Its respawn time.
    pub respawn_ms: Option<u64>,
    /// The place it guards: the engine key `Guard_Objective_Pos` and the position type
    /// `GuardObjectivePosition` of its trees (an Outpost Rush summon guards its summoning
    /// circle, [`crate::world`]'s `outpost_rush_summons`); `None` for a mob with no objective.
    pub guard_objective: Option<[f32; 3]>,
}

/// The overrides of each vitals spawn of `world`, in spawn order; `None` keeps the slice's AI.
///
/// The design fields map onto the trees' own values:
/// - `behaviour`: `guard` sets `Enable_Wander` false (the Wander sub-tree runs only while it is
///   true, Observed); `idle` also sets `Is_Passive` true (a passive mob takes only its attackers
///   as targets, see [`TreeMind::perceive`]); `patrol` walks the spawn's path.
/// - `leash_radius_m`: `AmbientLeashDistance` and `CombatLeashDistance` (DistanceLeash reads
///   them, Observed).
/// - `wander_radius_m`: `WanderDistanceMax` (the Wander sub-tree picks points up to it).
/// - `attack_interval_ms`: the times of the `AttackCooldown` cooldown.
/// - `speed_mps`: the top speed of the `RunToTarget` navigation config.
/// - `sight_m`: the distance of the ambient vision profile.
/// - `respawn_ms`: the respawn time.
///
/// `wake_radius_m`, `wander_pause_ms` and `attack_reach_m` have no value in the trees: the wake
/// radius is the sim's, the wander pause and the attack bands are node literals (the boar's
/// `LimitFidgetAndWander` 2-7 s, its 3 m and 7 m bands). They are left out with a warning.
pub fn resolve_ai(world: &WorldFile, ai: &MobAi) -> Arc<[Option<SpawnAi>]> {
    let names = &ai.names;
    world
        .vitals_ai
        .iter()
        .map(|spawn| {
            if spawn.profile.is_none() && spawn.path.is_none() {
                return None;
            }
            let id = spawn.profile.as_deref().unwrap_or_default();
            let profile = spawn
                .profile
                .as_ref()
                .and_then(|id| world.ai_profiles.get(id))
                .cloned()
                .unwrap_or_default();
            warn_unmapped(id, &profile);
            let route = spawn
                .path
                .as_ref()
                .and_then(|id| world.paths.get(id))
                .map(|path| Arc::new(route_of(path, ai)));
            let mut facts = Vec::new();
            let mut set = |key: Option<KeyId>, value: Value| {
                if let Some(key) = key {
                    facts.push((key, value));
                }
            };
            match profile.behaviour {
                AiBehaviour::Wander | AiBehaviour::Patrol => {}
                AiBehaviour::Guard => set(names.enable_wander, Value::Bool(false)),
                AiBehaviour::Idle => {
                    set(names.enable_wander, Value::Bool(false));
                    set(names.is_passive, Value::Bool(true));
                }
            }
            if let Some(leash) = profile.leash_radius_m {
                set(names.ambient_leash, Value::Float(leash));
                set(names.combat_leash, Value::Float(leash));
            }
            if let Some(wander) = profile.wander_radius_m {
                set(names.wander_max, Value::Float(wander));
            }
            Some(SpawnAi {
                facts,
                // A cooldown of seconds.
                #[allow(clippy::cast_precision_loss, reason = "a cooldown of seconds")]
                attack_cooldown_s: profile
                    .attack_interval_ms
                    .map(|ms| ms as f64 / MS_PER_S_F64),
                run_speed_mps: profile.speed_mps,
                sight_m: profile.sight_m,
                route: route.filter(|_| {
                    matches!(profile.behaviour, AiBehaviour::Patrol | AiBehaviour::Wander)
                }),
                respawn_ms: profile.respawn_ms,
                guard_objective: None,
            })
        })
        .collect()
}

fn warn_unmapped(id: &str, profile: &AiProfile) {
    let unmapped = [
        ("wake_radius_m", profile.wake_radius_m.is_some()),
        ("wander_pause_ms", profile.wander_pause_ms.is_some()),
        ("attack_reach_m", profile.attack_reach_m.is_some()),
    ];
    for (field, set) in unmapped {
        if set {
            tracing::warn!(
                profile = id,
                field,
                "AI profile field has no value in the behavior trees: left out"
            );
        }
    }
}

/// `data` with the waypoint task names `tasks` (a level's: [`WorldFile::waypoint_tasks`]; the
/// scripts': `DungeonScripts::waypoint_tasks`). A waypoint task names the fragment that the
/// mob plays at its waypoint; the trees name only some of them (the open world: 34 of its 148
/// task names, 6,764 of its 18,264 waypoint tasks), and a route keeps a task only by its name id
/// ([`route_of`]). Retail `12-6_pillageship`: three beach boars play
/// `POI_Lay_Down_On_Side_LOOP`, a name of no tree.
pub fn with_task_names<'a>(mut data: AiData, tasks: impl IntoIterator<Item = &'a str>) -> AiData {
    for task in tasks {
        data.intern(task);
    }
    data
}

/// The overrides of a script mob that spawns at `at` with the waypoints `path` of its spawner
/// slice (points from the spawner's own place).
pub fn script_mob_ai(path: &PatrolPath, at: Position, ai: &MobAi) -> SpawnAi {
    let placed = PatrolPath {
        points: path
            .points
            .iter()
            .map(|point| [point[0] + at.x, point[1] + at.y, point[2] + at.z])
            .collect(),
        ..path.clone()
    };
    SpawnAi {
        route: Some(Arc::new(route_of(&placed, ai))),
        ..SpawnAi::default()
    }
}

fn route_of(path: &PatrolPath, ai: &MobAi) -> Route {
    Route {
        points: path
            .points
            .iter()
            .map(|&[x, y, z]| Position { x, y, z })
            .collect(),
        waits_ms: path.waits_ms.clone(),
        mode: match path.mode {
            PathMode::Loop => RouteMode::Loop,
            PathMode::BackAndForth => RouteMode::BackAndForth,
            PathMode::Once => RouteMode::Once,
        },
        tasks: path
            .tasks
            .iter()
            .map(|task| {
                let task = task.as_ref()?;
                Some(RouteTask {
                    task: ai.data().name_id(&task.task)?,
                    duration_s: task.duration_s,
                    align: task.align,
                })
            })
            .collect(),
    }
}

/// The height of a mob that moved to `to` on `ground`: the floor's under it, unless that lies
/// more than [`MAX_STEP_DOWN_M`] below the mob.
pub fn height_after_move(ground: &dyn Ground, to: Position) -> f32 {
    height_over(ground.floor_at(to.x, to.y, to.z), to.z)
}

/// Where a mob stands after a move that ended at `on_floor`, the end of a [`floor_line`]: on the
/// floor there ([`height_after_move`]), unless that floor is more than [`MAX_STEP_RISE_M`] over
/// the line's own end. The floor search reaches [`nw_world::collision_index::FLOOR_SEARCH_ABOVE_M`]
/// over the feet, and the line and this second look ask with heights a few millimetres apart: at
/// that limit the second look found the top of a rock that the line did not, and the mob stood on
/// it with no check of the rise (sim test with the walk map on, 2026-11-24: the beach officer
/// strafed from (7058.77, 3134.56, 41.99) to (7058.79, 3134.52, 43.29), 1.30 m up in one tick, and
/// did not walk home from the rock).
pub fn stand_after_move(ground: &dyn Ground, on_floor: Position) -> Position {
    let floor = height_after_move(ground, on_floor);
    Position {
        z: if floor - on_floor.z > MAX_STEP_RISE_M {
            on_floor.z
        } else {
            floor
        },
        ..on_floor
    }
}

/// [`height_after_move`] of a mob at height `z` over `floor`.
fn height_over(floor: Option<f32>, z: f32) -> f32 {
    match floor {
        Some(height) if z - height <= MAX_STEP_DOWN_M => height,
        _ => z,
    }
}

/// The end of the straight line from `from` to `to` on floor: at each step of [`FLOOR_STEP_M`]
/// the body stands as [`height_after_move`] puts it (on the floor near its height; where the
/// level has no height or its ground lies far below, it keeps its height), and the rise between
/// two steps must stay within
/// `max_slope_deg` (the slice's `m_maxSlope`; no limit without one) and below
/// [`MAX_STEP_RISE_M`], no wall may stand at knee height between two steps, and no step may go
/// from a place where a mob may stand to one where it may not ([`Ground::no_stand`]: a solid, a
/// navigation mark, deep water; a mob already in such a place walks out; the walk map is asked
/// at the middle of a step too; a line crosses a ring of the map, [`ring_end`]). `None` when the
/// line is too steep, climbs too high, meets a wall or a closed place, or when a body standing
/// on a floor would step off an edge more than
/// [`MAX_STEP_DOWN_M`] high: kept at its height it walked on in the air (live
/// login-world-entry-01: boars off the wreck's deck 3.7 to 12.1 m above the floor for up to 84
/// s; retail newchar: no body more than 3 m over the floor for longer than a jump). The server has no navigation mesh (the level `.bai` files are not read, their format
/// is Unknown): the level's floors (the terrain and the level collision's structures) stand in
/// for it (Inferred).
pub fn floor_line(
    ground: &dyn Ground,
    from: Position,
    to: Position,
    max_slope_deg: Option<f32>,
) -> Option<Position> {
    let length = from.horizontal_distance(to);
    // A line of tens of metres.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a line of tens of metres"
    )]
    let steps = (length / FLOOR_STEP_M).ceil().max(1.0) as u32;
    let max_rise = max_slope_deg.map(|slope| slope.to_radians().tan());
    // The line starts where the body stands; a floor more than a step over its feet is not its
    // floor ([`stand_after_move`]).
    let mut last = stand_after_move(ground, from);
    let mut free = !ground.no_stand(last);
    // The last place of the line where a mob may stand, and the open place beyond the ring
    // of the walk map that the line is in ([`ring_end`]).
    let mut open_at = last;
    let mut beyond_ring = None;
    for step in 1..=steps {
        // A few hundred steps.
        #[allow(clippy::cast_precision_loss, reason = "a few hundred steps")]
        let share = step as f32 / steps as f32;
        let x = from.x + (to.x - from.x) * share;
        let y = from.y + (to.y - from.y) * share;
        let stand = floor_step(ground, last, [x, y], max_rise)?;
        // The walk map's cells are half a step wide: the map is asked at the middle of a step
        // too, so that no line goes over a closed cell unseen (a way search's line went over
        // the closed edge of a ledge that the steps of a tick could not cross).
        let middle = (last.horizontal_distance(stand) > RING_STEP_M).then(|| {
            let (x, y) = ((last.x + x) * HALF, (last.y + y) * HALF);
            Position {
                x,
                y,
                z: height_over(ground.floor_at(x, y, last.z), last.z),
            }
        });
        let middle_closed = middle.is_some_and(|middle| ground.closed_by_walk_map(middle));
        for (place, closed) in middle
            .map(|middle| (middle, middle_closed))
            .into_iter()
            .chain([(stand, ground.no_stand(stand))])
        {
            if closed {
                if free {
                    beyond_ring = Some(ring_end(ground, open_at, place, max_rise)?);
                }
            } else {
                open_at = place;
                beyond_ring = None;
            }
            free = !closed;
        }
        last = stand;
    }
    // A line that ends in a ring of the map ends at the open place beyond it.
    Some(beyond_ring.unwrap_or(last))
}

/// Undying (T390): how far over closed cells of the walk map a line goes to an open place on
/// `ground`: [`RING_REACH_M`], and twice the body's radius over the map body's
/// ([`Ground::walk_radius_m`]), as the map closes a wider body's cells that much further from
/// each side of a ledge or a solid. Seen: the ghost (`slices/characters/ghost`, walk radius
/// 0.5 m) at the top of a 0.26 m step, its target 2.6 m away below it, had closed cells from
/// 0.1 to 0.65 m along the way (open between 0.3 and 0.4 m); no open place was 0.5 m away and
/// every step of its homing failed: 15 s of swings out of reach, 0.03 m moved a swing (live
/// runs/1203-062939, mob 17179902579). For the map's own body the reach stays the same.
fn ring_reach_m(ground: &dyn Ground) -> f32 {
    RING_REACH_M + 2.0 * (ground.walk_radius_m() - MOB_BODY.radius_m).max(0.0)
}

/// The open place beyond a ring of the walk map that a line from the open place `open_at`
/// enters at `closed`, a place that only the map closes: the first place [`RING_REACH_M`] or
/// further from `open_at` the same way, by steps of [`RING_STEP_M`] up to [`ring_reach_m`],
/// where a mob may stand, which is one [`floor_step`] away and on the same level by the map's
/// own rule (no higher or lower than the map body's step, or its slope over that distance: the
/// edge of a ledge is no ring toward the drop). `None` when the line goes into a closed part
/// of the map. A line crosses such a ring and never ends in it. Without this a mob in an open
/// cell with closed cells around it failed every step of a tick's length, and the move of its
/// attack toward a player did not start, so its swings did not reach (live 2026-11-26
/// 17:20:04, four beach mobs on a ledge beside a tree, 341 failed steps, seen walking in place;
/// 17:19:08 to 17:19:34, a torch mob at the edge of a wreck's deck, the map's closed cells
/// along the edge between it and a player 1.7 m away on the deck, 12 swings out of reach).
fn ring_end(
    ground: &dyn Ground,
    open_at: Position,
    closed: Position,
    max_rise: Option<f32>,
) -> Option<Position> {
    let length = open_at.horizontal_distance(closed);
    let reach = ring_reach_m(ground);
    if length <= 0.0 || length >= reach || !ground.closed_by_walk_map(closed) {
        return None;
    }
    // Undying (T390): the places RING_REACH_M, then a map cell further each, up to the reach.
    let mut distance = RING_REACH_M;
    while distance <= reach + f32::EPSILON {
        let scale = distance / length;
        let beyond = [
            open_at.x + (closed.x - open_at.x) * scale,
            open_at.y + (closed.y - open_at.y) * scale,
        ];
        let level_m = MOB_BODY
            .step_m
            .max(MOB_BODY.max_slope_deg.to_radians().tan() * distance);
        let open = floor_step(ground, open_at, beyond, max_rise)
            .filter(|open| !ground.no_stand(*open) && (open.z - open_at.z).abs() <= level_m);
        if open.is_some() {
            return open;
        }
        distance += RING_STEP_M;
    }
    None
}

/// Undying (t-08): [`floor_step`] asks the floor under the step's start only for a drop; off
/// with `UNDYING_FLOOR_LAZY=0` (asked every step, as before; same answers either way).
fn lazy_floor_step() -> bool {
    static LAZY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *LAZY.get_or_init(|| std::env::var("UNDYING_FLOOR_LAZY").map_or(true, |value| value != "0"))
}

/// Where a body at `last` stands after one step of a [`floor_line`] to the ground point `to`
/// (east, north): on the floor there, `None` when the step goes off an edge more than
/// [`MAX_STEP_DOWN_M`] high, is steeper than `max_rise` (rise over run), climbs more than
/// [`MAX_STEP_RISE_M`] or meets a wall at knee height.
fn floor_step(
    ground: &dyn Ground,
    last: Position,
    [x, y]: [f32; 2],
    max_rise: Option<f32>,
) -> Option<Position> {
    let on_floor = || {
        ground
            .floor_at(last.x, last.y, last.z)
            .is_some_and(|floor| (last.z - floor).abs() <= ON_FLOOR_M)
    };
    // Undying (t-08): the floor under `last` matters only for a drop, so it is asked only then.
    let asked_first = (!lazy_floor_step()).then(on_floor);
    let below = ground.floor_at(x, y, last.z);
    if below.is_some_and(|floor| last.z - floor > MAX_STEP_DOWN_M)
        && asked_first.unwrap_or_else(on_floor)
    {
        return None;
    }
    let z = height_over(below, last.z);
    let stand = Position { x, y, z };
    let run = last.horizontal_distance(stand);
    if max_rise.is_some_and(|rise| run > 0.0 && (z - last.z).abs() / run > rise) {
        return None;
    }
    if z - last.z > MAX_STEP_RISE_M {
        return None;
    }
    // A wall at knee height stops the line, as it stops a pushed body (mob ground height
    // note: 13 of 14,548 live mob moves went into a solid, one 4 times next to a crate).
    let knee = |at: Position| Position {
        z: at.z + STEP_UP_M,
        ..at
    };
    (!ground.blocked(knee(last), knee(stand))).then_some(stand)
}

/// The end of a move from `from` toward `to` over the floors ([`floor_line`]); when the straight
/// line is blocked, the move of the same length along the nearest turn of [`DETOUR_TURNS_DEG`]
/// that is free.
pub(crate) fn floor_move(
    ground: &dyn Ground,
    from: Position,
    to: Position,
    max_slope_deg: Option<f32>,
) -> Option<Position> {
    floor_line(ground, from, to, max_slope_deg).or_else(|| {
        let length = from.horizontal_distance(to);
        let toward = yaw_toward(from, to);
        DETOUR_TURNS_DEG.iter().find_map(|degrees| {
            let side = ahead(from, turned(toward, *degrees), length);
            floor_line(ground, from, side, max_slope_deg)
        })
    })
}

/// Whether a mob at `from` reaches `to` over the floors: straight, or around one solid through a
/// side point along a turn of [`DETOUR_TURNS_DEG`] at most [`DETOUR_LEG_M`] away.
fn reaches(ground: &dyn Ground, from: Position, to: Position, max_slope_deg: Option<f32>) -> bool {
    floor_line(ground, from, to, max_slope_deg).is_some() || {
        let leg = from.horizontal_distance(to).min(DETOUR_LEG_M);
        let toward = yaw_toward(from, to);
        DETOUR_TURNS_DEG.iter().any(|degrees| {
            let side = ahead(from, turned(toward, *degrees), leg);
            floor_line(ground, from, side, max_slope_deg)
                .and_then(|side| floor_line(ground, side, to, max_slope_deg))
                .is_some()
        })
    }
}

/// Steers `mover` toward `goal` over `dt_s` along the way `path` when it serves that goal (a
/// way searched for a goal more than [`PATH_GOAL_SLACK_M`] away is dropped): to the way's next
/// place, then on. Whether it arrived at `goal`. At the end of a way that does not reach its
/// goal (the place nearest it) the mob stands.
fn steer_along(
    path: &mut Option<PathPlan>,
    mover: &mut Mover,
    goal: Position,
    steering: &Steering,
    dt_s: f32,
) -> bool {
    if path
        .as_ref()
        .is_some_and(|plan| plan.goal.horizontal_distance(goal) > PATH_GOAL_SLACK_M)
    {
        *path = None;
    }
    let Some(plan) = path.as_mut() else {
        return mover.steer_to(goal, steering, dt_s);
    };
    match plan.next_point() {
        Some(point) => {
            // The move's own arrival distance is for its goal, not for the places on the way.
            let to_point = Steering {
                arrival_m: 0.0,
                ..*steering
            };
            if mover.steer_to(point, &to_point, dt_s)
                || mover.position.horizontal_distance(point) <= WAYPOINT_REACHED_M
            {
                plan.advance();
            }
            false
        }
        // A way off the walk map ends where the mob is back on the map: it goes on from there
        // over the map (`mob_path::find_path`).
        None if plan.complete || plan.off_map => {
            *path = None;
            mover.steer_to(goal, steering, dt_s)
        }
        None => {
            mover.speed_mps = 0.0;
            false
        }
    }
}

/// The yaw of `facing` turned by `degrees` (a positive angle turns west, as the yaw does).
fn turned(facing: f32, degrees: f64) -> f32 {
    // An angle of a turn.
    #[allow(clippy::cast_possible_truncation, reason = "an angle of a turn")]
    let radians = degrees.to_radians() as f32;
    facing + radians
}

/// The clips of `windows`, each written once: a clip written again in the same entry, with the
/// same times and parameters, is the same hit or shot (Observed: the damned bowman's
/// `Fire_Bow_SpreadShot` holds three equal `CAGE-RangedAttack` clips at 1.47 s and hit the
/// retail player once, MSQ13-lv56 ledger 770,029 ms; the damned bear's `Attack_Lunge_L_Quad`
/// holds two equal `CAGE-Damage` clips and hit once, 1,342,703 ms). The undead pistoleer's
/// `Shoot_Pistol_BreakGuard` holds five equal shots at 0.93 s, which hit a live player five times
/// in one millisecond (sim log 2026-11-12 14:32:02.032).
fn once_each(windows: &[ProcWindow]) -> impl Iterator<Item = &ProcWindow> {
    windows
        .iter()
        .enumerate()
        .filter(|(index, window)| !windows[..*index].contains(window))
        .map(|(_, window)| window)
}

/// The point `distance` from `from` along yaw `yaw`.
fn ahead(from: Position, yaw: f32, distance: f32) -> Position {
    Position {
        x: from.x - yaw.sin() * distance,
        y: from.y + yaw.cos() * distance,
        z: from.z,
    }
}

/// How a mob moves now: its tree's navigation or strafe.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Motion {
    slot: Slot,
    kind: MotionKind,
    steering: Steering,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum MotionKind {
    /// To a point.
    To(Position),
    /// To the target: to a point that `around` picks around it (`goal`: the point, and where
    /// the target was then), picked again when the target moved more than `repath_m` from where
    /// it was (`m_targetRepathDistance`).
    Follow {
        goal: Option<(Position, Position)>,
        repath_m: f32,
        around: Option<Around>,
    },
    /// Around the target until `until_ms`, turning to face it by `facing`.
    Strafe {
        ideal_m: (f32, f32),
        left: bool,
        until_ms: u64,
        facing: StrafeFacing,
    },
    /// Away from its target, else from where it was last hit, until that point lies beyond the
    /// distance of its ambient vision: a `Flee` navigation without a picked point (Observed:
    /// MSQ13-lv56 ledger, 1,388,400 to 1,694,300 ms: nine retail turkeys ran `Move_Combat` from
    /// a player 3.4 to 15.3 m away, for 8.5 to 53.5 m at 1.7 to 4.2 m/s, six of them within 70
    /// degrees of straight away, and eight ended with the player beyond the turkey's 15 m
    /// ambient vision; Inferred: the end rule, as the engine's rule is Unknown).
    Away,
}

/// Whose `m_selectPositionParams` pick the point around the target that a mob runs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Around {
    /// The archetype's navigation config of this index.
    Config(usize),
    /// The navigation node.
    Node(NodeId),
}

impl Around {
    fn params(self, ai: &MobAi, archetype: u32) -> Option<&SelectPositionParams> {
        match self {
            Self::Config(index) => ai
                .arch(archetype)?
                .nav_configs
                .get(index)?
                .select_position
                .as_ref(),
            Self::Node(node) => match &ai.data().node(node).kind {
                NodeKind::Navigation(nav) => nav.motion.select_position.as_ref(),
                _ => None,
            },
        }
    }
}

/// The CAGE action a mob plays, as its replicated animation shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown {
    /// The CAGE action (index in the data's `cage_actions`).
    pub action: u32,
    /// When it started (sim ms).
    pub started_ms: u64,
    /// Counts the starts, so that a start of the same action again is a new entry.
    pub serial: u32,
}

/// The time of a damage window that waits for its run to get to the target: no time comes to
/// it until the run arrives (the boar's `Attack_Charge`: a `CAGE-Damage` clip from 0 s without
/// an end on a looping fragment, played by a `NavigationAction`; live 2026-11-10 and before, a
/// charge struck nobody).
const ON_CONTACT_MS: u64 = u64::MAX;

/// A moment of the action a mob plays: a damage window (`CAGE-Damage` of its fragment entry),
/// the moment its `CAGE-RangedAttack` clip fires, or the moment its `CAGE-CastSpell` clip casts.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    at_ms: u64,
    act: WindowAct,
}

/// What a [`Window`] does when it comes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum WindowAct {
    /// It strikes the target with its damage row.
    Strike {
        row: NameId,
        reach: MobReach,
        ranged: Option<RangedWindow>,
        /// How long the clip stays open after its start, ms (0: a clip with no end).
        open_ms: u64,
        /// Undying (T390): the hit it is a shape of ([`Strike::one_hit`]).
        hit: Option<u32>,
        /// Undying (T390): where its shape sits on the root ([`Strike::root_at`]).
        root_at: Option<[f32; 2]>,
        /// Undying (T390): the half sizes of its box there ([`Strike::root_box`]).
        root_box: Option<[f32; 2]>,
    },
    /// It casts its spell.
    Cast(CastWindow),
}

/// The parameters of a `CAGE-CastSpell` clip.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CastWindow {
    spell: NameId,
    /// `AIAimAtTarget`.
    aim: bool,
    /// `ProjectileSpeed`, m/s.
    speed_mps: f32,
}

/// A spell a mob's `CAGE-CastSpell` clip casts ([`nw_content::combat::MobSpell`]).
#[derive(Debug, Clone, PartialEq)]
pub struct SpellCast {
    /// `SpellName`.
    pub spell: String,
    /// The mob's target and where it was, when it has one.
    pub target: Option<(u64, Position)>,
    /// `AIAimAtTarget`: it opens on the target, not on the mob.
    pub aim: bool,
    /// `ProjectileSpeed`: how fast a spell that flies gets there, m/s.
    pub speed_mps: f32,
    /// The unique id of the creature's damage table, for the spell's damage row.
    pub table: Option<String>,
}

/// The parameters of a `CAGE-RangedAttack` clip.
#[derive(Debug, Clone, Copy, PartialEq)]
struct RangedWindow {
    attack: NameId,
    slice: Option<NameId>,
    lead: bool,
    lead_max_rad: f32,
    speed_mps: Option<f32>,
}

/// The projectile of a `CAGE-RangedAttack` clip, which the mob fires at its target.
#[derive(Debug, Clone, PartialEq)]
pub struct RangedClip {
    /// `RangedAttackName`: the attack of the main-hand weapon's ranged profile.
    pub attack: String,
    /// `SliceOverride`: the projectile slice (lower-case pak path); `None` when the clip names
    /// none.
    pub slice: Option<String>,
    /// `AILeadTarget`: it aims where the target will be when it gets there.
    pub lead: bool,
    /// `AILeadTargetMaxAngle`: how far from the target the lead may turn the aim (radians).
    pub lead_max_rad: f32,
    /// `ProjectileSpeed` (m/s): the speed its aim leads with; `None` when the clip names none.
    pub speed_mps: Option<f32>,
}

/// The hit of a damage window: its damage table row and how far it reaches.
#[derive(Debug, Clone, PartialEq)]
pub struct Strike {
    /// The unique id of the creature's damage table (`#DamageData` header).
    pub table: String,
    /// The `DamageTableRow` of the window.
    pub row: String,
    /// The creature's weapon item (main hand, else mouth slot), whose weapon row a block's
    /// stamina and a ranged clip's profile come from.
    pub weapon: Option<String>,
    /// How the swing reaches its target (a ranged strike lands by its projectile instead).
    pub reach: MobReach,
    /// The projectile of a ranged clip; `None` for a damage window.
    pub ranged: Option<RangedClip>,
    /// Until when (sim ms) its damage window is open: a swing that does not reach its target
    /// yet is judged again until then (`SimWorld::mob_hits`). `None`: it is judged once.
    pub open_until_ms: Option<u64>,
    /// Undying (T390): the hit this strike is one shape of: the strikes of one mob with the
    /// same number land on a target once (`SimWorld::mob_hits`). `None`: a hit of its own.
    pub one_hit: Option<u32>,
    /// Undying (T390): where its shape sits on the mob's root (`JointName` `Xform`), metres to
    /// its right and ahead: the shape reaches its radius around that place
    /// (`SimWorld::mob_swing_reaches`). `None`: a shape on another joint, which reaches from the
    /// front of the body.
    pub root_at: Option<[f32; 2]>,
    /// Undying (T390): a box shape at `root_at`: its half sizes to the right and ahead. The box
    /// reaches the bodies it touches there, not a radius around its place.
    pub root_box: Option<[f32; 2]>,
}

/// A hit of a damage window on the mob's target.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowHit {
    /// The target.
    pub target: u64,
    /// Where the target was.
    pub target_at: Position,
    /// The hit.
    pub strike: Strike,
}

/// What a mob's think step did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Thought {
    /// The hits whose damage windows came.
    pub hits: Vec<WindowHit>,
    /// The spells whose clips came.
    pub casts: Vec<SpellCast>,
    /// The target it took this step, when it had none.
    pub acquired: Option<u64>,
    /// A reset that heals ended: refill its health (Inferred: the `ResetAI` row of
    /// `javelindata_statuseffects_ai` has health columns that `ResetAINoHeal` lacks).
    pub healed: bool,
    /// Its tree ran this step (its tick was due).
    pub ticked: bool,
    /// The encounter events its tree sent (`EncounterEventDecorator`), for the encounter that
    /// spawned it (dungeon scripts).
    pub encounter_events: Vec<NameId>,
    /// The mobs its tree spawned (`ExecuteSpawn`).
    pub summons: Vec<Summon>,
    /// The slice triggers its tree and its CAGE actions ran (`TriggerEntity`): each goes to
    /// its clients as a 3135 (oquests triggers note, section 1.3).
    pub triggers: Vec<SliceTriggerRef>,
    /// The triggers its tree ran on other mobs (`TriggerRemoteEntity`): (mob, trigger name).
    pub remote_triggers: Vec<(u64, NameId)>,
    /// The facts its tree set on other mobs (`SetBlackboardFactOnRemoteEntityAction`).
    pub remote_facts: Vec<RemoteFact>,
    /// The orders its tree gave other mobs (`AssignOrder`): (mob, order CRC32).
    pub orders: Vec<(u64, u32)>,
}

/// A fact a mob's tree sets on another mob's tree.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RemoteFact {
    /// The mob.
    pub mob: u64,
    /// The fact.
    pub key: KeyId,
    /// Its value.
    pub value: Value,
    /// `OverwriteTargetFact`: it replaces a value the mob already has (else only a fact the mob
    /// does not have is set; Inferred from the name).
    pub overwrite: bool,
}

/// A mob whose tree gave it networked tags (`UpdateNWTags`), as the other trees see it in one
/// tick. The slices' own `NWTags` are not in the AI data (Unknown), so only these tags exist.
#[derive(Debug, Clone, PartialEq)]
pub struct TaggedMob {
    /// The mob.
    pub entity: u64,
    /// Where it is.
    pub position: Position,
    /// Its tags.
    pub tags: Vec<NameId>,
}

/// The status effects the sim holds on a mob (put there by players, by its tree and by the
/// instance's mutation), as its tree and its body read them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HeldEffects {
    /// The effect ids.
    pub effects: Vec<String>,
    /// Their `EffectCategories` (lower case).
    pub categories: Vec<String>,
    /// What they keep the mob from doing.
    pub control: Control,
    /// The sum of their `StaminaRate`: its guard's regen is `1 +` this times the plain one
    /// ([`MobGuard::regen_with`]).
    pub stamina_rate: f32,
    /// The sum of the `StaggerDamageReduction` of their equip abilities: the share of a hit's
    /// stagger its grit does not take ([`MobGuard::grit_loss`]).
    pub stagger_reduction: f32,
}

/// The other mobs a tree's remote actions reach in one step: the mob's own entity and the
/// tagged mobs.
#[derive(Debug, Clone, Copy)]
struct Others<'a> {
    entity: u64,
    tagged: &'a [TaggedMob],
}

impl Others<'_> {
    /// No other mob (a step of the engine's own actions, the reaction and the death).
    const NONE: Others<'static> = Others {
        entity: 0,
        tagged: &[],
    };
}

/// A tree's `ExecuteSpawn`: `count` mobs of creature slice `asset` at `at` (the node's
/// `TargetPosBlackboardKey`), else at the summoner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summon {
    /// The creature slice asset (`Slice`).
    pub asset: [u8; ASSET_ID_LEN],
    /// `Count`.
    pub count: u32,
    /// Where they spawn; `None`: at the summoner.
    pub at: Option<Position>,
}

/// The surroundings of a mob in one step.
pub struct Surroundings<'a> {
    /// The sim time.
    pub now_ms: u64,
    /// The players it may take as targets.
    pub seen: &'a [Seen],
    /// The level's ground: the terrain and the level collision's structures.
    pub ground: &'a (dyn Ground + Sync),
    /// Its health, 0 to 1.
    pub health_share: f32,
    /// Its own entity.
    pub entity: u64,
    /// The mobs of the sim with networked tags.
    pub tagged: &'a [TaggedMob],
    /// The status effects the sim holds on it.
    pub held: Option<&'a HeldEffects>,
    /// The way searches off the tick; `None`: a search runs in the step that asks it.
    pub paths: Option<&'a PathPool>,
}

/// One mob's mind: its tree's brain and what the engine keeps for it.
#[derive(Debug, Clone)]
pub struct TreeMind {
    brain: Brain,
    state: MindState,
}

/// What the engine keeps for a mob's tree: the parts its world view reads, apart from the brain
/// so that the brain can think while the view reads them.
#[derive(Debug, Clone)]
struct MindState {
    archetype: u32,
    /// The body radius of its walk map ([`MobAi::body_radius_m`]).
    body_radius_m: f32,
    spawn: Position,
    yaw: f32,
    /// Its facing is its own: it turned or moved since its spawn.
    turned: bool,
    speed_mps: f32,
    motion: Option<Motion>,
    shown: Option<Shown>,
    serial: u32,
    task_slot: Option<Slot>,
    /// The turn of a facing task: its start, its end and its start yaw.
    turn: Option<(u64, u64, f32)>,
    windows: Vec<Window>,
    /// Undying (T390): the hits its damage windows opened, the number of the last.
    hits_opened: u32,
    /// Undying (T390): the target its attack started at, and where it was then
    /// ([`Self::fire_windows`]).
    swing_target: Option<(u64, Position)>,
    /// The `Homing` clips of the attack it plays.
    homing: Vec<HomingRun>,
    /// The root motion of the CAGE action it plays, when the action's animation moves it.
    root: Option<RootRun>,
    /// The way it walks around solids to its motion's goal ([`crate::mob_path`]).
    path: Option<PathPlan>,
    /// When it may search for a way again.
    next_path_ms: u64,
    /// Its way searches in a row that found no whole way to about `missed_goal`
    /// ([`PATH_BACKOFF_DOUBLINGS`]).
    path_misses: u32,
    /// The goal of its last way search that found no whole way.
    missed_goal: Option<Position>,
    /// The way search it asked off the tick and waits for.
    pending_path: Option<PendingPath>,
    /// Undying (mob cost): its last ask and how it ended, to count why it asks again.
    last_search: Option<LastSearch>,
    /// The place of a target that its last reach search found no whole way to, and until when
    /// it asks no reach search to there again ([`UNREACHABLE_HOLD_MS`]).
    unreachable: Option<(Position, u64)>,
    /// Its places of the way out of a fight, for its way home ([`TRAIL_STEP_M`]).
    trail: Vec<Position>,
    target: Option<u64>,
    target_at: Option<Position>,
    threat: Threat,
    locked: bool,
    manual: Option<Position>,
    last_damage: Option<Position>,
    reachable_ms: Option<u64>,
    /// Its home and its route's points are fitted to the walk map ([`Self::fit_to_map`]).
    fitted: bool,
    /// On its way home the walk map gave it no way: it searches and walks without the map
    /// ([`OffMap`]) until its reset ends ([`Self::way_found`]).
    off_map: bool,
    /// Where and since when its motion to a goal makes no way ([`Self::stalled`]).
    stall: Option<(Position, u64)>,
    /// The size of its model against the slice's own ([`TreeMind::set_scale`]).
    scale: f32,
    /// Where and when it last placed each player within [`HEARING_M`] ([`Self::hears`]).
    heard: Vec<(u64, Position, u64)>,
    /// Undying: since when each player has been in its sight and in its vicinity, ms
    /// ([`AiRates::sight_hold_ms`]; `u64::MAX`: not in the vicinity now).
    noticing: Vec<(u64, u64, u64)>,
    reach: Option<ReachCheck>,
    statuses: Vec<NameId>,
    /// While a hit reaction plays: until when.
    reaction_until_ms: Option<u64>,
    route: Option<RouteWalk>,
    next_tick_ms: u64,
    /// Undying (think rate): no player within the wake radius plus the unseen margin at its
    /// last look ([`AiRates::unseen_interval_ms`]).
    alone: bool,
    last_step_ms: Option<u64>,
    picks: Rng48,
    run_speed_mps: Option<f32>,
    sight_m: Option<f32>,
    /// Its networked tags (`UpdateNWTags`).
    nw_tags: Vec<NameId>,
    /// The order another mob gave it (`AssignOrder`), the CRC32 the engine key `AI_Order`
    /// holds until it completes it (`CompleteOrder`; Inferred from the trees, which test
    /// `AI_Order` against the CRC of the order an `AssignOrder` gives).
    order: Option<u32>,
    /// The action target trackers it runs, the innermost last (`ActionTargetTrackerDecorator`).
    trackers: Vec<NodeId>,
    /// The status effects its tree put on it (`true`) or took off it since the last
    /// [`TreeMind::take_status_changes`] (`StatusEffectDecorator`).
    status_changes: Vec<(NameId, bool)>,
    /// The actions the engine runs by their condition.
    engine_runs: Vec<EngineRun>,
    /// The action of the reaction that plays (the grid's `Reaction`, or a broken guard's).
    reaction_action: Option<u32>,
    /// The stagger that plays, as its replicated animation shows it, and the fragment its
    /// `ChangeActionFragment` chose by the side of the hit ([`TreeMind::stagger`]).
    staggered: Option<(Shown, NameId)>,
    /// Its guard, for a mob type that can block.
    guard: Option<GuardState>,
    /// Its block is up (after its last step).
    blocking: bool,
    /// The node, CAGE task and target of the action or move it started last
    /// ([`TreeMind::log_decision`]).
    decision: Option<(NodeId, NameId, Option<u64>)>,
    /// Why its target changed in its last step ([`TargetReason`]).
    target_reason: Option<TargetReason>,
    /// Its chase distance where the data gives none ([`MobAi::chase_fallback`]): the engine key
    /// `CombatLeashDistance`.
    chase_fallback_m: Option<f32>,
    /// Its vitals row's difficulty tier ([`TreeMind::set_difficulty_tier`]).
    difficulty_tier: Option<u32>,
    /// The place it guards ([`SpawnAi::guard_objective`]).
    guard_objective: Option<[f32; 3]>,
    /// The structure it attacks and its place ([`TreeMind::set_attack_objective`]).
    attack_objective: Option<(u64, Position)>,
    /// The players it never takes as targets ([`TreeMind::spare`]).
    spared: Vec<u64>,
}

/// Why a mob's target changed, for the log of its decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TargetReason {
    /// The target left the players the mob may see (the wake radius), or the mob walks home in
    /// a leash reset.
    OutOfSight,
    /// It took the player that put the most threat on it.
    Threat,
    /// It saw a player in its ambient vision.
    Sight,
    /// It heard a player run near it, out of its sight ([`HEARING_M`]).
    Hearing,
}

/// An action the engine runs by its activation condition (`Block`, `BlockBroken`,
/// `Attack_Cooldown` of the mob block lists), and which of its tag activities are on.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EngineRun {
    action: u32,
    tags_on: Vec<bool>,
}

/// A mob's guard stamina.
#[derive(Debug, Clone, Copy, PartialEq)]
struct GuardState {
    rules: MobGuard,
    stamina: f32,
    /// When its regen last ran.
    regen_ms: Option<u64>,
}

/// What a hit did to a mob whose grit is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GritHit {
    /// The stamina took the hit.
    Held,
    /// The hit left no stamina: the stagger started.
    Staggered,
}

/// What a blocked hit did to a mob's guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardHit {
    /// The guard holds.
    Held,
    /// The hit took the last stamina: the guard broke.
    Broken,
}

/// One change to the engine runs of a mob, found before any is made.
enum EngineStep {
    /// The action starts with these tag activities on.
    Start(u32, Vec<bool>),
    /// The action ends with these tag activities on; `true`: its stamina reset runs.
    Stop(u32, Vec<bool>, bool),
    /// A tag activity of a running action turns on or off.
    Toggle(u32, usize, bool),
}

/// What a mob searches a way for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathPurpose {
    /// Whether its target can be reached ([`MindState::search_reach`]).
    Reach,
    /// A way around the solid its move ran into ([`MindState::plan_way`]).
    Way,
}

/// A way search a mob asked off the tick: the ask's id, when it asked, what for, and from and
/// to where.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingPath {
    id: u64,
    asked_ms: u64,
    purpose: PathPurpose,
    from: Position,
    to: Position,
}

/// Undying (mob cost): a mob's last way search ask: when, to where, and how it ended.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LastSearch {
    asked_ms: u64,
    to: Position,
    end: SearchEnd,
}

/// Undying (mob cost): how an ask ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchEnd {
    /// It waits for its answer.
    Waiting,
    /// A whole way.
    Found,
    /// A partial way or none.
    Missed,
    /// No answer in its life (the pool refused or dropped it).
    Lost,
}

/// Undying (mob cost): metric of the way search asks of the mobs, by `purpose` and `why`.
pub const METRIC_PATH_ASKS: &str = "sim_mob_path_asks_total";
/// An ask counts as a mob's first when its last one is older than this, ms.
const ASK_NEW_AFTER_MS: u64 = 30_000;

/// Undying (mob cost): why a mob whose last ask was `last` asks for `to` at `now_ms`.
fn ask_reason(last: Option<LastSearch>, to: Position, now_ms: u64) -> &'static str {
    let Some(last) = last.filter(|last| now_ms.saturating_sub(last.asked_ms) < ASK_NEW_AFTER_MS)
    else {
        return "new";
    };
    let moved = last.to.horizontal_distance(to) > PATH_RECHECK_M;
    match (last.end, moved) {
        (SearchEnd::Waiting, _) => "while_waiting",
        (SearchEnd::Lost, _) => "after_lost",
        (SearchEnd::Found, false) => "after_found_same",
        (SearchEnd::Found, true) => "after_found_moved",
        (SearchEnd::Missed, false) => "after_missed_same",
        (SearchEnd::Missed, true) => "after_missed_moved",
    }
}

/// The last reach check of a mob: where it and its target stood, and the answer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ReachCheck {
    from: Position,
    to: Position,
    reachable: bool,
    /// How far the mob and its target may move before the answer is checked again
    /// ([`REACH_RECHECK_M`], or [`PATH_RECHECK_M`] for an answer of a way search).
    recheck_m: f32,
}

impl ReachCheck {
    /// The answer for a mob at `from` and its target at `to`, while both stay within the
    /// check's `recheck_m` of the places of the check.
    fn answer(self, from: Position, to: Position) -> Option<bool> {
        let near = |checked: Position, now: Position| {
            checked.horizontal_distance(now) < self.recheck_m
                && (checked.z - now.z).abs() < self.recheck_m
        };
        (near(self.from, from) && near(self.to, to)).then_some(self.reachable)
    }
}

/// What a mob perceives in one step.
struct Perceived {
    target: Option<TargetView>,
    nearest_m: f32,
    candidates: u32,
}

#[derive(Debug, Clone, Copy)]
struct TargetView {
    position: Position,
    /// The gap between the mob's capsule and the player's (`Target_Dist`).
    gap_m: f32,
    angle_deg: f32,
    visible: bool,
    reachable: bool,
}

/// The step of the search for the place of the walk map nearest a point (the map's own cell).
const FIT_STEP_M: f32 = nw_sim_core::walk_map::RING_STEP_M;
/// The directions of that search, degrees.
const FIT_TURNS_DEG: [f64; 8] = [0.0, 45.0, 90.0, 135.0, 180.0, 225.0, 270.0, 315.0];

/// `at`, or when only the walk map closes it for a mob, the nearest place within
/// [`GOAL_REACH_M`] where a mob may stand: a spawn or a waypoint beside a wall is a place the
/// retail mesh did not hold either (3,622 of the 115,965 open world spawns and 1,380 of the
/// 50,921 patrol points are off the map, findings `2026-11-24-walk-map-phase0.md`, section 8),
/// and the trees' arrival checks need a place the mob can stand on.
fn on_map_near(ground: &dyn Ground, at: Position) -> Position {
    let stand = |place: Position| Position {
        z: height_after_move(ground, place),
        ..place
    };
    if !ground.closed_by_walk_map(stand(at)) {
        return at;
    }
    // A handful of search steps.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "a handful of search steps"
    )]
    let rings = (GOAL_REACH_M / FIT_STEP_M) as u32;
    (1..=rings)
        .flat_map(|ring| {
            #[allow(clippy::cast_precision_loss, reason = "a handful of search steps")]
            let reach = ring as f32 * FIT_STEP_M;
            FIT_TURNS_DEG
                .iter()
                .map(move |degrees| stand(ahead(at, turned(0.0, *degrees), reach)))
        })
        .find(|place| !ground.no_stand(*place))
        .unwrap_or(at)
}

impl MindState {
    /// Fits its home and the points of its route to the walk map, once ([`on_map_near`]).
    fn fit_to_map(&mut self, ground: &dyn Ground) {
        if self.fitted {
            return;
        }
        self.fitted = true;
        self.spawn = on_map_near(ground, self.spawn);
        if let Some(walk) = &mut self.route {
            let fitted: Vec<Position> = walk
                .route
                .points
                .iter()
                .map(|point| on_map_near(ground, *point))
                .collect();
            if fitted != walk.route.points {
                walk.route = Arc::new(Route {
                    points: fitted,
                    ..(*walk.route).clone()
                });
            }
        }
    }

    /// The vision of the archetype: ambient without a target, combat with one (the slice's
    /// `m_ambientVisionProfile` and `m_combatVisionProfile`; `-1` is none). A design override of
    /// the sight replaces the ambient distance.
    fn vision(&self, ai: &MobAi, combat: bool) -> Option<(f32, f32)> {
        let arch = ai.arch(self.archetype)?;
        let profile = if combat {
            arch.combat_vision.or(arch.ambient_vision)
        } else {
            arch.ambient_vision
        }?;
        let distance = if combat {
            profile.distance_m
        } else {
            self.sight_m.unwrap_or(profile.distance_m)
        };
        (profile.angle_deg >= 0.0 && distance >= 0.0).then_some((profile.angle_deg, distance))
    }

    /// Undying (T390): whether a move that ends at `goal`, near the target, with the mob at `at`
    /// ends out of the mob's reach: the target has no way to it and stands more than
    /// [`CLOSE_TARGET_RISE_M`] above or below the mob (a player on a ledge).
    fn beyond_reach(&self, at: Position, goal: Position) -> bool {
        let Some(target_at) = self.target_at else {
            return false;
        };
        let beyond = (target_at.z - at.z).abs() > CLOSE_TARGET_RISE_M
            && goal.horizontal_distance(target_at) <= CLOSE_TARGET_M
            && self.reach.and_then(|check| check.answer(at, target_at)) == Some(false);
        if beyond {
            tracing::debug!(
                rise = target_at.z - at.z,
                distance = at.horizontal_distance(target_at),
                "mob move failed: target out of reach above or below"
            );
        }
        beyond
    }

    fn stop_moving(&mut self) {
        self.motion = None;
        self.speed_mps = 0.0;
        self.stall = None;
    }

    /// Whether its motion to `goal` has failed because it makes no way: a mob that stays within
    /// [`STALL_REACH_M`] of one place for [`STALL_MS`] searches a new way from where it stands,
    /// and a move to a place (`to_a_place`: a waypoint, its home) that stands at the end of a
    /// way that does not reach it has failed, so that its tree picks again. Without it a move
    /// whose every step found a free side step never searched a way and went on against the
    /// solid, and a patrol mob at the end of a partial way stood for good (live 2026-11-26
    /// 01:49:18 to 01:54:40: a patrol mob of a beach camp in `PatrolMove` for 322 s with no
    /// waypoint reached and no failed move, seen walking in place against a tree).
    fn stalled(
        &mut self,
        ai: &MobAi,
        around: &Surroundings<'_>,
        at: Position,
        goal: Option<Position>,
        to_a_place: bool,
    ) -> bool {
        let Some(goal) = goal else {
            self.stall = None;
            return false;
        };
        let now_ms = around.now_ms;
        match self.stall {
            Some((from, since_ms)) if from.horizontal_distance(at) < STALL_REACH_M => {
                if now_ms.saturating_sub(since_ms) < STALL_MS {
                    return false;
                }
            }
            _ => {
                self.stall = Some((at, now_ms));
                return false;
            }
        }
        self.stall = Some((at, now_ms));
        tracing::debug!(x = at.x, y = at.y, z = at.z, "mob move stalled");
        let at_way_end = self
            .path
            .take()
            .is_some_and(|plan| !plan.complete && plan.walked());
        if to_a_place && at_way_end {
            return true;
        }
        // A stall asks for a new way at once, but not while the searches find none.
        if self.path_misses == 0 {
            self.next_path_ms = 0;
        }
        self.plan_way(ai, around, at, goal);
        false
    }

    /// A way search from `from` to `to` for `purpose`: in this step without a pool of
    /// `around` (its way), else off the tick (`None`: the answer comes in a later tick,
    /// [`TreeMind::path_answered`]). The mob's next search waits [`PATH_RETRY_MS`], longer after
    /// searches that found no whole way to about the same goal ([`Self::search_ended`]).
    /// Undying (path asks): a full pool gets no ask (the mob asks again when it has room); an
    /// ask past its life ([`PATH_ASK_LIFE`]) that still waits is brought up to date in its place,
    /// one a thread searches is waited for, and one the pool dropped is asked again; none of
    /// them counts as a search that found no way. Before, a refused or dropped ask cost the mob a
    /// whole ask life and a backoff step, and its next ask stood beside the old in a full pool.
    fn ask_path(
        &mut self,
        around: &Surroundings<'_>,
        purpose: PathPurpose,
        from: Position,
        to: Position,
        max_slope: Option<f32>,
    ) -> Option<Option<PathPlan>> {
        let purpose_label = match purpose {
            PathPurpose::Reach => "reach",
            PathPurpose::Way => "way",
        };
        if let Some(old) = self
            .pending_path
            .filter(|ask| around.now_ms.saturating_sub(ask.asked_ms) >= PATH_RETRY_MS)
        {
            // Undying (path asks): an ask past its life that still waits in the pool is brought
            // up to date in its place (no second ask beside it), and one a thread searches is
            // waited for (its answer comes); neither counts as a search that found no way. Only an
            // ask the pool no longer holds (dropped as too old) is lost, and that loss is the
            // pool's, not a missed way: no backoff step. A pool that keeps up answers every ask
            // within its life, and none of this happens.
            let state = around
                .paths
                .map_or(AskState::Gone, |paths| paths.state(old.id));
            let refreshed = state == AskState::Queued
                && around.paths.is_some_and(|paths| {
                    paths.refresh(
                        old.id,
                        from,
                        to,
                        max_slope,
                        self.body_radius_m,
                        self.off_map,
                    )
                });
            if refreshed || state == AskState::Running {
                let why = if refreshed { "refreshed" } else { "running" };
                metrics::counter!(METRIC_PATH_ASKS, "purpose" => purpose_label, "why" => why)
                    .increment(1);
                if self
                    .missed_goal
                    .is_some_and(|missed| missed.horizontal_distance(to) > PATH_RECHECK_M)
                {
                    self.path_misses = 0;
                    self.missed_goal = None;
                }
                self.next_path_ms =
                    around.now_ms + (PATH_RETRY_MS << self.path_misses.min(PATH_BACKOFF_DOUBLINGS));
                if refreshed {
                    self.pending_path = Some(PendingPath {
                        id: old.id,
                        asked_ms: around.now_ms,
                        purpose,
                        from,
                        to,
                    });
                }
                return None;
            }
            self.pending_path = None;
            if let Some(last) = &mut self.last_search {
                last.end = SearchEnd::Lost;
            }
        }
        // An ask of the same kind to about the same goal still waits for its answer: no second
        // one (a stall clears the wait while the first runs).
        if self.pending_path.is_some_and(|ask| {
            ask.purpose == purpose && ask.to.horizontal_distance(to) <= PATH_RECHECK_M
        }) {
            return None;
        }
        if self
            .missed_goal
            .is_some_and(|missed| missed.horizontal_distance(to) > PATH_RECHECK_M)
        {
            self.path_misses = 0;
            self.missed_goal = None;
        }
        let wait_ms = PATH_RETRY_MS << self.path_misses.min(PATH_BACKOFF_DOUBLINGS);
        // A reach search wants a whole way, which no search gives to a goal past its radius:
        // the answer is known without one.
        if purpose == PathPurpose::Reach && !may_end_at(from, to, MOB_SEARCH) {
            self.next_path_ms = around.now_ms + wait_ms;
            metrics::counter!(METRIC_PATH_ASKS, "purpose" => purpose_label, "why" => "far_known")
                .increment(1);
            return Some(None);
        }
        // Undying (path asks): a full pool takes no ask now: the mob asks when it has room,
        // with no ask that waits out a life unanswered and no backoff step for it (it keeps its
        // last answer meanwhile, as while it waits for one).
        if around.paths.is_some_and(|paths| !paths.has_room()) {
            metrics::counter!(METRIC_PATH_ASKS, "purpose" => purpose_label, "why" => "deferred")
                .increment(1);
            return None;
        }
        let why = ask_reason(self.last_search, to, around.now_ms);
        let Some(paths) = around.paths else {
            self.next_path_ms = around.now_ms + wait_ms;
            metrics::counter!(METRIC_PATH_ASKS, "purpose" => purpose_label, "why" => why)
                .increment(1);
            self.last_search = Some(LastSearch {
                asked_ms: around.now_ms,
                to,
                end: SearchEnd::Waiting,
            });
            return Some(find_path(around.ground, from, to, max_slope, self.off_map));
        };
        let Some(id) = paths.ask(
            around.entity,
            from,
            to,
            max_slope,
            self.body_radius_m,
            self.off_map,
        ) else {
            // Undying (path asks): the pool filled between the look and the ask: as a full one.
            metrics::counter!(METRIC_PATH_ASKS, "purpose" => purpose_label, "why" => "deferred")
                .increment(1);
            return None;
        };
        self.next_path_ms = around.now_ms + wait_ms;
        metrics::counter!(METRIC_PATH_ASKS, "purpose" => purpose_label, "why" => why).increment(1);
        self.last_search = Some(LastSearch {
            asked_ms: around.now_ms,
            to,
            end: SearchEnd::Waiting,
        });
        tracing::debug!(
            target: crate::mob_path::PATH_ASK_LOG,
            mob = around.entity,
            id,
            archetype = self.archetype,
            purpose = purpose_label,
            why,
            misses = self.path_misses,
            off_map = self.off_map,
            chased = self.target.unwrap_or(0),
            distance_m = from.horizontal_distance(to),
            "path ask"
        );
        self.pending_path = Some(PendingPath {
            id,
            asked_ms: around.now_ms,
            purpose,
            from,
            to,
        });
        None
    }

    /// Whether a way search reaches `to` from `at` (its answer and how long it holds): a way
    /// that ends at the target serves the mob's next move to it. A mob whose last search is not
    /// [`PATH_RETRY_MS`] old, or whose search runs off the tick, keeps its last answer.
    fn search_reach(
        &mut self,
        around: &Surroundings<'_>,
        at: Position,
        to: Position,
        max_slope: Option<f32>,
    ) -> (bool, f32) {
        let last = (
            self.reach.is_some_and(|check| check.reachable),
            REACH_RECHECK_M,
        );
        let held = self.unreachable.is_some_and(|(spot, until_ms)| {
            around.now_ms < until_ms
                && spot.horizontal_distance(to) < PATH_RECHECK_M
                && (spot.z - to.z).abs() < PATH_RECHECK_M
        });
        if held {
            return (false, PATH_RECHECK_M);
        }
        if around.now_ms < self.next_path_ms {
            return last;
        }
        match self.ask_path(around, PathPurpose::Reach, at, to, max_slope) {
            Some(plan) => (self.reach_found(to, around.now_ms, plan), PATH_RECHECK_M),
            None => last,
        }
    }

    /// Takes the way of a reach search to `to` asked at `asked_ms`: whether it ends at the
    /// target, and then the way to walk; without one, no reach search to there for
    /// [`UNREACHABLE_HOLD_MS`].
    fn reach_found(&mut self, to: Position, asked_ms: u64, plan: Option<PathPlan>) -> bool {
        let plan = plan.filter(|plan| plan.complete);
        let reachable = plan.is_some();
        self.search_ended(to, reachable);
        if reachable {
            self.path = plan;
            self.unreachable = None;
        } else {
            self.unreachable = Some((to, asked_ms.saturating_add(UNREACHABLE_HOLD_MS)));
        }
        reachable
    }

    /// A way search to `goal` ended: one that `found` a whole way ends the longer waits, one
    /// that found none makes the next wait longer ([`PATH_BACKOFF_DOUBLINGS`]).
    fn search_ended(&mut self, goal: Position, found: bool) {
        if let Some(last) = &mut self.last_search
            && last.end == SearchEnd::Waiting
        {
            last.end = if found {
                SearchEnd::Found
            } else {
                SearchEnd::Missed
            };
        }
        if found {
            self.path_misses = 0;
            self.missed_goal = None;
        } else {
            self.path_misses = self.path_misses.saturating_add(1);
            self.missed_goal = Some(goal);
        }
    }

    /// A way from `at` to `goal` when the straight move failed ([`Self::way_found`]). `false`
    /// when no way is found or the last search is not [`PATH_RETRY_MS`] old; `true` too while
    /// the mob waits for its search off the tick.
    fn plan_way(
        &mut self,
        ai: &MobAi,
        around: &Surroundings<'_>,
        at: Position,
        goal: Position,
    ) -> bool {
        if around.now_ms < self.next_path_ms {
            return self
                .pending_path
                .is_some_and(|pending| pending.purpose == PathPurpose::Way);
        }
        let max_slope = ai.arch(self.archetype).and_then(|arch| arch.max_slope_deg);
        match self.ask_path(around, PathPurpose::Way, at, goal, max_slope) {
            Some(plan) => self.way_found(ai, goal, plan),
            None => true,
        }
    }

    /// Takes the way a search found to `goal`. A mob on its way home with no way found over the
    /// walk map goes off the map: its next search and its moves are without the map until its
    /// reset ends (the map never holds a mob away from its home). With no way found without the
    /// map either, it walks its trail of the way out back. Whether it has a way, or searches on.
    fn way_found(&mut self, ai: &MobAi, goal: Position, plan: Option<PathPlan>) -> bool {
        let complete = plan.as_ref().is_some_and(|plan| plan.complete);
        self.search_ended(goal, complete);
        if !complete && !self.off_map && self.resetting(ai) {
            self.off_map = true;
            self.next_path_ms = 0;
            self.path = None;
            return true;
        }
        let plan = if complete || !self.resetting(ai) || self.trail.is_empty() {
            plan
        } else {
            let mut points: Vec<Position> = self.trail.iter().rev().copied().collect();
            points.push(goal);
            Some(PathPlan {
                goal,
                points,
                next: 0,
                complete: true,
                off_map: self.off_map,
            })
        };
        self.path = plan;
        self.path.is_some()
    }

    /// The players of `seen` that the mob at `at` hears at `now_ms`: those within
    /// [`HEARING_M`] that moved at [`HEARD_SPEED_MPS`] or more since it last placed them, at
    /// least [`HEARING_SAMPLE_MS`] ago. A player it places for the first time is not heard yet.
    fn hears(&mut self, at: Position, seen: &[Seen], now_ms: u64) -> Vec<u64> {
        let near = |player: &&Seen| player.position.horizontal_distance(at) <= HEARING_M;
        self.heard
            .retain(|(entity, ..)| seen.iter().filter(near).any(|p| p.entity == *entity));
        let mut heard = Vec::new();
        for player in seen.iter().filter(near) {
            let Some((_, from, since_ms)) = self
                .heard
                .iter_mut()
                .find(|(entity, ..)| *entity == player.entity)
            else {
                self.heard.push((player.entity, player.position, now_ms));
                continue;
            };
            let elapsed_ms = now_ms.saturating_sub(*since_ms);
            if elapsed_ms < HEARING_SAMPLE_MS {
                continue;
            }
            // A time of about half a second.
            #[allow(clippy::cast_precision_loss, reason = "a time of about half a second")]
            let speed_mps =
                from.horizontal_distance(player.position) / (elapsed_ms as f32 / MS_PER_S);
            if speed_mps >= HEARD_SPEED_MPS {
                heard.push(player.entity);
            }
            (*from, *since_ms) = (player.position, now_ms);
        }
        heard
    }

    /// Keeps the mob's place `at` in its trail while it fights (each [`TRAIL_STEP_M`]).
    fn keep_trail(&mut self, ai: &MobAi, at: Position) {
        if self.target.is_none() || self.resetting(ai) {
            return;
        }
        if self
            .trail
            .last()
            .is_some_and(|last| last.horizontal_distance(at) < TRAIL_STEP_M)
        {
            return;
        }
        self.trail.push(at);
        if self.trail.len() > TRAIL_MAX {
            let mut keep = false;
            self.trail.retain(|_| {
                keep = !keep;
                keep
            });
        }
    }

    /// The task `task` of `slot` that a move plays starts at `now_ms` (a `NavigationAction`):
    /// what it shows and the damage windows of its action, which wait for the run's arrival
    /// ([`ON_CONTACT_MS`]) when they have no end.
    fn start_move_action(
        &mut self,
        ai: &MobAi,
        tags: &[NameId],
        slot: Slot,
        task: NameId,
        now_ms: u64,
    ) {
        self.show(ai, slot, task, now_ms);
        // Undying (T390): the action a move plays ends the one before it, as a played task's
        // does ([`Self::play`]): its windows go with it. Kept, a charge started again before it
        // arrived left its contact window, and every one of them struck at the next arrival
        // (live 2026-12-03 06:47:34.564, build 0012: one mob hit a bot six times for 992 in
        // one tick; 29 of 550 mob landings on sim-2 hit more than once).
        self.end_attack();
        let moved = self.shown.and_then(|shown| ai.cage_action(shown.action));
        if let Some(cage) = moved {
            self.open_windows(ai, tags, cage, now_ms, None, true);
        }
    }

    /// The run gets to its target at `now_ms`: the windows that waited for it are due.
    fn contact(&mut self, now_ms: u64) {
        for window in &mut self.windows {
            if window.at_ms == ON_CONTACT_MS {
                window.at_ms = now_ms;
            }
        }
    }

    /// The attack it plays ends: its damage windows, its homing clips and its root motion with
    /// it.
    fn end_attack(&mut self) {
        self.windows.clear();
        self.homing.clear();
        self.root = None;
    }

    /// One step at `now_ms` of the homing clips and the root motion of the action it plays, for
    /// a mob at `at` whose target stands at `target`; a `rooted` mob only turns. A mob that its
    /// tree moves is neither homed nor moved by its root (the move steers it).
    ///
    /// The root moves the mob in the steps that no homing clip moves it, by the same floor rule
    /// (`floor_line` on its ground: no solid, no ledge, no place the walk map closes); a step the
    /// floor stops ends the root motion, and neither a homing nor a root step takes it into its
    /// target's body ([`held_by_body`]). Inferred from the retail knife attacks of the chaplain
    /// (`Playthrough_Part_01`, `Attack_Close_1H_Knife_01`): in 3 of its 5 starts the body went
    /// 1.06 to 2.08 m in its homing clip's move (from 0.15 s, over 0.33 to 0.5 s), then drifted
    /// 0.5 to 0.8 m more at the slow pace of its root up to 0.8 to 1.3 s; a homing move that also
    /// took the root's step would overshoot the clip's `MoveToDistance`.
    fn home_in(
        &mut self,
        ai: &MobAi,
        at: &mut Position,
        target: Option<Position>,
        ground: &dyn Ground,
        now_ms: u64,
        rooted: bool,
    ) {
        if self.motion.is_some() {
            // The steps that the move takes pass by the root.
            if let Some(run) = self.root.as_mut() {
                run.step(now_ms, self.yaw);
            }
            return;
        }
        let max_slope = ai.arch(self.archetype).and_then(|arch| arch.max_slope_deg);
        let floor = |from: Position, to: Position| {
            floor_line(ground, from, to, max_slope).map(|end| stand_after_move(ground, end))
        };
        let mut body = Body {
            position: *at,
            yaw: self.yaw,
        };
        mob_homing::step(&mut self.homing, now_ms, &mut body, target, rooted, &floor);
        let contact = contact_m(ai, self.archetype);
        if let Some(held) =
            target.and_then(|target| held_by_body(*at, body.position, target, contact))
        {
            body.position = held;
        }
        let homed = body.position != *at;
        if let Some(run) = self.root.as_mut() {
            let [east, north] = run.step(now_ms, body.yaw);
            let goal = Position {
                x: body.position.x + east,
                y: body.position.y + north,
                z: body.position.z,
            };
            let goal = target
                .and_then(|target| held_by_body(body.position, goal, target, contact))
                .unwrap_or(goal);
            if !rooted
                && !homed
                && goal.horizontal_distance(body.position) > ROOT_STEP_EPSILON_M
            {
                match floor(body.position, goal) {
                    Some(end) => body.position = end,
                    None => self.root = None,
                }
            }
        }
        if body
            != (Body {
                position: *at,
                yaw: self.yaw,
            })
        {
            *at = body.position;
            self.yaw = body.yaw;
            self.turned = true;
        }
    }

    fn motion_goal(&self) -> Option<Position> {
        match self.motion?.kind {
            MotionKind::To(goal) => Some(goal),
            MotionKind::Follow { goal, .. } => goal.map(|(point, _)| point),
            MotionKind::Strafe { .. } | MotionKind::Away => None,
        }
    }

    /// Where a mob at `at` that flees its target `target`, else where it was last hit, steers
    /// to ([`MotionKind::Away`]): [`FLEE_AHEAD_M`] on, straight away from it. `None` when it has
    /// fled past the distance of its ambient vision (none: at once), or has nothing to flee.
    fn flight_goal(
        &self,
        ai: &MobAi,
        at: Position,
        target: Option<TargetView>,
    ) -> Option<Position> {
        let from = target.map(|target| target.position).or(self.last_damage)?;
        let far_m = self.vision(ai, false).map_or(0.0, |(_, distance)| distance);
        (at.horizontal_distance(from) < far_m)
            .then(|| ahead(at, yaw_toward(from, at), FLEE_AHEAD_M))
    }

    /// Whether the mob is in a leash reset (it walks home and sees no player).
    fn resetting(&self, ai: &MobAi) -> bool {
        self.statuses.iter().any(|status| {
            Some(*status) == ai.names.reset || Some(*status) == ai.names.reset_no_heal
        })
    }

    /// Picks the target (the targeting profile's curve formula is Unknown, study section 3.2;
    /// this rule is Inferred): a mob in a leash reset has none (it walks home); a target is kept
    /// while the mob may see it (the sim's wake radius), and while locked
    /// (`LockTargetSelection`); else the top threat that it may see; else, for a mob that is not
    /// `passive`, the nearest player in its ambient vision cone (the slice profile: the angle
    /// from its facing to each side, and its distance).
    ///
    /// The combat vision distance does not end a chase (Observed, `aggro/chase.py` over the 19
    /// MSQ ledgers, 2026-11-12: of 147 retail mobs that walked home alive, half still ran at the
    /// player when it was 28.6 m or more away, a quarter at 40.1 m or more, for example a
    /// skeleton at 70.5 m in MSQ13-lv56 before its walk home at 1,211,901 ms and a boar at 56 m
    /// in MSQ5-lv25 before 1,343,598 ms; both slices have a 30 m combat vision). The walk home
    /// came 60 to 80 m from the mob's first place in 76 of the 147 (median 66.7 m): the tree's
    /// `DistanceLeash` on `CombatLeashDistance` (70 m on most slices) ends the chase, so the
    /// held target is kept to it.
    ///
    /// The cone's angle is the slice's `m_visionAngle` from the facing to each side, not the
    /// cone's full width (Observed, `aggro/hazard.py`, 2026-11-12: the mobs of a 75 deg / 12 m
    /// profile alerted 3.8 to 12 m away at 37.5 to 75 deg from their facing 7 times in 193 s of
    /// exposure there, at 75 to 120 deg once in 269 s and at 120 to 180 deg never in 318 s (with
    /// the full-width reading, a cone of 37.5 deg to each side, the 7 could not be); the
    /// 50 deg / 18 m mobs alerted
    /// at 37.5 to 60 deg 3 times and never at 60 to 180 deg within 18 m).
    fn perceive(
        &mut self,
        ai: &MobAi,
        at: Position,
        passive: bool,
        around: &Surroundings<'_>,
    ) -> Perceived {
        let combat = self.vision(ai, true);
        let open: Vec<Seen> = around
            .seen
            .iter()
            .filter(|player| !self.spared.contains(&player.entity))
            .copied()
            .collect();
        let seen: &[Seen] = if self.resetting(ai) { &[] } else { &open };
        let near = |entity: u64| seen.iter().find(|player| player.entity == entity).copied();
        let had = self.target;
        if self.target.is_some_and(|target| near(target).is_none()) {
            self.target = None;
            self.target_reason = Some(TargetReason::OutOfSight);
        }
        if !(self.locked && self.target.is_some()) {
            while let Some(top) = self.threat.top() {
                if near(top).is_some() {
                    if self.target != Some(top) {
                        self.target_reason = Some(TargetReason::Threat);
                    }
                    self.target = Some(top);
                    break;
                }
                self.threat.forget(top);
            }
        }
        if self.target.is_none()
            && !passive
            && let Some((angle_deg, distance_m)) = self.vision(ai, false)
        {
            let heard = self.hears(at, seen, around.now_ms);
            let yaw = self.yaw;
            let in_sight = |player: &Seen| {
                let distance = player.position.horizontal_distance(at);
                let bearing = yaw_gap(yaw, yaw_toward(at, player.position)).abs();
                distance <= IMMEDIATE_VICINITY_M
                    || (distance <= distance_m && bearing.to_degrees() <= angle_deg)
            };
            let now_ms = around.now_ms;
            let near =
                |player: &Seen| player.position.horizontal_distance(at) <= IMMEDIATE_VICINITY_M;
            self.noticing
                .retain(|(entity, ..)| seen.iter().any(|p| p.entity == *entity && in_sight(p)));
            for player in seen.iter().filter(|player| in_sight(player)) {
                let close = near(player);
                match self.noticing.iter_mut().find(|(e, ..)| *e == player.entity) {
                    Some((_, _, since)) => {
                        if !close {
                            *since = u64::MAX;
                        } else if *since == u64::MAX {
                            *since = now_ms;
                        }
                    }
                    None => self.noticing.push((
                        player.entity,
                        now_ms,
                        if close { now_ms } else { u64::MAX },
                    )),
                }
            }
            let noticing = &self.noticing;
            let (sight_hold, vicinity_hold) = ai.notice_holds(self.archetype);
            let held = |player: &Seen| {
                noticing.iter().any(|(entity, sight, close)| {
                    *entity == player.entity
                        && (now_ms.saturating_sub(*sight) >= sight_hold
                            || (*close != u64::MAX
                                && now_ms.saturating_sub(*close) >= vicinity_hold))
                })
            };
            let noticed = seen
                .iter()
                .filter(|player| {
                    (in_sight(player) && held(player)) || heard.contains(&player.entity)
                })
                .min_by(|a, b| {
                    let da = a.position.horizontal_distance(at);
                    let db = b.position.horizontal_distance(at);
                    da.total_cmp(&db).then(a.entity.cmp(&b.entity))
                });
            self.target = noticed.map(|player| player.entity);
            self.target_reason = noticed
                .map(|player| {
                    if in_sight(player) {
                        TargetReason::Sight
                    } else {
                        TargetReason::Hearing
                    }
                })
                .or(self.target_reason);
        }
        if self.target.is_some() && had.is_none() {
            // The fight takes over from the damage reaction (Inferred).
            self.last_damage = None;
        }
        if self.target != had {
            // The time since the target was reachable counts from its pick (module notes).
            // Counted from the sim's start, a target out of reach at its first sight sent the
            // mob home at once: `UnreachableTargetLeash` (node 239, `Time_Since_Target_Reachable
            // > 6`) took the risen of archetype 530 home 4.47 m from its spawn by `LeashOrDie`
            // (node 219) again and again, `since_reachable_ms=None` (live 2026-11-12 13:23:58).
            self.reachable_ms = self.target.map(|_| around.now_ms);
        }
        let max_slope = ai.arch(self.archetype).and_then(|arch| arch.max_slope_deg);
        let target = self.target.and_then(near).map(|player| {
            let position = self.manual.unwrap_or(player.position);
            let distance_m = position.horizontal_distance(at);
            let gap = yaw_gap(self.yaw, yaw_toward(at, position));
            let reachable = (distance_m <= CLOSE_TARGET_M
                && (position.z - at.z).abs() <= CLOSE_TARGET_RISE_M)
                || self
                    .reach
                    .and_then(|check| check.answer(at, position))
                    .unwrap_or_else(|| {
                        let started = std::time::Instant::now();
                        let straight = reaches(around.ground, at, position, max_slope);
                        tick_ground::count(&tick_ground::REACH, started);
                        let (reachable, recheck_m) =
                            if straight {
                                (true, REACH_RECHECK_M)
                            } else {
                                self.search_reach(around, at, position, max_slope)
                            };
                        self.reach = Some(ReachCheck {
                            from: at,
                            to: position,
                            reachable,
                            recheck_m,
                        });
                        reachable
                    });
            if reachable {
                self.reachable_ms = Some(around.now_ms);
            }
            TargetView {
                position,
                gap_m: capsule_gap_m(distance_m, ai.collider_radius_m(self.archetype)),
                angle_deg: gap.to_degrees(),
                visible: combat.is_none_or(|(_, distance)| distance_m <= distance),
                reachable,
            }
        });
        self.target_at = target.map(|target| target.position);
        if target.is_none() {
            self.reachable_ms = None;
        }
        let nearest_m = around
            .seen
            .iter()
            .map(|player| player.position.horizontal_distance(at))
            .fold(f32::INFINITY, f32::min);
        let candidates = seen
            .iter()
            .filter(|player| {
                combat
                    .is_none_or(|(_, distance)| player.position.horizontal_distance(at) <= distance)
            })
            .count();
        Perceived {
            target,
            nearest_m,
            candidates: u32::try_from(candidates).unwrap_or(u32::MAX),
        }
    }

    /// The world view of this state.
    fn view<'a>(&'a self, ai: &'a MobAi, at: Position, now_ms: u64, passive: bool) -> View<'a> {
        View {
            ai,
            state: self,
            at,
            now_ms,
            passive,
            target: None,
            candidates: 0,
            health_share: 1.0,
            ground: None,
            picks: Cell::new(self.picks),
            others: Others::NONE,
            seen: &[],
            held: None,
        }
    }

    /// The tag filter of the innermost action target tracker it runs: the tracker's
    /// `TargetTagFilter`, else that of its `ActionTarget`.
    fn tracker_filter(&self, ai: &MobAi) -> Option<NameId> {
        let node = *self.trackers.last()?;
        let NodeKind::ActionTargetTracker { params, .. } = &ai.data().node(node).kind else {
            return None;
        };
        [params.tag_filter, params.target.tag_filter]
            .into_iter()
            .find(|tag| !ai.name(*tag).is_empty())
    }

    /// The other mobs a remote action of the mob at `at` acts on: the tagged mobs of `others`
    /// (but itself) with the tag of `target`'s `TargetTagFilter`, else of the innermost tracker's,
    /// nearest first and at most `m_maxTargets` of them when set; target `index` of them inside a
    /// `ForEachTargetDecorator`, else all of them with `all`, else the nearest. Inferred: the
    /// targeting profile's curves are Unknown, so the nearest go first; an action with no tag
    /// takes the mob's players, on which the sim runs no remote action (a player's slice
    /// triggers and blackboard are Unknown), so it has none.
    fn remote_targets(
        &self,
        ai: &MobAi,
        at: Position,
        others: Others<'_>,
        target: Option<&ActionTarget>,
        all: bool,
        index: Option<u32>,
    ) -> Vec<u64> {
        let own = target
            .map(|target| target.tag_filter)
            .filter(|tag| !ai.name(*tag).is_empty());
        let Some(tag) = own.or_else(|| self.tracker_filter(ai)) else {
            return Vec::new();
        };
        let mut found: Vec<&TaggedMob> = others
            .tagged
            .iter()
            .filter(|mob| mob.entity != others.entity && mob.tags.contains(&tag))
            .collect();
        found.sort_by(|a, b| {
            let (da, db) = (
                a.position.horizontal_distance(at),
                b.position.horizontal_distance(at),
            );
            da.total_cmp(&db).then(a.entity.cmp(&b.entity))
        });
        let max = target
            .and_then(|target| target.limits.max_targets.number(&NoBoard))
            .filter(|max| *max > 0.0);
        if let Some(max) = max {
            // A handful of targets.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a handful of targets"
            )]
            found.truncate(max as usize);
        }
        let entities = found.into_iter().map(|mob| mob.entity);
        match index {
            Some(index) => entities.skip(index as usize).take(1).collect(),
            None if all => entities.collect(),
            None => entities.take(1).collect(),
        }
    }

    /// The tags after `operations` (`UpdateNWTags`: add or remove each tag); `None` when a
    /// strict operation changes nothing (Inferred from `PerformStrictOperation`: a strict add of a
    /// tag the mob has, or a strict remove of one it lacks, fails the node).
    fn tags_after<'a>(
        &self,
        operations: impl IntoIterator<Item = &'a TagOperation>,
    ) -> Option<Vec<NameId>> {
        let mut tags = self.nw_tags.clone();
        for operation in operations {
            let has = tags.contains(&operation.tag);
            if operation.strict && has == operation.add {
                return None;
            }
            if operation.add && !has {
                tags.push(operation.tag);
            } else if !operation.add {
                tags.retain(|tag| *tag != operation.tag);
            }
        }
        Some(tags)
    }

    /// Fires the damage, ranged and spell windows of mob `entity` that are due at `now_ms`.
    fn fire_windows(&mut self, ai: &MobAi, entity: u64, now_ms: u64, thought: &mut Thought) {
        let (due, later): (Vec<Window>, Vec<Window>) = self
            .windows
            .iter()
            .partition(|window| now_ms >= window.at_ms);
        self.windows = later;
        let Some(arch) = ai.arch(self.archetype) else {
            return;
        };
        let table = arch.damage_table_id.map(|table| ai.name(table).to_owned());
        let target = self.target.zip(self.target_at);
        for window in due {
            match window.act {
                WindowAct::Cast(cast) => thought.casts.push(SpellCast {
                    spell: ai.name(cast.spell).to_owned(),
                    target,
                    aim: cast.aim,
                    speed_mps: cast.speed_mps,
                    table: table.clone(),
                }),
                WindowAct::Strike {
                    row,
                    reach,
                    ranged,
                    open_ms,
                    hit,
                    root_at,
                    root_box,
                } => {
                    // With no target of its own, its structure attack strikes its objective.
                    // Undying (T390): a swing strikes the target it started at; the swing came
                    // around at it, not at a player that took the mob's threat during it.
                    // Observed: in the passive runs of 2026-12-03, 2 to 29 % of the damage
                    // windows judged a new target 3 to 6 m away while the first stood in the
                    // swing (archetype 599 `Attack_Swipe_R` at a bot 0.27 m away, then judged
                    // at another 3.1 m away: out of reach).
                    // A mob that lost its target strikes none.
                    let swung = match (self.swing_target, target) {
                        (Some((first, _)), Some((now, at))) if first == now => Some((now, at)),
                        (Some(first), Some(_)) => Some(first),
                        (_, now) => now,
                    };
                    let struck = swung.or(self.attack_objective);
                    let (Some((target, target_at)), Some(table)) = (struck, &table) else {
                        tracing::debug!(
                            mob = entity,
                            attack = ai.name(row),
                            reason = if struck.is_none() {
                                "no target"
                            } else {
                                "no damage table"
                            },
                            "mob attack not started"
                        );
                        continue;
                    };
                    thought.hits.push(WindowHit {
                        target,
                        target_at,
                        strike: Strike {
                            table: table.clone(),
                            row: ai.name(row).to_owned(),
                            weapon: arch.weapon_item.map(|item| ai.name(item).to_owned()),
                            reach,
                            ranged: ranged.map(|ranged| RangedClip {
                                attack: ai.name(ranged.attack).to_owned(),
                                slice: ranged.slice.map(|slice| ai.name(slice).to_lowercase()),
                                lead: ranged.lead,
                                lead_max_rad: ranged.lead_max_rad,
                                speed_mps: ranged.speed_mps,
                            }),
                            open_until_ms: (open_ms > 0).then(|| now_ms.saturating_add(open_ms)),
                            one_hit: hit,
                            root_at,
                            root_box,
                        },
                    });
                }
            }
        }
    }

    /// The task `task` of `slot` starts playing: the root motion of the action before it ends.
    fn show(&mut self, ai: &MobAi, slot: Slot, task: NameId, now_ms: u64) {
        self.root = None;
        let data = ai.data();
        let Some(action) = ai
            .arch(self.archetype)
            .and_then(|arch| data.grids.get(arch.grid? as usize))
            .and_then(|grid| grid.action(task))
        else {
            return;
        };
        self.serial = self.serial.wrapping_add(1);
        self.shown = Some(Shown {
            action,
            started_ms: now_ms,
            serial: self.serial,
        });
        self.task_slot = Some(slot);
    }

    /// A CAGE task starts: what it shows, its turn, and the damage windows of the fragment entries
    /// the mob plays, its body's and its weapon's (their `CAGE-Damage` clips: start and `DamageTableRow`; the reach comes from
    /// the clip's shape and the entry's `Homing`, see [`window_reach`]).
    #[allow(
        clippy::too_many_arguments,
        reason = "the fields of a PlayTask command"
    )]
    fn play(
        &mut self,
        ai: &MobAi,
        tags: &[NameId],
        slot: Slot,
        task: NameId,
        action: u32,
        done_at_ms: Option<u64>,
        now_ms: u64,
    ) {
        self.show(ai, slot, task, now_ms);
        self.end_attack();
        self.turn = None;
        self.swing_target = self.target.zip(self.target_at);
        let Some(cage) = ai.cage_action(action) else {
            return;
        };
        if cage.facing.is_some() {
            // Inferred: the animation turns the body over the action (retail `Combat_Turn` 1632
            // and 1683 ms for 77 to 107 degrees, trace finding a).
            self.turn = done_at_ms.map(|end| (now_ms, end, self.yaw));
        }
        self.open_windows(ai, tags, cage, now_ms, done_at_ms, false);
        // The body entry it plays, as its windows ([`Self::open_windows`]).
        self.root = cage.motion_multiplier.and_then(|multiplier| {
            let motion = cage
                .variant(&|tag| tags.contains(&tag))?
                .root_motion
                .clone()?;
            Some(RootRun::new(motion, multiplier * self.scale, now_ms))
        });
    }

    /// The damage windows, ranged clips and homing clips of `cage`, which starts at `now_ms`
    /// and ends at `ends_ms` (`None`: Unknown), for a mob with the tags `tags`. An action that a
    /// move plays (`moving`, a `NavigationAction`: the boar's `Attack_Charge`) keeps a damage
    /// clip without an end open for the whole run: it strikes when the run gets to its target
    /// ([`ON_CONTACT_MS`]).
    #[allow(
        clippy::too_many_arguments,
        reason = "the action, its times and how it plays"
    )]
    fn open_windows(
        &mut self,
        ai: &MobAi,
        tags: &[NameId],
        cage: &CageAction,
        now_ms: u64,
        ends_ms: Option<u64>,
        moving: bool,
    ) {
        let has_tag = |tag| tags.contains(&tag);
        // The weapon's `WeaponContext` scope plays the fragment from the weapon's database
        // beside the body. Its windows count only when the body's entry has no `CAGE-Damage`
        // clip (Inferred: 449 tasks hold damage clips in both, mostly the same count, as one hit
        // written twice; Janszoon's axe hits are only in the weapon's database).
        let body = cage
            .variant(&has_tag)
            .map_or(&[][..], |variant| &variant.windows[..]);
        let weapon = cage
            .weapon_variant(&has_tag)
            .map_or(&[][..], |variant| &variant.windows[..]);
        let is_damage = |window: &&ProcWindow| Some(window.kind) == ai.names.damage_clip;
        // Undying (mob behaviour 4): a mob with two weapons plays the weapon database's
        // `Offhand` entry for its off-hand weapon beside the main one. Observed: the retail
        // ancient guardian's `Attack_DualSickle_DoubleSlash_L` (main `atkL` at 0.367 s, off-hand
        // `atkR` at 0.533 s) hit 21 of 81 times twice, the hits 150 ms apart.
        let offhand = ai
            .names
            .offhand_tag
            .and_then(|tag| {
                cage.weapon_variant(&|t| t == tag || has_tag(t))
                    .filter(|variant| variant.tags.contains(&tag))
            })
            .map_or(&[][..], |variant| &variant.windows[..]);
        let both: Vec<ProcWindow>;
        let windows = if body.iter().any(|window| is_damage(&window)) {
            body
        } else if offhand.iter().any(|window| is_damage(&window)) {
            both = weapon.iter().chain(offhand).cloned().collect();
            &both[..]
        } else {
            weapon
        };
        // The homing clips of one database, as the damage clips (the body's first).
        let is_homing = |window: &&ProcWindow| Some(window.kind) == ai.names.homing_clip;
        let homing_windows = if body.iter().any(|window| is_homing(&window)) {
            body
        } else {
            weapon
        };
        let clips: Vec<HomingClip> = homing_windows
            .iter()
            .filter(is_homing)
            .map(|window| {
                HomingClip::from_params(
                    window.start_s,
                    window.end_s,
                    window
                        .params
                        .iter()
                        .map(|(name, value)| (ai.name(*name), ai.name(*value))),
                )
            })
            .collect();
        self.homing = clips
            .iter()
            .map(|clip| HomingRun::new(*clip, now_ms, ends_ms))
            .collect();
        let homing = clips.first();
        // Undying (T390): the clips of one `DamageKey` that start together are one hit made of
        // several shapes (`Attack_Slash_Left`: capsules of `atk1` at 0.625 s on two joints); a
        // target that any of them reaches takes it once (`SimWorld::mob_hits`). A key that
        // starts again later is a hit of its own.
        let mut keyed: Vec<((NameId, u32), u32)> = Vec::new();
        for window in once_each(windows).filter(is_damage) {
            let Some(row) = param_of(window, ai.names.damage_row) else {
                continue;
            };
            // Undying (T390): a clip on the mob itself (`DamageSelf`: the bomber's
            // `Spell_Self_Destruct_Hit_Self`) does not strike its target.
            if param_of(window, ai.names.damage_self).map(|value| ai.name(value))
                == Some(PARAM_TRUE)
            {
                continue;
            }
            let hit = param_of(window, ai.names.damage_key)
                .filter(|key| !ai.name(*key).trim().is_empty())
                .map(|key| {
                    let at = (key, window.start_s.to_bits());
                    if let Some((_, hit)) = keyed.iter().find(|(known, _)| *known == at) {
                        *hit
                    } else {
                        self.hits_opened = self.hits_opened.wrapping_add(1);
                        keyed.push((at, self.hits_opened));
                        self.hits_opened
                    }
                });
            // Seconds of a fragment.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "seconds of a fragment"
            )]
            let starts_ms = now_ms + (window.start_s * MS_PER_S).round() as u64;
            // The clip's length: the swing may still reach its target while it is open.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "seconds of a fragment"
            )]
            let open_ms = window.end_s.map_or(0, |end_s| {
                ((end_s - window.start_s).max(0.0) * MS_PER_S).round() as u64
            });
            let at_ms = if moving && window.end_s.is_none() {
                ON_CONTACT_MS
            } else {
                starts_ms
            };
            self.windows.push(Window {
                at_ms,
                act: WindowAct::Strike {
                    row,
                    reach: scaled(
                        window_reach(ai, shaped(ai, window, weapon), homing),
                        self.scale,
                    ),
                    ranged: None,
                    open_ms,
                    hit,
                    root_at: root_place(ai, shaped(ai, window, weapon))
                        .map(|[right, ahead]| [right * self.scale, ahead * self.scale]),
                    root_box: root_place(ai, shaped(ai, window, weapon))
                        .and_then(|_| root_box(ai, shaped(ai, window, weapon)))
                        .map(|[right, ahead]| [right * self.scale, ahead * self.scale]),
                },
            });
        }
        // A ranged clip written in both databases is one shot, as a damage clip.
        let is_ranged = |window: &&ProcWindow| Some(window.kind) == ai.names.ranged_clip;
        let ranged_windows = if body.iter().any(|window| is_ranged(&window)) {
            body
        } else {
            weapon
        };
        for window in once_each(ranged_windows).filter(is_ranged) {
            let (Some(row), Some(attack)) = (
                param_of(window, ai.names.damage_row),
                param_of(window, ai.names.ranged_attack),
            ) else {
                continue;
            };
            let text = |name| param_of(window, name).map(|value| ai.name(value).trim());
            // Undying (T147): without a `SliceOverride` the shot is the ammo's (or the weapon
            // item's own) projectile, so viewers are sent its entity.
            let ammo = || {
                let arch = ai.arch(self.archetype)?;
                if text(ai.names.use_ammo) == Some(PARAM_TRUE) {
                    arch.ammo_projectile(param_of(window, ai.names.ammo_slot)?)
                } else {
                    arch.weapon_projectile
                }
            };
            // Seconds of a fragment.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "seconds of a fragment"
            )]
            let at_ms = now_ms + (window.start_s * MS_PER_S).round() as u64;
            self.windows.push(Window {
                at_ms,
                act: WindowAct::Strike {
                    row,
                    reach: window_reach(ai, window, homing),
                    ranged: Some(RangedWindow {
                        attack,
                        slice: param_of(window, ai.names.slice_override)
                            .filter(|slice| !ai.name(*slice).trim().is_empty())
                            .or_else(ammo),
                        lead: text(ai.names.lead_target) == Some(PARAM_TRUE),
                        lead_max_rad: text(ai.names.lead_max_angle)
                            .and_then(|degrees| degrees.parse::<f32>().ok())
                            .unwrap_or(0.0)
                            .to_radians(),
                        speed_mps: text(ai.names.projectile_speed)
                            .and_then(|speed| speed.parse::<f32>().ok())
                            .filter(|speed| *speed > 0.0),
                    }),
                    open_ms: 0,
                    hit: None,
                    root_at: None,
                    root_box: None,
                },
            });
        }
        // A spell clip written in both databases is one cast, as a damage clip.
        let is_cast = |window: &&ProcWindow| Some(window.kind) == ai.names.cast_clip;
        let cast_windows = if body.iter().any(|window| is_cast(&window)) {
            body
        } else {
            weapon
        };
        for window in cast_windows.iter().filter(is_cast) {
            let Some(spell) = param_of(window, ai.names.spell_name) else {
                continue;
            };
            let text = |name| param_of(window, name).map(|value| ai.name(value).trim());
            // Seconds of a fragment.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "seconds of a fragment"
            )]
            let at_ms = now_ms + (window.start_s * MS_PER_S).round() as u64;
            self.windows.push(Window {
                at_ms,
                act: WindowAct::Cast(CastWindow {
                    spell,
                    aim: text(ai.names.aim_at_target) == Some(PARAM_TRUE),
                    speed_mps: text(ai.names.projectile_speed)
                        .and_then(|speed| speed.parse::<f32>().ok())
                        .unwrap_or(0.0),
                }),
            });
        }
    }

    /// The moves of the motion and the turn of a facing task over `dt_s`; the end of a motion
    /// goes to `brain`.
    fn move_and_turn(
        &mut self,
        ai: &MobAi,
        brain: &mut Brain,
        at: &mut Position,
        target: Option<TargetView>,
        around: &Surroundings<'_>,
        dt_s: f32,
    ) {
        let now_ms = around.now_ms;
        self.off_map &= self.resetting(ai);
        // A way found without the walk map is walked without it.
        let off_map = self.off_map || self.path.as_ref().is_some_and(|plan| plan.off_map);
        let plain = OffMap(around.ground);
        let ground: &dyn Ground = if off_map { &plain } else { around.ground };
        if let Some((start_ms, end_ms, from_yaw)) = self.turn {
            let facing = self
                .shown
                .and_then(|shown| ai.cage_action(shown.action))
                .and_then(|action| action.facing);
            let toward = match (facing, target) {
                (Some(FacingMode::AngleToTarget), Some(target)) => {
                    Some(yaw_toward(*at, target.position))
                }
                _ => self.motion_goal().map(|goal| yaw_toward(*at, goal)),
            };
            if let Some(toward) = toward {
                // A share of a turn of a second or two.
                #[allow(clippy::cast_precision_loss, reason = "a turn of a second or two")]
                let share = (now_ms.saturating_sub(start_ms) as f32
                    / end_ms.saturating_sub(start_ms).max(1) as f32)
                    .min(1.0);
                self.yaw = from_yaw + yaw_gap(from_yaw, toward) * share;
                self.turned = true;
            }
        }
        let Some(mut motion) = self.motion else {
            return;
        };
        let mut mover = Mover {
            position: *at,
            yaw: self.yaw,
            speed_mps: self.speed_mps,
        };
        let max_slope = ai.arch(self.archetype).and_then(|arch| arch.max_slope_deg);
        let flight = self.flight_goal(ai, *at, target);
        let outcome = match &mut motion.kind {
            MotionKind::To(goal) => {
                steer_along(&mut self.path, &mut mover, *goal, &motion.steering, dt_s)
                    .then_some(MotionOutcome::Arrived)
            }
            MotionKind::Follow {
                goal,
                repath_m,
                around: picker,
            } => match target {
                None => Some(MotionOutcome::Failed),
                Some(target) => {
                    let stale = goal.is_none_or(|(_, picked_at)| {
                        picked_at.horizontal_distance(target.position) > *repath_m
                    });
                    if stale {
                        let picked = picker
                            .and_then(|picker| picker.params(ai, self.archetype))
                            .and_then(|params| {
                                self.pick_around(ai, *at, target.position, params, around.ground)
                            })
                            .unwrap_or(target.position);
                        *goal = Some((picked, target.position));
                    }
                    goal.and_then(|(point, _)| {
                        steer_along(&mut self.path, &mut mover, point, &motion.steering, dt_s)
                            .then_some(MotionOutcome::Arrived)
                    })
                }
            },
            MotionKind::Strafe {
                ideal_m,
                left,
                until_ms,
                facing,
            } => match target {
                None => Some(MotionOutcome::Failed),
                Some(_) if now_ms >= *until_ms => Some(MotionOutcome::Arrived),
                Some(target) => {
                    mover.strafe_around(
                        target.position,
                        *ideal_m,
                        *left,
                        (&motion.steering, *facing),
                        dt_s,
                    );
                    None
                }
            },
            MotionKind::Away => match (target, self.last_damage) {
                (None, None) => Some(MotionOutcome::Failed),
                _ => match flight {
                    None => Some(MotionOutcome::Arrived),
                    Some(point) => {
                        steer_along(&mut self.path, &mut mover, point, &motion.steering, dt_s);
                        None
                    }
                },
            },
        };
        // Undying (mob behaviour 5): the target's body stops the move; a chase it stops has
        // arrived (the crawler's lunge, a run, ends where the capsules touch).
        let held = target.and_then(|target| {
            held_by_body(
                *at,
                mover.position,
                target.position,
                contact_m(ai, self.archetype),
            )
        });
        let outcome = match held {
            Some(held) => {
                mover.position = held;
                outcome.or_else(|| {
                    matches!(motion.kind, MotionKind::Follow { .. })
                        .then_some(MotionOutcome::Arrived)
                })
            }
            None => outcome,
        };
        let goal = match motion.kind {
            MotionKind::To(goal) => Some(goal),
            MotionKind::Follow { goal, .. } => goal.map(|(point, _)| point),
            MotionKind::Strafe { .. } => None,
            MotionKind::Away => flight,
        };
        let started = std::time::Instant::now();
        let moved = floor_move(ground, *at, mover.position, max_slope);
        tick_ground::count(&tick_ground::MOVE, started);
        let outcome = match moved {
            Some(on_floor) => {
                *at = stand_after_move(ground, on_floor);
                self.keep_trail(ai, *at);
                outcome
            }
            // Its goal is a place that only the walk map closes, and it stands as near as the
            // map lets a body come: it has arrived (a player beside a wall).
            None if goal.is_some_and(|goal| {
                at.horizontal_distance(goal) <= GOAL_REACH_M && ground.closed_by_walk_map(goal)
            }) =>
            {
                mover.speed_mps = 0.0;
                Some(MotionOutcome::Arrived)
            }
            // The straight move is closed: it searches a way around and walks it from its next
            // step.
            None if goal.is_some_and(|goal| self.plan_way(ai, around, *at, goal)) => {
                mover.speed_mps = 0.0;
                outcome
            }
            // It cannot go on: no floor ahead within its slope, and no way around.
            None => {
                tracing::debug!(
                    x = at.x,
                    y = at.y,
                    z = at.z,
                    step_x = mover.position.x,
                    step_y = mover.position.y,
                    "mob move failed: no floor ahead"
                );
                Some(MotionOutcome::Failed)
            }
        };
        let to_a_place = matches!(motion.kind, MotionKind::To(_));
        let outcome = outcome.or_else(|| {
            self.stalled(ai, around, *at, goal, to_a_place)
                .then_some(MotionOutcome::Failed)
        });
        // Undying (T390): a chase does not arrive at a target that it has no way to and that
        // stands above or below its reach (a player on a ledge): the move fails, so the tree's
        // attack after it does not start, and the tree's own rule for an unreachable target
        // (`UnreachableTargetLeash`) takes over.
        let outcome = match (outcome, target) {
            (Some(MotionOutcome::Arrived), Some(target))
                if matches!(motion.kind, MotionKind::Follow { .. })
                    && !target.reachable
                    && self.beyond_reach(*at, target.position) =>
            {
                Some(MotionOutcome::Failed)
            }
            (outcome, _) => outcome,
        };
        self.yaw = mover.yaw;
        self.turned = true;
        self.speed_mps = mover.speed_mps;
        match outcome {
            Some(outcome) => {
                if outcome == MotionOutcome::Arrived {
                    self.contact(now_ms);
                }
                brain.report_motion(motion.slot, outcome);
                self.stop_moving();
                // The tree learns of it at once.
                self.next_tick_ms = 0;
            }
            None => self.motion = Some(motion),
        }
    }

    /// A point around `anchor` that `params` pick (a navigation config's
    /// `m_selectPositionParams`: the boar's `RunToTarget` picks 1.5 to 2 m from its target), with
    /// the mob at `at`; the pick reads only the params' own values.
    fn pick_around(
        &mut self,
        ai: &MobAi,
        at: Position,
        anchor: Position,
        params: &SelectPositionParams,
        ground: &(dyn Ground + Sync),
    ) -> Option<Position> {
        let (picked, picks) = {
            let mut view = self.view(ai, at, 0, false);
            view.ground = Some(ground);
            let distance_m = anchor.horizontal_distance(at);
            view.target = Some(TargetView {
                position: anchor,
                gap_m: capsule_gap_m(distance_m, ai.collider_radius_m(self.archetype)),
                angle_deg: 0.0,
                visible: true,
                reachable: true,
            });
            let picked = view.select_position(params, &NoBoard).map(position_of);
            (picked, view.picks.get())
        };
        self.picks = picks;
        picked
    }
}

impl TreeMind {
    /// The mind of a mob of archetype `archetype` at `spawn` facing `yaw`, with random numbers
    /// from `seed` and the design overrides `spawn_ai`; `None` without a tree.
    pub fn new(
        ai: &MobAi,
        archetype: u32,
        spawn: Position,
        yaw: f32,
        seed: u64,
        spawn_ai: Option<&SpawnAi>,
    ) -> Option<Self> {
        if !ai.has_tree(archetype) {
            return None;
        }
        let mut brain = Brain::new(&ai.runtime, archetype, seed).ok()?;
        if let Some(key) = ai.data().key(DOES_LEASH_KEY)
            && ai
                .arch(archetype)
                .is_none_or(|arch| arch.config_value(key).is_none())
        {
            brain.set_fact(key, Value::Bool(true));
        }
        if let Some(overrides) = spawn_ai {
            for (key, value) in &overrides.facts {
                brain.set_fact(*key, *value);
            }
            if let (Some(seconds), Some(name)) =
                (overrides.attack_cooldown_s, ai.names.attack_cooldown)
            {
                brain.set_cooldown_times(name, seconds, seconds);
            }
        }
        Some(Self {
            brain,
            state: MindState {
                archetype,
                body_radius_m: ai.body_radius_m(archetype),
                spawn,
                yaw,
                turned: false,
                speed_mps: 0.0,
                motion: None,
                shown: None,
                serial: 0,
                task_slot: None,
                turn: None,
                windows: Vec::new(),
                hits_opened: 0,
                swing_target: None,
                homing: Vec::new(),
                root: None,
                path: None,
                next_path_ms: 0,
                path_misses: 0,
                missed_goal: None,
                pending_path: None,
                last_search: None,
                unreachable: None,
                trail: Vec::new(),
                target: None,
                target_at: None,
                threat: Threat::default(),
                locked: false,
                manual: None,
                last_damage: None,
                reachable_ms: None,
                fitted: false,
                off_map: false,
                stall: None,
                scale: PLAIN_SCALE,
                heard: Vec::new(),
                noticing: Vec::new(),
                reach: None,
                // The slice's `m_initialStatusEffects` (`AI_Enable_Stagger`); the cards do
                // not show them (Observed: no such effect on the heavies' and Seraphim's cards).
                statuses: ai
                    .arch(archetype)
                    .map_or_else(Vec::new, |arch| arch.initial_effects.clone()),
                reaction_until_ms: None,
                route: spawn_ai
                    .and_then(|overrides| overrides.route.clone())
                    .filter(|route| !route.points.is_empty())
                    .map(|route| {
                        let mut walk = RouteWalk {
                            route,
                            next: 0,
                            backwards: false,
                            task_s: 0.0,
                        };
                        walk.visit(Rng48::new(seed).unit());
                        walk
                    }),
                next_tick_ms: 0,
                alone: false,
                last_step_ms: None,
                picks: Rng48::new(seed.rotate_left(1)),
                run_speed_mps: spawn_ai.and_then(|overrides| overrides.run_speed_mps),
                sight_m: spawn_ai.and_then(|overrides| overrides.sight_m),
                nw_tags: Vec::new(),
                order: None,
                trackers: Vec::new(),
                status_changes: Vec::new(),
                engine_runs: Vec::new(),
                reaction_action: None,
                staggered: None,
                guard: None,
                blocking: false,
                decision: None,
                target_reason: None,
                chase_fallback_m: None,
                difficulty_tier: None,
                guard_objective: spawn_ai.and_then(|overrides| overrides.guard_objective),
                attack_objective: None,
                spared: Vec::new(),
            },
        })
    }

    /// It chases `chase_m` from its spawn: the chase distance of a mob whose data gives none.
    pub const fn set_chase_fallback(&mut self, chase_m: f32) {
        self.state.chase_fallback_m = Some(chase_m);
    }

    /// Its trees read `tier` as the engine key `Difficulty_Tier` (its vitals row's
    /// `DifficultyTierOverride`), over its slice's config.
    ///
    /// Observed: Valoth (`Damned_Cultist_Named_03`, override 1) never played
    /// `Cultist_CorruptingLight` in the retail fights `12-9_demonstorm2` (23 s) and
    /// `own/Valoth Retail Fight` (34 s: his hits on the player were his knife's thrust and slash
    /// and his mark, rows of 0.3, 0.25 and 0.7 only); his attack tree plays it only at
    /// `Difficulty_Tier` 2 or more (`DT2+`), and his slice's config sets `Difficulty_Tier` 3. With
    /// the slice's tier our Valoth played it every 20 to 25 s. Inferred: the row's override is the
    /// one value that gives him a tier below 2.
    pub const fn set_difficulty_tier(&mut self, tier: u32) {
        self.state.difficulty_tier = Some(tier);
    }

    /// Its model is `scale` times the size of its slice's (its vitals row's `CharacterScale`).
    /// The whole body grows with it, so its legs carry it that much farther in a step, its
    /// fragments move it that much farther, and the shapes on its joints reach that much
    /// farther: its move speeds, its root motion and the reach of its damage windows are
    /// multiplied by it.
    ///
    /// Observed for the speeds: the first mate of the starting beach has `CharacterScale` 1.45,
    /// and retail moved it 1.42 times as fast as its navigation configs say (`Strafe` p50 1.77
    /// m/s against 1.25, 21 state pairs of `newchar-retail-2026-09-18`; patrol `Move` 1.21 m/s
    /// against 0.85, 324 pairs of that ledger and `Playthrough_Part_01`); a knife mob with
    /// `CharacterScale` 1.4 ran 7.3 m/s in `Playthrough_Part_01` (interest 52) against the 4.0
    /// to 5.2 m/s of its config; a grenadier of the beach camp, with no `CharacterScale`,
    /// walked 2.72 m/s against its 2.75. For the root motion: a javelin thrower of scale 1.15
    /// dashed back 4.53 m in retail, its clip gives 4.14 m (4.76 scaled; one case). Inferred for
    /// the reach (the same body): the first mate's slam sphere of radius 1.5 reaches 2.4 m between
    /// the bodies' middles unscaled and 3.1 m scaled, and the tree he takes the slam from picks
    /// it up to 3.0 m. Not scaled (Unknown): the capsule's radius, the homing clips' distances,
    /// a spawn's measured run speed.
    pub fn set_scale(&mut self, scale: f32) {
        self.state.scale = scale;
    }

    /// It can block with guard `guard` (its mob type's): its stamina starts at the guard's
    /// initial stamina.
    pub fn set_guard(&mut self, guard: MobGuard) {
        self.state.guard = Some(GuardState {
            rules: guard,
            stamina: guard.stamina_initial,
            regen_ms: None,
        });
    }

    /// Its guard, when it can block.
    pub fn guard(&self) -> Option<MobGuard> {
        self.state.guard.map(|guard| guard.rules)
    }

    /// Its guard stamina now, when it can block: blocked hits lower it, its regen and the end of
    /// `BlockBroken` raise it.
    pub fn guard_stamina(&self) -> Option<f32> {
        self.state.guard.map(|guard| guard.stamina)
    }

    /// Its block is up: a task action it plays raises one (`Block_On`), or an action the engine
    /// runs does (`Block`, while no `DisableBlock` marker of its fragment is on), as of its last
    /// step. A mob without a guard never blocks.
    pub const fn blocking(&self) -> bool {
        self.state.blocking
    }

    /// A blocked hit of block stamina `loss` takes its guard share ([`MobGuard::blocked_loss`])
    /// from the mob at `at` at `now_ms`; the hit that takes the last breaks its guard: the
    /// `BrokenGuard`
    /// reaction plays and sets `BlockBroken`, whose engine action holds the regen and fills the
    /// stamina at its end. `None` for a mob without a guard.
    pub fn guard_hit(
        &mut self,
        ai: &MobAi,
        at: Position,
        now_ms: u64,
        loss: f32,
    ) -> Option<GuardHit> {
        let guard = self.state.guard.as_mut()?;
        guard.stamina = (guard.stamina - MobGuard::blocked_loss(loss)).max(0.0);
        if guard.stamina > 0.0 {
            return Some(GuardHit::Held);
        }
        self.break_guard(ai, at, now_ms);
        Some(GuardHit::Broken)
    }

    /// The length of the entry of reaction action `action` the mob plays with its tags now;
    /// `None` when it loops or is Unknown.
    fn reaction_length_ms(&self, ai: &MobAi, action: u32) -> Option<u64> {
        self.entry_length_ms(&ai.data().cage_actions.get(action as usize)?.variants)
    }

    /// The length of the entry of `variants` the mob plays with its tags now; `None` when it
    /// loops or is Unknown.
    fn entry_length_ms(&self, variants: &[FragmentVariant]) -> Option<u64> {
        let tags = self.brain.tags();
        let has_tag = |tag: NameId| tags.contains(&tag);
        // A reaction of a few seconds.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a reaction of a few seconds"
        )]
        CageAction::variant_of(variants, &has_tag)
            .and_then(|variant| variant.length.seconds_at(NO_FACING_RAD))
            .map(|seconds| (seconds * MS_PER_SECOND_F32).round() as u64)
    }

    /// Its grit is on at `now_ms` while it holds the effects `held`: its slice's grit is its
    /// stamina (`m_useStaminaAsValue`) and a running engine action's `ActivateGrit` branch
    /// holds (the stagger lists' `ActivateGrit`: while it holds `AI_Enable_Stagger`, no
    /// `DisableStagger` marker is on and `r_Stagger` does not play).
    fn grit_on(&self, ai: &MobAi, now_ms: u64, held: Option<&HeldEffects>) -> bool {
        if !ai
            .arch(self.state.archetype)
            .is_some_and(|arch| arch.grit_uses_stamina)
        {
            return false;
        }
        let data = ai.data();
        self.with_cage(ai, now_ms, held, |mob| {
            self.state
                .engine_runs
                .iter()
                .filter_map(|run| data.cage_actions.get(run.action as usize))
                .any(|cage| {
                    cage.grit_on
                        .as_ref()
                        .is_some_and(|condition| condition.holds_with(mob))
                })
        })
    }

    /// An unblocked hit of stagger `stagger` from `from` (the attacker's position, when known)
    /// lands on the mob at `at` at `now_ms` while it holds the effects `held`: with its grit
    /// on, its stamina loses [`MobGuard::grit_loss`] of it (Observed: 3,427 of 40,765 own
    /// direct hits of the ledgers lowered a mob's child 44, on the slices that hold
    /// `AI_Enable_Stagger`), and a hit that leaves none starts its stagger
    /// ([`Self::stagger`]). `None`: it has no stamina, or its grit is off.
    pub fn grit_hit(
        &mut self,
        ai: &MobAi,
        (at, from): (Position, Option<Position>),
        now_ms: u64,
        stagger: f32,
        held: Option<&HeldEffects>,
    ) -> Option<GritHit> {
        if self.state.guard.is_none() || !self.grit_on(ai, now_ms, held) {
            return None;
        }
        let reduction = held.map_or(0.0, |held| held.stagger_reduction);
        let side = from.map(|from| self.hit_angle_deg(at, from));
        let large_status_effects_fx = ai
            .arch(self.state.archetype)
            .is_some_and(|arch| arch.large_status_effects_fx);
        let guard = self.state.guard.as_mut()?;
        let body = guard.rules.grit_body(large_status_effects_fx);
        guard.stamina = (guard.stamina - MobGuard::grit_loss(stagger, reduction, body)).max(0.0);
        if guard.stamina > 0.0 || !self.stagger(ai, at, now_ms, held, side) {
            return Some(GritHit::Held);
        }
        Some(GritHit::Staggered)
    }

    /// The side a hit from `from` comes from for the mob at `at`, in degrees from its facing
    /// (-180 to 180), positive to its right (Inferred: the lists name 45 to 135 degrees
    /// `damaged_right`; the stagger's front and back need only the size).
    fn hit_angle_deg(&self, at: Position, from: Position) -> f32 {
        -yaw_gap(self.state.yaw, yaw_toward(at, from)).to_degrees()
    }

    /// The stagger (`Reaction_Staggered`) of the mob at `at` starts at `now_ms` after a hit
    /// from `side` degrees of its facing (`None`: Unknown), when its grid has one whose
    /// fragment length is known and its activation holds: the mob holds `AI_Enable_Stagger`
    /// (and not `ResetAI`), no `DisableStagger` or `DisableStaggerReaction` marker is on, it is
    /// not stunned and no stagger plays. The fragment its `ChangeActionFragment` picks by the
    /// side plays (`r_Stagger_F` from ahead, `r_Stagger_B` from behind, else `r_Stagger`) and
    /// shows (Observed: retail Blind Seraph cards played `r_Stagger_F`), with its `Stunned`
    /// tag; the tree's plan stops, it holds `AI_Staggered_Tracker`, and its end
    /// ([`STAGGER_EXIT_OFFSET_MS`] before the fragment's) fills the stamina. Whether it started.
    fn stagger(
        &mut self,
        ai: &MobAi,
        at: Position,
        now_ms: u64,
        held: Option<&HeldEffects>,
        side: Option<f32>,
    ) -> bool {
        let names = ai.names;
        let Some(action) = ai.named(self.state.archetype, names.stagger) else {
            return false;
        };
        let Some(cage) = ai.data().cage_actions.get(action as usize) else {
            return false;
        };
        let (fragment, variants) =
            self.with_cage_hit(ai, now_ms, held, side, |mob| cage.starting_fragment(mob));
        let Some(length_ms) = self.entry_length_ms(variants) else {
            return false;
        };
        let free = self.with_cage(ai, now_ms, held, |mob| {
            names
                .enable_stagger
                .is_some_and(|effect| (mob.has_effect)(effect))
                && !names.reset.is_some_and(|effect| (mob.has_effect)(effect))
                && !names
                    .disable_stagger
                    .iter()
                    .flatten()
                    .any(|marker| (mob.has_marker)(*marker))
        });
        let stunned = held.is_some_and(|held| !held.control.may_fight());
        if !free || stunned || self.state.reaction_action == Some(action) {
            return false;
        }
        self.state.reaction_until_ms =
            Some(now_ms + length_ms.saturating_sub(STAGGER_EXIT_OFFSET_MS));
        self.reaction(ai, at, now_ms, action, true);
        self.state.serial = self.state.serial.wrapping_add(1);
        self.state.staggered = Some((
            Shown {
                action,
                started_ms: now_ms,
                serial: self.state.serial,
            },
            fragment,
        ));
        self.state.stop_moving();
        self.state.end_attack();
        true
    }

    /// The guard of the mob at `at` breaks at `now_ms`: its `BrokenGuard` reaction plays.
    fn break_guard(&mut self, ai: &MobAi, at: Position, now_ms: u64) {
        self.state.blocking = false;
        let Some(action) = ai.named(self.state.archetype, ai.names.broken_guard) else {
            return;
        };
        let length_ms = self
            .reaction_length_ms(ai, action)
            .unwrap_or(BROKEN_GUARD_MS);
        self.state.reaction_until_ms = Some(now_ms + length_ms);
        self.reaction(ai, at, now_ms, action, true);
        self.state.stop_moving();
        self.state.end_attack();
    }

    /// The tags, markers and status effects its CAGE conditions read at `now_ms`, with the
    /// effects `held` the world holds on it, given to `with`; no hit is tested.
    fn with_cage<R>(
        &self,
        ai: &MobAi,
        now_ms: u64,
        held: Option<&HeldEffects>,
        with: impl FnOnce(&MobCage<'_>) -> R,
    ) -> R {
        self.with_cage_hit(ai, now_ms, held, None, with)
    }

    /// [`Self::with_cage`] testing a hit from `hit_angle_deg` degrees of its facing.
    fn with_cage_hit<R>(
        &self,
        ai: &MobAi,
        now_ms: u64,
        held: Option<&HeldEffects>,
        hit_angle_deg: Option<f32>,
        with: impl FnOnce(&MobCage<'_>) -> R,
    ) -> R {
        let data = ai.data();
        let tags = self.brain.tags();
        let has_tag = |tag: NameId| tags.contains(&tag);
        let shown = self
            .state
            .shown
            .and_then(|shown| Some((data.cage_actions.get(shown.action as usize)?, shown)));
        let has_marker = |marker: NameId| {
            let (Some((cage, shown)), Some(clip), Some(param)) =
                (shown, ai.names.named_clip, ai.names.named_clip_name)
            else {
                return false;
            };
            // Seconds into a fragment of a few seconds.
            #[allow(clippy::cast_precision_loss, reason = "seconds into a fragment")]
            let elapsed_s = now_ms.saturating_sub(shown.started_ms) as f32 / MS_PER_SECOND_F32;
            data.sets_marker(cage, &has_tag, (elapsed_s, marker), (clip, param))
        };
        let has_effect = |effect: NameId| {
            let name = ai.name(effect);
            self.state
                .statuses
                .iter()
                .any(|status| ai.name(*status).eq_ignore_ascii_case(name))
                || held.is_some_and(|held| {
                    held.effects
                        .iter()
                        .any(|held| held.eq_ignore_ascii_case(name))
                })
        };
        let playing = [
            self.state.shown.map(|shown| shown.action),
            self.state.reaction_action,
        ];
        let plays_fragment = |fragment: NameId| {
            playing
                .iter()
                .flatten()
                .filter_map(|action| data.cage_actions.get(*action as usize))
                .any(|cage| cage.fragment == fragment)
        };
        with(&MobCage {
            has_tag: &has_tag,
            has_marker: &has_marker,
            has_effect: &has_effect,
            plays_fragment: &plays_fragment,
            hit_angle_deg,
        })
    }

    /// Runs the actions the engine starts by their condition, for the mob at `at` at `now_ms`
    /// with the effects `held`: an action starts while its activation holds and ends when its
    /// deactivation holds (or, without one, when its activation stops holding); each of its tag
    /// activities is on while its branch holds. Then its regen runs unless a running action
    /// holds it, and its block state follows ([`Self::blocking`]).
    fn run_engine_actions(
        &mut self,
        ai: &MobAi,
        at: Position,
        now_ms: u64,
        held: Option<&HeldEffects>,
    ) {
        let engine = ai.engine_started(self.state.archetype);
        let data = ai.data();
        let steps: Vec<EngineStep> = self.with_cage(ai, now_ms, held, |mob| {
            let mut steps = Vec::new();
            for action in &engine {
                let Some(cage) = data.cage_actions.get(*action as usize) else {
                    continue;
                };
                let active = cage
                    .activation
                    .as_ref()
                    .is_some_and(|condition| condition.holds_with(mob));
                let on: Vec<bool> = cage
                    .tags
                    .iter()
                    .map(|tag| tag.condition.holds_with(mob))
                    .collect();
                match self
                    .state
                    .engine_runs
                    .iter()
                    .find(|run| run.action == *action)
                {
                    None if active => steps.push(EngineStep::Start(*action, on)),
                    None => {}
                    Some(run) => {
                        let stop = cage
                            .deactivation
                            .as_ref()
                            .map_or(!active, |condition| condition.holds_with(mob));
                        if stop {
                            let reset = cage
                                .stamina_reset
                                .as_ref()
                                .is_some_and(|condition| condition.holds_with(mob));
                            steps.push(EngineStep::Stop(*action, run.tags_on.clone(), reset));
                        } else {
                            for (index, (was, now)) in run.tags_on.iter().zip(&on).enumerate() {
                                if was != now {
                                    steps.push(EngineStep::Toggle(*action, index, *now));
                                }
                            }
                        }
                    }
                }
            }
            steps
        });
        if !steps.is_empty() {
            let passive = self.passive(ai);
            let mut out = Vec::new();
            {
                let view = self.state.view(ai, at, now_ms, passive);
                for step in &steps {
                    match step {
                        EngineStep::Start(action, on) | EngineStep::Stop(action, on, _) => {
                            let enter = matches!(step, EngineStep::Start(..));
                            for (index, _) in on.iter().enumerate().filter(|(_, on)| **on) {
                                self.brain.engine_activity(
                                    &ai.runtime,
                                    &view,
                                    (*action, index),
                                    enter,
                                    &mut out,
                                );
                            }
                        }
                        EngineStep::Toggle(action, index, on) => self.brain.engine_activity(
                            &ai.runtime,
                            &view,
                            (*action, *index),
                            *on,
                            &mut out,
                        ),
                    }
                }
            }
            for step in steps {
                match step {
                    EngineStep::Start(action, tags_on) => {
                        self.state.engine_runs.push(EngineRun { action, tags_on });
                    }
                    EngineStep::Stop(action, _, reset) => {
                        self.state.engine_runs.retain(|run| run.action != action);
                        if let Some(guard) = self.state.guard.as_mut().filter(|_| reset) {
                            guard.stamina = guard.rules.stamina_max;
                        }
                    }
                    EngineStep::Toggle(action, index, on) => {
                        if let Some(flag) = self
                            .state
                            .engine_runs
                            .iter_mut()
                            .find(|run| run.action == action)
                            .and_then(|run| run.tags_on.get_mut(index))
                        {
                            *flag = on;
                        }
                    }
                }
            }
            self.apply(ai, at, now_ms, out, &mut Thought::default(), Others::NONE);
        }
        self.guard_step(ai, now_ms, held);
    }

    /// The guard's regen at `now_ms` (none while a running engine action holds it; faster by
    /// the `StaminaRate` of the status effects `held`, [`MobGuard::regen_with`]) and the block
    /// state.
    fn guard_step(&mut self, ai: &MobAi, now_ms: u64, held: Option<&HeldEffects>) {
        if self.state.guard.is_none() {
            return;
        }
        let data = ai.data();
        let (regen_off, blocking) = self.with_cage(ai, now_ms, held, |mob| {
            let runs = || {
                self.state
                    .engine_runs
                    .iter()
                    .filter_map(|run| data.cage_actions.get(run.action as usize))
            };
            let regen_off = runs().any(|cage| {
                cage.regen_off
                    .as_ref()
                    .is_some_and(|condition| condition.holds_with(mob))
            });
            let shown = self
                .state
                .shown
                .and_then(|shown| data.cage_actions.get(shown.action as usize))
                .is_some_and(|cage| cage.raises_block(mob));
            (
                regen_off,
                shown || runs().any(|cage| cage.raises_block(mob)),
            )
        });
        self.state.blocking = blocking;
        if let Some(guard) = self.state.guard.as_mut() {
            let from = guard.regen_ms.unwrap_or(now_ms);
            guard.regen_ms = Some(now_ms);
            if !regen_off {
                // A step of a second or less.
                #[allow(clippy::cast_precision_loss, reason = "a step of a second or less")]
                let seconds = now_ms.saturating_sub(from) as f32 / MS_PER_SECOND_F32;
                let rate = held.map_or(0.0, |held| held.stamina_rate);
                guard.stamina = (guard.stamina + guard.rules.regen_with(rate) * seconds)
                    .min(guard.rules.stamina_max);
            }
        }
    }

    /// Its archetype.
    pub const fn archetype(&self) -> u32 {
        self.state.archetype
    }

    /// Where it faces.
    pub const fn yaw(&self) -> f32 {
        self.state.yaw
    }

    /// Whether its facing is its own: it turned or moved since its spawn (the spawn's facing is
    /// the prefab's, which the world file does not keep).
    pub const fn turned(&self) -> bool {
        self.state.turned
    }

    /// Its target.
    pub const fn target(&self) -> Option<u64> {
        self.state.target
    }

    /// Undying (think rate): whether no player is within the wake radius plus the unseen margin
    /// ([`AiRates::unseen_interval_ms`]), for its next step's rate.
    pub const fn set_alone(&mut self, alone: bool) {
        self.state.alone = alone;
    }

    /// Undying (think rate): whether its last look found no player near
    /// ([`Self::set_alone`]).
    pub const fn alone(&self) -> bool {
        self.state.alone
    }

    /// Undying (think rate): a player came within the margin of a mob that was alone: it steps
    /// at once and takes the rates of a mob with a player near.
    pub const fn not_alone(&mut self) {
        if self.state.alone {
            self.state.alone = false;
            self.state.next_tick_ms = 0;
        }
    }

    /// The action it plays: its stagger while one plays, else its tree's action.
    pub fn shown(&self) -> Option<Shown> {
        self.state
            .staggered
            .map(|(shown, _)| shown)
            .or(self.state.shown)
    }

    /// The fragment its stagger plays, while one plays ([`Self::stagger`]).
    pub fn stagger_fragment(&self) -> Option<NameId> {
        self.state.staggered.map(|(_, fragment)| fragment)
    }

    /// The task of the route point it is at, when the point has one.
    pub fn waypoint_task(&self) -> Option<NameId> {
        Some(self.state.route.as_ref()?.task()?.task)
    }

    /// Its Mannequin tags.
    pub fn tags(&self) -> &[NameId] {
        self.brain.tags()
    }

    /// The brain.
    pub const fn brain(&self) -> &Brain {
        &self.brain
    }

    /// Its networked tags (`UpdateNWTags`).
    pub fn nw_tags(&self) -> &[NameId] {
        &self.state.nw_tags
    }

    /// The answer of its way search off the tick ([`PathPool`]); an answer to an ask it gave up
    /// is dropped.
    pub fn path_answered(&mut self, ai: &MobAi, answer: PathAnswer) {
        let state = &mut self.state;
        let Some(pending) = state
            .pending_path
            .take_if(|pending| pending.id == answer.id)
        else {
            return;
        };
        match pending.purpose {
            PathPurpose::Reach => {
                let reachable = state.reach_found(pending.to, pending.asked_ms, answer.plan);
                state.reach = Some(ReachCheck {
                    from: pending.from,
                    to: pending.to,
                    reachable,
                    recheck_m: PATH_RECHECK_M,
                });
            }
            PathPurpose::Way => {
                state.way_found(ai, pending.to, answer.plan);
            }
        }
    }

    /// Another mob's tree sets `fact` on its tree ([`RemoteFact`]); its tree runs at once.
    pub fn set_remote_fact(&mut self, fact: &RemoteFact) {
        if fact.overwrite || self.brain.fact(fact.key).is_none() {
            self.brain.set_fact(fact.key, fact.value);
            self.state.next_tick_ms = 0;
        }
    }

    /// The status effects its tree put on it (`true`) or took off it since the last call, by
    /// id: the sim holds them with the effects players put on it, so that they change its
    /// damage and show to the clients.
    pub fn take_status_changes(&mut self) -> Vec<(NameId, bool)> {
        std::mem::take(&mut self.state.status_changes)
    }

    /// Another mob's tree gives it `order` (`AssignOrder`); its tree runs at once.
    pub const fn assign_order(&mut self, order: u32) {
        self.state.order = Some(order);
        self.state.next_tick_ms = 0;
    }

    /// Whether it walks home in a leash reset: the tree applied `ResetAI` or `ResetAINoHeal`
    /// (it takes no damage then; Inferred, as the old return state).
    pub fn returning(&self, ai: &MobAi) -> bool {
        self.state.statuses.iter().any(|status| {
            Some(*status) == ai.names.reset || Some(*status) == ai.names.reset_no_heal
        })
    }

    /// Its home: the tree's `Spawn_Pos`.
    pub const fn home(&self) -> Position {
        self.state.spawn
    }

    /// Undying (T152): its home takes the height of the floor it landed on at its spawn
    /// (`at`, `Mob::land`): a spawn whose height has no floor in our data (a structure the
    /// floor data lacks: a hole) put it on the floor under it, and its trees' `ResetToHome`
    /// (`Spawn_Pos GreaterThan 1.0`, the height counted beyond its 2 m `VerticalThreshold`)
    /// held for good there, so it reset forever at its home. Whether its home moved.
    pub fn settle_home(&mut self, at: Position) -> bool {
        let home = &mut self.state.spawn;
        if home.horizontal_distance(at) > SETTLE_HOME_M || (home.z - at.z).abs() <= f32::EPSILON {
            return false;
        }
        home.z = at.z;
        true
    }

    /// Sets its home (a test of the home before [`Self::settle_home`]).
    #[cfg(test)]
    pub fn set_home_for_test(&mut self, home: Position) {
        self.state.spawn = home;
    }

    /// Puts the reset effect on it as its tree would (a test of a reset that never ends).
    #[cfg(test)]
    pub fn hold_reset_for_test(&mut self, ai: &MobAi) {
        if let Some(reset) = ai.names.reset
            && !self.state.statuses.contains(&reset)
        {
            self.state.statuses.push(reset);
        }
    }

    /// Whether it plays an action with a damage window still to come.
    pub fn attacking(&self) -> bool {
        !self.state.windows.is_empty()
    }

    /// Whether its slice (or its spawn's override) makes it passive.
    fn passive(&self, ai: &MobAi) -> bool {
        ai.names
            .is_passive
            .and_then(|key| {
                self.brain
                    .fact(key)
                    .or_else(|| ai.arch(self.state.archetype)?.config_value(key))
            })
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// `attacker` at `from` hit the mob, adding `threat`: whether the hit counts (a mob in a
    /// leash reset takes none).
    pub fn hurt(&mut self, ai: &MobAi, attacker: u64, from: Position, threat: u64) -> bool {
        if self.returning(ai) {
            return false;
        }
        self.state.threat.add(attacker, threat);
        self.state.last_damage = Some(from);
        // A hit wakes a waiting tree at once.
        self.state.next_tick_ms = 0;
        true
    }

    /// The mob never takes the players `players` as targets, and drops its target and their
    /// threat when they are among them (an Outpost Rush summon spares its own team; Inferred
    /// from the summons' cards, which carry the summoning team's temporary affiliations).
    pub fn spare(&mut self, players: Vec<u64>) {
        for player in &players {
            self.forget(*player);
        }
        self.state.spared = players;
    }

    /// Whether it spares player `player` ([`Self::spare`]): the player's hits on it are
    /// refused (Inferred: the summon's card carries the temporary affiliations of the player's
    /// team, which make it a friend of that team; no capture shows a hit on an own summon).
    pub fn spares(&self, player: u64) -> bool {
        self.state.spared.contains(&player)
    }

    /// The players it spares ([`Self::spare`]).
    #[cfg(test)]
    pub fn spared(&self) -> &[u64] {
        &self.state.spared
    }

    /// The place it guards ([`SpawnAi::guard_objective`]).
    #[cfg(test)]
    pub const fn guard_objective(&self) -> Option<[f32; 3]> {
        self.state.guard_objective
    }

    /// The structure the mob attacks, with its place: the engine key `Attack_Objective_Pos` and
    /// the position type `AttackObjectivePosition` of its tree's `Base_ObjectiveBehaviors`
    /// (with no target, or one it cannot reach, it walks to the place and plays
    /// `Attack_Structure_CAGE_Task` within 2.25 m of it), and the target of the damage windows
    /// it opens while it has no target of its own. `None`: it has none.
    pub fn set_attack_objective(&mut self, objective: Option<(u64, Position)>) {
        self.state.attack_objective = objective;
    }

    /// The structure it attacks ([`Self::set_attack_objective`]).
    #[cfg(test)]
    pub const fn attack_objective(&self) -> Option<(u64, Position)> {
        self.state.attack_objective
    }

    /// The mob takes `target` as its target when it has none (group aggro).
    pub fn share_target(&mut self, target: u64) {
        if self.state.target.is_none() {
            self.state.threat.add(target, 0);
            self.state.next_tick_ms = 0;
        }
    }

    /// The mob forgets `entity`.
    pub fn forget(&mut self, entity: u64) {
        self.state.threat.forget(entity);
        if self.state.target == Some(entity) {
            self.state.target = None;
        }
    }

    /// A hit reaction of `length_ms` starts at `now_ms` on the mob at `at`: the engine's
    /// `Reaction` action reaches the tree (it cancels the plan and sets the action's tags, for
    /// example the boar's `Alerted`; Observed in `boar_reaction.actionlist`), and
    /// `Full_Body_Reaction` is true while it plays. A swing in progress is lost (retail dropped a
    /// creature's swing when a hit made it reel; swing note).
    pub fn react(&mut self, ai: &MobAi, at: Position, now_ms: u64, length_ms: u64) {
        self.state.reaction_until_ms = Some(now_ms + length_ms);
        if let Some(action) = ai.aliased(self.state.archetype, ai.names.reaction) {
            self.reaction(ai, at, now_ms, action, true);
        }
        self.state.stop_moving();
        self.state.end_attack();
    }

    /// The engine's reaction action `action` (the grid's `Reaction`, or a broken guard's)
    /// starts (`playing`) or ends.
    fn reaction(&mut self, ai: &MobAi, at: Position, now_ms: u64, action: u32, playing: bool) {
        self.state.next_tick_ms = 0;
        self.state.reaction_action = playing.then_some(action);
        if Some(action) == ai.named(self.state.archetype, ai.names.stagger) {
            if !playing {
                self.state.staggered = None;
            }
            // `ModifyStatusEffects`: the tracker on enter, off on exit; `ResetStamina` on exit.
            if let Some(tracker) = ai.names.stagger_tracker {
                self.state.status_changes.push((tracker, playing));
            }
            if let Some(guard) = self.state.guard.as_mut().filter(|_| !playing) {
                guard.stamina = guard.rules.stamina_max;
            }
        }
        let passive = self.passive(ai);
        let mut out = Vec::new();
        {
            let view = self.state.view(ai, at, now_ms, passive);
            if playing {
                self.brain
                    .engine_action(&ai.runtime, &view, action, &mut out);
            } else {
                self.brain
                    .engine_action_end(&ai.runtime, &view, action, &mut out);
            }
        }
        self.apply(ai, at, now_ms, out, &mut Thought::default(), Others::NONE);
    }

    /// The mob died at `at`: the engine's `Death` action cancels the plan.
    pub fn died(&mut self, ai: &MobAi, at: Position, now_ms: u64) {
        if let Some(action) = ai.aliased(self.state.archetype, ai.names.death) {
            let passive = self.passive(ai);
            let mut out = Vec::new();
            let view = self.state.view(ai, at, now_ms, passive);
            self.brain
                .engine_action(&ai.runtime, &view, action, &mut out);
        }
        let state = &mut self.state;
        state.stop_moving();
        state.end_attack();
        state.shown = None;
        state.engine_runs.clear();
        state.blocking = false;
        state.target = None;
        state.threat.clear();
        state.trackers.clear();
    }

    /// Whether the mind has work at `now_ms`: its tick, a damage window or the end of a
    /// reaction is due (between its ticks a mob neither perceives nor moves: the retail state
    /// rate, trace finding c).
    pub fn due(&self, now_ms: u64) -> bool {
        let state = &self.state;
        now_ms >= state.next_tick_ms
            || state.windows.iter().any(|window| now_ms >= window.at_ms)
            || state.reaction_until_ms.is_some_and(|until| now_ms >= until)
    }

    /// One step at `around.now_ms` of the mob at `at`: it perceives, its damage windows hit,
    /// and when its tick is due it moves, turns and its tree thinks.
    pub fn step(&mut self, ai: &MobAi, at: &mut Position, around: &Surroundings<'_>) -> Thought {
        // It walks the walk map of its kind's body.
        let sized = SizedGround::new(around.ground, self.state.body_radius_m);
        let around = &Surroundings {
            ground: &sized,
            ..*around
        };
        let now_ms = around.now_ms;
        let mut thought = Thought::default();
        self.state.fit_to_map(around.ground);
        if self
            .state
            .reaction_until_ms
            .is_some_and(|until| now_ms >= until)
        {
            self.state.reaction_until_ms = None;
            if let Some(action) = self.state.reaction_action {
                self.reaction(ai, *at, now_ms, action, false);
            }
        }
        self.run_engine_actions(ai, *at, now_ms, around.held);
        let control = around
            .held
            .map_or_else(Control::default, |held| held.control);
        if !control.may_fight() {
            // Inferred: a stunned mob (`Stunned`, `AI_Stun_2sec`) stands, its swing is lost as in
            // a hit reaction, and its tree waits until the stun ends, as a stunned player can
            // neither move nor attack.
            self.state.stop_moving();
            self.state.end_attack();
            return thought;
        }
        let had = self.state.target;
        let passive = self.passive(ai);
        let perceived = self.state.perceive(ai, *at, passive, around);
        self.log_target_change(ai, around.entity, had, *at);
        let perceived_target = self.state.target;
        // Out of the fight and home: the trail of its way out is done with.
        if self.state.target.is_none() && !self.state.resetting(ai) {
            self.state.trail.clear();
        }
        if had.is_none() {
            thought.acquired = self.state.target;
        }
        self.state
            .fire_windows(ai, around.entity, now_ms, &mut thought);
        if now_ms < self.state.next_tick_ms {
            return thought;
        }
        let dt_ms = self
            .state
            .last_step_ms
            .map_or(0, |last| now_ms.saturating_sub(last).min(MAX_STEP_MS));
        self.state.last_step_ms = Some(now_ms);
        // A step below a second.
        #[allow(clippy::cast_precision_loss, reason = "a step below a second")]
        let dt_s = dt_ms as f32 / MS_PER_S;
        // Inferred: a root (`NoDodge`: the roots and tethers) holds the mob where it stands; it
        // still turns and attacks.
        let target_at = perceived.target.map(|target| target.position);
        if control.may_dodge() {
            self.state
                .move_and_turn(ai, &mut self.brain, at, perceived.target, around, dt_s);
            self.state
                .home_in(ai, at, target_at, around.ground, now_ms, false);
            // A run that got to its target strikes now: the tree's next action starts in this
            // step and takes the windows of the run away.
            self.state
                .fire_windows(ai, around.entity, now_ms, &mut thought);
        } else {
            self.state.speed_mps = 0.0;
            self.state
                .home_in(ai, at, target_at, around.ground, now_ms, true);
        }
        let others = Others {
            entity: around.entity,
            tagged: around.tagged,
        };
        // A plan that ends at once after an action of the sim is planned again after the
        // action ([`Brain::tick`]).
        for _ in 0..MAX_PLANS_PER_TICK {
            let mut out = Vec::new();
            let (picks, again) = {
                let mut view = self.state.view(ai, *at, now_ms, passive);
                view.target = perceived.target;
                view.candidates = perceived.candidates;
                view.health_share = around.health_share;
                view.ground = Some(around.ground);
                view.others = others;
                view.seen = around.seen;
                view.held = around.held;
                let again = self.brain.tick(&ai.runtime, &view, &mut out);
                (view.picks.get(), again)
            };
            self.state.picks = picks;
            self.apply(ai, *at, now_ms, out, &mut thought, others);
            if !again {
                break;
            }
        }
        thought.ticked = true;
        self.log_target_change(ai, others.entity, perceived_target, *at);
        let activity = if self.state.target.is_some() {
            Activity::Combat
        } else if self.state.motion.is_some() {
            Activity::Moving
        } else {
            Activity::Idle
        };
        self.state.next_tick_ms = now_ms
            + ai
                .rates
                .interval_alone_ms(activity, perceived.nearest_m, self.state.alone);
        thought
    }

    /// Logs the start of an action or move by node `node` playing `task`, when it differs from
    /// the one the mob at `at` started last (the live check of a mob's decisions: one line per
    /// change, not per tick). Undying (T390): a new target is a change too: the same attack node
    /// played again at a new target wrote no line, and its swing looked like a switch with no
    /// decision (planted run 1203-043359: mob 599's `Attack_R` at bot 4302).
    fn log_decision(&mut self, ai: &MobAi, entity: u64, at: Position, node: NodeId, task: NameId) {
        let decision = (node, task, self.state.target);
        if self.state.decision == Some(decision) {
            return;
        }
        self.state.decision = Some(decision);
        let data = ai.data();
        tracing::debug!(
            mob = entity,
            archetype = self.state.archetype,
            node,
            node_name = ai.name(data.node(node).name),
            task = ai.name(task),
            target = ?self.state.target,
            target_m = ?self.state.target_at.map(|target| target.horizontal_distance(at)),
            reachable = ?self.state.reach.map(|check| check.reachable),
            x = at.x,
            y = at.y,
            z = at.z,
            "mob decision"
        );
    }

    /// Logs a change of the target from `from` and its reason (the live check of aggro and
    /// leash).
    fn log_target_change(&self, ai: &MobAi, entity: u64, from: Option<u64>, at: Position) {
        if self.state.target != from {
            tracing::debug!(
                // Undying (T390): which mob, as in its decision lines.
                mob = entity,
                archetype = self.state.archetype,
                from = ?from,
                to = ?self.state.target,
                reason = ?self.state.target_reason,
                resetting = self.state.resetting(ai),
                x = at.x,
                y = at.y,
                z = at.z,
                "mob target changed"
            );
        }
    }

    /// How far the target of a move may go from where it was before the move's point is picked
    /// again: the `m_targetRepathDistance` of the navigation config, or the node's own.
    #[allow(clippy::cast_possible_truncation, reason = "a node field of metres")]
    fn repath_m(
        &self,
        ai: &MobAi,
        node: NodeId,
        config: Option<&NavConfig>,
        view: &View<'_>,
    ) -> f32 {
        if let Some(config) = config {
            return config.target_repath_distance;
        }
        let NodeKind::Navigation(nav) = &ai.data().node(node).kind else {
            return 0.0;
        };
        self.brain
            .resolve(&ai.runtime, view, &nav.motion.target_repath_distance)
            .and_then(Value::as_number)
            .map_or(0.0, |value| value as f32)
    }

    /// The steering of a navigation config of the archetype, or of the node's own fields.
    fn steering(
        &self,
        ai: &MobAi,
        node: NodeId,
        config: Option<&NavConfig>,
        view: &View<'_>,
    ) -> Steering {
        let scale = self.state.scale;
        if let Some(config) = config {
            let run = Some(config.kind) == ai.names.run_config;
            // Undying (mob behaviour 2): a run speeds up from rest at half the config's rate
            // and its minimum speed is no floor. Observed, first 100 ms of retail runs from
            // rest: median 2.20 m/s for spider_melee (n=88, minimum 40), 2.16 wolf_grey (n=7,
            // minimum 7), 1.55 ghost (n=25, minimum 6) ([`RUN_ACCELERATION_SHARE`]).
            let combat_run = run || Some(config.kind) == ai.names.close_run_config;
            let share = if combat_run {
                RUN_ACCELERATION_SHARE
            } else {
                1.0
            };
            return Steering {
                max_speed_mps: self
                    .state
                    .run_speed_mps
                    .filter(|_| run)
                    .unwrap_or(config.max_speed * scale),
                min_speed_mps: if combat_run {
                    0.0
                } else {
                    config.min_speed * scale
                },
                acceleration_mps2: config.linear_acceleration * scale * share,
                deceleration_mps2: config.linear_deceleration * scale,
                turn_rate_deg_s: config.turn_rate_deg,
                arrival_m: config.arrival_threshold,
            };
        }
        let number = |param: &Param| {
            self.brain
                .resolve(&ai.runtime, view, param)
                .and_then(Value::as_number)
                // Node fields of metres and seconds.
                .map_or(0.0, |value| value as f32)
        };
        let (motion, turn_rate) = match &ai.data().node(node).kind {
            NodeKind::Navigation(nav) => (&nav.motion, &nav.turn_rate),
            // Inferred: `DirectionChangeRateDegs` (360 on every strafe node) is the turn rate of a
            // strafe without a config; its facing converges by `FacingConvergenceRate`, a time
            // in seconds ([`StrafeFacing`]).
            NodeKind::Strafe(strafe) => (&strafe.motion, &strafe.direction_change_rate),
            _ => return STANDING,
        };
        Steering {
            max_speed_mps: number(&motion.max_speed) * scale,
            min_speed_mps: number(&motion.min_speed) * scale,
            acceleration_mps2: number(&motion.linear_acceleration) * scale,
            deceleration_mps2: number(&motion.linear_deceleration) * scale,
            turn_rate_deg_s: number(turn_rate),
            arrival_m: number(&motion.arrival_threshold),
        }
    }

    /// Applies the tree's commands at `now_ms` to the mob at `at`; its remote actions reach
    /// `others`.
    fn apply(
        &mut self,
        ai: &MobAi,
        at: Position,
        now_ms: u64,
        out: Vec<Command>,
        thought: &mut Thought,
        others: Others<'_>,
    ) {
        let passive = self.passive(ai);
        for command in out {
            match command {
                Command::PlayTask {
                    slot,
                    node,
                    task,
                    action,
                    done_at_ms,
                } => {
                    self.log_decision(ai, others.entity, at, node, task);
                    let tags = self.brain.tags();
                    self.state
                        .play(ai, tags, slot, task, action, done_at_ms, now_ms);
                    // The action's `TriggerEntity` activities run as it starts, each when the
                    // conditions of its branches hold.
                    if let Some(cage) = ai.data().cage_actions.get(action as usize) {
                        let has_tag = |tag| tags.contains(&tag);
                        for trigger in &cage.triggers {
                            if trigger.condition.holds(&has_tag) {
                                self.trigger(ai, trigger.trigger, thought);
                            }
                        }
                    }
                }
                Command::EndTask { slot } => {
                    if self.state.task_slot == Some(slot) {
                        self.state.end_attack();
                        self.state.turn = None;
                    }
                }
                Command::Navigate {
                    slot,
                    node,
                    task,
                    destination,
                    config,
                } => {
                    let config_index = config;
                    let config = config
                        .and_then(|index| ai.arch(self.state.archetype)?.nav_configs.get(index));
                    let steering = {
                        let view = self.state.view(ai, at, now_ms, passive);
                        self.steering(ai, node, config, &view)
                    };
                    // A move to where the mob stands is done at once and shows no move: retail
                    // ends a navigation at its arrival (Inferred), and the live pistoleer of
                    // archetype 678 played `Move_CAGE_Task` 1,190 times on its own waypoint at
                    // (7773.8, 3565.8), its Patrol sub-tree's `PatrolMove` (node 1173) before
                    // each waypoint task: it walked in place (sim log 2026-11-12 14:28 to 14:35).
                    if let Destination::Point(point) = destination
                        && at.horizontal_distance(position_of(point)) <= steering.arrival_m
                    {
                        self.state.stop_moving();
                        // Undying (T390): nor at a place by a target out of its reach
                        // ([`MindState::beyond_reach`]).
                        let outcome = if self.state.beyond_reach(at, position_of(point)) {
                            MotionOutcome::Failed
                        } else {
                            MotionOutcome::Arrived
                        };
                        self.brain.report_motion(slot, outcome);
                        continue;
                    }
                    let flees = match &ai.data().node(node).kind {
                        NodeKind::Navigation(nav) => {
                            nav.motion.nav_config.is_some()
                                && nav.motion.nav_config == ai.names.flee_config
                        }
                        _ => false,
                    };
                    // A point the node picked around the target is picked again as the target
                    // moves, as the config's point of a move to the target is. Kept as it was
                    // picked, the mob ran to where the player had been and hit the air (live
                    // 2026-11-23 23:17:33 to 23:17:40: a skeleton of archetype 617 ran
                    // `RunToTarget_TicketPosition`, node 574, to the player's place of 3 s
                    // before and played `Attack_2H_Flurry` 11.35 m from the player).
                    let around_target = match &ai.data().node(node).kind {
                        NodeKind::Navigation(nav) => {
                            nav.nav_key.is_none()
                                && nav
                                    .motion
                                    .select_position
                                    .as_ref()
                                    .is_some_and(|params| params.origin == PositionType::Target)
                        }
                        _ => false,
                    };
                    let repath_m = {
                        let view = self.state.view(ai, at, now_ms, passive);
                        self.repath_m(ai, node, config, &view)
                    };
                    let kind = match (destination, self.state.target_at) {
                        (Destination::Point(point), Some(target_at)) if around_target => {
                            MotionKind::Follow {
                                goal: Some((position_of(point), target_at)),
                                repath_m,
                                around: Some(Around::Node(node)),
                            }
                        }
                        (Destination::Point(point), _) => MotionKind::To(position_of(point)),
                        (Destination::Target, _) if flees => MotionKind::Away,
                        (Destination::Target, _) => MotionKind::Follow {
                            goal: None,
                            repath_m,
                            around: config_index.map(Around::Config),
                        },
                    };
                    self.state.motion = Some(Motion {
                        slot,
                        kind,
                        steering,
                    });
                    self.log_decision(ai, others.entity, at, node, task);
                    self.state
                        .start_move_action(ai, self.brain.tags(), slot, task, now_ms);
                }
                Command::Strafe {
                    slot,
                    node,
                    task,
                    config,
                } => {
                    let NodeKind::Strafe(strafe) = &ai.data().node(node).kind else {
                        continue;
                    };
                    self.log_decision(ai, others.entity, at, node, task);
                    let config = config
                        .and_then(|index| ai.arch(self.state.archetype)?.nav_configs.get(index));
                    let (steering, ideal, lateral, convergence_s) = {
                        let view = self.state.view(ai, at, now_ms, passive);
                        // A field the node leaves unset comes from the slice's strafe config
                        // ([`strafe_config_number`]).
                        let number = |param: &Param, field: &str| {
                            self.brain
                                .resolve(&ai.runtime, &view, param)
                                .and_then(Value::as_number)
                                .or_else(|| strafe_config_number(config, field))
                        };
                        (
                            self.steering(ai, node, config, &view),
                            (
                                number(&strafe.ideal_distance_min, IDEAL_MIN_FIELD).unwrap_or(0.0),
                                number(&strafe.ideal_distance_max, IDEAL_MAX_FIELD).unwrap_or(0.0),
                            ),
                            number(&strafe.lateral_frequency_min, LATERAL_MIN_FIELD)
                                .zip(number(&strafe.lateral_frequency_max, LATERAL_MAX_FIELD)),
                            number(&strafe.facing_convergence_rate, FACING_CONVERGENCE_FIELD),
                        )
                    };
                    // Seconds of the node.
                    #[allow(clippy::cast_possible_truncation, reason = "seconds of the node")]
                    let facing = convergence_s.filter(|time_s| *time_s > 0.0).map_or(
                        StrafeFacing::TurnRate,
                        |time_s| StrafeFacing::Converge {
                            time_s: time_s as f32,
                        },
                    );
                    // Inferred: one sideways move lasts a random time of its lateral move
                    // frequency (seconds); retail strafes of 31 to 1303 ms were cut earlier by the
                    // next plan (trace finding b).
                    let lateral_s =
                        lateral.map_or(0.0, |(min, max)| self.state.picks.range(min, max));
                    let left = self.state.picks.unit() < HALF;
                    // Metres and seconds of the node.
                    #[allow(
                        clippy::cast_possible_truncation,
                        clippy::cast_sign_loss,
                        reason = "metres and seconds of the node"
                    )]
                    let (ideal_m, until_ms) = (
                        (ideal.0 as f32, ideal.1 as f32),
                        now_ms + (lateral_s * MS_PER_S_F64) as u64,
                    );
                    self.state.motion = Some(Motion {
                        slot,
                        kind: MotionKind::Strafe {
                            ideal_m,
                            left,
                            until_ms,
                            facing,
                        },
                        steering,
                    });
                    self.state.show(ai, slot, task, now_ms);
                }
                Command::StopMotion { slot } => {
                    if self.state.motion.is_some_and(|motion| motion.slot == slot) {
                        self.state.stop_moving();
                    }
                }
                Command::StatusEffect {
                    effect,
                    apply,
                    node,
                } => {
                    self.status_effect(ai, effect, apply, thought);
                    self.log_reset(ai, effect, apply, node, at, now_ms);
                }
                Command::LockTarget(locked) => self.state.locked = locked,
                Command::ManualTarget(point) => self.state.manual = point.map(position_of),
                Command::Action { node, target_index } => match &ai.data().node(node).kind {
                    NodeKind::ExecuteSpawn {
                        slice,
                        count,
                        position_key,
                        ..
                    } => {
                        let passive = self.passive(ai);
                        let view = self.state.view(ai, at, now_ms, passive);
                        let count = self
                            .brain
                            .resolve(&ai.runtime, &view, count)
                            .and_then(Value::as_number)
                            // A handful of adds.
                            .map_or(0, |count| count.max(0.0).round() as u32);
                        let at = position_key.and_then(|key| match self.brain.fact(key) {
                            Some(Value::Vec3(point)) => Some(position_of(point)),
                            _ => None,
                        });
                        thought.summons.push(Summon {
                            asset: slice.guid,
                            count,
                            at,
                        });
                    }
                    NodeKind::SelectWaypoint => {
                        if let Some(route) = &mut self.state.route {
                            route.advance();
                            route.visit(self.state.picks.unit());
                        }
                    }
                    NodeKind::TriggerEntity { trigger } => self.trigger(ai, *trigger, thought),
                    NodeKind::TriggerRemoteEntity {
                        trigger,
                        all_targets,
                        target,
                    } => {
                        let targets = self.state.remote_targets(
                            ai,
                            at,
                            others,
                            Some(target),
                            *all_targets,
                            target_index,
                        );
                        thought
                            .remote_triggers
                            .extend(targets.into_iter().map(|mob| (mob, *trigger)));
                    }
                    NodeKind::SetRemoteFact {
                        fact,
                        value,
                        overwrite,
                        target,
                    } => {
                        let value = {
                            let view = self.state.view(ai, at, now_ms, passive);
                            self.brain.resolve(&ai.runtime, &view, value)
                        };
                        let (Some(key), Some(value)) = (ai.data().key(ai.name(*fact)), value)
                        else {
                            continue;
                        };
                        // Inferred: the node names no `UseAllAvailableTargets`; it sets the fact
                        // on every target.
                        let targets = self.state.remote_targets(
                            ai,
                            at,
                            others,
                            Some(target),
                            true,
                            target_index,
                        );
                        thought
                            .remote_facts
                            .extend(targets.into_iter().map(|mob| RemoteFact {
                                mob,
                                key,
                                value,
                                overwrite: *overwrite,
                            }));
                    }
                    NodeKind::AssignOrder { order } => {
                        // Inferred: the node names no target; the order goes to every action
                        // target of its tracker.
                        let targets =
                            self.state
                                .remote_targets(ai, at, others, None, true, target_index);
                        thought
                            .orders
                            .extend(targets.into_iter().map(|mob| (mob, *order)));
                    }
                    NodeKind::CompleteOrder => self.state.order = None,
                    NodeKind::UpdateNwTags { main, operations } => {
                        if let Some(tags) = self
                            .state
                            .tags_after(std::iter::once(main).chain(operations))
                        {
                            self.state.nw_tags = tags;
                        }
                    }
                    other => tracing::warn!(
                        archetype = self.state.archetype,
                        node = ?std::mem::discriminant(other),
                        "tree action the sim does not run went out"
                    ),
                },
                Command::EncounterEvent(event) => {
                    tracing::debug!(
                        archetype = self.state.archetype,
                        event = ai.name(event),
                        "tree encounter event"
                    );
                    thought.encounter_events.push(event);
                }
                Command::TrackActionTargets(Some(tracker)) => self.state.trackers.push(tracker),
                Command::TrackActionTargets(None) => {
                    self.state.trackers.pop();
                }
                // The tags stay in the brain (the replicated tag state reads them).
                Command::Tag { .. } => {}
            }
        }
    }

    /// Runs the slice triggers named `trigger` of the mob's archetype: each joins `thought`.
    fn trigger(&self, ai: &MobAi, trigger: NameId, thought: &mut Thought) {
        let name = ai.name(trigger);
        let Some(arch) = ai.arch(self.state.archetype) else {
            return;
        };
        let before = thought.triggers.len();
        thought
            .triggers
            .extend(arch.triggers_named(name, |id| ai.name(id)).copied());
        if thought.triggers.len() == before {
            tracing::debug!(
                archetype = self.state.archetype,
                trigger = name,
                "trigger of no slice component"
            );
        }
    }

    /// Logs the start of a leash reset by tree node `node` (the live check of the leash): what
    /// the tree's leash conditions read then.
    fn log_reset(
        &self,
        ai: &MobAi,
        effect: NameId,
        apply: bool,
        node: NodeId,
        at: Position,
        now_ms: u64,
    ) {
        if !apply || (Some(effect) != ai.names.reset && Some(effect) != ai.names.reset_no_heal) {
            return;
        }
        let state = &self.state;
        tracing::debug!(
            archetype = state.archetype,
            node,
            since_reachable_ms = ?state.reachable_ms.map(|at_ms| now_ms.saturating_sub(at_ms)),
            from_spawn_m = at.horizontal_distance(state.spawn),
            from_waypoint_m = ?state.route.as_ref().and_then(RouteWalk::point).map(|point| at.horizontal_distance(point)),
            target_at = ?state.target_at,
            x = at.x,
            y = at.y,
            z = at.z,
            "mob leash reset"
        );
    }

    /// The tree applies (`apply`) or removes status effect `effect`. The sim keeps the effects
    /// for the `SE_` keys; a leash reset (`ResetAI`, `ResetAINoHeal`) ends the fight, and the
    /// end of `ResetAI` heals (see [`Thought::healed`]).
    fn status_effect(&mut self, ai: &MobAi, effect: NameId, apply: bool, thought: &mut Thought) {
        let state = &mut self.state;
        state.status_changes.push((effect, apply));
        if apply {
            if !state.statuses.contains(&effect) {
                state.statuses.push(effect);
            }
            if Some(effect) == ai.names.reset || Some(effect) == ai.names.reset_no_heal {
                // Inferred: the reset walks home and forgets the fight.
                state.target = None;
                state.threat.clear();
                state.last_damage = None;
            }
        } else {
            state.statuses.retain(|known| *known != effect);
            thought.healed |= Some(effect) == ai.names.reset;
        }
    }
}

/// The steering of a node that does not move.
const STANDING: Steering = Steering {
    max_speed_mps: 0.0,
    min_speed_mps: 0.0,
    acceleration_mps2: 0.0,
    deceleration_mps2: 0.0,
    turn_rate_deg_s: 0.0,
    arrival_m: 0.0,
};

/// The text value of parameter `name` of `window`.
fn param_of(window: &ProcWindow, name: Option<NameId>) -> Option<NameId> {
    let name = name?;
    window
        .params
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, value)| *value)
}

/// The reach `reach` of a damage window for a model `scale` times its slice's size
/// ([`TreeMind::set_scale`]).
fn scaled(reach: MobReach, scale: f32) -> MobReach {
    MobReach {
        reach_m: reach.reach_m * scale,
        ..reach
    }
}

/// How the swing of a damage window reaches (Inferred: the joint the shape hangs on is Unknown
/// without the creature's skeleton): the shape reaches its radius plus its length (twice the
/// capsule's half height) in front of the body. The body itself moves in by the entry's
/// `Homing` clips ([`mob_homing`]), so the swing does not lunge at the hit; it faces a target
/// within the clip's `MaxAngle` (Observed: the boar's gore homing angle 180). Without a homing
/// clip it faces where it aimed.
fn window_reach(ai: &MobAi, window: &ProcWindow, homing: Option<&HomingClip>) -> MobReach {
    let number = |name: Option<NameId>| {
        param_of(window, name).and_then(|value| ai.name(value).trim().parse::<f32>().ok())
    };
    let radius = number(ai.names.shape_radius).unwrap_or(0.0);
    let half_height = number(ai.names.shape_half_height).unwrap_or(0.0);
    // Undying (T390): a box on another joint reaches half its larger size from the front of the
    // body ([`root_box`]).
    let boxed = root_box(ai, window).map_or(0.0, |[right, ahead]| right.max(ahead));
    MobReach {
        lunge_max_m: 0.0,
        lunge_turn_rad: homing.map_or(0.0, |clip| clip.max_angle_rad),
        reach_m: (radius + CAPSULE_ENDS * half_height).max(boxed),
    }
}

/// The `m_strafeActionParams` fields of a slice's navigation config that a strafe node leaves
/// unset (Observed: the undead pistoleer's `Strafe_Close` sets `IdealDistanceMin` 2.5 and
/// `IdealDistanceMax` 5.5 and no `LateralMovementFrequency`; its slice's `Strafe` config holds
/// `m_lateralMovementFrequencyMin` 1 and `Max` 3). Without them its strafe ended in one tick and
/// it stood in `Combat_Idle` between its shots beside a player (sim test 2026-11-12); retail it
/// shot a player 1 m away every 1 to 2 s (MSQ5-lv25 ledger, 423,090 to 426,024 ms).
const IDEAL_MIN_FIELD: &str = "m_idealDistanceMin";
const IDEAL_MAX_FIELD: &str = "m_idealDistanceMax";
const LATERAL_MIN_FIELD: &str = "m_lateralMovementFrequencyMin";
const LATERAL_MAX_FIELD: &str = "m_lateralMovementFrequencyMax";
/// The slice config's facing convergence time of a strafe (Observed: 0.25 in the `Strafe` and
/// `StrafeFar` configs of the first mate, the beach grenadier and the chaplain, as on every
/// strafe node; [`StrafeFacing`]).
const FACING_CONVERGENCE_FIELD: &str = "m_facingConvergenceRate";

/// The number of strafe field `field` in the slice navigation config `config` (its
/// `action_params`, by the lower-case CRC32 of the field name).
fn strafe_config_number(config: Option<&NavConfig>, field: &str) -> Option<f64> {
    let crc = nw_formats::objectstream::lowercase_crc32(field);
    config?
        .action_params
        .iter()
        .find(|(known, _)| *known == crc)
        .and_then(|(_, value)| value.as_number())
}

/// How far a normal mob chases from its spawn where the game data and the captures give no
/// value: 50 yards. Player's design choice 2026-11-12, used only where the game data and the
/// captures give no value (898 of the 922 archetypes take their slice's `CombatLeashDistance` or
/// their trees' literal; the other 24 are spell slices, hazards, catacomb bosses and gorillas).
const NORMAL_CHASE_M: f32 = 45.72;
/// How far a named mob chases: 75 yards. Player's design choice 2026-11-12, used only where the
/// game data and the captures give no value.
const NAMED_CHASE_M: f32 = 68.58;
/// How far an elite or boss mob chases: 100 yards. Player's design choice 2026-11-12, used only
/// where the game data and the captures give no value.
const ELITE_CHASE_M: f32 = 91.44;
/// The starts of the `CreatureType`s of the vitals rows of named mobs (Observed values:
/// `Named_Solo`, `Named_Solo+`).
const NAMED_TYPE: &str = "Named";
/// The `CreatureType`s of the vitals rows of elite and boss mobs (Observed values: `Elite`,
/// `Elite+`, `EliteBoss`, `Dungeon`, `DungeonBoss`, `Raid10`, `Catacombs`, `SoloBoss`, ...): the
/// group content and every boss.
const ELITE_TYPES: [&str; 4] = ["Elite", "Dungeon", "Raid", "Catacombs"];
const BOSS_TYPE: &str = "Boss";

/// The chase distance of a mob of vitals `CreatureType` `creature_type` where the data gives
/// none: elite and boss mobs [`ELITE_CHASE_M`], named mobs [`NAMED_CHASE_M`], every other
/// [`NORMAL_CHASE_M`] (player's design choice 2026-11-12).
pub fn chase_fallback_m(creature_type: Option<&str>) -> f32 {
    let kind = creature_type.unwrap_or_default();
    if kind.contains(BOSS_TYPE) || ELITE_TYPES.iter().any(|elite| kind.starts_with(elite)) {
        ELITE_CHASE_M
    } else if kind.starts_with(NAMED_TYPE) {
        NAMED_CHASE_M
    } else {
        NORMAL_CHASE_M
    }
}

/// Undying: whether a tree of archetype `arch` runs from its target (a navigation with the flee
/// config, [`FLEE_CONFIG`]): prey.
fn flees_in_data(data: &AiData, arch: &Archetype, flee: Option<NameId>) -> bool {
    let Some(flee) = flee else {
        return false;
    };
    let mut open: Vec<NodeId> = arch
        .trees
        .iter()
        .filter_map(|tree| data.trees.get(tree.tree? as usize)?.root)
        .collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = open.pop() {
        if !seen.insert(id) {
            continue;
        }
        let kind = &data.node(id).kind;
        if let NodeKind::Navigation(nav) = kind
            && nav.motion.nav_config == Some(flee)
        {
            return true;
        }
        open.extend(kind.child());
        open.extend(data.children(id).iter().copied());
    }
    false
}

/// Whether the data gives archetype `arch` its chase distance (`combat_leash`, the key
/// `CombatLeashDistance`): its slice's config holds the key, or a condition of its trees reads
/// the key with a literal beside it (`$CombatLeashDistance|70`, the base trees' leashes).
fn chase_from_data(data: &AiData, arch: &Archetype, combat_leash: Option<KeyId>) -> bool {
    let Some(key) = combat_leash else {
        return false;
    };
    if arch.config_value(key).is_some() {
        return true;
    }
    let mut open: Vec<NodeId> = arch
        .trees
        .iter()
        .filter_map(|tree| data.trees.get(tree.tree? as usize)?.root)
        .collect();
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = open.pop() {
        if !seen.insert(id) {
            continue;
        }
        let kind = &data.node(id).kind;
        let gates = match kind {
            NodeKind::BlackboardCondition { gates, .. }
            | NodeKind::DistanceCondition { gates, .. } => Some(&**gates),
            NodeKind::EntityQuery { params, .. } => Some(&params.gates),
            _ => None,
        };
        let literal = gates.is_some_and(|gates| {
            [&gates.entry, &gates.continuation, &gates.interrupt]
                .into_iter()
                .flat_map(|group| &group.conditions)
                .flat_map(|condition| [&condition.left, &condition.right])
                .any(|param| param.key == Some(key) && param.value.is_some())
        });
        if literal {
            return true;
        }
        open.extend(kind.child());
        open.extend(data.children(id).iter().copied());
    }
    false
}

/// The clip whose shape the hit of damage clip `window` swings: its own, or, when it names no
/// shape, the clip of the weapon's database `weapon` with the same `DamageTableRow` (Inferred:
/// the hit written in both databases, as [`MindState::open_windows`] takes it; the weapon's
/// clip holds the shape of its hit volume). Observed: the undead berserker's
/// `Berserk_Sword_Swing_Right` holds `Undead_1H_Sword_Slash` at 0.41 s without a shape in its
/// body's entry, and at 0.40 s with radius 0.25 and half height 0.35 in its weapon's. Without
/// the shape the Quartermaster of "A Most Mysterious Tablet" (archetype 662) missed a live
/// player 0.96 to 2.06 m away "out of reach" (VM sim log 2026-11-12 16:53:26 to 16:53:48);
/// retail, its hits landed 0.99 to 1.31 m away (`12a_msq_08_destroyrune` ledger, 108,777 to
/// 130,076 ms).
fn shaped<'a>(ai: &MobAi, window: &'a ProcWindow, weapon: &'a [ProcWindow]) -> &'a ProcWindow {
    if param_of(window, ai.names.shape_radius).is_some() {
        return window;
    }
    let row = param_of(window, ai.names.damage_row);
    weapon
        .iter()
        .find(|clip| {
            clip.kind == window.kind
                && param_of(clip, ai.names.damage_row) == row
                && param_of(clip, ai.names.shape_radius).is_some()
        })
        .unwrap_or(window)
}

/// Undying (T390): where the shape of damage clip `window` sits on the mob's root, metres to
/// its right and ahead, when it hangs on the root (`JointName` `Xform`). Observed: the dryad
/// shaman's `Shaman_AOE_Combo` puts six spheres of radius 1.75 on its root at 1.7 s, two per
/// `DamageKey`: `atk1` ahead (0, 2.5) and (0, 5), `atk2` left (-2.5, 0) and (-5, -1), `atk3`
/// right (2.5, 0) and (5, -1); judged from the front of the body, all three reached the one
/// target and it took three hits of 992 in one tick (live 2026-12-03, 0014 to 0016).
///
/// Undying (T390): a box ([`root_box`]) on one of [`BOX_ROOT_JOINTS`] sits on the root too.
fn root_place(ai: &MobAi, window: &ProcWindow) -> Option<[f32; 2]> {
    let joint = param_of(window, ai.names.joint).map(|value| ai.name(value).trim());
    let boxed =
        root_box(ai, window).is_some() && BOX_ROOT_JOINTS.contains(&joint.unwrap_or_default());
    if !boxed && (joint != Some(ROOT_JOINT) || param_of(window, ai.names.shape_radius).is_none()) {
        return None;
    }
    let number = |name: Option<NameId>| {
        param_of(window, name)
            .and_then(|value| ai.name(value).trim().parse::<f32>().ok())
            .unwrap_or(0.0)
    };
    Some([number(ai.names.offset_x), number(ai.names.offset_y)])
}

/// Undying (T390): the half sizes of damage clip `window`'s box, to the right and ahead, when its
/// shape is a box. Inferred: the dimensions are full sizes and `ScaleX`/`Y`/`Z` are not applied
/// to them: the `Mist_Path_Eruption` boxes of `Attack_Close_2H_Axe_02` are 3 m long and sit
/// 2, 5, 8, 11 and 14 m ahead, a line without gaps; boxes with `ScaleY` and `ScaleZ` 0 hit in
/// retail. Observed: the black wolf's `Bite_Combo` box (0.6 by 0.8, 1.4 m ahead on
/// `bind_xform`) had no radius and so no reach: 16 of its 17 bites on standing bots missed at
/// 0.9 to 1.8 m (passive run 2026-12-03, build 0017).
fn root_box(ai: &MobAi, window: &ProcWindow) -> Option<[f32; 2]> {
    let cast = param_of(window, ai.names.shape_cast).map(|value| ai.name(value).trim());
    if cast != Some(BOX_CAST) {
        return None;
    }
    let half = |name: Option<NameId>| {
        param_of(window, name)
            .and_then(|value| ai.name(value).trim().parse::<f32>().ok())
            .map_or(0.0, |size| size.max(0.0) / 2.0)
    };
    Some([half(ai.names.box_x), half(ai.names.box_y)])
}

/// A capsule's length is twice its half height.
const CAPSULE_ENDS: f32 = 2.0;

fn position_of(point: [f32; 3]) -> Position {
    Position {
        x: point[0],
        y: point[1],
        z: point[2],
    }
}

fn vec3(at: Position) -> Value {
    Value::Vec3([at.x, at.y, at.z])
}

/// A blackboard with nothing set (a navigation config's own pick reads only its literals).
struct NoBoard;

impl Blackboard for NoBoard {
    fn value(&self, _key: KeyId) -> Option<Value> {
        None
    }

    fn dynamic_scale(&self) -> Option<f64> {
        None
    }
}

/// The world as one mob's tree reads it.
struct View<'a> {
    ai: &'a MobAi,
    state: &'a MindState,
    at: Position,
    now_ms: u64,
    passive: bool,
    target: Option<TargetView>,
    candidates: u32,
    health_share: f32,
    ground: Option<&'a (dyn Ground + Sync)>,
    /// The random numbers of position picks (the tree's own draws are in its brain).
    picks: Cell<Rng48>,
    /// The other mobs its remote actions reach.
    others: Others<'a>,
    /// The living players near it ([`Surroundings::seen`]).
    seen: &'a [Seen],
    /// The status effects the sim holds on it.
    held: Option<&'a HeldEffects>,
}

impl View<'_> {
    fn draw(&self) -> f32 {
        let mut rng = self.picks.get();
        let unit = rng.unit();
        self.picks.set(rng);
        unit
    }

    fn max_slope(&self) -> Option<f32> {
        self.ai.arch(self.state.archetype)?.max_slope_deg
    }
}

impl World for View<'_> {
    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn engine_value(&self, key: EngineKey) -> Option<Value> {
        let state = self.state;
        let target = self.target;
        Some(match key {
            EngineKey::HasTarget => Value::Bool(target.is_some()),
            EngineKey::TargetScore => {
                target?;
                Value::Float(HELD_TARGET_SCORE)
            }
            // Undying (mob behaviour 3): from the mob's capsule to the player's, as retail
            // ([`TargetView::gap_m`]).
            EngineKey::TargetDist => Value::Float(target?.gap_m),
            EngineKey::TargetAngle => Value::Float(target?.angle_deg),
            EngineKey::TargetPos | EngineKey::TargetLastKnownPos => vec3(target?.position),
            EngineKey::TargetVisible => Value::Bool(target.is_some_and(|target| target.visible)),
            EngineKey::TargetReachable | EngineKey::TargetDirectlyReachable => {
                Value::Bool(target.is_some_and(|target| target.reachable))
            }
            EngineKey::TargetVitalsState => {
                target?;
                Value::Int(ALIVE_VITALS_STATE)
            }
            EngineKey::VitalsState => Value::Int(ALIVE_VITALS_STATE),
            EngineKey::TimeSinceTargetReachable => {
                target?;
                let since = state
                    .reachable_ms
                    .map_or(self.now_ms, |at| self.now_ms.saturating_sub(at));
                // Seconds of a fight.
                #[allow(clippy::cast_precision_loss, reason = "seconds of a fight")]
                Value::Float(since as f32 / MS_PER_S)
            }
            EngineKey::HealthPercent => Value::Float(self.health_share * PERCENT),
            EngineKey::SpawnPos => vec3(state.spawn),
            EngineKey::LastDamagePos => vec3(state.last_damage?),
            EngineKey::FullBodyReaction => Value::Bool(state.reaction_until_ms.is_some()),
            EngineKey::Passive => Value::Int(i64::from(self.passive)),
            EngineKey::WaypointPos => vec3(state.route.as_ref()?.point()?),
            EngineKey::WaypointDuration => Value::Float(state.route.as_ref()?.wait_s()),
            EngineKey::WaypointTask => Value::Text(state.route.as_ref()?.task()?.task),
            EngineKey::WaypointDurationMin => {
                Value::Float(state.route.as_ref()?.task()?.duration_s[0])
            }
            EngineKey::WaypointDurationMax => {
                Value::Float(state.route.as_ref()?.task()?.duration_s[1])
            }
            EngineKey::WaypointAlign => Value::Bool(state.route.as_ref()?.task()?.align),
            EngineKey::LeashOptOut => {
                let opt_out = self
                    .ai
                    .config_number(state.archetype, LEASH_OPT_OUT_PARAM)
                    .unwrap_or(0.0);
                // An opt-out of 0 or 1.
                #[allow(clippy::cast_possible_truncation, reason = "an opt-out of 0 or 1")]
                Value::Int(opt_out.round() as i64)
            }
            EngineKey::DifficultyTier => {
                if let Some(tier) = state.difficulty_tier {
                    return Some(Value::Int(i64::from(tier)));
                }
                let tier = self
                    .ai
                    .config_number(state.archetype, DIFFICULTY_TIER_PARAM)?;
                // A tier of 0 to 3.
                #[allow(clippy::cast_possible_truncation, reason = "a tier of 0 to 3")]
                Value::Int(tier.round() as i64)
            }
            EngineKey::AiOrder => Value::Int(i64::from(state.order?)),
            EngineKey::GuardObjectivePos => Value::Vec3(state.guard_objective?),
            EngineKey::AttackObjectivePos => {
                let (_, at) = state.attack_objective?;
                Value::Vec3([at.x, at.y, at.z])
            }
            // The engine's leash: the fallback of a mob whose data gives none; else the slice
            // config and the trees' literals hold it.
            EngineKey::CombatLeashDistance => Value::Float(state.chase_fallback_m?),
            _ => return None,
        })
    }

    fn has_status_effect(&self, effect: &str) -> bool {
        self.state
            .statuses
            .iter()
            .any(|status| self.ai.name(*status) == effect)
            || self.held.is_some_and(|held| {
                held.effects
                    .iter()
                    .any(|held| held.eq_ignore_ascii_case(effect))
            })
    }

    fn has_status_category(&self, category: &str) -> bool {
        self.held.is_some_and(|held| {
            held.categories
                .iter()
                .any(|held| held.eq_ignore_ascii_case(category))
        })
    }

    fn position(&self, of: PositionType) -> Option<[f32; 3]> {
        let state = self.state;
        let at = match of {
            PositionType::Own => self.at,
            PositionType::Target | PositionType::LastKnownTarget | PositionType::ActionTarget => {
                self.target?.position
            }
            PositionType::SpawnPosition => state.spawn,
            PositionType::LastDamagePosition => state.last_damage?,
            PositionType::WaypointPosition => state.route.as_ref()?.point()?,
            PositionType::GuardObjectivePosition => return state.guard_objective,
            PositionType::AttackObjectivePosition => state.attack_objective?.1,
            // Group, nav link and above-start positions: the sim has no such data (a selected
            // position is a tree fact, read through the blackboard).
            PositionType::SelectedPosition
            | PositionType::GroupCenter
            | PositionType::AboveStartPosition
            | PositionType::NavLinkEndPosition => return None,
        };
        Some([at.x, at.y, at.z])
    }

    fn action_targets(&self, params: &TrackerParams) -> u32 {
        // Inferred: without a tag (or with `Player`), the players the mob could take as targets
        // within its combat vision (the targeting profile's curves are Unknown); with another
        // tag, the other mobs that carry it.
        let tag = [params.tag_filter, params.target.tag_filter]
            .into_iter()
            .find(|tag| !self.ai.name(*tag).is_empty());
        match tag {
            Some(tag) if self.ai.name(tag) != PLAYER_TAG => {
                let others = self.others;
                let tagged = others
                    .tagged
                    .iter()
                    .filter(|mob| mob.entity != others.entity && mob.tags.contains(&tag))
                    .count();
                u32::try_from(tagged).unwrap_or(u32::MAX)
            }
            _ => self.candidates,
        }
    }

    fn entity_query(&self, params: &EntityQueryParams, board: &dyn Blackboard) -> bool {
        // Inferred from the three query nodes of the data ("Check Enemies Dead": `Player`,
        // vitals state 4, radius 0 and 200; "Check For Players": `Player`, radius 100; all with
        // the entry condition `Unused Equal 0`): the node counts the entities with `TagFilter`
        // within `Radius` of `Center` (the mob without one) in `MatchingVitalsState` and not in
        // `NotMatchingVitalsState`, and its entry conditions compare that count (their left
        // operand is the placeholder text `Unused`) with their right operand. A state of 6
        // (past the last state: both fields of "Check For Players" hold it) is no filter, and a
        // radius of 0 is the node's limit of 200 m. The threat filter is 2 with an empty text
        // in every node (Inferred: no filter). Only living entities are known here, so a query
        // for another state than alive finds none (Unknown: the states of the dead).
        let state = |param: &Param| match param.resolve(&board) {
            Some(Value::Int(state)) if state != NO_VITALS_STATE_FILTER => Some(state),
            _ => None,
        };
        let wants_alive = state(&params.matching_vitals_state)
            .is_none_or(|state| state == ALIVE_VITALS_STATE)
            && state(&params.not_matching_vitals_state)
                .is_none_or(|state| state != ALIVE_VITALS_STATE);
        let centre = match params.center.resolve(&board) {
            Some(Value::Vec3([x, y, z])) => Position { x, y, z },
            _ => self.at,
        };
        // A radius of a few hundred metres.
        #[allow(clippy::cast_possible_truncation, reason = "a radius of at most 200 m")]
        let radius_m = params
            .radius
            .number(&board)
            .map(|radius| radius as f32)
            .filter(|radius| *radius > 0.0)
            .map_or(ENTITY_QUERY_MAX_RADIUS_M, |radius| {
                radius.min(ENTITY_QUERY_MAX_RADIUS_M)
            });
        let within = |at: Position| at.horizontal_distance(centre) <= radius_m;
        let tag = self.ai.name(params.tag_filter);
        let found = if !wants_alive {
            0
        } else if tag.is_empty() || tag == PLAYER_TAG {
            self.seen
                .iter()
                .filter(|player| within(player.position))
                .count()
        } else {
            self.others
                .tagged
                .iter()
                .filter(|mob| {
                    mob.entity != self.others.entity
                        && within(mob.position)
                        && mob.tags.iter().any(|own| self.ai.name(*own) == tag)
                })
                .count()
        };
        let found = Value::Int(i64::try_from(found).unwrap_or(i64::MAX));
        let entry = &params.gates.entry;
        if entry.is_empty() {
            // Inferred: a query with no condition passes when it finds an entity.
            return found != Value::Int(0);
        }
        entry.holds_for(found, &board)
    }

    fn entities_with_tag(&self, tag: &str) -> u32 {
        // Only the tags trees gave (`UpdateNWTags`) are known: the slices' own `NWTags` are not
        // in the AI data (Unknown).
        let tagged = self
            .others
            .tagged
            .iter()
            .filter(|mob| mob.tags.iter().any(|own| self.ai.name(*own) == tag))
            .count();
        u32::try_from(tagged).unwrap_or(u32::MAX)
    }

    fn can_act(&self, kind: &NodeKind, target_index: Option<u32>) -> bool {
        let state = self.state;
        let reaches = |target: Option<&ActionTarget>| {
            !state
                .remote_targets(self.ai, self.at, self.others, target, true, target_index)
                .is_empty()
        };
        match kind {
            NodeKind::ExecuteSpawn { .. }
            | NodeKind::TriggerEntity { .. }
            | NodeKind::SelectWaypoint => true,
            NodeKind::TriggerRemoteEntity { target, .. } => reaches(Some(target)),
            NodeKind::SetRemoteFact { fact, target, .. } => {
                self.ai.data().key(self.ai.name(*fact)).is_some() && reaches(Some(target))
            }
            NodeKind::AssignOrder { .. } => reaches(None),
            NodeKind::CompleteOrder => state.order.is_some(),
            NodeKind::UpdateNwTags { main, operations } => state
                .tags_after(std::iter::once(main).chain(operations))
                .is_some(),
            // Unknown: the node names no projectile and no beam; they are components of the
            // mob's slice (`ProjectileSpawner`, the beam attack of `BeamName`), which the AI data
            // does not hold, so the sim fires neither and the node fails.
            NodeKind::SpawnProjectile(_) | NodeKind::SetBeam { .. } => false,
            _ => false,
        }
    }

    fn has_patrol(&self) -> bool {
        self.state.route.is_some()
    }

    fn line_of_sight(&self, _from: [f32; 3], _to: [f32; 3]) -> bool {
        // The server has no level geometry to block a line (Inferred: nothing blocks).
        true
    }

    fn nav_clearance(&self, direction_deg: f64, distance: f64, _from_wall: f64) -> bool {
        let Some(ground) = self.ground else {
            return true;
        };
        // Metres of a node.
        #[allow(clippy::cast_possible_truncation, reason = "metres of a node")]
        let end = ahead(
            self.at,
            turned(self.state.yaw, direction_deg),
            distance as f32,
        );
        floor_line(ground, self.at, end, self.max_slope()).is_some()
    }

    fn select_position(
        &self,
        params: &SelectPositionParams,
        board: &dyn Blackboard,
    ) -> Option<[f32; 3]> {
        let (origin, anchor) = (
            position_of(self.position(params.origin)?),
            position_of(self.position(params.anchor)?),
        );
        let number = |plain: &Param, keyed: &Param| {
            if keyed.is_unset() {
                plain.number(&board)
            } else {
                keyed.number(&board)
            }
        };
        let direction = params.direction.number(&board).unwrap_or(0.0);
        // A small whole number.
        #[allow(clippy::cast_possible_truncation, reason = "a small whole number")]
        let base = match direction as i64 {
            ANCHOR_TO_ORIGIN => yaw_toward(anchor, origin),
            ORIGIN_ORIENTATION => self.state.yaw,
            _ => yaw_toward(origin, anchor),
        };
        let start = number(&params.start_angle, &params.start_angle_param).unwrap_or(0.0);
        let stop = number(&params.stop_angle, &params.stop_angle_param).unwrap_or(0.0);
        let span = (stop - start).rem_euclid(FULL_TURN_DEG);
        let range_min = number(&params.range_min, &params.range_min_param).unwrap_or(0.0);
        let range_max = number(&params.range_max, &params.range_max_param).unwrap_or(0.0);
        let attempts = number(&params.max_attempts, &params.max_attempts_param)
            .unwrap_or(1.0)
            .max(1.0);
        // A few attempts.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a few attempts"
        )]
        let attempts = attempts as u32;
        for attempt in 0..attempts {
            let angle = start + f64::from(self.draw()) * span;
            let range = range_min + f64::from(self.draw()) * (range_max - range_min);
            // Metres of a pick.
            #[allow(clippy::cast_possible_truncation, reason = "metres of a pick")]
            let point = ahead(origin, turned(base, angle), range as f32);
            let Some(ground) = self.ground else {
                return Some([point.x, point.y, point.z]);
            };
            // A pick that checks no path takes any floor point (Observed: `CheckPathToOrigin`
            // and `CheckPathToAnchor`); the move then walks a way to it. Requiring a straight
            // floor line from the mob made the beach sword sailor's `ResetToWaypoint` (node
            // 152, origin its waypoint, no path check) fail 25 m out: it played
            // `Combat_Idle` and `Combat_Fidget` again and again and never walked home (retail
            // test `the_beach_sword_sailor_walks_home_from_every_side`, bearing 180 degrees).
            // The point stands as a body moved there stands ([`height_after_move`]): on the
            // floor near its height, else at its own height where the level has no height data,
            // as the floor line keeps it. Requiring a floor there made every pick fail where the
            // level has no height data: a leash reset's walk home to the spawn failed at once and
            // the mob stood past its leash (sim test `a_returning_mob_is_refused`, 2026-11-12).
            if !(params.check_path_to_origin || params.check_path_to_anchor) {
                // With the walk map the point is a place of the map: one that only the map
                // closes becomes the nearest place where a body stands ([`on_map_near`]). Without
                // such a place near, the next attempt picks again, and the last attempt keeps
                // its point as before the map (sim test with the map on, 2026-11-24: the beach
                // officer picked a walk-home point inside a rock, did not arrive, and took no
                // player again).
                let z = height_after_move(ground, point);
                let fitted = on_map_near(ground, Position { z, ..point });
                if attempt + 1 < attempts && ground.closed_by_walk_map(fitted) {
                    continue;
                }
                return Some([fitted.x, fitted.y, fitted.z]);
            }
            if let Some(reached) = floor_line(ground, self.at, point, self.max_slope())
                .filter(|reached| reached.horizontal_distance(point) < FLOOR_STEP_M)
            {
                return Some([reached.x, reached.y, reached.z]);
            }
        }
        None
    }
}

/// A small test AI (feature `test-util`): one archetype whose tree walks home in a leash reset
/// when it is farther than its leash from its spawn, fights a target in reach, runs to a target
/// out of reach, and else stands.
#[cfg(any(test, feature = "test-util"))]
pub mod test_support {
    use nw_ai::build::{Build, run_config};
    use nw_ai::data::{
        AiData, BlockActivity, BlockEffect, CageAction, CageCondition, Creature, FragmentLength,
        FragmentVariant, ProcWindow, ProjectileSlice, RangedAttack, TagActivity, TagEffect, Vision,
    };
    use nw_ai::node::PositionType;
    use nw_ai::value::{CompareOp, Value};
    use nw_content::player_attacks::Flight;
    use nw_formats::objectstream::lowercase_crc32;

    use super::{
        AiRates, COMBAT_LEASH_KEY, DAMAGE_CLIP, DAMAGE_ROW_PARAM, DEATH_ALIAS, LookAssets, MobAi,
        REACTION_ALIAS, RUN_CONFIG, SHAPE_HALF_HEIGHT_PARAM, SHAPE_RADIUS_PARAM,
    };
    use crate::mob_homing::{
        HOMING_CLIP, MAX_ANGLE_PARAM, MOVE_TO_DISTANCE_PARAM, MOVE_TO_DURATION_PARAM,
        MOVE_TO_TARGET_PARAM, RADIUS_PARAM, TURN_RATE_PARAM,
    };

    /// The slice asset of the test archetype.
    pub const TEST_ASSET: [u8; 16] = [0x7e; 16];
    /// The test tree attacks a target this near.
    pub const TEST_REACH_M: f32 = 3.0;
    /// It sees a player this far, all around.
    pub const TEST_SIGHT_M: f32 = 20.0;
    const FULL_CIRCLE_DEG: f32 = 360.0;
    /// Its combat leash.
    pub const TEST_LEASH_M: f32 = 50.0;
    /// It shares a target it takes with mobs this near, at most this many.
    pub const TEST_GROUP_AGGRO_M: f32 = 10.0;
    /// The most mobs it shares a target with.
    pub const TEST_GROUP_AGGRO_CAP: u32 = 2;
    /// Its attack: the task, the length, the cooldown after it and its damage window.
    pub const TEST_ATTACK_TASK: &str = "Attack_Task";
    /// The length of its attack.
    pub const TEST_ATTACK_S: f32 = 1.5;
    /// The cooldown after its attack.
    pub const TEST_COOLDOWN_S: f32 = 2.0;
    /// When its damage window comes after the attack starts.
    pub const TEST_HIT_S: f32 = 0.5;
    /// The damage table and row of its hits.
    pub const TEST_MOB_TABLE: &str = "TestMobTable";
    /// The row of its hits.
    pub const TEST_MOB_ROW: &str = "Test_Mob_Attack";
    /// Its homing: radius, angle, turn rate (degrees per second) and its move to 1 m from the
    /// target in 0.3 s.
    const TEST_HOMING_RADIUS_M: &str = "4";
    const TEST_HOMING_ANGLE_DEG: &str = "180";
    const TEST_HOMING_TURN_DEG_S: &str = "1080";
    /// How near its homing draws it to its target.
    pub const TEST_HOMING_DISTANCE_M: f32 = 1.0;
    const TEST_HOMING_DURATION_S: &str = "0.3";
    const TEST_SHAPE_RADIUS_M: &str = "0.4";
    const TEST_SHAPE_HALF_HEIGHT_M: &str = "0.2";
    const TEST_HIT_LENGTH_S: f32 = 0.2;
    /// Its run, its combat idle and its idle tasks.
    pub const TEST_RUN_TASK: &str = "Move_Combat_Task";
    /// Its combat idle task.
    pub const TEST_COMBAT_IDLE_TASK: &str = "Combat_Idle_Task";
    /// Its idle task.
    pub const TEST_IDLE_TASK: &str = "Idle_Task";
    /// Its walk home in a leash reset.
    pub const TEST_RESET_TASK: &str = "Reset_Move_Task";
    const TEST_REACTION_S: f32 = 0.8;
    const TEST_DEATH_S: f32 = 2.0;
    const TRUE: f32 = 1.0;
    /// A ranged attack of the data: its profile, its name and its projectile slice.
    pub const TEST_RANGED_PROFILE: &str = "AI_Test";
    /// The name of the test ranged attack.
    pub const TEST_RANGED_ATTACK: &str = "Test_Shot";
    /// The projectile slice of the test ranged attack.
    pub const TEST_SHOT_SLICE: &str = "slices/characters/spellslices/test_shot.dynamicslice";
    /// The test ranged attack's range and radius.
    pub const TEST_SHOT_RANGE_M: f32 = 10.0;
    /// The radius of the test projectile.
    pub const TEST_SHOT_RADIUS_M: f32 = 0.5;
    /// The test projectile flies straight at this speed.
    pub const TEST_SHOT_SPEED_MPS: f32 = 20.0;
    const TEST_SHOT_LIFETIME_S: f32 = 5.0;

    /// The data of the test archetype.
    pub fn test_ai_data() -> AiData {
        let mut build = Build::default();
        let damage = build.name(DAMAGE_CLIP);
        let homing = build.name(HOMING_CLIP);
        let param =
            |build: &mut Build, name: &str, value: &str| (build.name(name), build.name(value));
        let windows = vec![
            ProcWindow {
                kind: homing,
                start_s: 0.0,
                end_s: Some(TEST_HIT_S),
                params: vec![
                    param(&mut build, RADIUS_PARAM, TEST_HOMING_RADIUS_M),
                    param(&mut build, MAX_ANGLE_PARAM, TEST_HOMING_ANGLE_DEG),
                    param(&mut build, TURN_RATE_PARAM, TEST_HOMING_TURN_DEG_S),
                    param(
                        &mut build,
                        MOVE_TO_TARGET_PARAM,
                        crate::mob_homing::PARAM_TRUE,
                    ),
                    param(
                        &mut build,
                        MOVE_TO_DISTANCE_PARAM,
                        &TEST_HOMING_DISTANCE_M.to_string(),
                    ),
                    param(&mut build, MOVE_TO_DURATION_PARAM, TEST_HOMING_DURATION_S),
                ],
            },
            ProcWindow {
                kind: damage,
                start_s: TEST_HIT_S,
                end_s: Some(TEST_HIT_S + TEST_HIT_LENGTH_S),
                params: vec![
                    param(&mut build, DAMAGE_ROW_PARAM, TEST_MOB_ROW),
                    param(&mut build, SHAPE_RADIUS_PARAM, TEST_SHAPE_RADIUS_M),
                    param(
                        &mut build,
                        SHAPE_HALF_HEIGHT_PARAM,
                        TEST_SHAPE_HALF_HEIGHT_M,
                    ),
                ],
            },
        ];
        build.action(
            TEST_ATTACK_TASK,
            FragmentLength::Seconds(TEST_ATTACK_S + nw_ai::build::COMPLETION_OFFSET_S),
            Vec::new(),
            windows,
        );
        let attack_params = build.cage_params(TEST_ATTACK_TASK);
        let attack = build.node(nw_ai::node::NodeKind::Cage(Box::new(attack_params)));
        let cooled = build.cooldown(
            super::ATTACK_COOLDOWN,
            TEST_COOLDOWN_S,
            TEST_COOLDOWN_S,
            attack,
        );
        // `Target_Dist` is the gap between the capsules: the gates hold at a centre distance of
        // `TEST_REACH_M`.
        let reach_gap_m = super::capsule_gap_m(TEST_REACH_M, super::DEFAULT_COLLIDER_M);
        let near = build.gate(
            "Target_Dist",
            CompareOp::LessThanOrEqual,
            reach_gap_m,
            cooled,
        );
        let run = build.navigation(TEST_RUN_TASK, Some(RUN_CONFIG));
        let far = build.gate("Target_Dist", CompareOp::GreaterThan, reach_gap_m, run);
        let combat_idle = build.idle(TEST_COMBAT_IDLE_TASK);
        let fight = build.selector(&[near, far, combat_idle]);
        let combat = build.gate("Has_Target", CompareOp::Equal, TRUE, fight);
        let leash_key = build.key(COMBAT_LEASH_KEY);
        let home = build.navigation_to(
            TEST_RESET_TASK,
            Some(RUN_CONFIG),
            PositionType::SpawnPosition,
        );
        // The walk home finishes before the tree plans again (as DistanceLeash's).
        build.data.nodes[home as usize].interruptable = false;
        let reset = build.status_effect(super::RESET_EFFECT, home);
        let leash_param = nw_ai::value::Param {
            key: Some(leash_key),
            value: Some(Value::Float(TEST_LEASH_M)),
        };
        let leash = build.farther_than("Spawn_Pos", leash_param, reset);
        let idle = build.idle(TEST_IDLE_TASK);
        let root = build.selector(&[leash, combat, idle]);
        build.action(
            REACTION_ALIAS,
            FragmentLength::Seconds(TEST_REACTION_S),
            Vec::new(),
            Vec::new(),
        );
        build.action(
            DEATH_ALIAS,
            FragmentLength::Seconds(TEST_DEATH_S),
            Vec::new(),
            Vec::new(),
        );
        let run_kind = build.name(RUN_CONFIG);
        // The keys the design overrides set, as the retail trees read them.
        for key in [
            super::IS_PASSIVE_KEY,
            super::ENABLE_WANDER_KEY,
            super::WANDER_MAX_KEY,
            super::AMBIENT_LEASH_KEY,
        ] {
            build.key(key);
        }

        let table = build.name(TEST_MOB_TABLE);
        let ranged_attacks = vec![RangedAttack {
            profile: build.name(TEST_RANGED_PROFILE),
            attack: build.name(TEST_RANGED_ATTACK),
            range_m: TEST_SHOT_RANGE_M,
            radius_m: TEST_SHOT_RADIUS_M,
            hit_scan: false,
        }];
        let projectile_slices = vec![ProjectileSlice {
            slice: build.name(TEST_SHOT_SLICE),
            flight: Flight {
                base_speed_mps: TEST_SHOT_SPEED_MPS,
                extra_speed_mps: 0.0,
                time_for_max_speed_s: 0.0,
                gravity_mps2: 0.0,
                lifetime_s: TEST_SHOT_LIFETIME_S,
            },
        }];
        let mut data = build.finish(root);
        data.ranged_attacks = ranged_attacks;
        data.projectile_slices = projectile_slices;
        let reaction = data.name_id(REACTION_ALIAS).expect("reaction");
        let death = data.name_id(DEATH_ALIAS).expect("death");
        let mut aliases = vec![(reaction, reaction), (death, death)];
        aliases.sort_unstable();
        data.grids[0].aliases = aliases;
        add_guard_actions(&mut data);
        let arch = &mut data.archetypes[0];
        let vision = Vision {
            angle_deg: FULL_CIRCLE_DEG,
            distance_m: TEST_SIGHT_M,
        };
        arch.ambient_vision = Some(vision);
        arch.nav_configs.push(run_config(run_kind));
        arch.config.push((leash_key, Value::Float(TEST_LEASH_M)));
        arch.damage_table_id = Some(table);
        arch.group_aggro_distance = Some(TEST_GROUP_AGGRO_M);
        arch.group_aggro_cap = Some(TEST_GROUP_AGGRO_CAP);
        data.creatures.push(Creature {
            asset: TEST_ASSET,
            archetype: 0,
        });
        data
    }

    /// Picks that give their origin exactly (every field a test does not set).
    pub fn exact_pick() -> nw_ai::node::SelectPositionParams {
        let zero = nw_ai::value::Param::literal(Value::Float(0.0));
        let unset = nw_ai::value::Param::UNSET;
        nw_ai::node::SelectPositionParams {
            origin: PositionType::Own,
            anchor: PositionType::Own,
            direction: unset,
            mode: unset,
            check_path_to_origin: false,
            check_path_to_anchor: false,
            start_angle: zero,
            stop_angle: zero,
            favor_middle_angle: false,
            range_min: zero,
            range_max: zero,
            distance_from_wall: unset,
            query_radius: unset,
            max_attempts: unset,
            start_angle_param: unset,
            stop_angle_param: unset,
            range_min_param: unset,
            range_max_param: unset,
            distance_from_wall_param: unset,
            query_radius_param: unset,
            max_attempts_param: unset,
            group_detector: unset,
            group_range: unset,
        }
    }

    /// How long the test `BlockBroken` holds its tag (retail `damned_block.actionlist`: 8 s).
    pub const TEST_BLOCK_BROKEN_S: f32 = 8.0;
    /// How long the test `BrokenGuard` reaction plays.
    pub const TEST_BROKEN_GUARD_S: f32 = 1.0;

    /// The block actions of the retail `damned_block.actionlist`, trimmed: the engine runs
    /// `Block` (raises the block and sets `Block` while `BlockBroken` is off; a mob without a
    /// guard never blocks) and `BlockBroken` (unsets its tag after 8 s, holds the regen and
    /// fills the stamina at its end); `BrokenGuard` is the reaction that sets `BlockBroken`.
    fn add_guard_actions(data: &mut AiData) {
        let mut name = |text: &str| {
            data.names.push(text.to_owned());
            u32::try_from(data.names.len() - 1).expect("name id")
        };
        let (block, broken, broken_guard) = (
            name("Block"),
            name("BlockBroken"),
            name(super::BROKEN_GUARD_ACTION),
        );
        let list = name("damned_block.actionlist");
        let not_broken = CageCondition::Not(Box::new(CageCondition::Tag(broken)));
        let action = |name: u32, length: FragmentLength| CageAction {
            list,
            action: name,
            fragment: name,
            completion: None,
            tags: Vec::new(),
            triggers: Vec::new(),
            motion_multiplier: None,
            facing: None,
            variants: vec![FragmentVariant {
                tags: Vec::new(),
                frag_tags: Vec::new(),
                length,
                windows: Vec::new(),
                root_motion: None,
            }],
            weapon_variants: Vec::new(),
            activation: None,
            deactivation: None,
            blocks: Vec::new(),
            regen_off: None,
            stamina_reset: None,
            grit_on: None,
            fragment_cases: Vec::new(),
        };
        let tag = |tag: u32, on_enter, on_exit, delay_s| TagActivity {
            condition: CageCondition::True,
            tag,
            on_enter,
            on_exit,
            delay_s,
        };
        let actions = [
            (
                block,
                CageAction {
                    activation: Some(not_broken),
                    deactivation: Some(CageCondition::Tag(broken)),
                    blocks: vec![BlockActivity {
                        condition: CageCondition::True,
                        on_enter: BlockEffect::Raise,
                        on_exit: BlockEffect::Lower,
                    }],
                    tags: vec![tag(block, TagEffect::Set, TagEffect::Clear, 0.0)],
                    ..action(block, FragmentLength::Loops)
                },
            ),
            (
                broken,
                CageAction {
                    activation: Some(CageCondition::Tag(broken)),
                    tags: vec![tag(
                        broken,
                        TagEffect::Clear,
                        TagEffect::NoEffect,
                        TEST_BLOCK_BROKEN_S,
                    )],
                    regen_off: Some(CageCondition::True),
                    stamina_reset: Some(CageCondition::True),
                    ..action(broken, FragmentLength::Loops)
                },
            ),
            (
                broken_guard,
                CageAction {
                    tags: vec![tag(broken, TagEffect::Set, TagEffect::NoEffect, 0.0)],
                    ..action(broken_guard, FragmentLength::Seconds(TEST_BROKEN_GUARD_S))
                },
            ),
        ];
        for (name, cage) in actions {
            let index = u32::try_from(data.cage_actions.len()).expect("action index");
            data.cage_actions.push(cage);
            data.grids[0].actions.push((name, index));
        }
        data.grids[0].actions.sort_unstable();
    }

    /// How long the test `r_Stagger` plays.
    pub const TEST_STAGGER_S: f32 = 6.0;

    /// The test AI data whose slice has the stagger of the retail `baseai_stagger.actionlist`,
    /// trimmed: its grit is its stamina and it spawns with `AI_Enable_Stagger`; the engine runs
    /// `ActivateGrit` (grit on while it holds the effect and `r_Stagger` does not play), and
    /// `Reaction_Staggered` plays `r_Stagger` with the `Stunned` tag.
    pub fn test_stagger_ai_data() -> AiData {
        let mut data = test_ai_data();
        let mut name = |text: &str| {
            data.names.push(text.to_owned());
            u32::try_from(data.names.len() - 1).expect("name id")
        };
        let (grit, stagger, fragment, enable, stunned) = (
            name("ActivateGrit"),
            name(super::STAGGER_ACTION),
            name("r_Stagger"),
            name(super::ENABLE_STAGGER_EFFECT),
            name("Stunned"),
        );
        name(super::STAGGER_TRACKER_EFFECT);
        let list = name("baseai_stagger.actionlist");
        let playing = CageCondition::FragmentPlaying(fragment);
        let plain = |name: u32, fragment: u32, length: FragmentLength| CageAction {
            list,
            action: name,
            fragment,
            completion: None,
            tags: Vec::new(),
            triggers: Vec::new(),
            motion_multiplier: None,
            facing: None,
            variants: vec![FragmentVariant {
                tags: Vec::new(),
                frag_tags: Vec::new(),
                length,
                windows: Vec::new(),
                root_motion: None,
            }],
            weapon_variants: Vec::new(),
            activation: None,
            deactivation: None,
            blocks: Vec::new(),
            regen_off: None,
            stamina_reset: None,
            grit_on: None,
            fragment_cases: Vec::new(),
        };
        let actions = [
            (
                grit,
                CageAction {
                    activation: Some(CageCondition::All(vec![
                        CageCondition::StatusEffect(enable),
                        CageCondition::Not(Box::new(playing.clone())),
                    ])),
                    deactivation: Some(playing),
                    grit_on: Some(CageCondition::True),
                    variants: Vec::new(),
                    ..plain(grit, grit, FragmentLength::Unknown)
                },
            ),
            (
                stagger,
                CageAction {
                    tags: vec![TagActivity {
                        condition: CageCondition::True,
                        tag: stunned,
                        on_enter: TagEffect::Set,
                        on_exit: TagEffect::Clear,
                        delay_s: 0.0,
                    }],
                    ..plain(stagger, fragment, FragmentLength::Seconds(TEST_STAGGER_S))
                },
            ),
        ];
        for (name, cage) in actions {
            let index = u32::try_from(data.cage_actions.len()).expect("action index");
            data.cage_actions.push(cage);
            data.grids[0].actions.push((name, index));
        }
        data.grids[0].actions.sort_unstable();
        for arch in &mut data.archetypes {
            arch.grit_uses_stamina = true;
            arch.initial_effects = vec![enable];
        }
        data
    }

    /// The test AI with the retail tick rates; the mobs of `vitals_ids` show the test slice.
    pub fn test_ai(vitals_ids: &[&str]) -> MobAi {
        test_ai_with(test_ai_data(), vitals_ids)
    }

    /// The AI of `data` with the retail tick rates; the mobs of `vitals_ids` show the test
    /// slice.
    pub fn test_ai_with(data: AiData, vitals_ids: &[&str]) -> MobAi {
        let looks: LookAssets = vitals_ids
            .iter()
            .map(|id| (lowercase_crc32(id), TEST_ASSET))
            .collect();
        MobAi::new(data, AiRates::default().without_notice_hold(), looks)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nw_ai::data::{FragmentLength, ProcWindow};
    use nw_content::combat::{GritBody, LARGE_BODY_GRIT_SHARE};
    use nw_sim_core::test_support::FlatGround;
    use nw_world::records::SpawnAi as DesignSpawn;

    use super::test_support::{TEST_ASSET, test_ai, test_ai_data};
    use super::*;

    const GROUND_Z: f32 = 10.0;
    const START: Position = Position {
        x: 100.0,
        y: 100.0,
        z: GROUND_Z,
    };
    const TEST_MOB: &str = "Test_Mob";

    /// A ground that rises `rise` metres per metre east of `START`.
    struct Ramp {
        rise: f32,
    }

    impl Ground for Ramp {
        fn height_at(&self, x: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z + (x - START.x).max(0.0) * self.rise)
        }
    }

    fn east(metres: f32) -> Position {
        Position {
            x: START.x + metres,
            ..START
        }
    }

    #[test]
    fn a_reach_answer_holds_until_the_mob_or_its_target_moves_a_floor_step() {
        let check = ReachCheck {
            from: START,
            to: east(20.0),
            reachable: false,
            recheck_m: REACH_RECHECK_M,
        };
        let short = REACH_RECHECK_M * 0.9;
        assert_eq!(check.answer(east(short), east(20.0 - short)), Some(false));
        assert_eq!(check.answer(east(REACH_RECHECK_M), east(20.0)), None);
        assert_eq!(check.answer(START, east(20.0 + REACH_RECHECK_M)), None);
        let climbed = Position {
            z: GROUND_Z + REACH_RECHECK_M,
            ..START
        };
        assert_eq!(check.answer(climbed, east(20.0)), None);
    }

    /// Undying (think rate): an alone mob steps once a second unless it fights.
    #[test]
    fn an_alone_mob_is_slowed_but_never_in_combat() {
        let rates = AiRates::default();
        let far = f32::INFINITY;
        assert_eq!(rates.interval_alone_ms(Activity::Idle, far, true), 1_000);
        assert_eq!(rates.interval_alone_ms(Activity::Moving, far, true), 1_000);
        assert_eq!(rates.interval_alone_ms(Activity::Combat, far, true), 33);
        assert_eq!(rates.interval_alone_ms(Activity::Idle, far, false), 333);
        assert_eq!(rates.interval_alone_ms(Activity::Moving, 19.9, false), 98);
        assert!(
            !AiRates {
                unseen_interval_ms: MAX_STEP_MS + 1,
                ..rates
            }
            .is_valid()
        );
    }

    #[test]
    fn the_retail_rates_pick_the_band_of_the_nearest_player() {
        let rates = AiRates::default();
        assert!(rates.is_valid());
        assert_eq!(rates.interval_ms(Activity::Combat, 100.0), 33);
        assert_eq!(rates.interval_ms(Activity::Idle, 1.0), 333);
        assert_eq!(rates.interval_ms(Activity::Moving, 19.9), 98);
        assert_eq!(rates.interval_ms(Activity::Moving, 20.0), 218);
        assert_eq!(rates.interval_ms(Activity::Moving, f32::INFINITY), 333);
        let falling = AiRates {
            moving_range_m: [40.0, 20.0],
            ..rates
        };
        assert!(!falling.is_valid());
        assert!(
            !AiRates {
                combat_interval_ms: 0,
                ..rates
            }
            .is_valid()
        );
    }

    #[test]
    fn a_mob_shows_its_spawns_slice_or_its_vitals_look() {
        let ai = test_ai(&[TEST_MOB]);
        let vitals = nw_formats::objectstream::lowercase_crc32(TEST_MOB);
        assert_eq!(ai.archetype_for(vitals, None), Some(0));
        assert_eq!(
            ai.archetype_for(vitals, Some([1; 16])),
            None,
            "an unknown slice"
        );
        assert_eq!(ai.archetype_for(vitals + 1, Some(TEST_ASSET)), Some(0));
        assert_eq!(ai.archetype_for(vitals + 1, None), None);
        assert!(ai.has_tree(0));
        assert!(!MobAi::empty().has_tree(0));
    }

    /// Ground whose floor search finds a rock's top, `rise` m up, only from feet a hair over the
    /// ground: the search's reach over the feet ends between the two.
    struct TopAtTheLimit {
        rise: f32,
    }

    const HAIR_M: f32 = 0.001;

    impl Ground for TopAtTheLimit {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn floor_at(&self, _: f32, _: f32, z: f32) -> Option<f32> {
            Some(if z > GROUND_Z + HAIR_M {
                GROUND_Z + self.rise
            } else {
                GROUND_Z
            })
        }
    }

    /// A mob is not lifted onto a rock by the second look at the floor after a move (the beach
    /// officer, 1.30 m up in one tick); a floor within a step is taken.
    #[test]
    fn a_move_does_not_lift_a_mob_more_than_a_step() {
        const ROCK_M: f32 = 1.3;
        const SILL_M: f32 = 0.2;
        let feet = Position {
            z: GROUND_Z + 2.0 * HAIR_M,
            ..START
        };
        let rock = TopAtTheLimit { rise: ROCK_M };
        assert_eq!(stand_after_move(&rock, feet).z, feet.z);
        assert_eq!(
            floor_line(&rock, feet, east(0.04), None),
            None,
            "and the line does not climb it"
        );
        let sill = TopAtTheLimit { rise: SILL_M };
        assert_eq!(stand_after_move(&sill, feet).z, GROUND_Z + SILL_M);
    }

    #[test]
    fn a_line_stands_on_the_floor_within_the_slope() {
        let gentle = Ramp { rise: 0.5 };
        let end = floor_line(&gentle, START, east(10.0), Some(45.0)).expect("a 27 degree ramp");
        assert!((end.z - (GROUND_Z + 5.0)).abs() < 1e-3, "{end:?}");
        assert_eq!(
            floor_line(&Ramp { rise: 2.0 }, START, east(10.0), Some(45.0)),
            None,
            "a 63 degree ramp is too steep"
        );
        assert!(
            floor_line(&Ramp { rise: 1.0 }, START, east(10.0), None).is_some(),
            "without a slope limit a 45 degree ramp rises 0.5 m a step"
        );
        assert_eq!(
            floor_line(&Ramp { rise: 2.0 }, START, east(10.0), None),
            None,
            "1 m a step is over the retail climb"
        );
        let deck = Position {
            z: GROUND_Z + MAX_STEP_DOWN_M + 1.0,
            ..START
        };
        let on_deck =
            floor_line(&FlatGround(GROUND_Z), deck, east(5.0), Some(45.0)).map(|end| end.z);
        assert_eq!(
            on_deck,
            Some(deck.z),
            "a deck above the height map keeps its height"
        );
    }

    /// A deck the floor holds east of `START` up to [`DECK_END_M`], [`DECK_HEIGHT_M`] above the
    /// ground; the ground lies under it.
    struct Deck;

    const DECK_END_M: f32 = 3.0;
    const DECK_HEIGHT_M: f32 = MAX_STEP_DOWN_M + 4.0;

    impl Ground for Deck {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn floor_at(&self, x: f32, _: f32, z: f32) -> Option<f32> {
            let deck = GROUND_Z + DECK_HEIGHT_M;
            Some(if x - START.x <= DECK_END_M && z >= deck - ON_FLOOR_M {
                deck
            } else {
                GROUND_Z
            })
        }
    }

    /// Flat ground with a wall across the line from 2 m to 3 m east of [`START`].
    struct Wall;

    impl Ground for Wall {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            let near = from.x.min(to.x) - START.x;
            let far = from.x.max(to.x) - START.x;
            far >= 2.0 && near <= 3.0
        }
    }

    #[test]
    fn a_line_stops_at_a_wall() {
        // Live 2026-10-29: mobs walked into rock and a crate; the line tested the floor only.
        assert!(
            floor_line(&Wall, START, east(1.5), None).is_some(),
            "short of it"
        );
        assert_eq!(
            floor_line(&Wall, START, east(5.0), None),
            None,
            "through it"
        );
    }

    /// A root motion of [`ROOT_M`] straight forward over 30 frames of 1/30 s.
    const ROOT_M: f32 = 2.0;
    const ROOT_FRAMES: u16 = 30;
    const ROOT_FRAME_MS: f32 = 1_000.0 / 30.0;

    fn forward_root() -> nw_content::player_attacks::AttackMotion {
        nw_content::player_attacks::AttackMotion {
            step_ms: ROOT_FRAME_MS,
            offsets: (0..=ROOT_FRAMES)
                .map(|frame| [0.0, ROOT_M * f32::from(frame) / f32::from(ROOT_FRAMES)])
                .collect(),
            inherit_velocity: false,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        }
    }

    /// Where a mob at `from` facing `yaw` stands after its action's root motion
    /// ([`forward_root`] times `multiplier`) played to its end on `ground`, with its target at
    /// `target`.
    fn after_root(
        ground: &dyn Ground,
        (from, yaw): (Position, f32),
        multiplier: f32,
        target: Option<Position>,
    ) -> Position {
        const TICK_MS: u64 = 33;
        const END_MS: u64 = 1_500;
        let ai = test_ai(&[]);
        let mut mind = TreeMind::new(&ai, 0, from, yaw, 1, None).expect("a tree");
        mind.state.root = Some(RootRun::new(forward_root(), multiplier, 0));
        let mut at = from;
        for now in (0..=END_MS).step_by(TICK_MS as usize) {
            mind.state.home_in(&ai, &mut at, target, ground, now, false);
        }
        at
    }

    #[test]
    fn a_root_motion_moves_the_mob_where_it_faces_times_its_multiplier() {
        const MULTIPLIER: f32 = 1.5;
        let west = after_root(
            &FlatGround(GROUND_Z),
            (START, std::f32::consts::FRAC_PI_2),
            MULTIPLIER,
            None,
        );
        assert!(
            (START.x - west.x - ROOT_M * MULTIPLIER).abs() < 1e-3,
            "{west:?}"
        );
        assert!((west.y - START.y).abs() < 1e-3, "{west:?}");
        let north = after_root(&FlatGround(GROUND_Z), (START, 0.0), 1.0, None);
        assert!((north.y - START.y - ROOT_M).abs() < 1e-3, "{north:?}");
    }

    #[test]
    fn a_root_motion_stops_short_of_its_target() {
        // The target stands 1.5 m ahead: the 2 m root stops at the bodies' distance.
        let target = Position {
            y: START.y + 1.5,
            ..START
        };
        let stopped = after_root(&FlatGround(GROUND_Z), (START, 0.0), 1.0, Some(target));
        let left = stopped.horizontal_distance(target);
        let contact = DEFAULT_COLLIDER_M + PLAYER_RADIUS_M;
        assert!((left - contact).abs() < 1e-3, "{left}");
    }

    #[test]
    fn a_root_motion_stops_at_a_wall_a_ledge_and_a_closed_map_cell() {
        /// Flat ground whose walk map closes every place east of [`CLOSED_FROM_M`].
        struct ClosedEast;
        const CLOSED_FROM_M: f32 = 1.0;
        impl Ground for ClosedEast {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(GROUND_Z)
            }

            fn no_stand(&self, feet: Position) -> bool {
                self.closed_by_walk_map(feet)
            }

            fn closed_by_walk_map(&self, feet: Position) -> bool {
                feet.x - START.x > CLOSED_FROM_M
            }
        }
        const EAST: f32 = -std::f32::consts::FRAC_PI_2;
        const LONG: f32 = 3.0;
        let walled = after_root(&Wall, (START, EAST), LONG, None);
        assert!(walled.x - START.x < 2.0, "short of the wall: {walled:?}");
        let on_deck = Position {
            z: GROUND_Z + DECK_HEIGHT_M,
            ..START
        };
        let decked = after_root(&Deck, (on_deck, EAST), LONG, None);
        assert!(decked.x - START.x <= DECK_END_M, "on the deck: {decked:?}");
        assert!(
            (decked.z - on_deck.z).abs() < 1e-3,
            "not dropped off it: {decked:?}"
        );
        let mapped = after_root(&ClosedEast, (START, EAST), LONG, None);
        assert!(
            mapped.x - START.x <= CLOSED_FROM_M,
            "on the map: {mapped:?}"
        );
    }

    /// Undying (T390): a wide body crosses the ring that its walk map closes around a ledge
    /// toward its target, as the map's own body does: the ghost (walk radius 0.5 m) at the top
    /// of a 0.26 m step, its target 2.6 m away below, failed every step of its homing (live
    /// runs/1203-062939, 15 s of swings out of reach).
    #[test]
    fn a_wide_body_crosses_the_ring_of_its_map_at_a_ledge() {
        /// Flat ground whose walk map closes the places nearer than a body's radius (less a
        /// little) to a ledge [`LEDGE_M`] east of [`START`].
        struct Ledge;
        const LEDGE_M: f32 = 0.45;
        const EDGE_M: f32 = 0.1;
        impl Ground for Ledge {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(GROUND_Z)
            }

            fn no_stand(&self, feet: Position) -> bool {
                self.closed_by_walk_map(feet)
            }

            fn closed_by_walk_map(&self, feet: Position) -> bool {
                self.closed_by_walk_map_sized(feet, MOB_BODY.radius_m)
            }

            fn no_stand_sized(&self, feet: Position, radius_m: f32) -> bool {
                self.closed_by_walk_map_sized(feet, radius_m)
            }

            fn closed_by_walk_map_sized(&self, feet: Position, radius_m: f32) -> bool {
                (feet.x - START.x - LEDGE_M).abs() < radius_m - EDGE_M
            }
        }
        const WIDE_M: f32 = 0.5;
        let target = east(2.6);
        for radius in [MOB_BODY.radius_m, WIDE_M] {
            let ground = SizedGround::new(&Ledge, radius);
            let line = floor_line(&ground, START, target, None);
            assert!(
                line.is_some_and(|end| end.horizontal_distance(target) < 1e-3),
                "radius {radius}: the whole line, {line:?}"
            );
            // The step of one tick of its homing goes over the ring.
            let step = floor_line(&ground, START, east(0.1), None);
            assert!(
                step.is_some_and(|end| end.x > START.x && !ground.no_stand(end)),
                "radius {radius}: one tick's step, {step:?}"
            );
        }
    }

    /// Flat ground with a rock from 2 m to 3 m east of [`START`], [`ROCK_HALF_WIDTH_M`] to each
    /// side of the line.
    struct Rock;

    const ROCK_HALF_WIDTH_M: f32 = 1.5;

    impl Ground for Rock {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn blocked(&self, from: Position, to: Position) -> bool {
            let near = from.x.min(to.x) - START.x;
            let far = from.x.max(to.x) - START.x;
            let beside = |at: Position| (at.y - START.y).abs() <= ROCK_HALF_WIDTH_M;
            far >= 2.0 && near <= 3.0 && beside(from) && beside(to)
        }
    }

    #[test]
    fn a_target_behind_a_rock_is_reached_around_it() {
        // Live 2026-10-29: Janszoon stood blocked by a rock 2 m from his spawn.
        assert_eq!(floor_line(&Rock, START, east(5.0), None), None, "straight");
        assert!(reaches(&Rock, START, east(5.0), None), "around it");
        assert!(
            !reaches(&Wall, START, east(5.0), None),
            "a long wall stays a wall"
        );
    }

    /// Flat ground with two walls across the way east of [`START`], their gaps at opposite
    /// ends: no one turn passes them.
    struct TwoWalls;

    impl Ground for TwoWalls {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_Z)
        }

        fn no_stand(&self, feet: Position) -> bool {
            let (x, y) = (feet.x - START.x, feet.y - START.y);
            ((4.0..=5.0).contains(&x) && (-20.0..=6.0).contains(&y))
                || ((9.0..=10.0).contains(&x) && (-6.0..=20.0).contains(&y))
        }
    }

    #[test]
    fn a_mob_walks_a_way_around_two_walls_to_its_target() {
        use super::test_support::TEST_REACH_M;
        const STEP_MS: usize = 33;
        const UNTIL_MS: u64 = 30_000;
        let ai = test_ai(&[]);
        let player = east(14.0);
        assert!(
            !reaches(&TwoWalls, START, player, None),
            "no one turn passes"
        );
        let seen = [Seen {
            entity: 7,
            position: player,
        }];
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &seen,
            ground: &TwoWalls,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        let mut nearest = f32::MAX;
        for now_ms in (0..UNTIL_MS).step_by(STEP_MS) {
            mind.step(&ai, &mut at, &around(now_ms));
            assert!(!TwoWalls.no_stand(at), "never in a wall: {at:?}");
            nearest = nearest.min(at.horizontal_distance(player));
        }
        assert!(nearest <= TEST_REACH_M, "it got to its target: {nearest}");
    }

    /// The first answer of `pool`, waited for up to a few seconds.
    fn first_answer(pool: &PathPool) -> PathAnswer {
        const WAIT: std::time::Duration = std::time::Duration::from_secs(10);
        const POLL: std::time::Duration = std::time::Duration::from_millis(1);
        let until = std::time::Instant::now() + WAIT;
        loop {
            if let Some(answer) = pool.answers().pop() {
                return answer;
            }
            assert!(std::time::Instant::now() < until, "no answer");
            std::thread::sleep(POLL);
        }
    }

    #[test]
    fn a_mob_stands_while_its_way_is_searched_off_the_tick_and_then_walks_it() {
        use super::test_support::TEST_REACH_M;
        const STEP_MS: usize = 33;
        const UNTIL_MS: u64 = 30_000;
        let ai = test_ai(&[]);
        let player = east(14.0);
        let seen = [Seen {
            entity: 7,
            position: player,
        }];
        let pool = PathPool::new(std::sync::Arc::new(TwoWalls), 1, PATH_ASK_LIFE).expect("a pool");
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &seen,
            ground: &TwoWalls,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: Some(&pool),
        };
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        let mut nearest = f32::MAX;
        let mut asks = 0;
        for now_ms in (0..UNTIL_MS).step_by(STEP_MS) {
            let before = at;
            let pending = mind.state.pending_path;
            mind.step(&ai, &mut at, &around(now_ms));
            assert!(!TwoWalls.no_stand(at), "never in a wall: {at:?}");
            nearest = nearest.min(at.horizontal_distance(player));
            let asked = mind.state.pending_path.filter(|ask| Some(*ask) != pending);
            if let Some(ask) = asked {
                asks += 1;
                if ask.purpose == PathPurpose::Way {
                    assert_eq!(at, before, "it stands while it waits");
                }
                // The answer comes in before the next tick.
                mind.path_answered(&ai, first_answer(&pool));
                assert_eq!(mind.state.pending_path, None, "the answer is taken");
            }
        }
        assert!(asks > 0, "the searches ran off the tick");
        assert!(nearest <= TEST_REACH_M, "it got to its target: {nearest}");
    }

    /// A wall all around the mob: no way leads to a goal outside.
    struct Walled;

    impl Ground for Walled {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(START.z)
        }

        fn no_stand(&self, feet: Position) -> bool {
            const WALL_M: f32 = 3.0;
            (feet.x - START.x).abs().max((feet.y - START.y).abs()) >= WALL_M
        }
    }

    /// One search a second would be 60 in the minute of [`walled_searches`]; with the doubled
    /// waits (1, 2, 4, then 8 s) about 9.
    const MOST_WALLED_SEARCHES: u32 = 12;

    /// A minute of a mob behind [`Walled`] that wants to its target outside: how many way
    /// searches it asked a pool whose asks live `life`, and its searches in a row with no way
    /// at the end.
    fn walled_searches(life: std::time::Duration) -> (u32, u32) {
        const STEP_MS: usize = 33;
        const UNTIL_MS: u64 = 60_000;
        let ai = test_ai(&[]);
        let seen = [Seen {
            entity: 7,
            position: east(14.0),
        }];
        let pool = PathPool::new(std::sync::Arc::new(Walled), 1, life).expect("a pool");
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &seen,
            ground: &Walled,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: Some(&pool),
        };
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        let mut asks = 0;
        for now_ms in (0..UNTIL_MS).step_by(STEP_MS) {
            let pending = mind.state.pending_path;
            mind.step(&ai, &mut at, &around(now_ms));
            if mind
                .state
                .pending_path
                .is_some_and(|ask| Some(ask) != pending)
            {
                asks += 1;
                if !life.is_zero() {
                    mind.path_answered(&ai, first_answer(&pool));
                }
            }
        }
        (asks, mind.state.path_misses)
    }

    /// Game VM 2026-11-28: mobs that found no way asked once a second for hours.
    #[test]
    fn way_searches_that_find_no_way_come_less_and_less_often() {
        let (asks, misses) = walled_searches(PATH_ASK_LIFE);
        assert!(asks > 0, "it searched");
        assert!(asks <= MOST_WALLED_SEARCHES, "{asks} searches in a minute");
        assert!(misses >= PATH_BACKOFF_DOUBLINGS);
    }

    /// Game VM 2026-11-28: a full pool dropped 98 of 100 asks as too old, the mobs got no
    /// answer and each asked again every second. Undying (path asks): an ask the pool dropped
    /// is no search that found no way (no backoff step for the pool's loss); the mob asks again
    /// at most once a [`PATH_RETRY_MS`], and only while the pool has room
    /// ([`a_full_pool_gets_no_ask_and_costs_the_mob_no_backoff`]).
    #[test]
    fn way_searches_the_pool_drops_come_at_most_once_a_retry_wait_and_are_no_missed_way() {
        let (asks, misses) = walled_searches(std::time::Duration::ZERO);
        assert!(asks > 0, "it searched");
        let most = u32::try_from(60_000 / PATH_RETRY_MS).expect("a count");
        assert!(asks <= most, "{asks} searches in a minute");
        assert_eq!(misses, 0, "a dropped ask is no missed way");
    }

    /// Undying (path asks): a mob whose pool is full asks nothing, keeps no ask that waits out
    /// a life, and takes no backoff step; it asks once the pool has room.
    #[test]
    fn a_full_pool_gets_no_ask_and_costs_the_mob_no_backoff() {
        use crate::mob_path::MAX_QUEUED_PER_THREAD;
        let ai = test_ai(&[]);
        // No thread takes a job off the queue while the test fills it: a pool of one thread
        // that searches a ground which holds it.
        let pool = PathPool::new(std::sync::Arc::new(Walled), 1, PATH_ASK_LIFE).expect("a pool");
        let mut filled = 0;
        while pool.has_room() && filled < 4 * MAX_QUEUED_PER_THREAD {
            let _ = pool.ask(99, START, east(30.0), None, 0.25, false);
            filled += 1;
        }
        if pool.has_room() {
            // The thread kept up with the asks: nothing to check here.
            return;
        }
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let waited = mind
            .state
            .plan_way(&ai, &walled_around(&pool, 0), START, east(14.0));
        assert!(waited, "it waits for room");
        assert_eq!(
            mind.state.pending_path, None,
            "no ask stands in the full pool"
        );
        assert_eq!(mind.state.path_misses, 0, "no backoff step");
        assert_eq!(
            mind.state.next_path_ms, 0,
            "it asks again once there is room"
        );
    }

    /// The surroundings of a mob behind [`Walled`] at `now_ms`, its searches off the tick in
    /// `pool`.
    fn walled_around(pool: &PathPool, now_ms: u64) -> Surroundings<'_> {
        Surroundings {
            now_ms,
            seen: &[],
            ground: &Walled,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: Some(pool),
        }
    }

    /// T380: a reach search wants a whole way, and no search gives one past its radius.
    #[test]
    fn a_target_past_the_search_radius_is_out_of_reach_without_a_search() {
        use crate::mob_path::SEARCH_RADIUS_M;
        let ai = test_ai(&[]);
        let pool = PathPool::new(std::sync::Arc::new(Walled), 1, PATH_ASK_LIFE).expect("a pool");
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let far = east(SEARCH_RADIUS_M + GOAL_REACH_M + 1.0);
        let (reachable, recheck_m) =
            mind.state
                .search_reach(&walled_around(&pool, 0), START, far, None);
        assert!(!reachable);
        assert_eq!(recheck_m, PATH_RECHECK_M, "an answer as a search's");
        assert_eq!(mind.state.pending_path, None, "no search asked");
        assert_eq!(
            mind.state.path_misses, 1,
            "it counts as a search with no way"
        );
        // A target within the radius is searched for.
        let near = east(14.0);
        mind.state
            .search_reach(&walled_around(&pool, 60_000), START, near, None);
        assert!(
            mind.state
                .pending_path
                .is_some_and(|ask| ask.purpose == PathPurpose::Reach && ask.to == near)
        );
    }

    /// T380 (load run 2026-12-02): mobs that kept picking players they could not reach
    /// searched again and again, each search walking all its cells.
    #[test]
    fn a_target_place_with_no_whole_way_gets_no_reach_search_for_a_while() {
        let ai = test_ai(&[]);
        let pool = PathPool::new(std::sync::Arc::new(Walled), 1, PATH_ASK_LIFE).expect("a pool");
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let target = east(14.0);
        let asks = |mind: &mut TreeMind, now_ms: u64, to: Position| {
            let before = mind.state.pending_path;
            let answer = mind
                .state
                .search_reach(&walled_around(&pool, now_ms), START, to, None);
            let asked = mind.state.pending_path.filter(|ask| Some(*ask) != before);
            if asked.is_some() {
                mind.path_answered(&ai, first_answer(&pool));
            }
            (asked.is_some(), answer)
        };
        assert_eq!(asks(&mut mind, 0, target), (true, (false, REACH_RECHECK_M)));
        assert_eq!(
            mind.state.reach.map(|check| check.reachable),
            Some(false),
            "no whole way"
        );
        // The backoff (2 s) is over, the hold is not: the same place is not searched again,
        // even after the mob gave the target up and picked it again.
        mind.state.reach = None;
        let held_ms = UNREACHABLE_HOLD_MS - 1;
        assert_eq!(
            asks(&mut mind, held_ms, east(15.0)),
            (false, (false, PATH_RECHECK_M))
        );
        // A target that moved away from that place is searched for at once.
        assert!(asks(&mut mind, held_ms, east(20.0)).0, "a new place");
        // The new search found no way to the new place: the old one is searched for again once
        // the backoff allows it.
        assert!(
            asks(&mut mind, 2 * UNREACHABLE_HOLD_MS, target).0,
            "the old place again"
        );
    }

    /// T380: a stall clears the wait between searches; an ask of the same kind that still
    /// waits for its answer is not asked twice.
    #[test]
    fn a_mob_asks_no_second_search_while_one_of_the_same_kind_waits() {
        let ai = test_ai(&[]);
        let pool = PathPool::new(std::sync::Arc::new(Walled), 1, PATH_ASK_LIFE).expect("a pool");
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let goal = east(14.0);
        assert!(
            mind.state
                .plan_way(&ai, &walled_around(&pool, 0), START, goal)
        );
        let first = mind.state.pending_path.expect("an ask");
        mind.state.next_path_ms = 0;
        assert!(
            mind.state
                .plan_way(&ai, &walled_around(&pool, 100), START, east(15.0)),
            "it waits for its search"
        );
        assert_eq!(mind.state.pending_path, Some(first), "the same ask");
        // Undying (path asks): an ask past its life is brought up to date in its place while
        // the pool still holds it, waited for while a thread searches it, and asked again once
        // the pool no longer holds it; none of them is a missed way.
        assert!(
            mind.state
                .plan_way(&ai, &walled_around(&pool, PATH_RETRY_MS), START, goal)
        );
        assert!(mind.state.pending_path.is_some(), "one ask out");
        assert_eq!(mind.state.path_misses, 0, "a late ask is no missed way");
    }

    #[test]
    fn a_stalled_move_searches_again_and_a_move_to_a_place_at_a_partial_way_s_end_fails() {
        let ai = test_ai(&[]);
        let goal = east(14.0);
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &[],
            ground: &TwoWalls,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        let partial = PathPlan {
            goal,
            points: Vec::new(),
            next: 0,
            complete: false,
            off_map: false,
        };
        // A move to a place at the end of a way that does not reach it: it fails.
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        mind.state.path = Some(partial.clone());
        assert!(!mind.state.stalled(&ai, &around(0), START, Some(goal), true));
        assert!(
            !mind
                .state
                .stalled(&ai, &around(STALL_MS - 1), START, Some(goal), true),
            "not yet"
        );
        assert!(
            mind.state
                .stalled(&ai, &around(STALL_MS), START, Some(goal), true)
        );
        assert_eq!(mind.state.path, None);
        // A chase in the same place searches a new way and goes on.
        let mut chase = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        chase.state.path = Some(partial);
        assert!(
            !chase
                .state
                .stalled(&ai, &around(0), START, Some(goal), false)
        );
        assert!(
            !chase
                .state
                .stalled(&ai, &around(STALL_MS), START, Some(goal), false)
        );
        assert!(
            chase.state.path.is_some_and(|plan| plan.complete),
            "a new way around the walls"
        );
        // A mob that moves on has not stalled.
        let mut moving = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        assert!(
            !moving
                .state
                .stalled(&ai, &around(0), START, Some(goal), true)
        );
        let on = east(STALL_REACH_M);
        assert!(
            !moving
                .state
                .stalled(&ai, &around(STALL_MS), on, Some(goal), true)
        );
        assert_eq!(moving.state.stall, Some((on, STALL_MS)));
    }

    #[test]
    fn a_mob_hears_a_player_who_runs_near_it_and_not_one_who_stands_or_is_far() {
        const RUNNER: u64 = 7;
        let ai = test_ai(&[]);
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let at = |metres: f32| {
            [Seen {
                entity: RUNNER,
                position: east(metres),
            }]
        };
        let near = HEARING_M - 1.0;
        // The first look places the player; a later look measures how fast it moved.
        assert!(mind.state.hears(START, &at(near), 0).is_empty());
        let step_m = HEARD_SPEED_MPS * HEARING_SAMPLE_MS as f32 / MS_PER_S;
        assert_eq!(
            mind.state
                .hears(START, &at(near - step_m), HEARING_SAMPLE_MS),
            [RUNNER]
        );
        assert!(
            mind.state
                .hears(START, &at(near - step_m), 2 * HEARING_SAMPLE_MS)
                .is_empty(),
            "it stands"
        );
        // A runner past the hearing radius is not placed at all.
        let mut far = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        assert!(
            far.state
                .hears(START, &at(HEARING_M + step_m + 1.0), 0)
                .is_empty()
        );
        assert!(
            far.state
                .hears(START, &at(HEARING_M + 1.0), HEARING_SAMPLE_MS)
                .is_empty()
        );
    }

    #[test]
    fn a_bigger_model_reaches_farther_by_its_scale() {
        const SCALE: f32 = 1.45;
        const REACH_M: f32 = 2.0;
        let reach = MobReach {
            lunge_max_m: 0.0,
            lunge_turn_rad: 0.0,
            reach_m: REACH_M,
        };
        assert_eq!(scaled(reach, SCALE).reach_m, REACH_M * SCALE);
        assert_eq!(scaled(reach, PLAIN_SCALE), reach);
    }

    #[test]
    fn an_answer_to_an_ask_the_mob_gave_up_is_dropped() {
        const ASK: u64 = 4;
        let ai = test_ai(&[]);
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let pending = PendingPath {
            id: ASK,
            asked_ms: 0,
            purpose: PathPurpose::Way,
            from: START,
            to: east(14.0),
        };
        mind.state.pending_path = Some(pending);
        let plan = find_path(&TwoWalls, START, east(14.0), None, false);
        assert!(plan.is_some(), "a way");
        mind.path_answered(
            &ai,
            PathAnswer {
                mob: 1,
                id: ASK + 1,
                plan: plan.clone(),
            },
        );
        assert_eq!(mind.state.path, None, "an old answer gives no way");
        assert_eq!(mind.state.pending_path, Some(pending), "it still waits");
        mind.path_answered(
            &ai,
            PathAnswer {
                mob: 1,
                id: ASK,
                plan: plan.clone(),
            },
        );
        assert_eq!(mind.state.path, plan, "its own answer gives its way");
    }

    #[test]
    fn a_move_into_a_rock_turns_along_it() {
        const STEP_M: f32 = 0.5;
        let before = east(1.75);
        let into = east(1.75 + STEP_M);
        let moved = floor_move(&Rock, before, into, None).expect("a free turn");
        assert!(moved.x - START.x < 2.0, "not into the rock");
        assert!(
            (moved.horizontal_distance(before) - STEP_M).abs() < 0.01,
            "the same step length"
        );
        assert_eq!(
            floor_move(&Rock, START, east(1.0), None),
            Some(east(1.0)),
            "straight"
        );
    }

    #[test]
    fn a_mob_on_a_floor_does_not_walk_off_a_high_edge() {
        let on_deck = Position {
            z: GROUND_Z + DECK_HEIGHT_M,
            ..START
        };
        assert!(
            floor_line(&Deck, on_deck, east(DECK_END_M - 1.0), None).is_some(),
            "along the deck"
        );
        assert_eq!(
            floor_line(&Deck, on_deck, east(DECK_END_M + 2.0), None),
            None,
            "off its edge, 7 m above the ground"
        );
    }

    #[test]
    fn a_design_profile_becomes_overrides_of_the_slice_values() {
        const LEASH_M: f32 = 30.0;
        const WANDER_M: f32 = 4.0;
        const INTERVAL_MS: u64 = 2_500;
        const RESPAWN_MS: u64 = 9_000;
        let ai = test_ai(&[]);
        let key = |name: &str| ai.data().key(name).expect("key");
        let world = WorldFile {
            ai_profiles: BTreeMap::from([(
                "guards".to_owned(),
                AiProfile {
                    behaviour: AiBehaviour::Guard,
                    leash_radius_m: Some(LEASH_M),
                    wander_radius_m: Some(WANDER_M),
                    attack_interval_ms: Some(INTERVAL_MS),
                    respawn_ms: Some(RESPAWN_MS),
                    ..AiProfile::default()
                },
            )]),
            paths: BTreeMap::from([(
                "walk".to_owned(),
                PatrolPath {
                    points: vec![[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]],
                    waits_ms: vec![1_500],
                    mode: PathMode::BackAndForth,
                    tasks: Vec::new(),
                },
            )]),
            vitals_ai: vec![
                DesignSpawn {
                    profile: Some("guards".to_owned()),
                    path: None,
                },
                DesignSpawn::default(),
                DesignSpawn {
                    profile: None,
                    path: Some("walk".to_owned()),
                },
            ],
            ..WorldFile::default()
        };
        let resolved = resolve_ai(&world, &ai);
        let guard = resolved[0].as_ref().expect("a profile");
        assert!(
            guard
                .facts
                .contains(&(key(ENABLE_WANDER_KEY), Value::Bool(false)))
        );
        assert!(
            guard
                .facts
                .contains(&(key(AMBIENT_LEASH_KEY), Value::Float(LEASH_M)))
        );
        assert!(
            guard
                .facts
                .contains(&(key(COMBAT_LEASH_KEY), Value::Float(LEASH_M)))
        );
        assert!(
            guard
                .facts
                .contains(&(key(WANDER_MAX_KEY), Value::Float(WANDER_M)))
        );
        assert_eq!(guard.attack_cooldown_s, Some(2.5));
        assert_eq!(guard.respawn_ms, Some(RESPAWN_MS));
        assert_eq!(resolved[1], None, "no profile, no path");
        let route = resolved[2]
            .as_ref()
            .and_then(|spawn| spawn.route.clone())
            .expect("a patrol");
        assert_eq!(route.points.len(), 2);
        assert_eq!(route.mode, RouteMode::BackAndForth);
    }

    #[test]
    fn a_route_goes_on_as_its_mode_says() {
        let walk = |mode| RouteWalk {
            route: Arc::new(Route {
                points: vec![START, east(1.0), east(2.0)],
                waits_ms: vec![2_000],
                mode,
                tasks: Vec::new(),
            }),
            next: 0,
            backwards: false,
            task_s: 0.0,
        };
        let visits = |mut walk: RouteWalk| {
            (0..5)
                .map(|_| {
                    walk.advance();
                    walk.next
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(visits(walk(RouteMode::Loop)), [1, 2, 0, 1, 2]);
        assert_eq!(visits(walk(RouteMode::BackAndForth)), [1, 2, 1, 0, 1]);
        assert_eq!(visits(walk(RouteMode::Once)), [1, 2, 2, 2, 2]);
        assert!((walk(RouteMode::Loop).wait_s() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn a_waypoint_task_stays_its_drawn_time_or_plays_once_without_one() {
        // The retail beach patrol spawner's graze waypoint (15 to 45 s) and the graze
        // spawner's (-1: no duration).
        const GRAZE: NameId = 7;
        let task = |duration_s| RouteTask {
            task: GRAZE,
            duration_s,
            align: false,
        };
        let mut walk = RouteWalk {
            route: Arc::new(Route {
                points: vec![START, east(1.0)],
                waits_ms: vec![2_000, 2_000],
                mode: RouteMode::Loop,
                tasks: vec![Some(task([15.0, 45.0])), Some(task([-1.0, -1.0]))],
            }),
            next: 0,
            backwards: false,
            task_s: 0.0,
        };
        walk.visit(0.5);
        assert!(
            (walk.wait_s() - 30.0).abs() < 1e-4,
            "the task's time, not the wait"
        );
        assert_eq!(walk.task().map(|task| task.task), Some(GRAZE));
        walk.advance();
        walk.visit(0.5);
        assert!(walk.wait_s() < 0.0, "no duration: the single task");
    }

    #[test]
    fn a_damage_window_reaches_by_its_shape_and_faces_by_its_homing() {
        let mut data = test_ai_data();
        let mut name = |text: &str| {
            data.name_id(text).unwrap_or_else(|| {
                data.names.push(text.to_owned());
                (data.names.len() - 1) as NameId
            })
        };
        let damage = ProcWindow {
            kind: name(DAMAGE_CLIP),
            start_s: 0.7,
            end_s: Some(0.9),
            params: vec![
                (name(SHAPE_RADIUS_PARAM), name("0.40000001")),
                (name(SHAPE_HALF_HEIGHT_PARAM), name("0.2")),
            ],
        };
        let homing = crate::mob_homing::HomingClip::from_params(
            0.0,
            None,
            [
                (crate::mob_homing::RADIUS_PARAM, "5"),
                (crate::mob_homing::MAX_ANGLE_PARAM, "180"),
            ],
        );
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        // The boar gore's clips (`npc_boar_anims.adb`): radius 0.4, half height 0.2, homing
        // radius 5 and angle 180. Its body moves in by the homing, so the hit does not lunge.
        let reach = window_reach(&ai, &damage, Some(&homing));
        assert!((reach.reach_m - 0.8).abs() < 1e-6);
        assert!(reach.lunge_max_m.abs() < f32::EPSILON);
        assert!((reach.lunge_turn_rad - std::f32::consts::PI).abs() < 1e-6);
        let still = window_reach(&ai, &damage, None);
        assert_eq!((still.lunge_max_m, still.lunge_turn_rad), (0.0, 0.0));
    }

    /// The test attack's homing clip draws the mob in to 1 m of its target before its damage
    /// window, and the mob turns to face it.
    #[test]
    fn an_attack_draws_the_mob_in_by_its_homing_before_its_hit() {
        use super::test_support::TEST_HOMING_DISTANCE_M;
        const STEP_MS: usize = 33;
        const UNTIL_MS: u64 = 5_000;
        let ai = test_ai(&[]);
        let ground = FlatGround(GROUND_Z);
        let player = east(2.8);
        let seen = [Seen {
            entity: 7,
            position: player,
        }];
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &seen,
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        let hit_at = (0..UNTIL_MS).step_by(STEP_MS).find_map(|now_ms| {
            let thought = mind.step(&ai, &mut at, &around(now_ms));
            (!thought.hits.is_empty()).then_some(at)
        });
        let hit_at = hit_at.expect("it attacks");
        let left = hit_at.horizontal_distance(player);
        assert!(
            (left - TEST_HOMING_DISTANCE_M).abs() < 0.1,
            "drawn in to 1 m: {left}"
        );
        let facing = yaw_gap(mind.yaw(), yaw_toward(hit_at, player));
        assert!(facing.abs() < 0.1, "faces the player: {facing}");
    }

    /// A tree's `TriggerEntity` node runs the slice components of that trigger name (any case),
    /// and a name the slice lacks runs none (oquests triggers note: the relic spear's
    /// `DeactivateVisibility`).
    #[test]
    fn a_trigger_entity_node_runs_the_slice_components_of_its_name() {
        const CHILD: u64 = 0x0000_0174_1dcf_e452;
        const COMPONENT: u64 = 0x1f2e_3d4c_5b6a_7988;
        let mut data = test_ai_data();
        let name = u32::try_from(data.names.len()).expect("name id");
        data.names.push("DeactivateVisibility".into());
        let other = name + 1;
        data.names.push("NoSuchTrigger".into());
        data.archetypes[0].triggers.push(SliceTriggerRef {
            name,
            child: CHILD,
            component: COMPONENT,
        });
        let node = u32::try_from(data.nodes.len()).expect("node id");
        for trigger in [name, other] {
            data.nodes.push(nw_ai::node::Node {
                name: 0,
                utility: 1.0,
                interruptable: true,
                kind: NodeKind::TriggerEntity { trigger },
            });
        }
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut thought = Thought::default();
        mind.apply(
            &ai,
            START,
            0,
            vec![
                Command::Action {
                    node,
                    target_index: None,
                },
                Command::Action {
                    node: node + 1,
                    target_index: None,
                },
            ],
            &mut thought,
            Others::NONE,
        );
        assert_eq!(
            thought.triggers,
            [SliceTriggerRef {
                name,
                child: CHILD,
                component: COMPONENT,
            }]
        );
    }

    /// A name id of `data`, added when it lacks the text.
    fn name_in(data: &mut AiData, text: &str) -> NameId {
        data.name_id(text).unwrap_or_else(|| {
            data.names.push(text.to_owned());
            NameId::try_from(data.names.len() - 1).expect("name id")
        })
    }

    /// A node of `kind` added to `data`.
    fn node_in(data: &mut AiData, kind: NodeKind) -> NodeId {
        data.nodes.push(nw_ai::node::Node {
            name: 0,
            utility: 1.0,
            interruptable: true,
            kind,
        });
        NodeId::try_from(data.nodes.len() - 1).expect("node id")
    }

    /// An `ActionTarget` of tag `tag` and no limits.
    fn tagged_target(tag: NameId) -> ActionTarget {
        let unset = Param::literal(Value::Int(-1));
        ActionTarget {
            profile: None,
            tag_filter: tag,
            limits: nw_ai::node::TargetLimits {
                min_targets: unset,
                max_targets: unset,
                top_exclude: unset,
                range_behavior: Param::literal(Value::Int(0)),
            },
        }
    }

    /// The mob of entity `entity` at `metres` east of `START` with tag `tag`.
    fn tagged_mob(entity: u64, metres: f32, tag: NameId) -> TaggedMob {
        TaggedMob {
            entity,
            position: east(metres),
            tags: vec![tag],
        }
    }

    /// A `TriggerRemoteEntity` (retail `tendril_leviathan_base` `TurnOnMarker`) runs the slice
    /// trigger on the tagged mobs, the nearest alone without `UseAllAvailableTargets`; with no
    /// tagged mob the sim cannot run it, so the node fails.
    #[test]
    fn a_remote_trigger_goes_to_the_tagged_mobs_and_fails_without_one() {
        const OWN: u64 = 1;
        let mut data = test_ai_data();
        let trigger = name_in(&mut data, "TurnOnMarker");
        let tag = name_in(&mut data, "Tendril");
        let kind = |all_targets| NodeKind::TriggerRemoteEntity {
            trigger,
            all_targets,
            target: tagged_target(tag),
        };
        let one = node_in(&mut data, kind(false));
        let all = node_in(&mut data, kind(true));
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let tagged = [
            tagged_mob(OWN, 0.0, tag),
            tagged_mob(8, 9.0, tag),
            tagged_mob(9, 3.0, tag),
        ];
        let others = Others {
            entity: OWN,
            tagged: &tagged,
        };
        {
            let mut view = mind.state.view(&ai, START, 0, false);
            assert!(
                !view.can_act(&ai.data().node(one).kind, None),
                "no mob near"
            );
            view.others = others;
            assert!(view.can_act(&ai.data().node(one).kind, None));
        }
        let mut thought = Thought::default();
        let action = |node| Command::Action {
            node,
            target_index: None,
        };
        mind.apply(
            &ai,
            START,
            0,
            vec![action(one), action(all)],
            &mut thought,
            others,
        );
        assert_eq!(
            thought.remote_triggers,
            [(9, trigger), (9, trigger), (8, trigger)],
            "the nearest, then every tagged mob but itself"
        );
    }

    /// The data's "Check Enemies Dead" query: `Player`, vitals state 4, not 6, `Unused Equal 0`.
    /// It passes when no living player is within its radius (0: the node's limit of 200 m).
    #[test]
    fn an_entity_query_holds_its_count_against_its_entry_condition() {
        const QUERY_RADIUS_M: f32 = 100.0;
        let mut data = test_ai_data();
        let player = name_in(&mut data, PLAYER_TAG);
        let unused = name_in(&mut data, "Unused");
        let none = name_in(&mut data, "");
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let query = |radius: f32| EntityQueryParams {
            gates: nw_ai::node::Gates {
                entry: nw_ai::value::ConditionGroup {
                    any: false,
                    conditions: vec![nw_ai::value::Condition {
                        left: Param::literal(Value::Text(unused)),
                        op: nw_ai::value::CompareOp::Equal,
                        right: Param::literal(Value::Int(0)),
                        auto_plan: false,
                        allow_dynamic_scaling: true,
                    }],
                },
                ..nw_ai::node::Gates::default()
            },
            center: Param {
                key: None,
                value: None,
            },
            radius: Param::literal(Value::Float(radius)),
            tag_filter: player,
            matching_vitals_state: Param::literal(Value::Int(ALIVE_VITALS_STATE)),
            not_matching_vitals_state: Param::literal(Value::Int(NO_VITALS_STATE_FILTER)),
            in_threat_filter: Param::literal(Value::Int(2)),
            in_threat_filter_string: none,
        };
        let player_at = |distance_m: f32| {
            [Seen {
                entity: 1,
                position: Position {
                    x: START.x + distance_m,
                    ..START
                },
            }]
        };
        let passes = |seen: &[Seen], radius: f32| {
            let mut view = mind.state.view(&ai, START, 0, false);
            view.seen = seen;
            view.entity_query(&query(radius), &NoBoard)
        };
        assert!(
            passes(&[], QUERY_RADIUS_M),
            "no player: the enemies are dead"
        );
        assert!(
            !passes(&player_at(50.0), QUERY_RADIUS_M),
            "a living player inside"
        );
        assert!(
            passes(&player_at(150.0), QUERY_RADIUS_M),
            "a player beyond the radius"
        );
        assert!(
            !passes(&player_at(150.0), 0.0),
            "a radius of 0 is the limit of 200 m"
        );
    }

    /// `UpdateNWTags` gives the mob its tags, which a tracker's tag filter and
    /// `CountEntitiesWithTag` of another mob then see (retail `hercyne_reindeer_turret`
    /// `BurstReady`); a strict add of a tag it has fails.
    #[test]
    fn tags_a_tree_gives_are_seen_by_other_trees() {
        let mut data = test_ai_data();
        let ready = name_in(&mut data, "BurstReady");
        let add = |strict| nw_ai::node::TagOperation {
            tag: ready,
            add: true,
            strict,
        };
        let update = node_in(
            &mut data,
            NodeKind::UpdateNwTags {
                main: add(false),
                operations: Vec::new(),
            },
        );
        let strict_kind = NodeKind::UpdateNwTags {
            main: add(true),
            operations: Vec::new(),
        };
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        mind.apply(
            &ai,
            START,
            0,
            vec![Command::Action {
                node: update,
                target_index: None,
            }],
            &mut Thought::default(),
            Others::NONE,
        );
        assert_eq!(mind.nw_tags(), [ready]);
        let view = mind.state.view(&ai, START, 0, false);
        assert!(
            !view.can_act(&strict_kind, None),
            "a strict add of a held tag"
        );
        let tagged = [tagged_mob(5, 2.0, ready)];
        let other = TreeMind::new(&ai, 0, START, 0.0, 2, None).expect("a tree");
        let mut view = other.state.view(&ai, START, 0, false);
        view.others = Others {
            entity: 6,
            tagged: &tagged,
        };
        assert_eq!(view.entities_with_tag("BurstReady"), 1);
        let unset = Param::literal(Value::Int(-1));
        let tracker = TrackerParams {
            target: tagged_target(0),
            evaluation_ms: unset,
            profile: None,
            tag_filter: ready,
            min_targets: unset,
            max_targets: unset,
            top_exclude: unset,
            all_valid_targets: false,
            range_behavior: unset,
        };
        assert_eq!(view.action_targets(&tracker), 1);
    }

    /// An order another tree gives (`AssignOrder`) is the `AI_Order` engine key until the mob
    /// completes it (`CompleteOrder`, which fails without one); a remote fact replaces a value
    /// only with `OverwriteTargetFact`.
    #[test]
    fn orders_and_remote_facts_reach_the_tree() {
        const DESPAWN: u32 = 3_967_816_091;
        let mut data = test_ai_data();
        let complete = node_in(&mut data, NodeKind::CompleteOrder);
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let order = |mind: &TreeMind| {
            mind.state
                .view(&ai, START, 0, false)
                .engine_value(EngineKey::AiOrder)
        };
        assert_eq!(order(&mind), None);
        assert!(
            !mind
                .state
                .view(&ai, START, 0, false)
                .can_act(&NodeKind::CompleteOrder, None)
        );
        mind.assign_order(DESPAWN);
        assert_eq!(order(&mind), Some(Value::Int(i64::from(DESPAWN))));
        mind.apply(
            &ai,
            START,
            0,
            vec![Command::Action {
                node: complete,
                target_index: None,
            }],
            &mut Thought::default(),
            Others::NONE,
        );
        assert_eq!(order(&mind), None);
        let key = ai.data().key(COMBAT_LEASH_KEY).expect("key");
        let fact = |value: f32, overwrite| RemoteFact {
            mob: 1,
            key,
            value: Value::Float(value),
            overwrite,
        };
        mind.set_remote_fact(&fact(1.0, false));
        mind.set_remote_fact(&fact(2.0, false));
        assert_eq!(mind.brain().fact(key), Some(Value::Float(1.0)), "kept");
        mind.set_remote_fact(&fact(3.0, true));
        assert_eq!(
            mind.brain().fact(key),
            Some(Value::Float(3.0)),
            "overwritten"
        );
    }

    /// The sim has no projectile or beam of a tree node (Unknown in the AI data): those nodes
    /// fail.
    #[test]
    fn a_tree_projectile_or_beam_fails() {
        let ai = test_ai(&[]);
        let mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let view = mind.state.view(&ai, START, 0, false);
        let unset = Param::literal(Value::Int(-1));
        let projectile = NodeKind::SpawnProjectile(Box::new(nw_ai::node::ProjectileParams {
            target: tagged_target(0),
            target_pos: unset,
            use_all_available_targets: true,
            min_targets_per_shot: unset,
            max_targets_per_shot: unset,
            min_seconds_between_shots: unset,
            max_seconds_between_shots: unset,
        }));
        let beam = NodeKind::SetBeam {
            beam: 0,
            active: true,
            aim_mode: unset,
            lock_target: false,
        };
        assert!(!view.can_act(&projectile, None));
        assert!(!view.can_act(&beam, None));
    }

    /// The tree reads the effects the sim holds on the mob (a player's stun), and the effects
    /// the tree puts on the mob go to the sim.
    #[test]
    fn the_tree_sees_held_effects_and_hands_its_own_to_the_sim() {
        const STUN: &str = "AI_Stun_2sec";
        let mut data = test_ai_data();
        let empower = name_in(&mut data, "Empower");
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let held = HeldEffects {
            effects: vec![STUN.to_owned()],
            categories: vec!["stun".to_owned()],
            control: Control {
                stunned: true,
                ..Control::default()
            },
            ..HeldEffects::default()
        };
        {
            let mut view = mind.state.view(&ai, START, 0, false);
            assert!(!view.has_status_effect(STUN));
            view.held = Some(&held);
            assert!(view.has_status_effect(STUN));
            assert!(view.has_status_category("Stun"));
        }
        let mut thought = Thought::default();
        mind.status_effect(&ai, empower, true, &mut thought);
        mind.status_effect(&ai, empower, false, &mut thought);
        assert_eq!(
            mind.take_status_changes(),
            [(empower, true), (empower, false)]
        );
        assert!(mind.take_status_changes().is_empty());
    }

    /// A mob with a guard holds its block up, loses stamina to blocked hits, and the hit that
    /// takes the last breaks the guard: `BlockBroken` takes the block down for 8 s, holds the
    /// regen, then fills the stamina, and the block rises again (retail `damned_block`).
    /// The guard of nearly every blocking mob type (`StaminaBaseMax` 50, `StaminaBaseTickRate`
    /// 2 per `StaminaTickDelay` 1: 130 of the 180 vitals rows of the mobs that blocked in the
    /// retail ledgers, the damned pistoleer's too), with its regen of [`MobGuard::of`].
    const GUARD: MobGuard = MobGuard {
        stamina_max: 50.0,
        stamina_initial: 50.0,
        row_stamina_max: 50.0,
        row_stamina_initial: 50.0,
        tick_rate: 2.0,
        regen_per_s: 2.0,
        mitigation: 1.0,
        beast: false,
    };

    #[test]
    fn a_guard_breaks_at_no_stamina_and_rises_again_after_block_broken() {
        use super::test_support::{TEST_BLOCK_BROKEN_S, TEST_BROKEN_GUARD_S};
        const STEP_MS: u64 = 100;
        let ai = test_ai(&[]);
        let ground = FlatGround(GROUND_Z);
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &[],
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        let mut plain = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        plain.step(&ai, &mut at, &around(0));
        assert!(!plain.blocking(), "no guard, no block");
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        mind.set_guard(GUARD);
        mind.step(&ai, &mut at, &around(0));
        assert!(mind.blocking(), "its block rises");
        assert_eq!(
            mind.guard_stamina(),
            Some(GUARD.stamina_max),
            "a fresh guard is full"
        );
        assert_eq!(mind.guard_hit(&ai, at, 0, 20.0), Some(GuardHit::Held));
        assert_eq!(
            mind.guard_stamina(),
            Some(GUARD.stamina_max - MobGuard::blocked_loss(20.0)),
            "a blocked hit lowers it"
        );
        assert_eq!(mind.guard_hit(&ai, at, 0, 50.0), Some(GuardHit::Broken));
        assert!(!mind.blocking());
        assert_eq!(
            mind.guard_stamina(),
            Some(0.0),
            "a broken guard shows empty"
        );
        let broken_ms = (TEST_BLOCK_BROKEN_S * 1000.0) as u64;
        let mut rose_ms = None;
        for now_ms in (STEP_MS..broken_ms * 2).step_by(STEP_MS as usize) {
            mind.step(&ai, &mut at, &around(now_ms));
            if mind.blocking() && rose_ms.is_none() {
                rose_ms = Some(now_ms);
            }
        }
        let rose_ms = rose_ms.expect("the block rises again");
        assert_eq!(
            mind.guard_stamina(),
            Some(GUARD.stamina_max),
            "the end of BlockBroken fills it"
        );
        assert!(
            rose_ms >= broken_ms
                && rose_ms <= broken_ms + (TEST_BROKEN_GUARD_S * 1000.0) as u64 + 2_000,
            "after BlockBroken: {rose_ms}"
        );
        assert_eq!(
            mind.guard_hit(
                &ai,
                at,
                broken_ms * 2,
                GUARD.stamina_max / nw_content::combat::MOB_GUARD_STAMINA_SHARE - 1.0
            ),
            Some(GuardHit::Held),
            "the stamina is full again"
        );
    }

    /// A heavy mob (its slice's grit is its stamina, `AI_Enable_Stagger` from its spawn) loses
    /// stamina to unblocked hits while its grit is on, less under a stagger resist; the hit that
    /// leaves none staggers it: `r_Stagger` plays with the tracker on, its grit is off and the
    /// stamina stays empty, and the stagger's end fills the stamina, takes the tracker off and
    /// turns the grit on again. A mob without the stagger loses none.
    #[test]
    fn a_heavy_mobs_grit_takes_unblocked_hits_from_its_stamina_and_staggers_it_at_none() {
        use super::test_support::{TEST_STAGGER_S, test_ai_with, test_stagger_ai_data};
        /// `Bear_Grizzly_Named_00`: 1,000 stamina, `BlockDamageMitigation` 0, a `Beast`.
        const BEAR: MobGuard = MobGuard {
            stamina_max: 1_000.0,
            stamina_initial: 1_000.0,
            row_stamina_max: 1_000.0,
            row_stamina_initial: 1_000.0,
            tick_rate: 0.0,
            regen_per_s: 0.0,
            mitigation: 0.0,
            beast: true,
        };
        const BEAR_BODY: GritBody = GritBody::Large;
        /// A great sword heavy: 60 x 1.85.
        const HEAVY_STAGGER: f32 = 111.0;
        const RESIST: f32 = 0.5;
        const MOST_HITS: u64 = 20;
        let ai = test_ai_with(test_stagger_ai_data(), &[]);
        let tracker = ai.data().name_id(super::STAGGER_TRACKER_EFFECT);
        let ground = FlatGround(GROUND_Z);
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &[],
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        let trackers = |mind: &mut TreeMind| -> Vec<bool> {
            mind.take_status_changes()
                .into_iter()
                .filter(|(effect, _)| Some(*effect) == tracker)
                .map(|(_, on)| on)
                .collect()
        };
        let mut at = START;
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        mind.set_guard(BEAR);
        assert_eq!(
            mind.grit_hit(&ai, (at, None), 0, HEAVY_STAGGER, None),
            None,
            "before its first step its grit is off"
        );
        mind.step(&ai, &mut at, &around(0));
        assert_eq!(
            mind.grit_hit(&ai, (at, None), 0, HEAVY_STAGGER, None),
            Some(GritHit::Held)
        );
        let after_one = BEAR.stamina_max - MobGuard::grit_loss(HEAVY_STAGGER, 0.0, BEAR_BODY);
        assert_eq!(mind.guard_stamina(), Some(after_one));
        let resisting = HeldEffects {
            stagger_reduction: RESIST,
            ..HeldEffects::default()
        };
        mind.grit_hit(&ai, (at, None), 0, HEAVY_STAGGER, Some(&resisting));
        assert_eq!(
            mind.guard_stamina(),
            Some(after_one - MobGuard::grit_loss(HEAVY_STAGGER, RESIST, BEAR_BODY)),
            "the stagger resist takes half off"
        );
        let staggered_ms = (1..=MOST_HITS)
            .find(|now_ms| {
                mind.grit_hit(&ai, (at, None), *now_ms, HEAVY_STAGGER, None)
                    == Some(GritHit::Staggered)
            })
            .expect("the hits stagger it");
        assert_eq!(mind.guard_stamina(), Some(0.0));
        assert_eq!(trackers(&mut mind), [true], "the tracker holds its regen");
        mind.step(&ai, &mut at, &around(staggered_ms + 1));
        assert_eq!(
            mind.grit_hit(&ai, (at, None), staggered_ms + 1, HEAVY_STAGGER, None),
            None,
            "r_Stagger plays: its grit is off"
        );
        let end_ms =
            staggered_ms + (TEST_STAGGER_S * 1_000.0) as u64 - super::STAGGER_EXIT_OFFSET_MS;
        mind.step(&ai, &mut at, &around(end_ms - 1));
        assert_eq!(mind.guard_stamina(), Some(0.0), "empty while it plays");
        mind.step(&ai, &mut at, &around(end_ms));
        assert_eq!(
            mind.guard_stamina(),
            Some(BEAR.stamina_max),
            "its end fills it"
        );
        assert_eq!(trackers(&mut mind), [false]);
        assert_eq!(
            mind.grit_hit(&ai, (at, None), end_ms, HEAVY_STAGGER, None),
            Some(GritHit::Held),
            "its grit is on again"
        );
        let plain_ai = test_ai(&[]);
        let mut plain = TreeMind::new(&plain_ai, 0, START, 0.0, 1, None).expect("a tree");
        plain.set_guard(BEAR);
        plain.step(&plain_ai, &mut at, &around(0));
        assert_eq!(
            plain.grit_hit(&plain_ai, (at, None), 0, HEAVY_STAGGER, None),
            None
        );
        assert_eq!(plain.guard_stamina(), Some(BEAR.stamina_max));
    }

    /// A hit takes 0.75 of the grit share from a large body: a mob whose slice holds the large
    /// status effect FX list (an ogre, a brute) or whose vitals row is a `Beast` (the Motherwell
    /// stag), and all of it from the others (a dynasty heavy, a Seraph boss).
    #[test]
    fn a_large_bodys_grit_takes_three_quarters_of_the_share_from_a_hit() {
        use super::test_support::{test_ai_with, test_stagger_ai_data};
        /// A great sword heavy: 60 x 1.85.
        const HEAVY_STAGGER: f32 = 111.0;
        /// `Dynasty_Heavy`: 500 stamina, its block stops all.
        const HEAVY: MobGuard = MobGuard {
            stamina_max: 500.0,
            stamina_initial: 500.0,
            row_stamina_max: 500.0,
            row_stamina_initial: 500.0,
            tick_rate: 0.0,
            regen_per_s: 0.0,
            mitigation: 1.0,
            beast: false,
        };
        const STAG: MobGuard = MobGuard {
            beast: true,
            ..HEAVY
        };
        let ground = FlatGround(GROUND_Z);
        let around = Surroundings {
            now_ms: 0,
            seen: &[],
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        let first_loss = |large_status_effects_fx: bool, guard: MobGuard| {
            let mut data = test_stagger_ai_data();
            for arch in &mut data.archetypes {
                arch.large_status_effects_fx = large_status_effects_fx;
            }
            let ai = test_ai_with(data, &[]);
            let mut at = START;
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.set_guard(guard);
            mind.step(&ai, &mut at, &around);
            assert_eq!(
                mind.grit_hit(&ai, (at, None), 0, HEAVY_STAGGER, None),
                Some(GritHit::Held)
            );
            guard.stamina_max - mind.guard_stamina().expect("a stamina")
        };
        let full = MobGuard::grit_loss(HEAVY_STAGGER, 0.0, GritBody::Standard);
        let large = full * LARGE_BODY_GRIT_SHARE;
        assert!(
            (first_loss(false, HEAVY) - full).abs() < 1e-3,
            "a humanoid heavy"
        );
        assert!(
            (first_loss(true, HEAVY) - large).abs() < 1e-3,
            "the large FX list"
        );
        assert!((first_loss(false, STAG) - large).abs() < 1e-3, "a beast");
        assert!((first_loss(true, STAG) - large).abs() < 1e-3, "both: once");
    }

    /// A staggered mob plays the stagger its `ChangeActionFragment` picks by the side it was
    /// hit from (`r_Stagger_F` ahead, `r_Stagger_B` behind), shows it while it plays, and the
    /// picked fragment's length ends it; a hit from an Unknown side plays its own `r_Stagger`.
    #[test]
    fn a_staggered_mob_plays_the_front_or_back_stagger_of_the_side_it_was_hit_from() {
        use nw_ai::data::{CageCondition, FragmentCase};

        use super::test_support::{TEST_STAGGER_S, test_ai_with, test_stagger_ai_data};
        const FRONT_S: f32 = 5.0;
        const BACK_S: f32 = 4.0;
        /// A great sword heavy: 60 x 1.85.
        const HEAVY_STAGGER: f32 = 111.0;
        const MOST_HITS: u64 = 20;
        const AWAY_M: f32 = 5.0;
        const GUARD: MobGuard = MobGuard {
            stamina_max: 250.0,
            stamina_initial: 250.0,
            row_stamina_max: 250.0,
            row_stamina_initial: 250.0,
            tick_rate: 0.0,
            regen_per_s: 0.0,
            mitigation: 0.0,
            beast: false,
        };
        let mut data = test_stagger_ai_data();
        let mut name = |text: &str| {
            data.names.push(text.to_owned());
            u32::try_from(data.names.len() - 1).expect("name id")
        };
        let (front, back) = (name("r_Stagger_F"), name("r_Stagger_B"));
        let entry = |seconds| {
            vec![FragmentVariant {
                tags: Vec::new(),
                frag_tags: Vec::new(),
                length: FragmentLength::Seconds(seconds),
                windows: Vec::new(),
                root_motion: None,
            }]
        };
        let side = |min_deg, max_deg| CageCondition::DamagedByAngle { min_deg, max_deg };
        let stagger_name = data.name_id(super::STAGGER_ACTION).expect("stagger name");
        let own_fragment = {
            let stagger = data
                .cage_actions
                .iter_mut()
                .find(|cage| cage.action == stagger_name)
                .expect("stagger action");
            stagger.fragment_cases = vec![
                FragmentCase {
                    condition: CageCondition::Any(vec![side(0, 90), side(-90, 0)]),
                    fragment: front,
                    variants: entry(FRONT_S),
                },
                FragmentCase {
                    condition: CageCondition::Any(vec![side(90, 180), side(-180, -90)]),
                    fragment: back,
                    variants: entry(BACK_S),
                },
            ];
            stagger.fragment
        };
        let ai = test_ai_with(data, &[]);
        let ground = FlatGround(GROUND_Z);
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &[],
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        // The mob faces yaw 0 (+y): ahead is +y, behind -y.
        let staggered_by = |from: Option<Position>, seconds: f32| {
            let mut at = START;
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.set_guard(GUARD);
            mind.step(&ai, &mut at, &around(0));
            let staggered_ms = (1..=MOST_HITS)
                .find(|now_ms| {
                    mind.grit_hit(&ai, (at, from), *now_ms, HEAVY_STAGGER, None)
                        == Some(GritHit::Staggered)
                })
                .expect("the hits stagger it");
            let fragment = mind.stagger_fragment();
            assert_eq!(
                mind.shown().map(|shown| shown.action),
                ai.named(0, ai.names.stagger),
                "the stagger shows"
            );
            let end_ms = staggered_ms + (seconds * 1_000.0) as u64 - super::STAGGER_EXIT_OFFSET_MS;
            mind.step(&ai, &mut at, &around(end_ms - 1));
            let empty_before = mind.guard_stamina() == Some(0.0);
            mind.step(&ai, &mut at, &around(end_ms));
            let full_at_end = mind.guard_stamina() == Some(GUARD.stamina_max);
            assert!(empty_before && full_at_end, "its fragment's length ends it");
            assert_eq!(mind.stagger_fragment(), None, "it shows no more");
            fragment
        };
        let ahead = Position {
            y: START.y + AWAY_M,
            ..START
        };
        let behind = Position {
            y: START.y - AWAY_M,
            ..START
        };
        assert_eq!(staggered_by(Some(ahead), FRONT_S), Some(front));
        assert_eq!(staggered_by(Some(behind), BACK_S), Some(back));
        assert_eq!(staggered_by(None, TEST_STAGGER_S), Some(own_fragment));
    }

    /// One retail guard sequence: the attacker's weapon, its blocked hits (seconds after the
    /// first, raw stamina loss) and the hit that broke the guard.
    type GuardSequence = (&'static str, &'static [(f32, f32)], Option<usize>);

    /// Retail blocked hits on a fresh guard, each as (seconds after the first, the attacker's
    /// weapon `BlockStaminaDamage` x the attack row's `BlockStaminaDmgMod`), and the hit whose
    /// fall of the block was a guard break (the block fell with it and stayed down 7 s or more,
    /// or the mob died first), `None` when the block stayed up 0.3 s or more after the last hit.
    /// Observed (blocksweep and attackseq over the 45 ledgers with breaks; the hit's attack is
    /// the attacker's last slayer start within 1.5 s before it: a release start is a light, a
    /// hold start a charged attack).
    const RETAIL_GUARD_SEQUENCES: [GuardSequence; 6] = [
        // Playthrough_Part_07 interest 110, a rapier (28): six lights (0.4), then the charged
        // attack (2.4) at 1753.22 s.
        (
            "rapier",
            &[
                (0.0, 28.0 * 0.4),
                (0.22, 28.0 * 0.4),
                (0.75, 28.0 * 0.4),
                (2.42, 28.0 * 0.4),
                (2.97, 28.0 * 0.4),
                (3.19, 28.0 * 0.4),
                (4.18, 28.0 * 2.4),
            ],
            Some(6),
        ),
        // Playthrough_Part_04 interest 62, a sword (36): four lights (`1H_Sword_Attack1` of the
        // player damage table, 0.4), then the charged attack (2.4) at 104.76 s.
        (
            "sword",
            &[
                (0.0, 36.0 * 0.4),
                (3.86, 36.0 * 0.4),
                (4.29, 36.0 * 0.4),
                (4.76, 36.0 * 0.4),
                (7.15, 36.0 * 2.4),
            ],
            Some(4),
        ),
        // Playthrough_Part_16 interest 57, a flail (39): four lights (0.4), then the charged
        // attack (2.0) at 153.37 s.
        (
            "flail",
            &[
                (0.0, 39.0 * 0.4),
                (0.6, 39.0 * 0.4),
                (4.79, 39.0 * 0.4),
                (5.43, 39.0 * 0.4),
                (8.16, 39.0 * 2.0),
            ],
            Some(4),
        ),
        // Playthrough_Part_06 interest 118, a great sword (60): its charged attack (1.85) at
        // 3749.52 s.
        ("great sword", &[(0.0, 60.0 * 1.85)], Some(0)),
        // Playthrough_Part_01 interest 58, a hatchet (30): seven lights (0.4) from 4040.47 s; the
        // regen between them holds the guard until the seventh.
        (
            "hatchet run",
            &[
                (0.0, 30.0 * 0.4),
                (0.46, 30.0 * 0.4),
                (0.89, 30.0 * 0.4),
                (1.43, 30.0 * 0.4),
                (2.79, 30.0 * 0.4),
                (3.36, 30.0 * 0.4),
                (5.03, 30.0 * 0.4),
            ],
            Some(6),
        ),
        // Playthrough_Part_01 interest 76, a hatchet (30): three lights (0.4) from 2390.95 s;
        // the block stayed up.
        (
            "hatchet",
            &[(0.0, 30.0 * 0.4), (0.47, 30.0 * 0.4), (0.91, 30.0 * 0.4)],
            None,
        ),
    ];

    /// A blocked hit takes [`nw_content::combat::MOB_GUARD_STAMINA_SHARE`] of the attacker's
    /// weapon `BlockStaminaDamage` x the row's `BlockStaminaDmgMod`, and the guard regains its
    /// stamina at 2 per second between them: the six retail sequences break where retail broke,
    /// the hatchet run at its seventh light (Observed: the guard's ALC child 44 of each run gives
    /// the same loss and regen, [`MobGuard::regen_per_s`]).
    #[test]
    fn the_retail_blocked_hits_break_the_guard_where_retail_broke() {
        const STEP_MS: u64 = 50;
        const MS_PER_S: f32 = 1_000.0;
        let ai = test_ai(&[]);
        let ground = FlatGround(GROUND_Z);
        let around = |now_ms| Surroundings {
            now_ms,
            seen: &[],
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        };
        for (weapon, hits, broken_at) in RETAIL_GUARD_SEQUENCES {
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.set_guard(GUARD);
            let mut at = START;
            let mut now_ms = 0;
            mind.step(&ai, &mut at, &around(now_ms));
            let mut broken = None;
            for (index, (after_s, loss)) in hits.iter().enumerate() {
                let hit_ms = (after_s * MS_PER_S).round() as u64;
                while now_ms + STEP_MS <= hit_ms {
                    now_ms += STEP_MS;
                    mind.step(&ai, &mut at, &around(now_ms));
                }
                if mind.guard_hit(&ai, at, hit_ms, *loss) == Some(GuardHit::Broken) {
                    broken = Some(index);
                    break;
                }
            }
            assert_eq!(broken, broken_at, "the {weapon}'s sequence");
        }
    }

    /// A guard regains its stamina at its plain regen (2 per second for 2 per 1 s and for the
    /// `Inquisitor_Warden` 2 per 0 s, a `Dungeon` guard of 200 too) and `1 +` the held
    /// `StaminaRate` times it while the world holds status effects on the mob
    /// (`AI_EvilKnight_Rally` 5: 12 per second, a segment of 5 points in 0.417 s).
    #[test]
    fn a_guard_regains_its_stamina_at_its_plain_or_held_rate() {
        const STEP_MS: u64 = 100;
        const STEPS: u64 = 10;
        const SPENT: f32 = 40.0;
        const RALLY_RATE: f32 = 5.0;
        const DUNGEON_STAMINA_MOD: f64 = 4.0;
        let ai = test_ai(&[]);
        let ground = FlatGround(GROUND_Z);
        let rally = HeldEffects {
            stamina_rate: RALLY_RATE,
            ..HeldEffects::default()
        };
        let warden = MobGuard::of((75, 75, 2, 0), 1).expect("a guard");
        let dungeon = GUARD.in_category(DUNGEON_STAMINA_MOD);
        for (guard, held, per_s) in [
            (GUARD, None, 2.0),
            (warden, None, 2.0),
            (dungeon, None, 2.0),
            (GUARD, Some(&rally), 12.0),
        ] {
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.set_guard(guard);
            let mut at = START;
            let around = |now_ms| Surroundings {
                now_ms,
                seen: &[],
                ground: &ground,
                health_share: 1.0,
                entity: 1,
                tagged: &[],
                held,
                paths: None,
            };
            mind.step(&ai, &mut at, &around(0));
            assert_eq!(mind.guard_hit(&ai, at, 0, SPENT), Some(GuardHit::Held));
            let after_hit = mind.guard_stamina().expect("a guard");
            for step in 1..=STEPS {
                mind.step(&ai, &mut at, &around(step * STEP_MS));
            }
            let regained = mind.guard_stamina().expect("a guard") - after_hit;
            assert!(
                (regained - per_s).abs() < 1e-3,
                "{guard:?} {held:?}: {regained} in 1 s"
            );
        }
    }

    /// A stunned mob neither perceives, moves nor thinks; a root holds it in place while it
    /// thinks.
    #[test]
    fn a_stun_holds_the_tree_and_a_root_holds_the_body() {
        let ai = test_ai(&[]);
        let ground = FlatGround(GROUND_Z);
        let seen = [Seen {
            entity: 7,
            position: east(1.0),
        }];
        let around = |held| Surroundings {
            now_ms: 0,
            seen: &seen,
            ground: &ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held,
            paths: None,
        };
        let stunned = HeldEffects {
            control: Control {
                stunned: true,
                ..Control::default()
            },
            ..HeldEffects::default()
        };
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        let thought = mind.step(&ai, &mut at, &around(Some(&stunned)));
        assert!(!thought.ticked && thought.acquired.is_none(), "{thought:?}");
        let thought = mind.step(&ai, &mut at, &around(None));
        assert!(thought.ticked && thought.acquired == Some(7));
    }

    /// A tree's `ExecuteSpawn` (retail `medusa_minionsummon_attackbehavior` `Spawn_Boar`:
    /// `Count` 1, `TargetPosBlackboardKey` unset) gives the sim a summon of its slice at the
    /// mob.
    #[test]
    fn an_execute_spawn_node_summons_its_slice() {
        const SLICE: [u8; ASSET_ID_LEN] = [3; ASSET_ID_LEN];
        const COUNT: i64 = 2;
        let mut data = test_ai_data();
        let node = u32::try_from(data.nodes.len()).expect("node id");
        data.nodes.push(nw_ai::node::Node {
            name: 0,
            utility: 1.0,
            interruptable: true,
            kind: NodeKind::ExecuteSpawn {
                slice: nw_ai::node::AssetRef {
                    guid: SLICE,
                    hint: None,
                },
                alias: None,
                count: Param::literal(Value::Int(COUNT)),
                position_key: None,
                use_owner_rotation: true,
            },
        });
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut thought = Thought::default();
        mind.apply(
            &ai,
            START,
            0,
            vec![Command::Action {
                node,
                target_index: None,
            }],
            &mut thought,
            Others::NONE,
        );
        assert_eq!(
            thought.summons,
            [Summon {
                asset: SLICE,
                count: 2,
                at: None,
            }]
        );
    }

    #[test]
    fn a_ring_pick_lands_within_its_range_and_angles() {
        const RANGE: (f32, f32) = (3.0, 6.0);
        const PICKS: u64 = 200;
        let ai = test_ai(&[]);
        let mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let ground = FlatGround(GROUND_Z);
        let value = |metres: f32| Param::literal(Value::Float(metres));
        // The wander's straight pick: from the spawn, away from the mob, 310 to 50 degrees.
        let params = SelectPositionParams {
            origin: PositionType::SpawnPosition,
            anchor: PositionType::Own,
            direction: Param::literal(Value::Int(ANCHOR_TO_ORIGIN)),
            start_angle_param: value(310.0),
            stop_angle_param: value(50.0),
            range_min_param: value(RANGE.0),
            range_max_param: value(RANGE.1),
            max_attempts_param: Param::literal(Value::Int(5)),
            ..test_support::exact_pick()
        };
        let at = Position {
            y: START.y - 1.0,
            ..START
        };
        for seed in 0..PICKS {
            let mut view = mind.state.view(&ai, at, 0, false);
            view.ground = Some(&ground);
            view.picks = Cell::new(Rng48::new(seed));
            let point = view
                .select_position(&params, &NoBoard)
                .map(position_of)
                .expect("a point");
            let distance = point.horizontal_distance(START);
            assert!((RANGE.0..=RANGE.1 + 1e-3).contains(&distance), "{distance}");
            // Away from the mob (south of the spawn): north of it, within 50 degrees.
            let bearing = yaw_toward(START, point).to_degrees();
            assert!(bearing.abs() <= 50.0 + 1e-3, "{bearing}");
            assert_eq!(point.z, GROUND_Z);
        }
    }

    /// The surroundings of one step: player 7 at `player` on `ground`.
    fn alone_with<'a>(
        now_ms: u64,
        seen: &'a [Seen],
        ground: &'a (dyn Ground + Sync),
    ) -> Surroundings<'a> {
        Surroundings {
            now_ms,
            seen,
            ground,
            health_share: 1.0,
            entity: 1,
            tagged: &[],
            held: None,
            paths: None,
        }
    }

    /// Undying (leftovers): a mob stops at its slice's retail stand-off when that is past the
    /// capsules' contact.
    #[test]
    fn a_mob_stops_at_its_retail_standoff() {
        let ai = test_ai(&[]);
        let archetype = ai.archetype_of(&TEST_ASSET).expect("the test slice's archetype");
        let touching = DEFAULT_COLLIDER_M + PLAYER_RADIUS_M;
        assert!((contact_m(&ai, archetype) - touching).abs() < 1e-6, "no stand-off");
        let crawler = standoff_m("slices/characters/skeleton/skeleton_crawler.dynamicslice")
            .expect("the crawler's row");
        assert!((crawler - 1.02).abs() < 1e-6, "{crawler}");
        assert_eq!(standoff_m("slices/characters/boar.dynamicslice"), None);
        let ai = ai.with_standoffs([(TEST_ASSET, 1.25), (TEST_ASSET, crawler)]);
        assert!((contact_m(&ai, archetype) - crawler).abs() < 1e-6, "the smallest");
        let target = east(0.0);
        let held = held_by_body(east(3.0), east(0.2), target, contact_m(&ai, archetype))
            .expect("the run stops");
        assert!((held.horizontal_distance(target) - crawler).abs() < 1e-4);
        let near = test_ai(&[]).with_standoffs([(TEST_ASSET, 0.5)]);
        assert!(
            (contact_m(&near, archetype) - touching).abs() < 1e-6,
            "never inside the body"
        );
    }

    /// Undying (mob behaviour 3): `Target_Dist` is the gap between the mob's capsule (its slice's
    /// collider radius, else 0.5 m) and the player's.
    #[test]
    fn target_dist_is_the_gap_between_the_capsules() {
        const WOLF_RADIUS_M: f32 = 0.7;
        let ai = test_ai(&[]);
        let archetype = ai.archetype_of(&TEST_ASSET).expect("the test slice's archetype");
        assert_eq!(ai.collider_radius_m(archetype), DEFAULT_COLLIDER_M);
        let ai = ai.with_collider_radii([(TEST_ASSET, WOLF_RADIUS_M), (TEST_ASSET, 0.9)]);
        assert_eq!(ai.collider_radius_m(archetype), WOLF_RADIUS_M, "the smallest");
        let gap = capsule_gap_m(3.0, ai.collider_radius_m(archetype));
        assert!((gap - (3.0 - WOLF_RADIUS_M - PLAYER_RADIUS_M)).abs() < 1e-6, "{gap}");
        assert_eq!(capsule_gap_m(0.5, WOLF_RADIUS_M), 0.0, "touching bodies");
        let mind = TreeMind::new(&ai, archetype, START, 0.0, 1, None).expect("a tree");
        let mut view = mind.state.view(&ai, START, 0, false);
        view.target = Some(TargetView {
            position: east(3.0),
            gap_m: gap,
            angle_deg: 0.0,
            visible: true,
            reachable: true,
        });
        assert_eq!(
            view.engine_value(EngineKey::TargetDist)
                .and_then(Value::as_number),
            Some(f64::from(gap))
        );
    }

    /// A held target has a `Target_Score` above the prey trees' bars (`> 0`, `>= 0.05`); a mob
    /// without a target has none.
    #[test]
    fn a_held_target_has_a_score_and_no_target_none() {
        const PREY_BAR: f32 = 0.05;
        let ai = test_ai(&[]);
        let mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut view = mind.state.view(&ai, START, 0, false);
        assert_eq!(view.engine_value(EngineKey::TargetScore), None);
        view.target = Some(TargetView {
            position: east(5.0),
            gap_m: 5.0,
            angle_deg: 0.0,
            visible: true,
            reachable: true,
        });
        let score = view
            .engine_value(EngineKey::TargetScore)
            .and_then(Value::as_number)
            .expect("a score");
        assert!(score >= f64::from(PREY_BAR), "{score}");
    }

    /// A target out of reach at its first sight is unreachable since its pick, not since the
    /// sim's start (live 2026-11-12: the risen of archetype 530 went home at once).
    #[test]
    fn the_unreachable_time_of_a_new_target_counts_from_its_pick() {
        const LATE_MS: u64 = 3_600_000;
        let ai = test_ai(&[]);
        let seen = [Seen {
            entity: 7,
            position: east(5.0),
        }];
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        mind.step(&ai, &mut at, &alone_with(LATE_MS, &seen, &Wall));
        assert_eq!(
            mind.target(),
            Some(7),
            "it takes the player behind the wall"
        );
        assert_eq!(mind.state.reachable_ms, Some(LATE_MS));
    }

    /// A target within [`CLOSE_TARGET_M`] stays reachable whatever the floor check says (the
    /// `1434_0103` dryad went home from the bot 0.3 to 1.8 m away); one farther behind the wall
    /// is not reachable after its pick.
    #[test]
    fn a_close_target_is_reachable_behind_a_wall() {
        const FIRST_MS: u64 = 1_000;
        const LATER_MS: u64 = 9_000;
        let ai = test_ai(&[]);
        let close = [Seen {
            entity: 7,
            position: east(1.0),
        }];
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        mind.step(&ai, &mut at, &alone_with(FIRST_MS, &close, &Wall));
        mind.step(&ai, &mut at, &alone_with(LATER_MS, &close, &Wall));
        assert_eq!(mind.target(), Some(7));
        assert_eq!(mind.state.reachable_ms, Some(LATER_MS), "still reachable");
        let far = [Seen {
            entity: 7,
            position: east(CLOSE_TARGET_M + 2.0),
        }];
        let mut behind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut there = START;
        behind.step(&ai, &mut there, &alone_with(FIRST_MS, &far, &Wall));
        behind.step(&ai, &mut there, &alone_with(LATER_MS, &far, &Wall));
        assert_eq!(behind.state.reachable_ms, Some(FIRST_MS), "only its pick");
    }

    // Undying (T390): build 0018, a wolf of archetype 929 bit a bot standing still 2.3 to 2.9 m
    // away and 2.75 m above it on a ledge again and again; every bite closed out of reach. Its
    // tree's `ChaseAndAttack` runs `MoveToTarget` before the bite: a mob cannot arrive at a
    // target it has no way to, and the close-target rule kept the ledge reachable, so
    // `UnreachableTargetLeash` never took it home.
    #[test]
    fn a_mob_does_not_bite_a_target_on_a_ledge_it_cannot_reach() {
        use super::test_support::TEST_SIGHT_M;
        const RUN_TASK: &str = "Move_Combat_CAGE_Task";
        const BITE_TASK: &str = "Bite_Task";
        const IDLE_TASK: &str = "Idle_Task";
        const NODE_ARRIVAL_M: f32 = 3.0;
        const LEDGE_M: f32 = 2.75;
        const STEP_MS: u64 = 100;
        let mut build = nw_ai::build::Build::default();
        let run = build.navigation_to(RUN_TASK, None, PositionType::Target);
        let bite = build.idle(BITE_TASK);
        let chase = build.sequence(&[run, bite]);
        let fight = build.gate("Has_Target", nw_ai::value::CompareOp::Equal, 1.0, chase);
        let stand = build.idle(IDLE_TASK);
        let root = build.selector(&[fight, stand]);
        let mut data = build.finish(root);
        if let NodeKind::Navigation(nav) = &mut data.nodes[run as usize].kind {
            nav.motion.arrival_threshold = Param::literal(Value::Float(NODE_ARRIVAL_M));
        }
        data.archetypes[0].ambient_vision = Some(nw_ai::data::Vision {
            angle_deg: 360.0,
            distance_m: TEST_SIGHT_M,
        });
        let bite_action = data.grids[0]
            .action(data.name_id(BITE_TASK).expect("task"))
            .expect("action");
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        // Behind the wall, 2.5 m east: within the close-target distance.
        let bites = |rise_m: f32| {
            let seen = [Seen {
                entity: 7,
                position: Position {
                    z: GROUND_Z + rise_m,
                    ..east(2.5)
                },
            }];
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            let mut at = START;
            let mut bit = false;
            for now_ms in (0..3_000).step_by(STEP_MS as usize) {
                mind.step(&ai, &mut at, &alone_with(now_ms, &seen, &Wall));
                bit |= mind.state.shown.map(|shown| shown.action) == Some(bite_action);
            }
            (bit, mind.state.reachable_ms)
        };
        let (bit, reachable_ms) = bites(0.0);
        assert!(bit, "a close target level with it is bitten");
        assert!(reachable_ms > Some(0), "and stays reachable");
        let (bit, reachable_ms) = bites(LEDGE_M);
        assert!(!bit, "a target on the ledge is not bitten");
        assert_eq!(reachable_ms, Some(0), "unreachable since its pick");
    }

    /// An Outpost Rush summon never takes a player of its own team, and drops one it held.
    #[test]
    fn a_spared_player_is_never_its_target() {
        const NOW_MS: u64 = 1_000;
        const OWN: u64 = 7;
        const FOE: u64 = 8;
        let ai = test_ai(&[]);
        let own = [Seen {
            entity: OWN,
            position: east(5.0),
        }];
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        mind.step(&ai, &mut at, &alone_with(NOW_MS, &own, &Wall));
        assert_eq!(mind.target(), Some(OWN));
        mind.spare(vec![OWN]);
        assert_eq!(mind.target(), None, "the held target is dropped");
        assert!(mind.spares(OWN), "its team's hits on it are refused");
        assert!(!mind.spares(FOE), "a foe's hits land");
        mind.step(&ai, &mut at, &alone_with(2 * NOW_MS, &own, &Wall));
        assert_eq!(mind.target(), None, "a spared player is never taken");
        let both = [
            own[0],
            Seen {
                entity: FOE,
                position: east(6.0),
            },
        ];
        mind.step(&ai, &mut at, &alone_with(3 * NOW_MS, &both, &Wall));
        assert_eq!(mind.target(), Some(FOE));
    }

    /// Undying (mob behaviour from recordings): retail standing hostile mobs alerted a median
    /// 1.085 s after a player entered their cone (n=346) and 0.55 s after one came within the
    /// vicinity (n=149); a player who leaves the cone starts again.
    #[test]
    fn a_seen_player_becomes_the_target_after_the_retail_alert_time() {
        const PLAYER: u64 = 7;
        let mut ai = test_ai(&[]);
        ai.rates = RETAIL_AI_RATES;
        let north = |metres: f32| {
            [Seen {
                entity: PLAYER,
                position: Position {
                    y: START.y + metres,
                    ..START
                },
            }]
        };
        let cone = north(IMMEDIATE_VICINITY_M + 1.0);
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        mind.step(&ai, &mut at, &alone_with(0, &cone, &Wall));
        assert_eq!(mind.target(), None, "just seen");
        mind.step(&ai, &mut at, &alone_with(SIGHT_HOLD_MS - 1, &cone, &Wall));
        assert_eq!(mind.target(), None);
        mind.step(&ai, &mut at, &alone_with(SIGHT_HOLD_MS, &cone, &Wall));
        assert_eq!(mind.target(), Some(PLAYER), "after the hold");

        let close = north(IMMEDIATE_VICINITY_M - 1.0);
        let mut near = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        near.step(&ai, &mut at, &alone_with(0, &close, &Wall));
        assert_eq!(near.target(), None);
        near.step(&ai, &mut at, &alone_with(VICINITY_HOLD_MS, &close, &Wall));
        assert_eq!(near.target(), Some(PLAYER), "the vicinity holds shorter");

        let mut gone = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        gone.step(&ai, &mut at, &alone_with(0, &cone, &Wall));
        gone.step(&ai, &mut at, &alone_with(SIGHT_HOLD_MS / 2, &[], &Wall));
        gone.step(&ai, &mut at, &alone_with(SIGHT_HOLD_MS, &cone, &Wall));
        assert_eq!(gone.target(), None, "seen again: the hold starts again");
    }

    /// The guard objective of the spawn's overrides is the engine's `Guard_Objective_Pos` and
    /// the trees' `GuardObjectivePosition`.
    #[test]
    fn a_guard_objective_is_its_engine_key_and_position() {
        const GUARD: [f32; 3] = [3.0, 4.0, 5.0];
        let ai = test_ai(&[]);
        let overrides = SpawnAi {
            guard_objective: Some(GUARD),
            ..SpawnAi::default()
        };
        let guarding = TreeMind::new(&ai, 0, START, 0.0, 1, Some(&overrides)).expect("a tree");
        let view = guarding.state.view(&ai, START, 0, false);
        assert_eq!(
            view.engine_value(EngineKey::GuardObjectivePos),
            Some(Value::Vec3(GUARD))
        );
        assert_eq!(
            view.position(PositionType::GuardObjectivePosition),
            Some(GUARD)
        );
        let plain = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let view = plain.state.view(&ai, START, 0, false);
        assert_eq!(view.engine_value(EngineKey::GuardObjectivePos), None);
        assert_eq!(view.position(PositionType::GuardObjectivePosition), None);
    }

    /// A damage clip written twice in one entry is one hit (retail damned bear
    /// `Attack_Lunge_L_Quad`: two equal clips, one hit).
    #[test]
    fn a_clip_written_twice_is_one_hit() {
        use super::test_support::TEST_ATTACK_TASK;
        let mut data = test_ai_data();
        let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
        let action = data.grids[0].action(task).expect("its action") as usize;
        let windows = &mut data.cage_actions[action].variants[0].windows;
        let damage = windows
            .iter()
            .find(|window| data.names[window.kind as usize] == DAMAGE_CLIP)
            .cloned()
            .expect("a damage clip");
        windows.push(damage);
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let cage = ai.cage_action(action as u32).expect("the attack");
        mind.state.open_windows(&ai, &[], cage, 0, None, false);
        let strikes = mind
            .state
            .windows
            .iter()
            .filter(|window| matches!(window.act, WindowAct::Strike { .. }))
            .count();
        assert_eq!(strikes, 1);
    }

    /// Undying (T390): a damage clip on the root (`JointName` `Xform`) gives its strike the
    /// shape's place there (`OffsetX` right, `OffsetY` ahead; the dryad shaman's
    /// `Shaman_AOE_Combo` `atk2` at (-2.5, 0)); a clip on another joint gives none.
    /// Undying (T390): a box clip on a root joint gives its strike the box's place and half
    /// sizes (the black wolf's `Bite_Combo` on `bind_xform`); a box on another joint reaches
    /// half its larger size from the front of the body.
    /// Undying (T390): a swing strikes the target it started at, though another took the mob's
    /// threat before its damage window.
    #[test]
    fn a_swing_strikes_the_target_it_started_at() {
        use super::test_support::TEST_ATTACK_TASK;
        let data = test_ai_data();
        let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
        let action = data.grids[0].action(task).expect("its action");
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let other = Position {
            x: START.x + 3.0,
            ..START
        };
        mind.state.target = Some(8);
        mind.state.target_at = Some(START);
        mind.state.play(&ai, &[], 1, task, action, None, 0);
        mind.state.target = Some(9);
        mind.state.target_at = Some(other);
        let mut thought = Thought::default();
        mind.state.fire_windows(&ai, 1, 10_000, &mut thought);
        let struck: Vec<u64> = thought.hits.iter().map(|hit| hit.target).collect();
        assert_eq!(struck, vec![8], "the first target");
    }

    #[test]
    fn a_box_clip_on_the_root_names_its_place_and_size() {
        use super::test_support::TEST_ATTACK_TASK;
        let strike = |joint_name: &str| {
            let mut data = test_ai_data();
            let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
            let action = data.grids[0].action(task).expect("its action") as usize;
            let params = [
                (JOINT_PARAM, joint_name),
                (OFFSET_X_PARAM, "0"),
                (OFFSET_Y_PARAM, "1.4"),
                (SHAPE_CAST_PARAM, BOX_CAST),
                (BOX_X_PARAM, "0.60000002"),
                (BOX_Y_PARAM, "0.80000001"),
            ]
            .map(|(name, value)| (data.intern(name), data.intern(value)));
            let radius = data.intern(SHAPE_RADIUS_PARAM);
            let half_height = data.intern(SHAPE_HALF_HEIGHT_PARAM);
            let windows = &mut data.cage_actions[action].variants[0].windows;
            for window in windows
                .iter_mut()
                .filter(|window| data.names[window.kind as usize] == DAMAGE_CLIP)
            {
                window.params.retain(|(known, _)| {
                    *known != radius
                        && *known != half_height
                        && !params.iter().any(|(name, _)| name == known)
                });
                window.params.extend(params);
            }
            let ai = MobAi::new(
                data,
                AiRates::default().without_notice_hold(),
                LookAssets::new(),
            );
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.state.target = Some(8);
            mind.state.target_at = Some(START);
            let cage = ai.cage_action(action as u32).expect("the attack");
            mind.state.open_windows(&ai, &[], cage, 0, None, false);
            let mut thought = Thought::default();
            mind.state.fire_windows(&ai, 1, 10_000, &mut thought);
            thought
                .hits
                .into_iter()
                .map(|hit| {
                    (
                        hit.strike.root_at,
                        hit.strike.root_box,
                        hit.strike.reach.reach_m,
                    )
                })
                .collect::<Vec<_>>()
        };
        let on_root = strike("bind_xform");
        assert_eq!(on_root.len(), 1);
        assert_eq!(on_root[0].0, Some([0.0, 1.4]));
        let [right, ahead] = on_root[0].1.expect("a box");
        assert!((right - 0.3).abs() < 1e-6 && (ahead - 0.4).abs() < 1e-6);
        // Undying (T390): the aim joints sit on the root and look ahead (the Void Gauntlet
        // scream's box 2.5 m ahead on `aim_direction`, the mindthieves' 1 m ahead on
        // `reference_aim`); judged from the front of the body they fell 1 to 2.5 m short.
        for aim in ["aim_direction", "reference_aim"] {
            let on_aim = strike(aim);
            assert_eq!(on_aim[0].0, Some([0.0, 1.4]), "{aim}");
            assert!(on_aim[0].1.is_some(), "{aim}");
        }
        let on_head = strike("head_attach");
        assert_eq!((on_head[0].0, on_head[0].1), (None, None));
        assert!((on_head[0].2 - 0.4).abs() < 1e-6, "half its larger size");
    }

    #[test]
    fn a_damage_clip_on_the_root_names_its_place() {
        use super::test_support::TEST_ATTACK_TASK;
        let strike_place = |joint_name: &str| {
            let mut data = test_ai_data();
            let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
            let action = data.grids[0].action(task).expect("its action") as usize;
            let params = [
                (JOINT_PARAM, joint_name),
                (OFFSET_X_PARAM, "-2.5"),
                (OFFSET_Y_PARAM, "0"),
                (SHAPE_RADIUS_PARAM, "1.75"),
            ]
            .map(|(name, value)| (data.intern(name), data.intern(value)));
            let windows = &mut data.cage_actions[action].variants[0].windows;
            for window in windows
                .iter_mut()
                .filter(|window| data.names[window.kind as usize] == DAMAGE_CLIP)
            {
                window
                    .params
                    .retain(|(known, _)| !params.iter().any(|(name, _)| name == known));
                window.params.extend(params);
            }
            let ai = MobAi::new(
                data,
                AiRates::default().without_notice_hold(),
                LookAssets::new(),
            );
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.state.target = Some(8);
            mind.state.target_at = Some(START);
            let cage = ai.cage_action(action as u32).expect("the attack");
            mind.state.open_windows(&ai, &[], cage, 0, None, false);
            let mut thought = Thought::default();
            mind.state.fire_windows(&ai, 1, 10_000, &mut thought);
            thought
                .hits
                .into_iter()
                .map(|hit| hit.strike.root_at)
                .collect::<Vec<_>>()
        };
        assert_eq!(strike_place(ROOT_JOINT), vec![Some([-2.5, 0.0])]);
        assert_eq!(strike_place("Bip01 R Hand"), vec![None]);
    }

    /// Undying (T147): the projectile slice of a ranged clip added to the test attack with
    /// `params`, fired by an archetype holding `ammo` in its arrow slot and `own` as its weapon
    /// item's projectile.
    fn ranged_slice(
        params: &[(&str, &str)],
        ammo: Option<&str>,
        own: Option<&str>,
    ) -> Option<String> {
        use super::test_support::{TEST_ATTACK_TASK, TEST_MOB_ROW, TEST_RANGED_ATTACK};
        let mut data = test_ai_data();
        let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
        let action = data.grids[0].action(task).expect("its action") as usize;
        let mut clip = ProcWindow {
            kind: data.intern(RANGED_CLIP),
            start_s: 0.1,
            end_s: None,
            params: vec![
                (data.intern(DAMAGE_ROW_PARAM), data.intern(TEST_MOB_ROW)),
                (
                    data.intern(RANGED_ATTACK_PARAM),
                    data.intern(TEST_RANGED_ATTACK),
                ),
            ],
        };
        for (name, value) in params {
            clip.params.push((data.intern(name), data.intern(value)));
        }
        let damage = data.name_id(DAMAGE_CLIP);
        let windows = &mut data.cage_actions[action].variants[0].windows;
        windows.retain(|window| Some(window.kind) != damage);
        windows.push(clip);
        let slot = data.intern(ARROW_SLOT);
        let ammo = ammo.map(|slice| nw_ai::data::ArchetypeAmmo {
            slot,
            projectile: data.intern(slice),
        });
        let own = own.map(|slice| data.intern(slice));
        data.archetypes[0].ammo.extend(ammo);
        data.archetypes[0].weapon_projectile = own;
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        mind.state.target = Some(8);
        mind.state.target_at = Some(START);
        let cage = ai.cage_action(action as u32).expect("the attack");
        mind.state.open_windows(&ai, &[], cage, 0, None, false);
        let mut thought = Thought::default();
        mind.state.fire_windows(&ai, 1, 10_000, &mut thought);
        let [hit] = &thought.hits[..] else {
            panic!("one shot, not {}", thought.hits.len());
        };
        hit.strike.ranged.as_ref().expect("a shot").slice.clone()
    }

    const ARROW_SLOT: &str = "PaperdollSlotTypes::ARROW_AMMO_SLOT";
    const ARROW_SLICE: &str = "slices/items/weapons/ai/arrow_ai.dynamicslice";
    const BALL_SLICE: &str = "slices/items/weapons/ai/risen_vomit_ball.dynamicslice";

    /// Undying (T147): a bowman's clip names no `SliceOverride`, `UseAmmo` true and `AmmoSlot`
    /// `PaperdollSlotTypes::ARROW_AMMO_SLOT`; the shot is the arrow of that slot, so viewers are
    /// sent its entity (before: no slice, so no entity and an unseen arrow). A clip without ammo
    /// fires the weapon item's own projectile (the regurgitator's ball); a `SliceOverride` still
    /// wins; an empty slot fires no entity.
    #[test]
    fn a_ranged_clip_without_a_slice_fires_its_ammo() {
        use super::test_support::TEST_SHOT_SLICE;
        let uses_ammo = [(USE_AMMO_PARAM, PARAM_TRUE), (AMMO_SLOT_PARAM, ARROW_SLOT)];
        assert_eq!(
            ranged_slice(&uses_ammo, Some(ARROW_SLICE), Some(BALL_SLICE)).as_deref(),
            Some(ARROW_SLICE)
        );
        let no_ammo = [(USE_AMMO_PARAM, "false")];
        assert_eq!(
            ranged_slice(&no_ammo, Some(ARROW_SLICE), Some(BALL_SLICE)).as_deref(),
            Some(BALL_SLICE)
        );
        let quick = [
            (USE_AMMO_PARAM, PARAM_TRUE),
            (AMMO_SLOT_PARAM, "PaperdollSlotTypes::QUICK_SLOT_1"),
        ];
        assert_eq!(ranged_slice(&quick, Some(ARROW_SLICE), None), None);
        let overridden = [
            (USE_AMMO_PARAM, PARAM_TRUE),
            (AMMO_SLOT_PARAM, ARROW_SLOT),
            (SLICE_OVERRIDE_PARAM, TEST_SHOT_SLICE),
        ];
        assert_eq!(
            ranged_slice(&overridden, Some(ARROW_SLICE), None).as_deref(),
            Some(TEST_SHOT_SLICE)
        );
    }

    /// Undying (T390): the debug lines of a run, each its fields as ` name=value`.
    #[derive(Default)]
    struct Lines(std::sync::Mutex<Vec<String>>);

    impl tracing::Subscriber for Lines {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Text(String);
            impl tracing::field::Visit for Text {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push_str(&format!(" {}={value:?}", field.name()));
                }
            }
            let mut text = Text(String::new());
            event.record(&mut text);
            if let Ok(mut lines) = self.0.lock() {
                lines.push(text.0);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The debug lines that `run` writes.
    fn lines_of(run: impl FnOnce()) -> Vec<String> {
        let lines = std::sync::Arc::new(Lines::default());
        tracing::subscriber::with_default(std::sync::Arc::clone(&lines), run);
        lines.0.lock().map(|held| held.clone()).unwrap_or_default()
    }

    /// Undying (T390): planted run 1203-043359: mob 599 swung `Attack_R` at bot 4302 after its
    /// target changed, and no decision line named the new target (the same node played again
    /// wrote none), so the swing looked like a switch without a decision. The same node at a new
    /// target is a decision line; the same node at the same target is not.
    #[test]
    fn the_same_attack_at_a_new_target_is_a_decision_line() {
        use super::test_support::TEST_ATTACK_TASK;
        let ai = MobAi::new(
            test_ai_data(),
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let task = ai
            .data()
            .name_id(TEST_ATTACK_TASK)
            .expect("the attack task");
        let node = 1;
        let decisions = |mind: &mut TreeMind, target: u64| {
            mind.state.target = Some(target);
            lines_of(|| mind.log_decision(&ai, 7, START, node, task))
                .into_iter()
                .filter(|line| line.contains("mob decision"))
                .count()
        };
        assert_eq!(decisions(&mut mind, 8), 1);
        assert_eq!(decisions(&mut mind, 8), 0, "the same decision");
        assert_eq!(decisions(&mut mind, 9), 1, "a new target");
    }

    /// Undying (T390): the strikes of the test attack after its damage clip is written as
    /// `shapes` clips of `DamageKey` `atk1` at its start with other shape radii, a second hit
    /// `atk2` one second later, and a clip on the mob itself; each strike with its hit number.
    fn keyed_strikes() -> Vec<(String, Option<u32>)> {
        use super::test_support::TEST_ATTACK_TASK;
        let mut data = test_ai_data();
        let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
        let action = data.grids[0].action(task).expect("its action") as usize;
        let key = data.intern(DAMAGE_KEY_PARAM);
        let damage_self = data.intern(DAMAGE_SELF_PARAM);
        let row = data.intern(DAMAGE_ROW_PARAM);
        let radius = data.intern(SHAPE_RADIUS_PARAM);
        let [atk1, atk2, yes] = ["atk1", "atk2", PARAM_TRUE].map(|text| data.intern(text));
        let rows =
            ["Slash_L", "Slash_L_Wide", "Slash_L_Late", "Self_Hit"].map(|text| data.intern(text));
        let radii = ["0.45", "0.8", "0.45", "3"].map(|text| data.intern(text));
        let windows = &mut data.cage_actions[action].variants[0].windows;
        let first = windows
            .iter()
            .position(|window| data.names[window.kind as usize] == DAMAGE_CLIP)
            .expect("a damage clip");
        let clip = windows.remove(first);
        let with = |name: NameId, value: NameId, clip: &mut ProcWindow| {
            clip.params.retain(|(known, _)| *known != name);
            clip.params.push((name, value));
        };
        for (index, (hit_key, later)) in [(atk1, false), (atk1, false), (atk2, true), (atk1, false)]
            .into_iter()
            .enumerate()
        {
            let mut shape = clip.clone();
            with(key, hit_key, &mut shape);
            with(row, rows[index], &mut shape);
            with(radius, radii[index], &mut shape);
            if later {
                shape.start_s += 1.0;
                shape.end_s = shape.end_s.map(|end| end + 1.0);
            }
            if index == 3 {
                with(damage_self, yes, &mut shape);
            }
            windows.push(shape);
        }
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        mind.state.target = Some(8);
        mind.state.target_at = Some(START);
        let cage = ai.cage_action(action as u32).expect("the attack");
        mind.state.open_windows(&ai, &[], cage, 0, None, false);
        let mut thought = Thought::default();
        mind.state.fire_windows(&ai, 1, 10_000, &mut thought);
        thought
            .hits
            .into_iter()
            .map(|hit| (hit.strike.row, hit.strike.one_hit))
            .collect()
    }

    /// Undying (T390): `Attack_Slash_Left` (the fire naga's, the medusa's) writes its one hit
    /// `atk1` at 0.625 s as several capsules on two joints; each struck the target (build 0012:
    /// 27 mob landings of two to three hits in one tick). The shapes of one key and start are
    /// one hit; a key that comes again later, a two-hit combo, is a second hit; a clip on the
    /// mob itself strikes no target.
    #[test]
    fn the_shapes_of_one_damage_key_and_start_are_one_hit() {
        let strikes = keyed_strikes();
        let rows: Vec<&str> = strikes.iter().map(|(row, _)| row.as_str()).collect();
        assert_eq!(
            rows,
            ["Slash_L", "Slash_L_Wide", "Slash_L_Late"],
            "no self hit"
        );
        let hits: Vec<u32> = strikes
            .iter()
            .map(|(_, hit)| hit.expect("a keyed hit"))
            .collect();
        assert_eq!(hits[0], hits[1], "the shapes of atk1 at its start: one hit");
        assert_ne!(hits[0], hits[2], "atk2 a second later: a hit of its own");
    }

    /// Undying (mob behaviour 4): a mob with two weapons strikes with the weapon database's
    /// `Offhand` entry beside its main one (Observed: the retail ancient guardian's
    /// `Attack_DualSickle_DoubleSlash_L` hit 21 of 81 times twice, 150 ms apart; main `atkL` at
    /// 0.367 s, off-hand `atkR` at 0.533 s). A mob without the off-hand entry strikes once.
    #[test]
    fn a_mob_with_two_weapons_strikes_with_its_offhand_entry_too() {
        use super::test_support::TEST_ATTACK_TASK;
        const OFFHAND_LATER_S: f32 = 0.167;
        let strikes = |offhand: bool| {
            let mut data = test_ai_data();
            let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
            let action = data.grids[0].action(task).expect("its action") as usize;
            let row = data.intern(DAMAGE_ROW_PARAM);
            let [main_row, off_row, off_tag] =
                ["Slash_Main", "Slash_Off", OFFHAND_TAG].map(|text| data.intern(text));
            let cage = &mut data.cage_actions[action];
            let mut weapon = cage.variants[0].clone();
            let body = &mut cage.variants[0].windows;
            let first = body
                .iter()
                .position(|window| data.names[window.kind as usize] == DAMAGE_CLIP)
                .expect("a damage clip");
            let clip = body.remove(first);
            let with_row = |value: NameId, later_s: f32| {
                let mut clip = clip.clone();
                clip.params.retain(|(known, _)| *known != row);
                clip.params.push((row, value));
                clip.start_s += later_s;
                clip.end_s = clip.end_s.map(|end| end + later_s);
                clip
            };
            weapon.windows = vec![with_row(main_row, 0.0)];
            let mut off = weapon.clone();
            off.tags.push(off_tag);
            off.windows = vec![with_row(off_row, OFFHAND_LATER_S)];
            cage.weapon_variants.push(weapon);
            if offhand {
                cage.weapon_variants.push(off);
            }
            let ai = MobAi::new(
                data,
                AiRates::default().without_notice_hold(),
                LookAssets::new(),
            );
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.state.target = Some(8);
            mind.state.target_at = Some(START);
            let cage = ai.cage_action(action as u32).expect("the attack");
            mind.state.open_windows(&ai, &[], cage, 0, None, false);
            let mut thought = Thought::default();
            mind.state.fire_windows(&ai, 1, 10_000, &mut thought);
            thought
                .hits
                .into_iter()
                .map(|hit| hit.strike.row)
                .collect::<Vec<String>>()
        };
        assert_eq!(strikes(true), ["Slash_Main", "Slash_Off"]);
        assert_eq!(strikes(false), ["Slash_Main"], "one weapon");
    }

    /// Undying (T390): the test attack's action played by a move, its damage clip with no end
    /// (a charge: it waits for the arrival), and a mind with a target.
    fn charging_mind(open_end: bool) -> (MobAi, TreeMind, NameId) {
        use super::test_support::TEST_ATTACK_TASK;
        let mut data = test_ai_data();
        let task = data.name_id(TEST_ATTACK_TASK).expect("the attack task");
        let action = data.grids[0].action(task).expect("its action") as usize;
        if open_end {
            for window in &mut data.cage_actions[action].variants[0].windows {
                if data.names[window.kind as usize] == DAMAGE_CLIP {
                    window.end_s = None;
                }
            }
        }
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        mind.state.target = Some(8);
        mind.state.target_at = Some(START);
        (ai, mind, task)
    }

    /// The hits mind `mind` lands from `from_ms` to `to_ms`, a tick at a time.
    fn hits_through(ai: &MobAi, mind: &mut TreeMind, from_ms: u64, to_ms: u64) -> usize {
        let mut thought = Thought::default();
        let mut now = from_ms;
        while now <= to_ms {
            mind.state.fire_windows(ai, 1, now, &mut thought);
            now += 33;
        }
        thought.hits.len()
    }

    /// Undying (T390): live 2026-12-03 06:47:34.564, build 0012: one mob struck a bot six
    /// times in one tick. A charge started again before it arrived must strike once at the
    /// arrival, not once for each start.
    #[test]
    fn a_charge_started_again_strikes_once_at_its_arrival() {
        let (ai, mut mind, task) = charging_mind(true);
        for start_ms in [0, 400, 800] {
            mind.state
                .start_move_action(&ai, &[], Slot::default(), task, start_ms);
        }
        assert_eq!(
            hits_through(&ai, &mut mind, 800, 1_500),
            0,
            "no hit before it arrives"
        );
        mind.state.contact(1_500);
        assert_eq!(hits_through(&ai, &mut mind, 1_500, 5_000), 1);
    }

    /// Undying (T390): one action a mob plays damages its target at most once per damage
    /// window: a move that plays it again ends the run before, whose window has not come.
    #[test]
    fn an_action_damages_its_target_once_per_damage_window() {
        let (ai, mut mind, task) = charging_mind(false);
        mind.state
            .start_move_action(&ai, &[], Slot::default(), task, 0);
        mind.state
            .start_move_action(&ai, &[], Slot::default(), task, 10);
        assert_eq!(hits_through(&ai, &mut mind, 0, 5_000), 1);
        // Played once and let run, its one window strikes once over all its ticks.
        let (ai, mut mind, task) = charging_mind(false);
        mind.state
            .start_move_action(&ai, &[], Slot::default(), task, 0);
        assert_eq!(hits_through(&ai, &mut mind, 0, 5_000), 1);
    }

    /// A move to where the mob stands is done at once and shows no move (live 2026-11-12: a
    /// pistoleer walked in place on its waypoint).
    #[test]
    fn a_move_to_where_the_mob_stands_shows_no_move() {
        const WALK_TASK: &str = "Walk_Task";
        const WAIT_TASK: &str = "Wait_Task";
        let mut build = nw_ai::build::Build::default();
        let walk = build.navigation_to(WALK_TASK, None, PositionType::SpawnPosition);
        let wait = build.idle(WAIT_TASK);
        let root = build.sequence(&[walk, wait]);
        let data = build.finish(root);
        let action_of = |task: &str| {
            data.grids[0]
                .action(data.name_id(task).expect("task"))
                .expect("action")
        };
        let (walk_action, wait_action) = (action_of(WALK_TASK), action_of(WAIT_TASK));
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let ground = FlatGround(GROUND_Z);
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        mind.step(&ai, &mut at, &alone_with(0, &[], &ground));
        assert!(mind.state.motion.is_none(), "no move");
        assert_ne!(
            mind.state.shown.map(|shown| shown.action),
            Some(walk_action)
        );
        // The tree learns of the arrival at its next tick.
        mind.step(
            &ai,
            &mut at,
            &alone_with(RETAIL_AI_RATES.idle_interval_ms, &[], &ground),
        );
        assert_eq!(
            mind.state.shown.map(|shown| shown.action),
            Some(wait_action)
        );
        assert_eq!(at, START);
    }

    /// A run to a point that the node picks around the target goes where the target goes
    /// (live 2026-11-23: a skeleton ran to the player's place of 3 s before and hit the air).
    #[test]
    fn a_run_to_a_point_around_the_target_follows_the_target() {
        use super::test_support::TEST_SIGHT_M;
        const RUN_TASK: &str = "Move_Combat_CAGE_Task";
        const STEP_MS: u64 = 33;
        const NODE_MAX_SPEED: f32 = 5.0;
        const NODE_MIN_SPEED: f32 = 2.0;
        const NODE_ACCELERATION: f32 = 2.0;
        const NODE_ARRIVAL_M: f32 = 0.25;
        const NODE_REPATH_M: f32 = 0.15;
        const NODE_TURN_RATE_DEG: f32 = 720.0;
        const PLAYER_M: f32 = 8.0;
        const PLAYER_MOVED_M: f32 = 5.0;
        let mut build = nw_ai::build::Build::default();
        let run = build.navigation_to(RUN_TASK, None, PositionType::Target);
        let fight = build.gate("Has_Target", nw_ai::value::CompareOp::Equal, 1.0, run);
        let stand = build.idle("Idle_Task");
        let root = build.selector(&[fight, stand]);
        let mut data = build.finish(root);
        if let NodeKind::Navigation(nav) = &mut data.nodes[run as usize].kind {
            let literal = |value: f32| Param::literal(Value::Float(value));
            nav.motion.max_speed = literal(NODE_MAX_SPEED);
            nav.motion.min_speed = literal(NODE_MIN_SPEED);
            nav.motion.linear_acceleration = literal(NODE_ACCELERATION);
            nav.motion.linear_deceleration = literal(NODE_ACCELERATION);
            nav.motion.arrival_threshold = literal(NODE_ARRIVAL_M);
            nav.motion.target_repath_distance = literal(NODE_REPATH_M);
            nav.turn_rate = literal(NODE_TURN_RATE_DEG);
        }
        data.archetypes[0].ambient_vision = Some(nw_ai::data::Vision {
            angle_deg: 360.0,
            distance_m: TEST_SIGHT_M,
        });
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let ground = FlatGround(GROUND_Z);
        let player = |position| {
            [Seen {
                entity: 7,
                position,
            }]
        };
        let first = east(PLAYER_M);
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        mind.step(&ai, &mut at, &alone_with(0, &player(first), &ground));
        let goal = mind.state.motion_goal().expect("it runs");
        assert!(goal.horizontal_distance(first) < NODE_ARRIVAL_M, "{goal:?}");
        let moved = Position {
            y: first.y + PLAYER_MOVED_M,
            ..first
        };
        mind.step(&ai, &mut at, &alone_with(STEP_MS, &player(moved), &ground));
        let goal = mind.state.motion_goal().expect("it still runs");
        assert!(
            goal.horizontal_distance(moved) < NODE_ARRIVAL_M,
            "the point goes with the target: {goal:?}"
        );
    }

    /// Undying (mob behaviour 5): a run whose arrival lies inside the target's body ends where
    /// the capsules touch, and the run has arrived (harness 2026-12-04: the crawler's lunge, a
    /// run at 13 m/s with a 0.5 m arrival, ended 0.41 m from a still player; retail's came no
    /// nearer than p10 0.91 m).
    #[test]
    fn a_run_into_its_target_stops_at_the_target_body() {
        use super::test_support::TEST_SIGHT_M;
        const RUN_TASK: &str = "Move_Combat_CAGE_Task";
        const STAND_TASK: &str = "Stand_Task";
        const STEP_MS: u64 = 33;
        const NODE_SPEED: f32 = 13.0;
        const NODE_ARRIVAL_M: f32 = 0.25;
        const PLAYER_M: f32 = 4.0;
        let mut build = nw_ai::build::Build::default();
        let run = build.navigation_to(RUN_TASK, None, PositionType::Target);
        let stand = build.idle(STAND_TASK);
        let chase = build.sequence(&[run, stand]);
        let fight = build.gate("Has_Target", nw_ai::value::CompareOp::Equal, 1.0, chase);
        let idle = build.idle("Idle_Task");
        let root = build.selector(&[fight, idle]);
        let mut data = build.finish(root);
        if let NodeKind::Navigation(nav) = &mut data.nodes[run as usize].kind {
            let literal = |value: f32| Param::literal(Value::Float(value));
            nav.motion.max_speed = literal(NODE_SPEED);
            nav.motion.min_speed = literal(NODE_SPEED);
            nav.motion.arrival_threshold = literal(NODE_ARRIVAL_M);
        }
        data.archetypes[0].ambient_vision = Some(nw_ai::data::Vision {
            angle_deg: 360.0,
            distance_m: TEST_SIGHT_M,
        });
        let stand_action = data.grids[0]
            .action(data.name_id(STAND_TASK).expect("task"))
            .expect("action");
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let ground = FlatGround(GROUND_Z);
        let player = east(PLAYER_M);
        let seen = [Seen {
            entity: 7,
            position: player,
        }];
        let contact = DEFAULT_COLLIDER_M + PLAYER_RADIUS_M;
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        let mut nearest = f32::MAX;
        for now_ms in (0..3_000).step_by(STEP_MS as usize) {
            mind.step(&ai, &mut at, &alone_with(now_ms, &seen, &ground));
            nearest = nearest.min(at.horizontal_distance(player));
        }
        assert!(nearest >= contact - 1e-3, "never inside it: {nearest}");
        assert!(nearest < contact + 0.1, "it got to it: {nearest}");
        assert_eq!(
            mind.state.shown.map(|shown| shown.action),
            Some(stand_action),
            "the run arrived"
        );
    }

    #[test]
    fn a_step_into_the_target_body_stops_at_contact() {
        let target = east(2.0);
        let contact = 0.9;
        // Through the target: it stops on its own side.
        let held = held_by_body(START, east(3.0), target, contact).expect("held");
        assert!((held.x - (target.x - contact)).abs() < 1e-4, "{held:?}");
        // Short of contact, or away from the target: not held.
        assert_eq!(held_by_body(START, east(1.0), target, contact), None);
        assert_eq!(held_by_body(east(1.5), START, target, contact), None);
        // Already inside: it goes no further in.
        let held = held_by_body(east(1.5), east(1.8), target, contact).expect("held");
        assert!((held.horizontal_distance(target) - 0.5).abs() < 1e-4, "{held:?}");
    }

    /// A `Flee` navigation to the target runs straight away from it until the target lies
    /// beyond the mob's ambient vision (the prey trees' `FleeFromTarget`: the node's own speeds
    /// 5 and 2 m/s, no slice config of that kind; retail turkeys, MSQ13-lv56 ledger).
    #[test]
    fn a_fleeing_mob_runs_from_its_target_past_its_sight() {
        use super::test_support::TEST_SIGHT_M;
        const FLEE_TASK: &str = "Move_Combat_CAGE_Task";
        const STEP_MS: u64 = 33;
        const UNTIL_MS: u64 = 20_000;
        const NODE_MAX_SPEED: f32 = 5.0;
        const NODE_MIN_SPEED: f32 = 2.0;
        const NODE_ACCELERATION: f32 = 2.0;
        const NODE_ARRIVAL_M: f32 = 0.2;
        const NODE_TURN_RATE_DEG: f32 = 720.0;
        const PLAYER_M: f32 = 5.0;
        let mut build = nw_ai::build::Build::default();
        let flee = build.navigation(FLEE_TASK, Some(FLEE_CONFIG));
        let fight = build.gate("Has_Target", nw_ai::value::CompareOp::Equal, 1.0, flee);
        let stand = build.idle("Idle_Task");
        let root = build.selector(&[fight, stand]);
        let mut data = build.finish(root);
        if let NodeKind::Navigation(nav) = &mut data.nodes[flee as usize].kind {
            let literal = |value: f32| Param::literal(Value::Float(value));
            nav.motion.max_speed = literal(NODE_MAX_SPEED);
            nav.motion.min_speed = literal(NODE_MIN_SPEED);
            nav.motion.linear_acceleration = literal(NODE_ACCELERATION);
            nav.motion.linear_deceleration = literal(NODE_ACCELERATION);
            nav.motion.arrival_threshold = literal(NODE_ARRIVAL_M);
            nav.turn_rate = literal(NODE_TURN_RATE_DEG);
        }
        data.archetypes[0].ambient_vision = Some(nw_ai::data::Vision {
            angle_deg: 360.0,
            distance_m: TEST_SIGHT_M,
        });
        let ai = MobAi::new(
            data,
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let ground = FlatGround(GROUND_Z);
        let player = east(PLAYER_M);
        let seen = [Seen {
            entity: 7,
            position: player,
        }];
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        let mut fled = false;
        for now_ms in (0..UNTIL_MS).step_by(STEP_MS as usize) {
            let before = at;
            mind.step(&ai, &mut at, &alone_with(now_ms, &seen, &ground));
            // It keeps its target (the chase rule of `perceive`), so its tree runs the flight
            // again: the flight has ended when a step no longer moves it.
            if now_ms > 0 && at == before {
                fled = true;
                break;
            }
        }
        assert!(fled, "the flight ends");
        assert!(at.horizontal_distance(player) >= TEST_SIGHT_M, "{at:?}");
        assert!(
            at.x < START.x && (at.y - START.y).abs() < 1.0,
            "straight away: {at:?}"
        );
    }

    /// Undying (mob behaviour from recordings): prey notice sooner than hostile mobs. Retail
    /// prey alerted a median 0.65 s after a player entered their cone (n=274), hostile mobs
    /// 1.085 s (n=346).
    #[test]
    fn prey_take_a_seen_player_after_the_retail_prey_alert_time() {
        const PLAYER: u64 = 7;
        let mut build = nw_ai::build::Build::default();
        let flee = build.navigation("Move_Combat_CAGE_Task", Some(FLEE_CONFIG));
        let fight = build.gate("Has_Target", nw_ai::value::CompareOp::Equal, 1.0, flee);
        let stand = build.idle("Idle_Task");
        let root = build.selector(&[fight, stand]);
        let mut data = build.finish(root);
        data.archetypes[0].ambient_vision = Some(nw_ai::data::Vision {
            angle_deg: 360.0,
            distance_m: super::test_support::TEST_SIGHT_M,
        });
        let ai = MobAi::new(data, RETAIL_AI_RATES, LookAssets::new());
        assert_eq!(
            ai.notice_holds(0),
            (PREY_SIGHT_HOLD_MS, PREY_VICINITY_HOLD_MS)
        );
        let seen = [Seen {
            entity: PLAYER,
            position: east(IMMEDIATE_VICINITY_M + 1.0),
        }];
        let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let mut at = START;
        mind.step(&ai, &mut at, &alone_with(0, &seen, &Wall));
        mind.step(
            &ai,
            &mut at,
            &alone_with(PREY_SIGHT_HOLD_MS - 1, &seen, &Wall),
        );
        assert_eq!(mind.target(), None);
        mind.step(&ai, &mut at, &alone_with(PREY_SIGHT_HOLD_MS, &seen, &Wall));
        assert_eq!(mind.target(), Some(PLAYER));
        assert!(PREY_SIGHT_HOLD_MS < SIGHT_HOLD_MS);
    }

    /// The test data without a chase distance: no `CombatLeashDistance` in the slice config and
    /// none beside the key in the leash condition of its tree.
    fn data_without_a_chase_distance() -> AiData {
        let mut data = test_ai_data();
        let leash = data.key(COMBAT_LEASH_KEY).expect("the leash key");
        data.archetypes[0].config.retain(|(key, _)| *key != leash);
        for node in &mut data.nodes {
            if let NodeKind::DistanceCondition { gates, .. } = &mut node.kind {
                for condition in &mut gates.entry.conditions {
                    if condition.right.key == Some(leash) {
                        condition.right.value = None;
                    }
                }
            }
        }
        data
    }

    /// Where the data gives no chase distance, a normal mob chases 50 yards and a named one 75
    /// yards (player's design choice 2026-11-12); the data's own value goes first.
    #[test]
    fn a_mob_without_a_chase_distance_in_its_data_takes_the_fallback_of_its_kind() {
        const NAMED_TYPE_ROW: &str = "Named_Solo+";
        const BOSS_TYPE_ROW: &str = "DungeonBoss";
        let with_data = MobAi::new(
            test_ai_data(),
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        assert_eq!(with_data.chase_fallback(0, None), None, "its slice's leash");
        let ai = MobAi::new(
            data_without_a_chase_distance(),
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        assert_eq!(ai.chase_fallback(0, Some("Solo")), Some(NORMAL_CHASE_M));
        assert_eq!(
            ai.chase_fallback(0, Some(NAMED_TYPE_ROW)),
            Some(NAMED_CHASE_M)
        );
        assert_eq!(
            ai.chase_fallback(0, Some(BOSS_TYPE_ROW)),
            Some(ELITE_CHASE_M)
        );
        assert_eq!(ai.chase_fallback(0, None), Some(NORMAL_CHASE_M));
    }

    /// A normal mob keeps chasing a player 40 m from its spawn and a named one at 60 m, when no
    /// data value exists; past the fallback they walk home.
    #[test]
    fn a_mob_chases_its_fallback_distance_from_its_spawn() {
        const STEP_MS: u64 = 33;
        const STEPS: u64 = 10;
        const PLAYER_AHEAD_M: f32 = 2.0;
        let ai = MobAi::new(
            data_without_a_chase_distance(),
            AiRates::default().without_notice_hold(),
            LookAssets::new(),
        );
        let ground = FlatGround(GROUND_Z);
        let goes_home = |chase_m: f32, out_m: f32| {
            let mut mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
            mind.set_chase_fallback(chase_m);
            let mut at = east(out_m);
            let seen = [Seen {
                entity: 7,
                position: east(out_m + PLAYER_AHEAD_M),
            }];
            (0..STEPS).any(|step| {
                mind.step(&ai, &mut at, &alone_with(step * STEP_MS, &seen, &ground));
                mind.returning(&ai)
            })
        };
        assert!(!goes_home(NORMAL_CHASE_M, 40.0), "a normal mob at 40 m");
        assert!(
            goes_home(NORMAL_CHASE_M, 50.0),
            "a normal mob past 50 yards"
        );
        assert!(!goes_home(NAMED_CHASE_M, 60.0), "a named mob at 60 m");
        assert!(goes_home(NAMED_CHASE_M, 70.0), "a named mob past 75 yards");
    }

    /// A strafe field the node leaves unset comes from the slice's strafe config by its CRC (the
    /// undead pistoleer's `m_lateralMovementFrequencyMin` 1 and `Max` 3).
    #[test]
    fn a_strafe_takes_its_lateral_frequency_from_the_slice_config() {
        const LATERAL_MIN_S: f64 = 1.0;
        let kind = name_in(&mut test_ai_data(), "Strafe");
        let config = NavConfig {
            action_params: vec![(
                nw_formats::objectstream::lowercase_crc32(LATERAL_MIN_FIELD),
                Value::Float(LATERAL_MIN_S as f32),
            )],
            ..nw_ai::build::run_config(kind)
        };
        assert_eq!(
            strafe_config_number(Some(&config), LATERAL_MIN_FIELD),
            Some(LATERAL_MIN_S)
        );
        assert_eq!(strafe_config_number(Some(&config), LATERAL_MAX_FIELD), None);
        assert_eq!(strafe_config_number(None, LATERAL_MIN_FIELD), None);
    }

    /// A pick that checks no path takes a floor point behind a wall; one that checks the path
    /// to its anchor (the mob) does not (`CheckPathToAnchor`; the beach sword sailor's
    /// `ResetToWaypoint` checks none).
    #[test]
    fn a_pick_checks_the_path_only_when_its_node_asks() {
        const BEHIND_WALL_M: f32 = 5.0;
        let ai = test_ai(&[]);
        let mind = TreeMind::new(&ai, 0, east(BEHIND_WALL_M), 0.0, 1, None).expect("a tree");
        let params = SelectPositionParams {
            origin: PositionType::SpawnPosition,
            anchor: PositionType::Own,
            ..test_support::exact_pick()
        };
        let mut view = mind.state.view(&ai, START, 0, false);
        view.ground = Some(&Wall);
        assert_eq!(
            view.select_position(&params, &NoBoard).map(position_of),
            Some(east(BEHIND_WALL_M)),
            "no path check"
        );
        let checked = SelectPositionParams {
            check_path_to_anchor: true,
            ..params
        };
        assert_eq!(
            view.select_position(&checked, &NoBoard),
            None,
            "through the wall"
        );
    }

    /// Ground without height data anywhere.
    struct NoHeights;

    impl Ground for NoHeights {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            None
        }
    }

    /// A pick that checks no path takes its point at the point's own height where the level has
    /// no height data, as the floor line keeps a body's height there (sim test 2026-11-12: the
    /// walk home to the spawn failed at once and the mob stood past its leash).
    #[test]
    fn a_pick_without_a_path_check_keeps_its_height_where_the_level_has_none() {
        const OUT_M: f32 = 55.0;
        let ai = test_ai(&[]);
        let mind = TreeMind::new(&ai, 0, START, 0.0, 1, None).expect("a tree");
        let params = SelectPositionParams {
            origin: PositionType::SpawnPosition,
            anchor: PositionType::Own,
            ..test_support::exact_pick()
        };
        let mut view = mind.state.view(&ai, east(OUT_M), 0, false);
        view.ground = Some(&NoHeights);
        assert_eq!(
            view.select_position(&params, &NoBoard).map(position_of),
            Some(START)
        );
    }

    /// Undying (t-08): flat floors, one at `high_z` west of x 5 and one at `low_z` east of it,
    /// whose floor asks are counted.
    struct Shelf {
        high_z: f32,
        low_z: f32,
        asks: std::cell::Cell<usize>,
    }

    impl Ground for Shelf {
        fn height_at(&self, x: f32, _: f32) -> Option<f32> {
            Some(if x < 5.0 { self.high_z } else { self.low_z })
        }

        fn floor_at(&self, x: f32, y: f32, _: f32) -> Option<f32> {
            self.asks.set(self.asks.get() + 1);
            self.height_at(x, y)
        }
    }

    /// Undying (t-08): a line still stops at a drop higher than a mob steps down and still
    /// takes a lower one, and asks the floor under a step's start only at a drop.
    #[test]
    fn a_line_asks_the_floor_under_a_step_only_at_a_drop() {
        let shelf = |high_z: f32, low_z: f32| Shelf {
            high_z,
            low_z,
            asks: std::cell::Cell::new(0),
        };
        let from = |z: f32| Position { x: 0.0, y: 0.0, z };
        let to = |z: f32| Position { x: 10.0, y: 0.0, z };
        let cliff = shelf(20.0, 10.0);
        assert_eq!(floor_line(&cliff, from(20.0), to(20.0), None), None, "off a cliff");
        let ledge = shelf(12.0, 10.0);
        let end = floor_line(&ledge, from(12.0), to(12.0), None).expect("down a ledge");
        assert!((end.z - 10.0).abs() < 1e-4, "{end:?}");
        let flat = shelf(10.0, 10.0);
        let end = floor_line(&flat, from(10.0), to(10.0), None).expect("on the flat");
        assert!((end.x - 10.0).abs() < 1e-4 && (end.z - 10.0).abs() < 1e-4, "{end:?}");
        // 20 steps of 0.5 m: the line's start, and a floor ahead and one at the middle per step;
        // the floor under each step's start only when it is not asked lazily.
        let steps = 20;
        let expected = 1 + 2 * steps + if lazy_floor_step() { 0 } else { steps };
        assert_eq!(flat.asks.get(), expected);
    }
}
