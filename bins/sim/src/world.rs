// SPDX-License-Identifier: AGPL-3.0-or-later
//! The world state of `sim` (M4 spec sections 3.1, 7.3; M5 spec sections 3.3, 3.4, 7), in a
//! `bevy_ecs` world, with no I/O: the caller passes times in and sends what a tick returns.
//!
//! Every tick, each player gets replication bundles on channel 1, unreliable, as in the captures:
//! the player's own state first, then the nearest players, mobs and ghosts inside the interest
//! radius, at most [`MAX_BUNDLE_MEMBERS`] members' bytes per bundle. Other players go by priority
//! ([`replica`]): near or fighting ones every tick, far ones less often, each state with its full
//! position, so a lost datagram costs one state. How the retail service removes an entity from a
//! client is Unknown, so a player who leaves the radius is simply not in the next bundles.
//!
//! With a cell table, a tick also starts the handoff of each player that is past the margin into
//! another sim's cells (the player is frozen until the answer), and lists the players near each
//! other sim's cells as ghosts for that sim.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use std::time::Instant;

use bevy_ecs::change_detection::Mut;
use bevy_ecs::component::Component;
use bevy_ecs::entity::Entity;
use bevy_ecs::world::World;
use nw_bus::{
    AccountBalances, Admit, BusId, CarriedItem, CellTable, ConnectionRef, Ghost, GhostName,
    HandoffOffer, ItemPlace, MOB_STATES, MissionTake, MobGhost, PlayerGhost, PlayerInventory,
    PlayerProgression, PlayerQuests, Point, QuestRun, ScriptLogLine, SimSlot, SnapMob, SnapPlayer,
};
use nw_content::player_sequences::DodgeLoad;
use nw_content::recipe_cooldowns::{CooldownCount, RecipeCooldownCounts};
use nw_messages::alc::PLAYER_DATA_BITS_HIGH;
use nw_messages::client_input::{
    CRAFTING_STATION_KIND, GATHER_KIND, LOOT_KIND, LORE_KIND, PLAY_CINEMATIC_VIDEO_KIND,
    REVIVE_PLAYER_KIND, TALK_KIND, TOWN_BOARD_KIND, TRIGGER_KIND, WAR_BOARD_KIND,
    WATER_GATHER_KIND,
};
use nw_messages::entity_ids::IdHolder;
use nw_messages::items::{FIRST_VERSION, FullList};
use nw_messages::paperdoll::slot::{
    CHEST, FEET, HANDS, HEAD, LEGS, OFF_HAND_OPTION_1, OFF_HAND_OPTION_3, QUICK_SLOT_1,
};
use nw_messages::{
    ABILITY_COMPONENT, ATTRIBUTE_COMPONENT, Adopted, BundleGroup, BundleMember, ClientFacetMsg,
    ConsumableCooldown, CooldownChange, CooldownMap, CooldownsState, CurrencyState,
    DisableCollisionMsg, GatheringInterruptedMsg, Hands, HealthChange, InputRecord,
    InteractionEndedMsg, InteractionRequest, InteractionValidatedMsg, LOGIN_CLIENT_CONTEXT,
    LevelSpec, LookDir, LookupRequest, MeleeHitMsg, MemberState, MessageError, PlayerIdentity,
    PlayerLook, PlayerSeenByAiMsg, PlayerStates, ProgressionState, RemoteMoveFlags,
    SelectedAsTargetMsg, ServerMessage, ShownItem, TUTORIAL_LEVEL, TargetMsg, TeleportStep,
    TimeSynchMsg, UnselectedAsTargetMsg, VitalsData, WorldPosition, facet_entity,
    put_looking_through_loadout, put_member,
};
use nw_messages::{SyncExecuteEntitiesMsg, TriggerAddress};
use nw_sim_core::{
    AmongCharacters, CellBounds, CellGrid, CellOwners, Dice, Footing, Ground, GroundCheck, Health,
    Interest, LevelGround, MobState, Motion, MotionState, MoveLimits, MoveRefusal, Position, Seen,
    SpatialGrid, StartBeach, TrackedBody, at_tutorial_exit,
};
use nw_world::collision_index::CollisionIndex;
use thiserror::Error;
use uuid::Uuid;

mod abilities;
mod ability_instances;
mod admin;
mod afflictions;
mod afk;
mod anti_cheat;
mod area_blockers;
mod arena_match;
mod asset_script;
mod attack;
mod barber;
mod boss_phases;
mod boss_plan;
mod boss_scripts;
mod breach_map;
mod camp_raid;
mod camps;
mod capture_the_flag;
mod catacombs;
mod charms;
mod claim_entities;
mod combat_status;
mod company_looks;
mod control_points;
mod conversation;
mod crafting;
pub(crate) mod day_night;
pub mod door_frames;
mod duel;
mod earn;
mod dungeon_entrances;
// Undying: The Depths' level script flow.
mod depths;
mod dungeon_script;
pub mod economy;
mod effect_areas;
mod encounter;
mod encounter_roots;
mod events;
mod expedition_mode;
mod expedition_scripts;
mod facing;
mod faction;
mod faction_board;
mod fall_damage;
mod fishing;
mod game_event_log;
mod game_mode;
mod game_mode_entity;
mod gates;
mod gathering;
mod gear;
mod gm_chat;
// Undying: closed game modes.
mod closed_modes;
mod gm_client;
mod governance;
mod health_floors;
mod hit_effects;
mod forced_motion;
mod hit_reaction;
mod hit_shape;
mod housing_states;
mod influence;
pub(crate) mod instances;
mod invasions;
mod invites;
mod item_calls;
mod kill_rewards;
pub(crate) mod land_claims;
mod layers;
mod map_markers;
mod map_routes;
mod presets;
// Undying: `!stats`.
mod live_stats;
mod shard_invites;
mod level_assets;
mod level_boards;
mod level_doors;
mod level_flow;
mod linked_bosses;
pub mod locked_doors;
mod loot_bag;
mod members;
mod meta_achievements;
mod missions;
mod mob_bodies;
mod mob_shot;
mod mob_timeline;
mod mob_trail;
mod mount;
mod emotes;
mod music;
mod mutations;
mod notifications;
mod outpost_rush;
mod outpost_rush_boss;
mod outpost_rush_doors;
mod outpost_rush_events;
mod outpost_rush_structures;
mod outpost_rush_summons;
mod passives;
mod points;
mod progression;
mod projectile;
mod puzzles;
mod quest_objects;
mod quest_tracker;
mod quest_walk;
mod queue;
mod quick_course;
mod raids;
#[cfg(all(test, feature = "local-data"))]
mod loop_measure;
// Undying (move1): a retail player's movement as others see it, retail against ours.
#[cfg(all(test, feature = "local-data"))]
mod move_replay;
// Undying (move1, T374): players back from a match see each other move.
#[cfg(test)]
mod arrival_view;
mod remote_now;
mod repair;
mod replica;
mod report_proof;
mod rested;
mod revive;
mod rolled_loot;
mod run_plan;
mod salvage;
mod schedule_gate;
mod scripts;
mod seasons;
mod shot_entity;
mod siege_areas;
mod siege_structures;
mod slayer;
mod slots;
pub mod social;
mod social_bus;
mod social_states;
mod soul_trials;
mod spell_areas;
mod staff;
mod stamina;
mod statics;
mod status_effects;
mod storage_search;
pub(crate) mod store_purchase;
mod supply_generators;
mod title_choice;
mod town_projects;
mod town_props;
mod town_stations;
mod trade_plan;
mod tradeskill;
mod trading_post_cards;
pub mod transmog;
mod travel;
mod turrets;
mod walked_floor;
mod wallet;
mod war_fight;
mod wars;
#[cfg(test)]
mod world_event_doors;

use asset_script::Step;
use combat_status::CombatTimer;
use encounter::{BAG_PREFIX, FtueStage, Order, Shove, Tutorial};
pub(crate) use gathering::DepletedNode;
use gathering::{GATHERABLE_ENTITY_BASE, KeptGathers, Nodes, OpenGather};
use gear::{Gear, ItemReason, Stow, unix_ns};
use level_assets::{ASSET_ENTITY_BASE, AssetViews, asset_gde_ref, spell_gde_ref};
use level_flow::{AchievementRules, LevelFlow};
use members::{
    CARD_REFRESH_BUNDLES, EntityKind, MobCard, OwnCard, OwnClock, OwnPlaces, OwnTeleport, OwnTick,
    StateNumber, bundles, card_of, log_mob_group, log_player_card, log_player_state, mob_group,
    own_group, own_state_counter, remote_group,
};
use mob_timeline::{
    Animations, MobFrame, MobPose, MobTimelines, TimelineSlot, TreeEntry, TreePose, animations_of,
};
use quest_tracker::{JournalRecord, QuestTracker, instance_of};
pub use quest_walk::QuestGuide;
pub(crate) use quest_walk::{Outcome, QuestWalk};
use replica::{RemoteCandidate, Replica, ReplicaSource};
use slots::Slots;
use stamina::Stamina;
use statics::{
    GatherCounters, STATIC_ENTITY_BASE, StaticViews, bag_emptied, bag_loot, chest_gather_ended,
    chest_gather_started, facet_of, interactor_target,
};

pub use attack::{
    AttackKeys, Blow, INPUT_RECORD_MS, KeyAttack, KeyFire, record_share, start_attack_motion,
};
pub use capture_the_flag::{FLAG_PICKUP_ASSETS, flag_bases};
pub use gathering::GATHER_REACH_M;
pub use gm_chat::{
    COMPANY_IN_COMPANY, COMPANY_NAME_TAKEN, DONE as GM_DONE, FACTION_UNCHANGED, ForwardedRun,
    GmChat, NOT_ANYWHERE, SHEET_ATTRIBUTES, SHEET_LINE, SHEET_POINTS, SHEET_STORAGE, answer_lines,
    company_made,
};
pub use land_claims::claim_position;
pub use shard_invites::{LayerWork, ShardAsk};
pub use outpost_rush::outpost_places;
pub use war_fight::CAPTURE_RADIUS_M as WAR_CAPTURE_RADIUS_M;

use attack::{PendingMobSwing, PlayerSwing, Vitals};

use crate::combat::{AttackOutcome, AttackRefusal, CombatSettings};
use crate::login::{SessionIds, WorldIds, level_change_messages, login_level_info, login_messages};
use crate::mob_ai::SpawnAi;
use crate::mobs::{Mob, MobAttackIntent, MobChanges, Mobs, VitalsSpawn};
use crate::objectives::{Effect, Event, Facts, ObjectiveRun, TaskProgress};
use crate::player_content::{
    MobLooks, PlayerContent, QuestDef, QuestObjects, TUTORIAL_OBJECTIVE, TUTORIAL_SWORD,
};
use crate::stats::StatEvent;
use nw_content::creature_animations::CreatureAnimations;
use nw_content::ftue_entities::{self, FACET_LEN, FtueLevel};
use nw_content::mob_prefabs::ASSET_ID_LEN;
use nw_content::progression::Progression;
use nw_content::store::EntitlementIndexes;
use nw_messages::FRAG_TAGS_LEN;
use nw_messages::raw_id_of_entity;
use nw_protocol::store_api::StoreTable;

/// The paperdoll slots whose items count toward the equip load: the armor and the off hand (a
/// shield; Inferred, no capture shows its weight counted or not). The main-hand weapons do not
/// count (live 2026-11-17: the Musketeer kit's light armor weighs 100.6 and its rapier and musket
/// 95, the Ranger kit's medium armor 178.4 and its spear and bow 120; both clients dodged as
/// their armor, light and medium, and with the weapons the server played the medium and heavy
/// dodges. The tutorial swordsman's heavy armor alone, 268.5, is slow as retail's dodges were).
const EQUIP_LOAD_SLOTS: [u32; 7] = [
    HEAD,
    CHEST,
    HANDS,
    LEGS,
    FEET,
    OFF_HAND_OPTION_1,
    OFF_HAND_OPTION_3,
];

/// How long a bow's or a gun's camera glides back out to its boom after the aim's release, ms
/// (Observed in the retail tutorial musket aims: from 1 m back to 5 m in about 0.6 s; the
/// 2026-11-18 replay chose 0.7 s).
const AIM_CAMERA_OUT_MS: u64 = 700;

/// Until when (input clock, ms) the camera of a record at `clock_ms` is on or gliding off an aim's
/// boom, after a hold until `until_ms`: from a record that holds the aim (`aiming`) to
/// [`AIM_CAMERA_OUT_MS`] after the last one; `None` once the camera carries the body again.
fn aim_camera_hold(until_ms: Option<u64>, aiming: bool, clock_ms: u64) -> Option<u64> {
    if aiming {
        return Some(clock_ms.saturating_add(AIM_CAMERA_OUT_MS));
    }
    until_ms.filter(|until| clock_ms < *until)
}

/// Whether the camera of `record` is on an aim's own boom: a drawn bow or gun (`weapon_aims`)
/// held at the right-click (the block bit), or in an ability's aim view (`ability_aims`,
/// [`abilities::AbilityRun::aims`]).
fn camera_aims(weapon_aims: bool, record: &InputRecord, ability_aims: bool) -> bool {
    weapon_aims && (record.blocking() || ability_aims)
}

/// How far a player's input clock may fall behind the sim's clock, ms (our choice, near retail's
/// stamp age: in the 2026-11-18 timing study of 398 ledgers retail stamped another player's
/// states 4 to 28 ms before it first sent them).
const MAX_INPUT_CLOCK_LAG_MS: u64 = 100;
/// The share of its lag behind a record's arrival that a player's input clock closes at each
/// record: one part in this many (our choice, Inferred: it closes a lag to a third in about 9
/// records, 0.3 s at 30 Hz, and moves a stamp 1 to 3 ms for the 10 to 20 ms arrival jitter of
/// the live 2026-11-19c records). Without it a clock that fell behind stayed behind: the frame
/// times, in whole ms, of some clients count fewer ms than the server's clock (live 2026-11-19e,
/// player 185: its stamps fell from 13 to 70 ms before its states went out over 20:39:23 to
/// 20:39:27 UTC, about 14 ms a second, then stayed 65 to 115 ms before them on the
/// [`MAX_INPUT_CLOCK_LAG_MS`] floor; 19c player 184 the same from 17:36:26; Inferred cause: a
/// 1/30 s frame time rounds to 33 ms, 1 % short, and the client's frame times may run slow).
/// The viewer's client saw stamp ages of -136/-107/-13 ms, p10/50/90, where retail's were
/// -36/-23/-12 ms, and set its delay for the player to 154 ms at the median, retail 71 ms.
const INPUT_CLOCK_CATCH_UP_RECORDS: u64 = 8;
/// Milliseconds per second, for the input clock.
const INPUT_CLOCK_MS_PER_S: f32 = 1_000.0;

/// The client's time of its next input record on the sim's clock: the time of the record before
/// (`clock`) plus the record's frame time (`frame_s`) and a share of its lag behind `now_ms`
/// ([`INPUT_CLOCK_CATCH_UP_RECORDS`]), at most `now_ms` and at least [`MAX_INPUT_CLOCK_LAG_MS`]
/// before it; `now_ms` for the first record. Retail stamps a player's states by its client's
/// frame times (Observed, 2026-11-18 timing study: exactly 33.3 or 50.0 ms per state number);
/// ours stamped the server time each record came at, and when a controller's records came in
/// bursts its states carried stamps up to 1,132 ms old, then jumped (live 2026-11-18: other
/// players saw it late and jerky).
fn input_clock_after(clock: Option<u64>, frame_s: f32, now_ms: u64) -> u64 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a frame time of a fraction of a second"
    )]
    let frame_ms = (frame_s.max(0.0) * INPUT_CLOCK_MS_PER_S).round() as u64;
    clock.map_or(now_ms, |clock| {
        let stepped = clock + frame_ms;
        let catch_up = now_ms.saturating_sub(stepped) / INPUT_CLOCK_CATCH_UP_RECORDS;
        (stepped + catch_up)
            .min(now_ms)
            .max(now_ms.saturating_sub(MAX_INPUT_CLOCK_LAG_MS))
    })
}

/// Carrier channel of the login messages and the time messages.
pub const MESSAGE_CHANNEL: u8 = 0;
/// Carrier channel of the replication bundles.
pub const REPLICATION_CHANNEL: u8 = 1;

/// First replication-bundle sequence of a fresh login. The real client drops a bundle whose
/// sequence is not greater than its `m_lastUnreliableReplicationSeq`, which is already 1 right
/// after `LevelInfoChanged`, so a login that started its sequence at 0 had its first bundles
/// rejected and never spawned. A fresh login starts above that mark; a handed-off player keeps
/// its own running sequence (see [`SimWorld::take`]).
const FIRST_LOGIN_BUNDLE_SEQUENCE: u64 = 2;

/// Thousandths per unit of a saved mana or stamina ([`nw_bus::VitalsAtSave`]).
const VITALS_MILLI_PER_UNIT: f32 = 1_000.0;

/// `value` (mana or stamina, at least 0 and at most some hundreds) in thousandths.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "mana and stamina are at least 0 and at most some hundreds"
)]
fn to_milli(value: f32) -> u32 {
    (value.max(0.0) * VITALS_MILLI_PER_UNIT).round() as u32
}

/// A saved mana or stamina in thousandths, as its value.
#[allow(
    clippy::cast_precision_loss,
    reason = "mana and stamina are at most some hundreds"
)]
fn from_milli(milli: u32) -> f32 {
    milli as f32 / VITALS_MILLI_PER_UNIT
}

/// Wait after a fresh login before the one-time own spawn card goes out. The card is sent once
/// before the client spawns (see [`Neighbourhood`]); a card sent on the login tick reaches the
/// client before it has applied `LevelInfoChanged` (channel 0), so the client drops it as a
/// bundle "for a previous ClientContext", never loads the level, and never moves to spawn.
pub(crate) const OWN_CARD_DELAY_MS: u64 = 1_000;
/// Time between two own states that clear the input throttle while the client has not reported
/// it off (998 `00`). The bundles go unreliable: a lost clear left the client's input at the
/// throttled 20 Hz for the rest of its stay, and its holds (heavy attacks) took 1.5 times as many
/// records (heavy hold study 2026-11-29; Inferred: how often a clear was lost live). Retail
/// cleared the throttle 40,583 ms into newchar-retail-2026-09-18 and the client answered 998
/// `00`; Unknown: retail's own resend time.
const THROTTLE_CLEAR_RESEND_MS: u64 = 1_000;
/// The age of the last move of a player that enters this level from another ([`SimWorld::take`]):
/// it arrives now.
const ARRIVAL_MOVE_AGE_MS: u64 = 0;
/// Time between two sends of the own spawn card bundle while the client loads its level.
/// Retail resends its first bundle about every 350 ms until the client answers with its
/// first time sync request (Soul Survivor capture, 2026-09-27: bundle 1 at 0, 348 and
/// 697 ms, the stream from 797 ms). One send is not enough: the client drops every bundle
/// that reaches it while its level context is down (live 2026-09-22, the beach switch).
const OWN_CARD_RESEND_MS: u64 = 350;
/// The longest pause between two inputs that repeat one interaction request: after the client's
/// cancel, a longer one starts a new press of it (Observed: retail `Hive_Dye` repeats every 50 ms, then the second water
/// gather's requests came 0.5 s after the first's with the same interaction id; live clients
/// repeat every 30 to 40 ms; the value between them is Inferred).
const INTERACTION_REPEAT_GAP_MS: u64 = 250;

/// The last open-world interaction request of a player: the client repeats it in each input until
/// it ends the interaction, and retail answers each one once (retail 2026-09-18: one 3743 for a
/// talk the client held 20 s; ours answered all 667 inputs). One interaction id can carry two
/// kinds: an inn's open (70) and its check in (18) (retail `12a_msq_02_inntutorial`, 110.8 s and
/// 112.5 s). The same request is a new press only after the client's cancel of it and a pause
/// of more than [`INTERACTION_REPEAT_GAP_MS`] (retail `Hive_Dye`: a second water gather on the
/// same id came 0.5 s after the first's cancel; the client repeated for 100 ms after that cancel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LastInteraction {
    /// Its (kind, interaction id).
    asked: (u8, u64),
    /// The object it named: entity id and facet entity.
    target: ([u8; nw_messages::wire::RAW_ID_LEN], u64),
    /// When the client last asked, ms.
    at_ms: u64,
    /// Whether the client cancelled it, or a door pass ended it, since.
    cancelled: bool,
}

impl LastInteraction {
    /// Whether request `asked` at `now_ms` repeats this one.
    fn repeats(&self, asked: (u8, u64), now_ms: u64) -> bool {
        self.asked == asked
            && !(self.cancelled && now_ms.saturating_sub(self.at_ms) > INTERACTION_REPEAT_GAP_MS)
    }

    /// The request it was.
    const fn request(&self) -> InteractionRequest {
        InteractionRequest {
            target: self.target.0,
            target_entity: self.target.1,
            interaction: self.asked.1,
            kind: self.asked.0,
            gatherable: None,
        }
    }
}
/// Time after the client's time-sync (InGame) before other entities go out.
/// Retail starts the stream about 797 ms after the first own bundle; dumping
/// every nearby first-card in the same tick as InGame failed the live client's
/// StateReplication (Game.log 2026-09-24, `stateSequence` 4585).
const OTHER_ENTITY_SETTLE_MS: u64 = 800;
/// Sentinel: the time-sync just ended the spawn hold; the next bundle starts
/// the settle clock.
const OTHER_ENTITY_SETTLE_PENDING: u64 = u64::MAX;
/// How long a mob stands from the start of its alert before it moves (retail sailors: 2.0 s from
/// sailor 1's `Alert_Turn` at 73978 to its run at 76014; 2.8-3.1 s for sailors 2 and 3).
const ALERT_STAND_MS: u64 = 2_000;
/// How long a player who asked to leave the tutorial (502) stays: its last states (the quest's
/// end, the lore, the potions) go out before the handoff (retail: 3951 at 653944, the bundles to
/// 654011, the empty 6310 at 654271, 361 ms after the 502).
const LEAVE_DELAY_MS: u64 = 361;
/// How long after the empty phasing of a leave the handoff starts (retail 6310 at 654271 ms, the
/// open world's level change at 654344 ms).
const PHASING_BEFORE_HANDOFF_MS: u64 = 73;
/// Undying: how long a due tutorial leave waits for a client that never reported in game (no
/// time sync request: a bot) before it goes anyway (T350, bot 532 stayed for good).
const UNSPAWNED_LEAVE_GRACE_MS: u64 = 10_000;

/// How long a row of refused moves may run before the server moves the player back to the last
/// good position. A refused move leaves the client where it was — but it never sees that, because
/// it only applies the teleport-numbered own state (own-player-position note). Without this
/// move-back the client keeps walking on its own while the server keeps the stale position:
/// later moves miss the distance check too, and area tasks never see the player (live run of
/// 2026-09-14). The honest case — one unlucky refused move — resynchronises on the next input.
const REFUSED_RESYNC_MS: u64 = 1_000;
/// How long the client camera still glides back after the inventory closes, while its inputs
/// do not yet carry the body (retail 2026-09-18: 663 ms, 870114 to 870777).
const LOADOUT_CAMERA_SETTLE_MS: u64 = 700;

/// How a body the server puts somewhere lands there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// It stands at the place (the last good place of a player whose moves were refused).
    Stand,
    /// It falls from the place to the floor it finds (a teleport, a respawn, a script's move:
    /// retail's move into the tutorial sea put the player 7.6 m above the water, and it fell).
    Drop,
}

/// How far under the terrain a body estimate may be and still count as standing on it (our
/// choice: the terrain samples are about 0.06 m apart in height; the camera estimate is good to
/// about 0.1 m, retail median).
const GROUNDED_SLACK_M: f32 = 0.5;

/// Debug bisection knob (env `NW_RELIABLE_BUNDLES`): send the replication bundles reliably on
/// channel 1 instead of unreliably. Off by default; used to test a client that ignores our
/// unreliable channel-1 frames. The name is outside the `NW_SIM_` prefix on purpose, because the
/// sim config parser rejects unknown `NW_SIM_*` env vars. Read once.
fn reliable_bundles() -> bool {
    use std::sync::OnceLock;
    static RELIABLE: OnceLock<bool> = OnceLock::new();
    *RELIABLE.get_or_init(|| std::env::var_os("NW_RELIABLE_BUNDLES").is_some())
}

/// Debug bisection knob (env `NW_POSITIONS_ONLY`): put only the own player's group in the
/// bundles and omit every other entity, to test the local-player spawn with nothing else in the
/// bundles. Off by default. Read once.
fn positions_only() -> bool {
    use std::sync::OnceLock;
    static POSITIONS_ONLY: OnceLock<bool> = OnceLock::new();
    *POSITIONS_ONLY.get_or_init(|| std::env::var_os("NW_POSITIONS_ONLY").is_some())
}
/// Time between two `TimeSynchMsg` of one player (about 3 s in the captures).
pub const TIME_SYNCH_INTERVAL_MS: u64 = 3000;
/// Most members in one bundle. An unreliable carrier message must fit one datagram (it is never
/// chunked), and a member takes at most 18 bytes (a 5-byte entity number, a 1-byte class, a
/// 12-byte position), so 48 members leave room for the headers.
pub const MAX_BUNDLE_MEMBERS: usize = 48;

/// Settings of the world state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldSettings {
    /// The world this sim serves: every player's home world on its card (3935 `homeWorldId`).
    pub world_id: Uuid,
    /// Undying (T259): the folder of the GM `!mark` files (`[marks] folder`); `None`: off.
    pub mark_folder: Option<&'static std::path::Path>,
    /// Players see each other inside this radius, in metres.
    pub interest_radius_m: f32,
    /// Most other players and ghosts in a player's bundles: the nearest.
    pub max_visible_players: usize,
    /// Most players in this world.
    pub max_players: u32,
    /// The movement limits.
    pub limits: MoveLimits,
    /// The edges of the level.
    pub bounds: CellBounds,
    /// How far into another sim's cells a player goes before its handoff starts.
    pub handoff_margin_m: f32,
    /// Wait after a refused or late handoff, and after a take, before the next handoff.
    pub handoff_retry_ms: u64,
    /// Ghosts not renewed for this long are dropped.
    pub ghost_ttl_ms: u64,
    /// Threads of the bundle step.
    pub tick_threads: usize,
    /// Undying (T389): fewest players for each thread of the bundle step
    /// ([`MIN_PLAYERS_PER_THREAD`] by default).
    pub bundle_min_players: usize,
    /// The level this sim runs. The tutorial is a set of private instances: it hands players
    /// on only at its exit, into the open world (new-player-start note).
    pub level: LevelSpec,
    /// The height of the level's sea (`terrain.json` `oceanLevel`), in metres: a player near it
    /// swims.
    pub ocean_level_m: f32,
    /// Whether this sim has the instance role: it runs one expedition, raid or trial at a time
    /// ([`instances`]).
    pub instance_role: bool,
    /// Whether this sim runs the open world's encounters (the open map role on
    /// [`nw_world::dungeon_scripts::OPEN_WORLD_LEVEL`]).
    pub world_events: bool,
    /// Longest wait for the director's answer to an expedition request.
    pub instance_request_timeout_ms: u64,
    /// Most GM mobs one command spawns (`[admin] max_gm_spawn`).
    pub max_gm_spawn: u32,
    /// The game modes closed here (`closed_modes`).
    pub closed_modes: crate::config::ClosedModes,
    /// The system chat line of a closed mode (`closed_mode_message`).
    pub closed_mode_message: &'static str,
    /// Tutorial sims: the beach every new character goes to (`start_beach`); `None`: a random
    /// one.
    pub start_beach: Option<StartBeach>,
    /// Undying (intro1): whether a fresh character's first open-world login gets the
    /// tutorial's kit and quest (`skip_kit`).
    pub skip_kit: bool,
    /// Undying (T249): the duel area (`[duel]`).
    pub duel: crate::config::DuelConfig,
    /// Undying (T060): the layer whose cell tables this sim takes.
    pub layer: u16,
    /// Undying (t-09): a refused-full border handoff asks for another layer (`layer_overflow`).
    pub layer_overflow: bool,
    /// Undying: every player may use `!stats` (`[admin] stats_for_everyone`), not only staff.
    pub stats_for_everyone: bool,
    /// Undying (T071): one storage per character, the same at every settlement
    /// (`shared_storage`).
    pub shared_storage: bool,
    /// Undying: the AFK kick (`afk_kick_minutes`, [`afk`]); `None`: off.
    pub afk_kick: Option<crate::config::AfkKick>,
    /// Undying (T405): an instance empty this long sleeps ([`instances`]); 0: never.
    pub instance_sleep_after_ms: u64,
    /// Undying: expeditions take any group size up to capacity (`small_group_entry`).
    pub small_group_entry: bool,
}

/// Fewest players for which the bundle step uses more than one thread; below that, starting
/// threads costs more than it saves.
// Undying (T389): 24 measured best at 60, 100 and 150 piled players (was 64).
pub const MIN_PLAYERS_PER_THREAD: usize = 24;

/// Why a move did not happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MoveError {
    /// The connection has no player in the world.
    #[error("no player on this connection")]
    NotInWorld,
    /// The player waits for the answer to its handoff; its moves are ignored.
    #[error("the player is frozen for a handoff")]
    Frozen,
    /// The movement checks refused the move; the player keeps its last good position.
    #[error("move refused: {}", .0.reason())]
    Refused(MoveRefusal),
    /// The player is dead.
    #[error("the player is dead")]
    Dead,
    /// The server moves the player now (a pull or push); its client's moves wait.
    #[error("the server moves the player")]
    Pushed,
}

/// A move of the player that the server makes over time (a boss's pull or push).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Push {
    from: Position,
    to: Position,
    start_ms: u64,
    end_ms: u64,
    /// The player got to `to`: the next tick ends the push, after its last own state.
    arrived: bool,
    /// Undying (skillc): how it spreads over its time.
    curve: forced_motion::Curve,
}

/// Messages for one connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// The connection.
    pub connection: ConnectionRef,
    /// The carrier channel.
    pub channel: u8,
    /// Whether the carrier sends them reliably.
    pub reliable: bool,
    /// The envelopes.
    pub envelopes: Vec<Vec<u8>>,
}

/// A player who left, for the last save.
#[derive(Debug, Clone, PartialEq)]
pub struct Departure {
    /// The connection the player had.
    pub connection: ConnectionRef,
    /// The character.
    pub character: Uuid,
    /// Its account.
    pub account: Uuid,
    /// The last good position.
    pub position: Position,
    /// Server time of the last good move: a save of an older move never overwrites a newer one.
    pub moved_at_ms: u64,
    /// The quests to save; `None` when there is nothing to save (no change since the last save,
    /// or the tutorial).
    pub quests: Option<PlayerQuests>,
    /// The items to save; `None` when there is nothing to save (no change since the last save,
    /// or the tutorial, which always starts from the starter kit).
    pub items: Option<Vec<CarriedItem>>,
    /// The storage chests and loadouts, saved with the items: `Some` with them.
    pub inventory: Option<PlayerInventory>,
    /// The progression to save; `None` when there is nothing to save (no change since the last
    /// save, or the tutorial).
    pub progression: Option<PlayerProgression>,
    /// Whether the character is female: its worn armor shows the female appearances on the
    /// character select screen.
    pub female: bool,
}

/// A handoff that a tick started: the player is frozen until [`SimWorld::handoff_done`].
#[derive(Debug, Clone, PartialEq)]
pub struct HandoffStart {
    /// The sim that owns the player's cell.
    pub target: SimSlot,
    /// What the target needs.
    pub offer: HandoffOffer,
}

/// The end of a handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffEnd {
    /// The target took the player; it is gone from this world.
    Moved,
    /// The target refused or did not answer; the player stays and may move again.
    Kept,
    /// The player left during the handoff.
    Gone,
}

/// Time of each part of one tick, in seconds, in the order they run.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TickParts {
    /// Old ghosts, handoffs to start and the ghost lists for other sims.
    pub ghosts: f64,
    /// Mob minds, their swings and shots.
    pub mobs: f64,
    /// Everything players do: quests, effects, gathers, crafts, abilities, travel.
    pub gameplay: f64,
    /// The replicas of the players and the cards of the shown mobs, on one thread.
    pub cards: f64,
    /// The bundles of every player and the messages of the tick.
    pub bundles: f64,
}

impl TickParts {
    /// Label value of the ghost part.
    pub const GHOSTS: &'static str = "ghosts";
    /// Label value of the mob part.
    pub const MOBS: &'static str = "mobs";
    /// Label value of the gameplay part.
    pub const GAMEPLAY: &'static str = "gameplay";
    /// Label value of the card part.
    pub const CARDS: &'static str = "cards";
    /// Label value of the bundle part.
    pub const BUNDLES: &'static str = "bundles";

    /// Each part with its label value.
    #[must_use]
    pub fn labelled(&self) -> [(&'static str, f64); 5] {
        [
            (Self::GHOSTS, self.ghosts),
            (Self::MOBS, self.mobs),
            (Self::GAMEPLAY, self.gameplay),
            (Self::CARDS, self.cards),
            (Self::BUNDLES, self.bundles),
        ]
    }
}

/// What one tick sends.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TickOutput {
    /// Hit and death messages, then bundles and time messages.
    pub messages: Vec<Outgoing>,
    /// Handoffs to ask for.
    pub handoffs: Vec<HandoffStart>,
    /// Ghost lists for other sims; an empty list clears the receiver's last one.
    pub ghosts: Vec<(BusId, Vec<Ghost>)>,
    /// What the mobs' hits on players did this tick.
    pub mob_hits: Vec<AttackOutcome>,
    /// What the players' swings that landed this tick did.
    pub player_attacks: Vec<Result<AttackOutcome, AttackRefusal>>,
    /// Players who died since the last tick, to save at once (M6-A spec section 8).
    pub deaths: Vec<Departure>,
    /// Time of each part of the tick.
    pub parts: TickParts,
    /// Members put in this tick's bundles: each player's own member and every other entity.
    pub bundle_members: u64,
    /// The script run log lines of this tick.
    pub script_log: Vec<ScriptLogLine>,
}

/// The bundle messages of some players and the members they hold.
#[derive(Debug, Default)]
struct Bundled {
    outgoing: Vec<Outgoing>,
    members: u64,
    /// Time of the replicas and mob cards before the bundles, in seconds.
    cards_seconds: f64,
}

/// A refused world change.
#[derive(Debug, Error)]
pub enum WorldError {
    /// The connection is already in the world.
    #[error("connection {0:?} is already in the world")]
    AlreadyJoined(ConnectionRef),
    /// The position is not a finite point.
    #[error("position is not finite")]
    NotFinite,
    /// The character is already in the world on another connection.
    #[error("character {0} is already in the world")]
    CharacterInWorld(Uuid),
    /// The world has `max_players` players.
    #[error("the sim is full")]
    Full,
    /// No random bytes for the session ids.
    #[error("no random bytes: {0}")]
    Random(#[from] getrandom::Error),
    /// A message cannot be encoded.
    #[error(transparent)]
    Message(#[from] MessageError),
    /// An instance sim takes only the members of the instance it runs.
    #[error("character {0} is not a member of this sim's instance")]
    NotInInstance(Uuid),
}

/// A cell table that does not fit the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TableError {
    /// Its grid is not the grid of this level, or its owner list has another length.
    #[error("the cell table does not fit the level")]
    WrongSize,
}

/// The ALC fields of a player frozen when its state moves on to its number
/// ([`SimWorld::step_state`]).
#[derive(Debug, Clone, PartialEq)]
struct StateSnapshot {
    place: Position,
    view: Option<LookDir>,
    facing: Option<f32>,
    sequence: Option<f32>,
    upper_sequence: [Option<f32>; nw_messages::UPPER_SLOTS],
    movement: (u64, u64),
    action: Option<nw_messages::SlayerState>,
    upper: Option<nw_messages::RemoteUpper>,
    posture: nw_messages::AlcPosture,
    flags: RemoteMoveFlags,
    stamina_segments: u8,
    movement_accuracy: f32,
}

impl Player {
    /// Undying (T363): its client sent a record newer than its state's number.
    pub(super) fn has_new_number(&self) -> bool {
        self.input_counter.is_some_and(|counter| {
            self.state_number
                .is_none_or(|number| number.number != own_state_counter(counter))
        })
    }

    /// Undying (T363): milliseconds since its newest input record arrived, at `now_ms`.
    pub(super) fn since_input_ms(&self, now_ms: u64) -> Option<u64> {
        self.input_arrived_ms.map(|at| now_ms.saturating_sub(at))
    }

    /// The body's place frozen at its last [`SimWorld::step_state`], if any.
    pub(super) const fn state_place(&self) -> Option<Position> {
        match &self.state_snapshot {
            Some(snapshot) => Some(snapshot.place),
            None => None,
        }
    }

    /// Snapshots the live ALC fields at `place` for the current `state_number`.
    fn snapshot_state(&self, place: Position) -> StateSnapshot {
        StateSnapshot {
            place,
            view: self.view,
            facing: self.facing,
            sequence: self.slayer.remote_sequence(),
            upper_sequence: self.slayer.remote_upper_seconds(),
            movement: self.slayer.card_movement(),
            action: self.slayer.remote_action(),
            upper: self.slayer.remote_upper(),
            posture: self.slayer.remote_posture(),
            flags: RemoteMoveFlags {
                grounded: self.slayer.jump_holds_floor()
                    || (!self.tracked.is_lifted() && !self.tracked.is_swimming()),
                dodging: self.slayer.dodge_clears_flag(),
            },
            stamina_segments: self.stamina.segments(),
            movement_accuracy: self.slayer.remote_movement_accuracy(),
        }
    }
}

#[derive(Component)]
struct Player {
    connection: ConnectionRef,
    character: Uuid,
    name: String,
    /// The saved look, sent with the own spawn card.
    look: Option<PlayerLook>,
    /// The backstory of the archetype pick; it goes on with a handoff.
    backstory: Option<String>,
    /// The worn and carried items, sent with the own spawn card and after each change.
    gear: Option<Gear>,
    /// The items at the last gear change, to count the 7048 of the next one.
    item_changes: storage_search::ItemChanges,
    number: u64,
    bundles_sent: u64,
    /// The ticks that built its bundle: the steps of [`Self::remote_plan`] and of the mob card
    /// refresh, which the bundles sent between ticks ([`remote_now`]) do not move on.
    bundled_ticks: u64,
    last_time_synch_ms: u64,
    /// The client's time component and the day phase it has ([`day_night`]): from its time
    /// request (4248) at a login; from its number at a handoff, whose client asks no more and
    /// gets the phase at the next tick. `None` until then.
    day_phase: Option<(nw_messages::FacetHeader, Option<u32>)>,
    interest: Interest<u64>,
    /// The client's entity slots.
    slots: Slots,
    /// Whether the own spawn card went out from this sim.
    own_card_sent: bool,
    /// Earliest time the own spawn card may go out.
    own_card_due_ms: u64,
    /// The envelopes of the own spawn card bundle, kept so the same bundle can go out again
    /// until the client spawns ([`OWN_CARD_RESEND_MS`]); `None` before the card and after
    /// the spawn.
    own_card_bundle: Option<Vec<Vec<u8>>>,
    /// It came by a login ([`Arrival::login`]).
    login: bool,
    /// When the own spawn card bundle last went out.
    own_card_sent_ms: u64,
    /// When other entities may go out after the time-sync spawn ([`OTHER_ENTITY_SETTLE_MS`]).
    /// `None` until the client has spawned; `Some(0)` when this player was already in the
    /// world (a same-level handoff).
    others_due_ms: Option<u64>,
    /// The client-context id of the player's current level; every bundle carries it.
    client_context: u8,
    /// What the client and this server still say to each other in this level.
    flow: LevelFlow,
    /// When the player leaves the tutorial, once its client asked to (502).
    leave_at_ms: Option<u64>,
    /// When the empty phasing of the leave went out; the handoff waits for it.
    phasing_left_ms: Option<u64>,
    /// Whether the server moved the player: its next own state moves it ([`OwnTeleport`]).
    moved: bool,
    /// Its body as the server moves it from its client's keys, held to the client's camera
    /// ([`Self::move_from_input`]).
    tracked: TrackedBody,
    /// The counter of the newest input record its body moved by.
    input_counter: Option<u16>,
    /// The client's time of that record on the sim's clock ([`input_clock_after`]).
    input_clock_ms: Option<u64>,
    /// Until when (its input clock, ms) its camera is on or gliding off the short boom of a bow's
    /// or a gun's aim, and carries no body ([`Self::move_from_input`]).
    aim_camera_until_ms: Option<u64>,
    /// The number of its ALC states from that counter ([`StateNumber`]).
    state_number: Option<StateNumber>,
    /// Its state moved on to a new number between ticks ([`remote_now`]): the next tick's own
    /// state carries that step, and the tick steps it no more.
    state_stepped: bool,
    /// Undying (T363): the own state of its last step went at the half tick ([`remote_now`]):
    /// the tick steps it again only for a newer record.
    own_state_sent: bool,
    /// Undying (T363): the tick stepped it after its viewers' states were built: they get that
    /// state at the next half tick ([`remote_now`]).
    remote_behind: bool,
    /// Undying (T363): when (sim ms) its newest input record arrived, for the own state's log.
    input_arrived_ms: Option<u64>,
    /// The ALC fields frozen when its state moved on to its number ([`SimWorld::step_state`]):
    /// every state of that number (at the half tick and the full tick) carries the same snapshot
    /// to viewers so a newer input arriving in between never tears `sequence_s`, `posture`,
    /// `flags`, `facing`, `view`, `stamina`, or `place` away from `state_number`.
    state_snapshot: Option<StateSnapshot>,
    /// The view angles of its newest input: where other players see it look.
    view: Option<LookDir>,
    /// Where other players see it face: the camera yaw, or a game pad's run direction while the
    /// stick last moved it ([`nw_sim_core::Intent::toward_stick`]). Undying (T370): the camera
    /// yaw of its last move, block, attack or action; a still body keeps it.
    facing: Option<f32>,
    /// [`Self::facing`] is a pad run's: it stays while the stick is at rest.
    facing_from_stick: bool,
    /// The facing the newest own state carried back to its client (own `rotation`).
    facing_sent: Option<f32>,
    /// Its client's strafe camera setting (2515 bit `0x100`): a key's move faces the camera.
    strafe_camera: bool,
    /// The camera point of its newest input.
    camera: Option<Position>,
    /// The newest aim point its input carried (row 3), and when it came: where the client aims
    /// a targeted spell ([`abilities`]).
    aim: Option<(Position, u64)>,
    /// The view angles the newest own state carried back to its client.
    view_sent: Option<LookDir>,
    /// Its slayer state: the action its client started, then the server's follow-up, or its
    /// movement ([`slayer`]).
    slayer: slayer::SlayerTrack,
    /// Which other players it got in which bundle step ([`replica::RemotePlan`]).
    remote_plan: replica::RemotePlan,
    /// The client reported the input throttle that the spawn state sets off (998 `00`) after
    /// an own state cleared it.
    throttle_cleared: bool,
    /// When the last own state that cleared the input throttle went out.
    throttle_clear_sent_ms: Option<u64>,
    /// The client reported throttle on (998 `01`). The next plain state does not clear the
    /// bit; the state after that does. Retail clears only after the client has applied it.
    defer_throttle_clear: bool,
    /// The client still auto-pins a new quest (2709). A mask of all zeros turns it off.
    auto_pin: bool,
    /// The chat mute and the jail that staff put on its account ([`staff`]).
    holds: nw_bus::StaffHolds,
    /// Undying (T060): the layer it belongs to: its sim's, or where an exit of the tutorial or an
    /// instance takes it.
    home_layer: u16,
    /// The player's PvP flag is on (after its countdown: [`faction`]); combat counts it.
    pvp_flagged: bool,
    /// Its faction holds the fort of the territory it is in: its character experience gains get
    /// [`nw_db::FORT_EXPERIENCE_BONUS_PERCENT`] more ([`control_points`]).
    fort_experience_bonus: bool,
    /// The share its territory standing experience points add to its character experience
    /// gains in the territory it is in ([`quest_objects`]).
    territory_experience_share: f64,
    /// Undying (T125): the share its held effects add to its character experience gains
    /// (`XPIncreases` `General`, [`quest_objects`]).
    effect_experience_share: f64,
    /// Its affliction meters ([`afflictions`]).
    afflictions: afflictions::AfflictionMeters,
    /// The PvP flag on its way on ([`faction`]).
    pvp_wait: faction::PvpFlagWait,
    /// Its free-for-all flag ([`faction::FfaWatch`]).
    ffa: faction::FfaWatch,
    /// The own places its client has ([`own_group`]).
    own_places: OwnPlaces,
    /// The ground and water under its body after its newest moves ([`SimWorld::footing_of`]).
    footing: Footing,
    /// The footing its client has: the spawn state's, then what the own states carried.
    footing_sent: Footing,
    /// Where the player faces after the server's move, when the move says so.
    move_facing: Option<f32>,
    /// The server moves the player now: its own states carry the place.
    push: Option<Push>,
    /// The next state of a server move still to send.
    teleport_step: Option<TeleportStep>,
    /// Server time of the first refused move in the current row; `None` after a good move.
    /// A row of [`REFUSED_RESYNC_MS`] sets `moved`, so the client returns to the last good
    /// position it could not otherwise see.
    refused_since_ms: Option<u64>,
    /// The last accepted position on or above the terrain: where a move-back goes. An accepted
    /// body estimate can be under the terrain within the ground tolerance, and a move-back there
    /// put the player under the world (live 2026-09-18: 12 move-backs to 1.8 m under the beach).
    last_grounded: Option<Position>,
    /// Until this server time the client camera does not carry the body: the inventory camera
    /// is open, or still gliding back. Its inputs move nothing (retail held the player still).
    camera_held_until_ms: Option<u64>,
    /// Its inventory is open (`lookingThroughLoadout` of its 3935 state), as its client said in
    /// its newest 3970.
    looking_through_loadout: bool,
    /// The change of [`Player::looking_through_loadout`] is not sent yet
    /// ([`put_looking_through_loadout`]).
    loadout_change_due: bool,
    /// Undying: its `dataBitsHigh` (ALC child 42): `0x53` from the end of a fast
    /// travel's channel until its client loaded the arrival ([`travel`]).
    data_bits_high: u8,
    /// How many more own states carry [`Self::data_bits_high`].
    own_bits_echoes: u8,
    /// When it arrived from a fast travel, until its client loaded.
    arrived_ms: Option<u64>,
    /// Server time of the first own state, the start of the own clock.
    own_spawned_ms: Option<u64>,
    /// Moves of the player by the server so far.
    teleports: u8,
    /// The quest tracker of its tutorial or active quest.
    quest: Option<QuestTracker>,
    /// The objectives it finished.
    done_quests: Vec<String>,
    /// Whether its quests changed since they were last taken for a save.
    quests_unsaved: bool,
    /// The version of the newest quest tracker lists its client got from the sim before: this
    /// sim's lists go on above it.
    tracker_floor: u64,
    /// Its experience points, and whether they changed since the last bundle.
    experience: u32,
    experience_changed: bool,
    /// Its rested experience pool.
    rested: rested::RestedPool,
    /// Its coins, and whether they changed since the last bundle.
    coins: u64,
    coins_changed: bool,
    /// The changes of its coins since the wallet watch looked ([`Player::set_coins`]).
    coin_changes: Vec<wallet::CoinChange>,
    /// Its progression as last taken for a save, or as loaded at its join; `None` after a
    /// handoff (the sender may not have saved it), so the next save round saves it.
    progression_saved: Option<PlayerProgression>,
    /// Its weapon masteries and weapon points.
    masteries: progression::Masteries,
    /// Undying: the named markers on its world map, by id ([`map_markers`]).
    map_markers: Vec<nw_bus::PlayerMapMarker>,
    /// Undying: the routes on its world map, by id, and the routes other players offered it
    /// that it did not take or turn down yet ([`map_routes`]; offers are not saved).
    map_routes: Vec<nw_bus::PlayerMapRoute>,
    route_offers: Vec<map_routes::RouteOffer>,
    /// Its attribute points.
    attributes: points::Attributes,
    /// Its meta achievements.
    meta: meta_achievements::MetaState,
    /// The title it shows (2474), and whether its client was not told of it yet.
    title: Option<u32>,
    title_changed: bool,
    /// The pronoun type it chose (4751), and whether its client was not told of it yet.
    pronoun: u8,
    pronoun_changed: bool,
    /// The barber change of its look that its client was not sent yet, and the change flag its
    /// look has now ([`barber`]; Inferred: a new sim starts it again from the first body's).
    look_change: Option<nw_messages::PlayerAppearanceState>,
    look_flag: u8,
    /// Its still time for the AFK rule ([`afk`]).
    afk: afk::AfkWatch,
    /// The level its client was last sent; `None` before the first card.
    level_sent: Option<u32>,
    /// Whether its account has the game master rank: the sim takes its client's GM messages.
    game_master: bool,
    /// Whether its account is in probation: its client blocks global and trade chat.
    account_in_probation: bool,
    /// Its account.
    account: Uuid,
    /// The store entitlements its account holds (the store mounts it got).
    entitlements: BTreeSet<String>,
    /// Its account's store currency and consumables.
    balances: AccountBalances,
    /// Whether what its account holds changed since its client got the entitlement state.
    entitlements_changed: bool,
    /// The crafting station it uses and the interaction it opened it with, until that
    /// interaction ends.
    station: Option<String>,
    /// The interaction that opened [`Player::station`].
    station_interaction: Option<u64>,
    /// Its recipe cooldown counts ([`nw_content::recipe_cooldowns`]).
    recipe_cooldowns: RecipeCooldownCounts,
    /// Its faction ([`faction`]).
    faction: nw_bus::PlayerFaction,
    /// The quick course it rides ([`quick_course`]).
    course: quick_course::PlayerCourse,
    /// The last open-world interaction its client asked for ([`LastInteraction`]).
    last_interaction: Option<LastInteraction>,
    /// The open-world interaction it runs and the interact tags of its object, from its start
    /// to the client's end of it (`TaskInteract`).
    open_interaction: Option<(u64, Vec<String>)>,
    /// The raw id of the mission board it opened last.
    open_board: Option<[u8; nw_bus::MISSION_BOARD_ID_LEN]>,
    /// The version of its objective interactor's mission list.
    board_version: u64,
    /// The missions its faction's board offers it ([`faction_board`]).
    faction_offers: Option<faction_board::BoardOffers>,
    /// Its client asks for an interaction in its inputs: the interaction ends at the first input
    /// without one (retail gives a gather's put-away weapon back then, [`Stow::Gather`]).
    interacting: bool,
    /// The territory areas its client says it is in (2297 and 6416), for go-to and exit tasks.
    territories: Vec<u16>,
    /// The zone (`IsTerritory`) of the newest area its client named on entering or leaving, for
    /// a camp's place: the client names a zone only on crossing into it, and the points of
    /// interest it passes lie in the zone it is in (Inferred).
    last_zone: Option<u32>,
    /// Its hits on the level's quest objects.
    strikes: quest_objects::Strikes,
    /// The level's quest objects whose detection sphere it is in and whose game event it set off
    /// on the way in (an index of [`crate::player_content::QuestObjects`]).
    detected: HashSet<usize>,
    /// Its running consumable cooldowns, and whether they changed since the last bundle.
    cooldowns: Vec<ConsumableCooldown>,
    cooldowns_changed: bool,
    /// The repeating vitals changes of the consumables it used.
    item_effects: item_calls::ItemEffects,
    /// Its status effects ([`status_effects`]).
    status_effects: status_effects::StatusEffects,
    /// When its passive abilities fire again ([`passives`]).
    passives: passives::PassiveReady,
    /// The fall its body is in ([`fall_damage`]).
    fall: fall_damage::FallTrack,
    /// The health its client last got (a card or a vitals change).
    health_sent: Option<u32>,
    /// Its client got its death's door block and not yet the end of it.
    deaths_door_sent: bool,
    /// The max health its client was last sent; `None` before the first card.
    health_max_sent: Option<u32>,
    /// The server time of its last spawn or respawn (ms since 2000-01-01).
    life_ms: u64,
    /// Its stamina.
    stamina: Stamina,
    /// Its weapon abilities: the key presses, the running ability actions, the cooldowns and the
    /// mana ([`abilities`]).
    abilities: abilities::AbilityRun,
    /// The basic attack its client plays, for the dodge's cancel windows
    /// ([`attack::PlayingAttack`]).
    attack_playing: Option<attack::PlayingAttack>,
    /// Its mounts: the chosen one, their dyes and names, the summon, the ride and its stamina
    /// ([`mount`]).
    mount: mount::PlayerMount,
    /// Its fishing: the pole, the cast and the replicated steps ([`fishing`]).
    fishing: fishing::PlayerFishing,
    /// Its side of the musical performances: the one it plays in, the one it watches, its
    /// lockout and what its client got of each ([`music`]).
    music: music::PlayerMusicState,
    /// How often each event notification was shown to it ([`notifications`]).
    notifications: notifications::ShownNotifications,
    /// Its season pass ([`seasons`]).
    season: seasons::SeasonPass,
    /// Its combat status timer.
    combat: CombatTimer,
    /// The version of its replicated lists that this server sends besides the gear.
    list_version: u64,
    /// Own-group members to append to the next bundle (the interactor target of a take, the
    /// gather states of the chest).
    extra_members: Vec<BundleMember>,
    /// Its last game events on this sim and what its client has not had of them
    /// ([`game_event_log`]).
    game_events: game_event_log::GameEventLog,
    /// Its replicated social states and group entity from the social service
    /// ([`social_states`]).
    social: social_states::PlayerSocial,
    /// The counters of its own gather state ([`GatherCounters`]).
    gathers: GatherCounters,
    /// Its turns of each cyclic gatherable whose gatherable shows in many states (a puzzle
    /// stone), by lowercase variant id: the state it sees is the turns modulo its states, from 0
    /// (retail `99c_msq_03_ancientbridge`: the first turn of a stone was its state 0, the third
    /// its state 2).
    cyclic_turns: HashMap<String, u32>,
    /// The version of each gather node its client has, by slot key.
    node_versions: HashMap<u64, u32>,
    /// The version of each encounter root its client has ([`encounter_roots`]).
    encounter_root_versions: HashMap<u64, u32>,
    /// The version of each encounter start object its client has ([`encounter_roots`]).
    encounter_object_versions: HashMap<u64, u32>,
    /// The version of each loot bag its client has, by slot key.
    bag_versions: HashMap<u64, u32>,
    /// Its loot tracker's bags.
    loot: loot_bag::PlayerLoot,
    /// Its last open-world gather that ended: its client's cancel of it comes after the end.
    ended_gather: Option<InteractionRequest>,
    /// The tutorial's static level entities it sees.
    statics: StaticViews,
    /// The tutorial's asset entities it sees.
    assets: AssetViews,
    /// The solids of the asset entities it sees ([`crate::asset_solids`]): its ground stands on
    /// them over the level's.
    solids: Option<Arc<CollisionIndex>>,
    /// Its travel state: what a save keeps and the travel that runs.
    travel: travel::TravelState,
    /// Its expeditions, raids and trials ([`instances`]).
    arena: instances::ArenaPlayer,
    /// What its client has of the wars, and the war board it uses ([`wars`]).
    war: wars::WarView,
    /// Its matchmaking queue ([`queue`]).
    queue: queue::QueuePlayer,
    /// The weekly mutations its client has ([`mutations`]).
    mutation_view: mutations::ScheduleView,
    /// The claims version its client has; `None` while it has not the slot-2 world entity
    /// ([`land_claims`]).
    claims_sent: Option<u64>,
    /// The map points version its client has ([`breach_map`]).
    map_sent: Option<u64>,
    /// Undying: the map points version its client had when another sim handed it over; the
    /// lists this sim sends it go on above it.
    map_floor: u64,
    /// The governor's desk it has open ([`governance`]).
    desk: governance::PlayerDesk,
    frozen: bool,
    handoffs: u64,
    no_handoff_before_ms: u64,
    /// Undying: the own spawn time the players who see it have from the sim that handed it
    /// over: their states of it go on from there, not from this sim's first own state.
    remote_spawned_ms: Option<u64>,
    /// Undying: it crossed a sim border to here: its first own state keeps its slayer keys.
    crossed: bool,
    /// Undying: the state the giver's viewers had of it stays until its next input record.
    hold_snapshot: bool,
    /// Undying: since when an action holds its handoff ([`CROSSING_HOLD_MAX_MS`]).
    crossing_wait_since_ms: Option<u64>,
}

impl Player {
    /// Its experience, coins, achievement bits and loot limit counts.
    fn progression(&self) -> PlayerProgression {
        PlayerProgression {
            experience: self.experience,
            coins: self.coins,
            achievements: self.flow.achievement_bits(),
            loot_limits: self.loot.limit_counts(),
            masteries: self.masteries.carried(),
            attributes: self.attributes.carried(),
            weapon_points: self.masteries.carried_points(),
            territory_points: self.masteries.carried_territory_points(),
            travel: self.travel.carried(),
            mounts: self.mount.carried(),
            ability_slots: self.masteries.carried_slots(),
            meta_counters: self.meta.carried_counters(),
            meta_completed: self.meta.carried_completed(),
            title: self.title,
            pronoun: self.pronoun,
            arena: self.arena.carried(),
            music: self.music.carried(),
            notifications: self.notifications.carried(),
            recipe_cooldowns: self
                .recipe_cooldowns
                .counts()
                .into_iter()
                .map(|count| nw_bus::RecipeCooldownCount {
                    recipe_id: count.recipe,
                    count: count.count,
                    ends_ns: count.ends_ns,
                })
                .collect(),
            faction: self.faction,
            status_effects: self
                .status_effects
                .kept(|status_id| self.item_effects.repeat_of(status_id)),
            consumable_cooldowns: self
                .cooldowns
                .iter()
                .map(|cooldown| nw_bus::PlayerConsumableCooldown {
                    group: cooldown.group,
                    consumable: cooldown.consumable,
                    end_us: cooldown.end_us,
                })
                .collect(),
            vitals: self.health_sent.map(|health| nw_bus::VitalsAtSave {
                health,
                mana_milli: to_milli(self.abilities.mana.current),
                stamina_milli: to_milli(self.stamina.current()),
            }),
            ability_cooldowns: self.abilities.carried_cooldowns(),
            pvp_wanted: self.pvp_flagged || self.pvp_wait.is_pending(),
            cyclic_turns: self
                .cyclic_turns
                .iter()
                .map(|(stone, turns)| (stone.clone(), *turns))
                .collect(),
            fishing_bait: self.fishing.bait().map(str::to_owned),
            season: self.season.carried(),
            rested_experience: self.rested.experience(),
            // A handoff counts no time away.
            away_ns: 0,
            mastery_presets: self.masteries.carried_presets(),
            map_markers: self.map_markers.clone(),
            map_routes: self.map_routes.clone(),
        }
    }

    /// Its progression when it changed since it was last taken for a save or loaded; `None`
    /// when it did not.
    fn take_unsaved_progression(&mut self) -> Option<PlayerProgression> {
        let progression = self.progression();
        if self.progression_saved.as_ref() == Some(&progression) {
            return None;
        }
        self.progression_saved = Some(progression.clone());
        Some(progression)
    }

    /// The version of the newest quest tracker lists its client has: its tracker's, or what the
    /// sim before sent.
    fn tracker_shown(&self) -> u64 {
        self.quest
            .as_ref()
            .map_or(0, QuestTracker::version)
            .max(self.tracker_floor)
    }
}

/// What a client already has of the replication stream: it goes on across a handoff.
struct Replication {
    bundles_sent: u64,
    slots: Slots,
}

#[derive(Component, Clone, Copy)]
struct Body {
    motion: Motion,
}

/// The cells as this sim sees them.
struct Cells {
    owners: CellOwners<u16>,
    sims: Vec<SimSlot>,
    me: u16,
}

struct ReceivedGhosts {
    received_ms: u64,
    entities: Vec<ReceivedGhost>,
}

/// One entity of another sim.
#[derive(Clone, Copy)]
struct ReceivedGhost {
    entity: u64,
    position: Position,
    /// A mob's state; `None` for a player.
    mob: Option<MobGhost>,
    /// A player's state, for the players who see it.
    player: Option<PlayerGhost>,
}

/// The players of one sim.
pub struct SimWorld {
    world: World,
    by_connection: HashMap<ConnectionRef, Entity>,
    settings: WorldSettings,
    ids: WorldIds,
    ground: Arc<dyn Ground + Send + Sync>,
    /// The mobs' ground: the solids of their `AI` filter and the navigation marks (the players'
    /// ground until [`Self::set_mob_ground`]).
    mob_ground: Arc<dyn Ground + Send + Sync>,
    /// The floor the players walked on: where a server push may go.
    walked_floor: walked_floor::WalkedFloor,
    /// What the viewers were last sent of each player ([`replica`]).
    replica_memory: FxHashMap<u64, replica::ReplicaMemory>,
    /// Where the mobs stood in the last moments: where a swing may find them.
    mob_trails: mob_trail::MobTrails,
    /// Undying (T390): where the players stood in the last moments: where a PvP swing may find
    /// them ([`SimWorld::attack_places`]).
    player_trails: mob_trail::MobTrails,
    me: SimSlot,
    cells: Option<Cells>,
    /// The last cell table this sim applied. The director sends its table again every second (on
    /// its heartbeat timer), and applying one walks every spawn of the level: 30 to 38 ms for
    /// the open world's 115,965 spawns, a late tick each second (run 13: 505 in 9 minutes).
    applied_table: Option<CellTable>,
    /// Tutorial sims only: each start beach with the open-world sim that owns its start
    /// ([`StartBeach::start`]), where the exit hands players.
    exit_targets: Vec<(StartBeach, SimSlot)>,
    /// Undying (T060): tutorial and instance sims only: the tables of the other layers, for exits to
    /// them ([`SimWorld::table_of_layer`]).
    other_tables: BTreeMap<u16, CellTable>,
    /// Undying (T060): tutorial sims only: [`SimWorld::exit_targets`] of the other layers.
    other_exit_targets: BTreeMap<u16, Vec<(StartBeach, SimSlot)>>,
    /// Undying (T060): the shard invites that cross sims ([`shard_invites`]).
    shard_invites: shard_invites::ShardInvites,
    /// Undying (T060): the bus calls and director asks of the layers, for the server loop.
    layer_work: Vec<shard_invites::LayerWork>,
    /// Undying (T060, slice 6): the moves out of this layer while it drains.
    layer_drain: layers::DrainState,
    /// Undying (t-09): overflow asks for players a full border sim refused.
    layer_overflow: layers::OverflowState,
    /// Undying (T060, l-07): the layer moves that start a fast travel's channel at the next
    /// travel tick ([`travel`]).
    layer_channels: Vec<(ConnectionRef, nw_bus::LayerMove)>,
    /// Undying (T060, l-07): the players that kneel while the director answers their layer move.
    layer_kneels: BTreeSet<u64>,
    /// Undying (loop3): tracked, for the mob bodies ([`mob_bodies`]).
    ghosts: mob_bodies::Tracked<HashMap<BusId, ReceivedGhosts>>,
    ghost_targets: BTreeSet<BusId>,
    /// Whether this sim has the instance role ([`WorldSettings::instance_role`]).
    instance_sim: bool,
    /// The instance this instance sim runs.
    instance_run: Option<instances::InstanceRun>,
    /// The company treasury coin moves done here, by move id, with their answer and sim ms
    /// ([`social_bus`]): a repeat of a move gets its answer and moves nothing.
    coin_moves: HashMap<Uuid, (nw_bus::CoinReply, u64)>,
    /// The territory claims and the companies that own them ([`land_claims`]).
    territories: land_claims::Territories,
    /// The fort and tower captures of this sim's players ([`control_points`]).
    faction_control: control_points::FactionControl,
    /// The land claim entity of each territory ([`claim_entities`]).
    claim_entities: claim_entities::ClaimEntities,
    /// The settlements' crafting and refining stations it shows ([`town_stations`]).
    town_stations: town_stations::TownStationsShown,
    /// The world clock anchor reads and sets ([`day_night`]).
    world_clock: day_night::WorldClock,
    /// The territory wars as this sim last read them ([`wars`]).
    wars: wars::Wars,
    /// The invasion this instance sim runs ([`invasions`]).
    invasion: Option<invasions::InvasionRun>,
    /// The raid war moves ([`raids`]).
    raids: raids::SimRaids,
    /// The inputs for the social service of this sim's own systems
    /// ([`SimWorld::take_social_inputs`]).
    social_inputs: Vec<nw_bus::SocialInput>,
    /// The encounters of the running instance's level script.
    dungeon_run: Option<dungeon_script::DungeonRun>,
    /// The gates of the running instance ([`gates`]).
    dungeon_gates: Option<gates::LevelGates>,
    /// The encounters of the open world, on the sim of its level.
    world_events: Option<dungeon_script::DungeonRun>,
    /// The schedules a game master opened on this sim, by lower case id: until when, Unix ms
    /// ([`schedule_gate`]).
    schedule_openings: std::collections::HashMap<String, u64>,
    /// Which kinds of spawn count as each enemy of a quest plan ([`quest_walk`]).
    enemy_spawns: quest_walk::EnemySpawns,
    /// Which loot tables give each item a quest plan asked about ([`quest_walk`]).
    item_tables: quest_walk::ItemTables,
    /// The root groups of the open world's encounters ([`encounter_roots`]).
    encounter_roots: encounter_roots::EncounterRoots,
    /// The start objects of the open world's encounters ([`encounter_roots`]).
    encounter_objects: encounter_roots::EncounterObjects,
    /// The runs of the level's dungeon entrances ([`dungeon_entrances`]).
    entrance_runs: dungeon_entrances::EntranceRuns,
    /// The expedition requests for the director since the last tick.
    instance_requests: Vec<(ConnectionRef, nw_bus::InstanceRequest)>,
    /// The level of each instance game mode, by its CRC: an instance names its own frame.
    instance_levels: HashMap<(u32, String), LevelSpec>,
    /// The framed level of each war fort's instance, by territory ([`war_fight`]).
    war_levels: HashMap<u16, LevelSpec>,
    /// This world's hold on the raw ids of its players, its shown mobs and the ghosts it adopted
    /// (GDE id note, "Dynamic entities").
    raw_ids: IdHolder,
    /// The ghosts whose owner's ids this world holds.
    ghost_ids: HashSet<u64>,
    /// Undying (loop3): tracked, for the mob bodies ([`mob_bodies`]).
    mobs: mob_bodies::Tracked<Mobs>,
    /// Undying (loop3): the living mobs' bodies for the players' moves.
    mob_bodies: mob_bodies::MobBodies,
    mob_changes: MobChanges,
    combat: CombatSettings,
    /// The starter kits and achievement bits.
    content: Arc<PlayerContent>,
    /// The achievement bits players start with and the tutorial flow sets.
    achievement_rules: AchievementRules,
    /// Tutorial sims only: the tutorial of each player, by entity number.
    tutorials: HashMap<u64, Tutorial>,
    /// Open-world sims: the running quests of each player, by entity number.
    quests: HashMap<u64, Vec<ActiveQuest>>,
    /// Each player's progress in each puzzle its quests wait on, by player and slayer script
    /// ([`puzzles`]).
    puzzle_runs: HashMap<(u64, &'static str), puzzles::PuzzleRun>,
    /// The time of the last tick, for the quest runs that a save takes between ticks.
    last_now_ms: u64,
    /// The players' hits on each mob that credit them for its kill.
    kill_credits: kill_rewards::KillCredits,
    /// Undying (T354): the kill credits for the players of other sims, to send.
    kill_credits_out: Vec<(BusId, nw_bus::KillCredit)>,
    /// Undying (T354): the encounter events for the players of other sims, to send.
    event_credits_out: Vec<(BusId, nw_bus::EventCredit)>,
    /// Undying (T354): the harvests of nodes in other sims' cells that wait for their sim.
    gather_claims: gathering::GatherClaims,
    /// The scripts of the level and their runs.
    scripts: scripts::Scripts,
    /// The events of the level and the running ones.
    events: events::Events,
    /// The state numbers, clock and animation of each shown mob.
    mob_timelines: MobTimelines,
    /// The animations of each creature slice.
    creature_animations: HashMap<[u8; ASSET_ID_LEN], Animations>,
    /// The health each shown mob had in the last bundle step.
    mob_health_shown: FxHashMap<u64, u32>,
    /// The boss phase of each boss mob that left phase 0.
    boss_phases: HashMap<u64, u32>,
    /// The boss phase each shown boss mob last sent.
    boss_phases_shown: FxHashMap<u64, u32>,
    /// When each boss mob with an engage phase took its first target ([`boss_phases`]).
    boss_engaged_ms: HashMap<u64, u64>,
    /// How each mob's last card showed its invulnerability ([`crate::mobs::Mobs::set_invulnerable`]).
    invulnerable_shown: FxHashMap<u64, Option<crate::mobs::Invulnerable>>,
    /// The scripted bosses of the story trials ([`boss_scripts`]).
    boss_fights: boss_scripts::BossFights,
    /// The health floors of the mobs that have one ([`health_floors`]).
    health_floors: health_floors::HealthFloors,
    /// The intros and the linked Goliaths of the expedition bosses ([`linked_bosses`]).
    linked_bosses: linked_bosses::LinkedBosses,
    /// The remote effects each shown mob's clients have, with the map's version.
    mob_effects_shown: FxHashMap<u64, (u64, Vec<(u16, nw_messages::RemoteEffect)>)>,
    /// The last player each shown mob picked as its target, by entity number.
    look_targets: FxHashMap<u64, u64>,
    /// The open world's gather nodes that left their default state.
    nodes: Nodes,
    /// The level's crafting stations.
    stations: crafting::Stations,
    /// The trade skill runs of the players ([`trade_plan`]).
    trade_runs: trade_plan::TradeRuns,
    /// The loot bags of killed mobs.
    bags: loot_bag::LootBags,
    /// The musical performances of this sim's players.
    performances: music::Performances,
    /// The gathers that run.
    open_gathers: Vec<OpenGather>,
    /// The work left of the stopped gathers that keep it.
    kept_gathers: KeptGathers,
    /// The crafts that run.
    crafts: Vec<crafting::PendingCraft>,
    /// The dead mobs that were skinned, and those whose corpse state the bundles sent.
    skinned: HashMap<u64, u64>,
    skinned_shown: FxHashSet<u64>,
    /// The block state each mob's clients were last sent.
    blocks_shown: FxHashMap<u64, bool>,
    /// The mobs and CAGE actions already logged as having no client number ([`tree_pose`]).
    unnumbered_actions: FxHashSet<(u64, u32)>,
    /// Undying (loop3): the fewest shown mobs per tick thread for the cards ([`CARD_CHUNK_MIN`]).
    card_chunk_min: usize,
    /// The guard segments each mob's states last carried (ALC child 44).
    guard_segments_shown: FxHashMap<u64, u8>,
    dice: Dice,
    deaths: Vec<Departure>,
    /// Hit, death and facet messages since the last [`SimWorld::take_messages`].
    combat_messages: Vec<Outgoing>,
    /// Undying: the serial of the last hidden answer, of the mastery presets ([`presets`]) and
    /// the map markers ([`map_markers`]) and the map routes ([`map_routes`]): each answer differs
    /// from the last.
    preset_serial: u32,
    /// Undying: the tick ring and the players who watch `!stats`.
    live_stats: live_stats::LiveStats,
    /// The players the AFK rule removes, until the server loop takes them ([`afk`]).
    afk_removals: Vec<u64>,
    /// Messages that go out after the bundles of this tick: an answer that must reach the client
    /// after the states it names (the craft progress after its items, crafting module).
    after_bundles: Vec<Outgoing>,
    /// Quick slot items pressed: the player number, the quick slot and when the use works.
    drinks: Vec<(u64, u32, u64)>,
    /// Mob swings that have not hit yet: the time they hit, the server time they started, and
    /// the swing.
    swings: Vec<PendingMobSwing>,
    /// Mob swings whose damage window is open and that did not reach their target yet
    /// ([`SimWorld::mob_hits`]).
    open_swings: Vec<attack::OpenMobSwing>,
    /// Player swings that have not hit yet.
    player_swings: Vec<PlayerSwing>,
    /// The projectiles of ranged and magic attacks on their way to their mob.
    projectile_flights: Vec<projectile::ProjectileFlight>,
    /// The status effects of friendly ability projectiles on their way to their player.
    effect_flights: Vec<abilities::EffectFlight>,
    /// The spell areas of player abilities, open or still to open.
    spell_areas: Vec<spell_areas::SpellArea>,
    /// Undying (skillc): the pushes of hits ([`forced_motion`]).
    forced: forced_motion::Forced,
    /// The players in the status effect areas of the level and of the open spell areas.
    effect_area_runs: effect_areas::EffectAreaRuns,
    /// Undying (T389): the bundle step builds a remote player's state group once for each
    /// sight its viewers have of it ([`Neighbourhood::share_remote_steps`]); off only in tests.
    share_remote_steps: bool,
    /// The hits of the mobs' spell areas on players this tick.
    spell_area_mob_hits: Vec<AttackOutcome>,
    /// The spell entities in the world: their slot key and when each one goes.
    spell_entities: Vec<(u64, u64)>,
    /// The projectile entities of the shots that fly or stick ([`shot_entity`]).
    live_shots: Vec<shot_entity::LiveShot>,
    /// Undying (T116): the live offsets of player shots along the camera ray (`!aim`).
    aim_tuning: projectile::AimTuning,
    /// The duels of this sim's players ([`duel`]).
    duels: duel::Duels,
    /// The PvP camps under attack ([`camp_raid`]).
    camp_raids: camp_raid::CampRaids,
    /// The arena match of this instance sim ([`arena_match`]).
    arena_matches: arena_match::ArenaMatches,
    /// The company names and crests read from the world database ([`company_looks`]).
    company_looks: company_looks::CompanyLooks,
    /// The matchmaking queue calls for the director since the last tick ([`queue`]).
    queue_calls: Vec<nw_bus::QueueCall>,
    /// The projectiles mobs fired, on their way to where they aimed.
    mob_shots: Vec<mob_shot::MobShot>,
    /// Swings that a tutorial script started, for the next tick.
    scripted_swings: Vec<MobAttackIntent>,
    /// What the players did that leaderboard stats count, since the last
    /// [`SimWorld::take_stat_events`].
    stat_events: Vec<StatEvent>,
    /// The flag scores of the players and the world audit rows not written yet
    /// ([`SimWorld::take_audit_rows`]).
    anti_cheat: anti_cheat::AntiCheat,
    /// The trading post calls, deliveries and player trades of this sim's players.
    economy: economy::Economy,
    /// The status effects of the mobs that have any, by entity number.
    mob_effects: HashMap<u64, status_effects::StatusEffects>,
    /// The server time of the last tick (ms since 2000-01-01).
    server_ms: u64,
}

/// A quest a player runs.
#[derive(Debug)]
struct ActiveQuest {
    def: QuestDef,
    run: ObjectiveRun,
    /// A mission's take.
    take: Option<MissionTake>,
}

/// The journal record of quest `def`, taken as `take` when it is a mission.
fn record_of(def: &QuestDef, take: Option<MissionTake>) -> JournalRecord {
    JournalRecord {
        mission: def.mission.unwrap_or_default(),
        take,
        ..JournalRecord::of(&def.wire_objective)
    }
}

/// Why a quest did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum QuestRefusal {
    /// The player is not on this sim.
    #[error("the player is not here")]
    NoPlayer,
    /// The content has no such objective, or its root task is missing.
    #[error("no such quest")]
    NoQuest,
    /// The player runs this quest already, or the tutorial.
    #[error("the player already runs this quest or the tutorial")]
    Active,
    /// The journal holds as many quests of its kind as the kind's limit.
    #[error("the journal holds the most quests of this kind")]
    Full,
    /// The player finished it and it is not repeatable.
    #[error("the player finished this quest")]
    Done,
    /// The player is not of its `RequiredFaction`, or is of the faction it excludes.
    #[error("the player's faction may not take this quest")]
    Faction,
    /// Its `ScheduleId` names a schedule that is closed now (a season event's).
    #[error("the schedule of this quest is closed")]
    ScheduleClosed,
    /// A reset of a quest the player neither runs nor finished.
    #[error("the player has not taken this quest")]
    NotTaken,
}

/// A new player before it is in the world.
struct Arrival {
    connection: ConnectionRef,
    character: Uuid,
    name: String,
    look: Option<PlayerLook>,
    backstory: Option<String>,
    number: u64,
    position: Position,
    health: Health,
    /// Whether the player is already in the world (spawn protection off). A fresh login is
    /// `false`; a handed-off player is `true`. See [`attack::Vitals`].
    spawned: bool,
    /// Earliest time the own spawn card may go out ([`OWN_CARD_DELAY_MS`]).
    own_card_due_ms: u64,
    /// A login, not a handoff: only a login resends its own card ([`OWN_CARD_RESEND_MS`]) and
    /// waits [`OTHER_ENTITY_SETTLE_MS`] after the spawn (retail newchar 2026-09-18: at the beach
    /// level change the card went once and the other entities 2 ms after it).
    login: bool,
    /// The client-context id of the player's current level.
    client_context: u8,
    /// The flow of the level it arrives in.
    flow: LevelFlow,
    /// The items another sim sent; `None` gives the login kit.
    items: Option<Vec<CarriedItem>>,
    /// Its storage chests and saved loadouts.
    inventory: PlayerInventory,
    /// The main-hand option slot it held drawn on the other sim.
    drawn_weapon: Option<u32>,
    /// The main-hand option slot it had selected on the other sim.
    active_weapon: Option<u32>,
    /// Its saved or carried progression.
    progression: PlayerProgression,
    /// Whether its items, quests and progression are what the database holds or a save of this
    /// sim waits with (a join). A handoff's may not be saved yet: the sender saves nothing at a
    /// handoff, so this sim saves them at its next save round.
    saved: bool,
    /// The versions of the newest 911 and 3681 lists its client has (0 for none).
    mastery_versions: (u64, u64),
    /// The version of the newest 129 lists its client has (0 for none).
    attribute_version: u64,
    /// The sequence of the next fishing step its client expects (0 for a join).
    fishing_sequence: u16,
    /// Whether its account has the game master rank.
    game_master: bool,
    /// Undying: its idle time for the AFK kick: 0 at a login, carried by a handoff.
    afk_idle_ms: u64,
    /// Whether its account is in probation.
    account_in_probation: bool,
    /// Its account.
    account: Uuid,
    /// The store entitlements its account holds.
    entitlements: BTreeSet<String>,
    /// Its account's store currency and consumables.
    balances: AccountBalances,
    /// Its saved or carried quests.
    quests: PlayerQuests,
    /// Its PvP flag: off at a login, carried by a handoff.
    pvp_flagged: bool,
    /// What is left of its PvP flag countdown (ms), carried by a handoff.
    pvp_flag_left_ms: Option<u64>,
    /// Whether its client auto-pins a new quest: on at a login, carried by a handoff.
    auto_pin: bool,
    /// Its account's staff holds.
    holds: nw_bus::StaffHolds,
    /// Undying (T060): the layer it belongs to: its sim's, or where an exit of the tutorial or an
    /// instance takes it.
    home_layer: u16,
}

impl SimWorld {
    /// An empty world of the sim `me` on the ground of `ground`, with the mobs of `combat`.
    pub fn new(
        settings: WorldSettings,
        ids: WorldIds,
        ground: Arc<dyn Ground + Send + Sync>,
        me: SimSlot,
        combat: CombatSettings,
        content: Arc<PlayerContent>,
    ) -> Self {
        let mut stations = crafting::Stations::build(
            &content.stations,
            &content.structure_costs,
            &content.town_props,
        );
        let claim_entities = claim_entities::ClaimEntities::place(
            &mut stations,
            &content.claim_plots,
            &content.structure_costs,
        );
        stations.add_level(dungeon_entrances::stations(&content.entrance_entities));
        level_doors::add_to(&mut stations, &content.level_doors);
        level_boards::add_to(&mut stations, &content.war_boards, &content.town_boards);
        // Only an instance sim names the levels of the game modes.
        let (instance_levels, war_levels) = if settings.instance_role {
            (
                instances::instance_levels(&content.instances),
                war_fight::war_levels(&content.war_forts),
            )
        } else {
            (HashMap::new(), HashMap::new())
        };
        Self {
            achievement_rules: AchievementRules::of(
                &content.achievements,
                &content.archetype_unlocks,
            ),
            tutorials: HashMap::new(),
            quests: HashMap::new(),
            puzzle_runs: HashMap::new(),
            last_now_ms: 0,
            kill_credits: kill_rewards::KillCredits::default(),
            kill_credits_out: Vec::new(),
            event_credits_out: Vec::new(),
            gather_claims: gathering::GatherClaims::default(),
            scripts: scripts::Scripts::default(),
            events: events::Events::default(),
            mob_timelines: MobTimelines::default(),
            creature_animations: animations_of(&content.creature_animations),
            mob_health_shown: FxHashMap::default(),
            boss_phases: HashMap::new(),
            boss_phases_shown: FxHashMap::default(),
            boss_engaged_ms: HashMap::new(),
            invulnerable_shown: FxHashMap::default(),
            boss_fights: boss_scripts::BossFights::default(),
            health_floors: health_floors::HealthFloors::default(),
            linked_bosses: linked_bosses::LinkedBosses::default(),
            mob_effects_shown: FxHashMap::default(),
            look_targets: FxHashMap::default(),
            nodes: Nodes::default(),
            stations,
            trade_runs: trade_plan::TradeRuns::default(),
            claim_entities,
            town_stations: town_stations::TownStationsShown::default(),
            bags: loot_bag::LootBags::default(),
            performances: music::Performances::default(),
            open_gathers: Vec::new(),
            kept_gathers: KeptGathers::default(),
            crafts: Vec::new(),
            skinned: HashMap::new(),
            skinned_shown: FxHashSet::default(),
            blocks_shown: FxHashMap::default(),
            unnumbered_actions: FxHashSet::default(),
            card_chunk_min: CARD_CHUNK_MIN,
            guard_segments_shown: FxHashMap::default(),
            content,
            mobs: mob_bodies::Tracked::new(Mobs::new(Arc::clone(&combat.spawns), &combat)),
            mob_bodies: mob_bodies::MobBodies::default(),
            raw_ids: IdHolder::new(),
            ghost_ids: HashSet::new(),
            mob_changes: MobChanges::default(),
            dice: Dice::new(combat.seed),
            deaths: Vec::new(),
            walked_floor: walked_floor::WalkedFloor::default(),
            replica_memory: FxHashMap::default(),
            mob_trails: mob_trail::MobTrails::default(),
            player_trails: mob_trail::MobTrails::default(),
            combat_messages: Vec::new(),
            preset_serial: 0,
            live_stats: live_stats::LiveStats::default(),
            afk_removals: Vec::new(),
            after_bundles: Vec::new(),
            drinks: Vec::new(),
            swings: Vec::new(),
            open_swings: Vec::new(),
            player_swings: Vec::new(),
            projectile_flights: Vec::new(),
            effect_flights: Vec::new(),
            spell_areas: Vec::new(),
            forced: forced_motion::Forced::default(),
            effect_area_runs: effect_areas::EffectAreaRuns::default(),
            share_remote_steps: true,
            spell_area_mob_hits: Vec::new(),
            spell_entities: Vec::new(),
            live_shots: Vec::new(),
            aim_tuning: projectile::AimTuning::default(),
            duels: duel::Duels::default(),
            camp_raids: camp_raid::CampRaids::default(),
            arena_matches: arena_match::ArenaMatches::default(),
            company_looks: company_looks::CompanyLooks::default(),
            queue_calls: Vec::new(),
            mob_shots: Vec::new(),
            scripted_swings: Vec::new(),
            stat_events: Vec::new(),
            anti_cheat: anti_cheat::AntiCheat::default(),
            economy: economy::Economy::default(),
            mob_effects: HashMap::new(),
            server_ms: 0,
            instance_sim: settings.instance_role,
            instance_run: None,
            coin_moves: HashMap::new(),
            territories: land_claims::Territories::default(),
            faction_control: control_points::FactionControl::default(),
            world_clock: day_night::WorldClock::default(),
            wars: wars::Wars::of_world(ids.calendar_block.value),
            invasion: None,
            raids: raids::SimRaids::default(),
            social_inputs: Vec::new(),
            dungeon_run: None,
            dungeon_gates: None,
            world_events: None,
            schedule_openings: std::collections::HashMap::new(),
            enemy_spawns: quest_walk::EnemySpawns::default(),
            item_tables: quest_walk::ItemTables::default(),
            encounter_roots: encounter_roots::EncounterRoots::default(),
            encounter_objects: encounter_roots::EncounterObjects::default(),
            entrance_runs: dungeon_entrances::EntranceRuns::default(),
            instance_requests: Vec::new(),
            instance_levels,
            war_levels,
            combat,
            world: World::new(),
            by_connection: HashMap::new(),
            settings,
            ids,
            mob_ground: Arc::clone(&ground),
            ground,
            me,
            cells: None,
            applied_table: None,
            exit_targets: Vec::new(),
            other_tables: BTreeMap::new(),
            other_exit_targets: BTreeMap::new(),
            shard_invites: shard_invites::ShardInvites::default(),
            layer_work: Vec::new(),
            layer_drain: layers::DrainState::default(),
            layer_overflow: layers::OverflowState::default(),
            layer_channels: Vec::new(),
            layer_kneels: BTreeSet::new(),
            ghosts: mob_bodies::Tracked::new(HashMap::new()),
            ghost_targets: BTreeSet::new(),
        }
    }

    /// Whether the player of `connection` is here.
    pub fn has(&self, connection: &ConnectionRef) -> bool {
        self.by_connection.contains_key(connection)
    }

    /// The mobs' ground (`run::LoadedLevel::mob_ground`); set before the first cells.
    pub fn set_mob_ground(&mut self, ground: Arc<dyn Ground + Send + Sync>) {
        self.mob_ground = ground;
    }

    /// The mobs' way searches run off the tick, on the tick's threads, over the mobs' ground; set
    /// after [`Self::set_mob_ground`] ([`Mobs::search_paths_off_tick`]).
    ///
    /// # Errors
    ///
    /// The system refused a thread; the searches stay in the tick.
    pub fn search_paths_off_tick(&mut self) -> std::io::Result<()> {
        self.mobs
            .search_paths_off_tick(Arc::clone(&self.mob_ground), self.settings.tick_threads)
    }

    /// The design overrides of the level's spawns (`mob_ai::resolve_ai`); set before the first
    /// cells.
    pub fn set_mob_ai(&mut self, ai: Arc<[Option<SpawnAi>]>) {
        self.mobs.set_ai(ai);
    }

    /// Players in the world.
    pub fn players(&self) -> usize {
        self.by_connection.len()
    }

    /// Adds the player of `admit` and returns its login messages, or `None` for a resumed
    /// player, which has them already. A resume of a player that this sim already has on that
    /// connection with that entity number (it took the player in a handoff that its lost sender
    /// never ended) keeps the player as it is.
    ///
    /// # Errors
    ///
    /// Returns [`WorldError`] when the world is full, the connection or the character is already
    /// in the world, or the position is not finite.
    pub fn admit(
        &mut self,
        admit: &Admit,
        now_ms: u64,
        server_time: u64,
    ) -> Result<Option<Outgoing>, WorldError> {
        let here = self
            .by_connection
            .get(&admit.connection)
            .and_then(|entity| self.world.get::<Player>(*entity))
            .is_some_and(|player| player.number == admit.entity);
        if here && !admit.login {
            return Ok(None);
        }
        let level = self.arrival_level();
        let level_info = if admit.login {
            Some(login_level_info(
                level,
                server_time,
                self.entry_phase(level)?,
            ))
        } else {
            None
        };
        let flow = match &level_info {
            Some(level_info) => LevelFlow::after_level_info(
                admit.entity,
                level_info.clone(),
                now_ms,
                0,
                &self.achievement_rules,
                self.settings.level.private,
                admit.backstory.as_deref(),
                &admit.progression.achievements,
                0,
            ),
            None => LevelFlow::resumed(admit.entity, 0, &admit.progression.achievements, 0),
        };
        let arrival = Arrival {
            connection: admit.connection.clone(),
            character: admit.character,
            name: admit.name.clone(),
            look: admit.look.map(PlayerLook::of_choices),
            backstory: admit.backstory.clone(),
            number: admit.entity,
            // A saved spot can be in the air or under the ground (a save during a jump, or a
            // height from another world file); the player arrives on the ground.
            position: self.settings.limits.onto_ground(
                &*self.ground,
                Position::from(admit.position),
                self.settings.ocean_level_m,
            ),
            // A saved player comes back with the health it had, dead too (retail: a run that
            // ended at health 0 started its next part at 0 and respawned); a new one is full.
            health: {
                let max = self
                    .player_max_health(admit.progression.experience, &admit.progression.attributes);
                admit
                    .progression
                    .vitals
                    .map_or(Health::full(max), |vitals| Health::at(vitals.health, max))
            },
            // A fresh login gets spawn protection until its client spawns; a resume was already
            // in the world.
            spawned: !admit.login,
            own_card_due_ms: if admit.login {
                now_ms.saturating_add(OWN_CARD_DELAY_MS)
            } else {
                now_ms
            },
            login: admit.login,
            client_context: LOGIN_CLIENT_CONTEXT,
            flow,
            items: admit.items.clone(),
            inventory: admit.inventory.clone(),
            drawn_weapon: None,
            active_weapon: None,
            progression: admit.progression.clone(),
            saved: true,
            mastery_versions: (0, 0),
            attribute_version: 0,
            fishing_sequence: 0,
            game_master: admit.game_master,
            afk_idle_ms: 0,
            account_in_probation: admit.account_in_probation,
            account: admit.account,
            entitlements: admit.entitlements.iter().cloned().collect(),
            balances: admit.balances.clone(),
            quests: admit.quests.clone(),
            pvp_flagged: false,
            pvp_flag_left_ms: None,
            auto_pin: true,
            holds: admit.holds,
            home_layer: admit.layer,
        };
        self.check(&arrival)?;
        let login = if let Some(level_info) = &level_info {
            let mut envelopes = login_messages(
                &self.ids,
                SessionIds::random()?,
                admit.entity,
                server_time,
                level_info,
            )?;
            // Retail syncs the notification counts in the login burst, before the level info.
            if let Some(sync) =
                notifications::ShownNotifications::of(&admit.progression.notifications)
                    .login_sync(admit.entity)
            {
                let level_info_at = envelopes.len().saturating_sub(1);
                envelopes.insert(level_info_at, sync.envelope()?);
            }
            if admit.login {
                // Retail leaves the game-mode queue 24 ms after the level info (4970, value 1).
                envelopes.push(
                    ServerMessage::LeftGameModeQueue(nw_messages::LeftGameModeQueueMsg::tutorial(
                        admit.entity,
                    ))
                    .envelope()?,
                );
            }
            Some(Outgoing {
                connection: admit.connection.clone(),
                channel: MESSAGE_CHANNEL,
                reliable: true,
                envelopes,
            })
        } else {
            None
        };
        let motion = Motion::new(arrival.position, now_ms, &self.settings.limits);
        // A fresh login must start its bundle sequence above the client's mark; a resume keeps the
        // sequence it already carried.
        let first_sequence = if admit.login {
            admit.bundles_sent.max(FIRST_LOGIN_BUNDLE_SEQUENCE)
        } else {
            admit.bundles_sent
        };
        let replication = Replication {
            bundles_sent: first_sequence,
            slots: Slots::new(),
        };
        self.spawn(arrival, motion, replication, now_ms, admit.handoffs, now_ms);
        // Undying (T270): the server set the place; the client's moves on their way are no
        // teleport.
        if let Some(entity) = self.player_by_number(admit.entity) {
            self.note_placement(entity, now_ms);
        }
        self.arena_arrived(admit.entity);
        self.transmog_arrived(admit.entity, admit.login);
        if admit.login {
            // Retail's login state lists the loot limit counts and the recipe cooldowns.
            self.send_loot_limits(admit.entity, loot_bag::LimitsSent::Spawn);
            self.send_recipe_cooldowns(admit.entity, loot_bag::LimitsSent::Spawn);
        }
        if admit.login && self.is_tutorial() {
            self.start_tutorial(admit.entity, now_ms);
        } else if admit.login
            && self.settings.skip_kit
            && !self.instance_sim
            && is_fresh_character(admit)
        {
            self.start_on_beach(admit.entity, now_ms);
        } else {
            for (objective, run) in &admit.quests.active {
                self.resume_quest(admit.entity, objective, run, now_ms);
            }
        }
        Ok(login)
    }

    /// Takes the player of `offer` from another sim, with the same entity number, bundle
    /// sequence and movement budget. A player that enters this level from another one (the end
    /// of the tutorial) gets the level change messages, which this returns, the next
    /// client-context id, and a new spawn as at a login; it lands on the ground.
    ///
    /// # Errors
    ///
    /// Returns [`WorldError`] as [`SimWorld::admit`] does.
    pub fn take(
        &mut self,
        offer: &HandoffOffer,
        now_ms: u64,
        server_time: u64,
    ) -> Result<Option<Outgoing>, WorldError> {
        // The player keeps the id the giver's client knows it by.
        if let Err(refusal) = nw_messages::adopt_raw_id(self.raw_ids, offer.entity, offer.gde_ref) {
            tracing::warn!(player = offer.entity, %refusal, "handoff id not adopted");
        }
        let enters = offer.enter_level;
        let position = Position::from(offer.position);
        let client_context = if enters {
            offer.client_context.saturating_add(1)
        } else {
            offer.client_context
        };
        let level_info = if enters {
            Some(self.entry_level_info(offer, client_context, server_time)?)
        } else {
            None
        };
        let flow = match &level_info {
            Some(level_info) => LevelFlow::after_level_info(
                offer.entity,
                level_info.clone(),
                now_ms,
                offer.phasing_sequence,
                &self.achievement_rules,
                self.settings.level.private,
                offer.backstory.as_deref(),
                &offer.progression.achievements,
                offer.achievement_version,
            ),
            None => LevelFlow::resumed(
                offer.entity,
                offer.phasing_sequence,
                &offer.progression.achievements,
                offer.achievement_version,
            ),
        };
        let arrival = Arrival {
            connection: offer.connection.clone(),
            character: offer.character,
            name: offer.name.clone(),
            look: offer.look.map(PlayerLook::of_choices),
            backstory: offer.backstory.clone(),
            number: offer.entity,
            position: if enters {
                self.settings.limits.onto_ground(
                    &*self.ground,
                    position,
                    self.settings.ocean_level_m,
                )
            } else {
                position
            },
            health: Health::at(
                offer.health,
                self.player_max_health(offer.progression.experience, &offer.progression.attributes),
            ),
            // A handed-off player was already in the world; one that enters a new level spawns
            // again once its client has loaded it.
            spawned: !enters,
            own_card_due_ms: if enters {
                now_ms.saturating_add(OWN_CARD_DELAY_MS)
            } else {
                now_ms
            },
            login: false,
            client_context,
            flow,
            items: offer.items.clone(),
            inventory: offer.inventory.clone(),
            drawn_weapon: offer.drawn_weapon,
            active_weapon: offer.active_weapon,
            progression: offer.progression.clone(),
            saved: false,
            mastery_versions: offer.mastery_versions,
            attribute_version: offer.attribute_version,
            fishing_sequence: offer.fishing_sequence,
            game_master: offer.game_master,
            afk_idle_ms: offer.afk_idle_ms,
            account_in_probation: offer.account_in_probation,
            account: offer.account,
            entitlements: offer.entitlements.iter().cloned().collect(),
            balances: offer.balances.clone(),
            quests: offer.quests.clone(),
            pvp_flagged: offer.pvp_flagged,
            pvp_flag_left_ms: offer.pvp_flag_left_ms,
            auto_pin: offer.auto_pin,
            holds: offer.holds,
            // Undying (T060): an instance's player goes back to its stay's layer.
            home_layer: offer
                .progression
                .arena
                .stay
                .as_ref()
                .map_or(self.settings.layer, |stay| stay.return_layer),
        };
        self.check(&arrival)?;
        let level_change = if let Some(level_info) = &level_info {
            let envelopes = level_change_messages(offer.entity, level_info)?;
            Some(Outgoing {
                connection: offer.connection.clone(),
                channel: MESSAGE_CHANNEL,
                reliable: true,
                envelopes,
            })
        } else {
            None
        };
        let arrival_position = arrival.position;
        let state = MotionState {
            position: arrival_position,
            // A player that enters this level arrives now, as at a login: its saves here are
            // newer than every save the level it left made of it. With the age of its last move
            // there, a player that left the tutorial and logged out before a move was saved at
            // the tutorial's time, the database kept the tutorial's place, and the next login
            // started in the tutorial with no progression (bot run 2026-11-21: a bot's faction
            // went back to 0 at each login).
            move_age_ms: if enters {
                ARRIVAL_MOVE_AGE_MS
            } else {
                offer.move_age_ms
            },
            budget_m: offer.budget_m,
        };
        let motion = Motion::import(state, now_ms, &self.settings.limits);
        let retry_at = now_ms.saturating_add(self.settings.handoff_retry_ms);
        // A new level starts with no entity slots on the client.
        let slots = if enters {
            Slots::new()
        } else {
            Slots::restored(
                offer.slots.iter().copied().collect(),
                offer.pending_stops.clone(),
            )
        };
        let replication = Replication {
            // A new client-context starts its bundle sequence as a login does.
            // Carrying the tutorial's sequence (live 6077) onto context 2 failed
            // StateReplication at InGame (Game.log 2026-09-24).
            bundles_sent: if enters {
                FIRST_LOGIN_BUNDLE_SEQUENCE
            } else {
                offer.bundles_sent
            },
            slots,
        };
        self.spawn(
            arrival,
            motion,
            replication,
            now_ms.saturating_sub(offer.time_synch_age_ms),
            offer.handoffs,
            retry_at,
        );
        // Undying: the block it holds stays up over the border. A new vitals had it down until
        // the player's next input here, and the others saw it drop and rise (VPS load test 0047:
        // the action-to-visible p99 of 1.6 s came only with crossings).
        if !enters
            && let Some(entity) = self.player_by_number(offer.entity)
            && let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
        {
            vitals.hold_block(offer.block_key, offer.guard_broken);
        }
        if !enters
            && let Some(crossing) = &offer.crossing
            && let Some(entity) = self.player_by_number(offer.entity)
        {
            self.continue_crossing(entity, crossing, now_ms);
        }
        // Undying (T270): moves from the level it left are no teleport on this one.
        if enters && let Some(entity) = self.player_by_number(offer.entity) {
            self.note_placement(entity, now_ms);
        }
        self.arena_arrived(offer.entity);
        self.transmog_arrived(offer.entity, false);
        self.handoff_arrived(offer, enters);
        if enters {
            // A new level's spawn state lists them as a login's does (Inferred).
            self.send_loot_limits(offer.entity, loot_bag::LimitsSent::Spawn);
            self.send_recipe_cooldowns(offer.entity, loot_bag::LimitsSent::Spawn);
        }
        // From the tutorial only: an instance move keeps the quests (its offer has a stay), and
        // so does a layer move (Undying T060).
        if enters
            && !self.is_tutorial()
            && !self.instance_sim
            && offer.progression.arena.stay.is_none()
            && !offer.layer_move
        {
            // Retail: the first open-world state lists the tutorial as completed.
            if let Some(entity) = self.player_by_number(offer.entity)
                && let Some(mut player) = self.world.get_mut::<Player>(entity)
            {
                player.done_quests.push(TUTORIAL_OBJECTIVE.to_owned());
            }
            // The beach the tutorial's exit put the player on gives its quest.
            let objective = StartBeach::nearest(arrival_position).objective();
            if let Err(refusal) = self.start_quest(offer.entity, objective, now_ms) {
                tracing::debug!(player = offer.entity, ?refusal, "no open-world quest");
            }
        } else {
            for (objective, run) in &offer.quests.active {
                self.resume_quest(offer.entity, objective, run, now_ms);
            }
        }
        // A player that comes into a running instance enters its game mode (`TaskGameMode`).
        if let Some(mode) = self
            .instance_run
            .as_ref()
            .map(|run| run.game_mode().to_owned())
        {
            self.quest_event(offer.entity, Event::GameModeEntered(&mode), now_ms);
            self.update_quest_tracker(offer.entity);
        }
        Ok(level_change)
    }

    /// Undying: a player that walked over a sim border goes on here as it was there: its
    /// stamina, mana, fight, effects, keys, ride, meters and waits, the input records the giver
    /// read (none is read twice), and what the giver's viewers had of it, which stays until its
    /// client's next record here. Built once per crossing; nothing runs per tick.
    fn continue_crossing(&mut self, entity: Entity, crossing: &nw_bus::CrossingState, now_ms: u64) {
        let rider = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.mount.riding())
            .and_then(|mount_id| self.content.mounts.mount(mount_id))
            .and_then(|mount| self.combat.data.player_sequences().rider(&mount.mount_type));
        let place = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position());
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.continue_keys(&crossing.keys, crossing.input_counter, now_ms);
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            let player = &mut *player;
            player.input_counter = crossing.input_counter;
            player.strikes.continue_from(crossing.input_counter);
            player.fishing.continue_from(crossing.input_counter);
            player.list_version = player.list_version.max(crossing.list_version);
            player.stamina = Stamina::continued(&crossing.stamina, now_ms);
            player.abilities.continue_from(&crossing.mana, crossing.input_counter, now_ms);
            player.combat = CombatTimer::continued(crossing.combat, now_ms);
            player.status_effects = status_effects::StatusEffects::continued(&crossing.effects);
            player.afflictions = afflictions::AfflictionMeters::continued(&crossing.afflictions);
            player.passives = passives::PassiveReady::continued(&crossing.passives);
            player.fall = fall_damage::FallTrack::continued(crossing.fall_apex_z);
            player.slayer.continue_from(&crossing.slayer, rider);
            player.crossed = true;
            if let Some(remote) = &crossing.remote
                && let Some(place) = place
            {
                let ghost = &remote.ghost;
                if let Some(gear) = player.gear.as_mut() {
                    gear.continue_version(ghost.gear_version);
                }
                player.remote_spawned_ms = Some(ghost.spawned_ms);
                player.state_number = ghost
                    .state_number
                    .map(|(number, since_ms)| StateNumber { number, since_ms });
                player.facing_from_stick = remote.facing_from_stick;
                let seen = ReplicaSource::of_ghost(ghost);
                player.view = seen.view;
                player.facing = seen.facing;
                player.state_snapshot = Some(StateSnapshot {
                    place,
                    view: seen.view,
                    facing: seen.facing,
                    sequence: seen.sequence,
                    upper_sequence: seen.upper_sequence,
                    movement: seen.movement,
                    action: seen.action,
                    upper: seen.upper,
                    posture: seen.posture,
                    flags: seen.flags,
                    stamina_segments: seen.stamina_segments,
                    movement_accuracy: seen.movement_accuracy,
                });
                player.hold_snapshot = true;
            }
        }
        self.continue_mount(entity, &crossing.mount, crossing.input_counter);
    }

    /// Undying: what a player that another sim handed over needs beyond its offer's state.
    ///
    /// A player that stays in its level keeps the areas its client named last.
    ///
    /// The social service hears a `Joined` (as at a login): it routes the player's chat, invites
    /// and group states to this sim at once, not at the next save round, and sends every social
    /// state again (company, group, raid), because this sim's card of the player starts without
    /// them. Without it a player had no company on the taker until its next login.
    ///
    /// The map points lists go on above the version the client has.
    ///
    /// A player that walked over a sim border (`enters` false, the open world) gets the raid
    /// invite of its open war again: the first one's answer goes to the sim that asked.
    fn handoff_arrived(&mut self, offer: &HandoffOffer, enters: bool) {
        let Some(entity) = self.player_by_number(offer.entity) else {
            return;
        };
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.map_floor = offer.map_version;
            if !enters {
                // The client names its areas only at a change: it is where it was.
                player.territories.clone_from(&offer.areas);
                player.last_zone = offer.zone;
            }
        }
        let sim = self.me.id.clone();
        if let Some(view) = self.social_player_of(entity, &sim) {
            self.social_inputs.push(nw_bus::SocialInput::Joined(view));
        }
        if !enters && !self.instance_sim {
            self.invite_arrived_roster_player(offer.character);
        }
    }

    /// Notes that the client of `connection` is in the game: it sent its first time sync
    /// request after the own spawn card. That request comes in the same moment the client
    /// logs `player spawn succeeds, in game` (live 2026-09-10 and 2026-09-18; retail beach
    /// capture 2026-09-27: the request, then the bundle stream starts). So that message ends
    /// the hold on the replication stream and the spawn protection. Other messages do not:
    /// after a level change the client sends its teardown calls (4143, 3970 and more) while
    /// it unloads the old level, and mob cards sent then show a name plate without a model
    /// (live 2026-09-18). Movement input does not count either: on a fresh connection the
    /// client sends it before the new level has loaded (live 2026-09-22, the beach switch:
    /// the card flood it let loose reached a client with no level context, which dropped the
    /// bundles and failed the first bundle it read after the load). Before the card the
    /// request means nothing, and a player who already spawned is not changed.
    pub fn heard_from(&mut self, connection: &ConnectionRef) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let server_ms = self.server_ms;
        if !self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.own_card_sent)
        {
            return;
        }
        let was_spawned = self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.spawned);
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.spawned = true;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            if !was_spawned && player.login {
                player.others_due_ms = Some(OTHER_ENTITY_SETTLE_PENDING);
            }
            if !was_spawned && let Some(quest) = player.quest.as_mut() {
                quest.in_game();
            }
            // The season states go with the next tick ([`SimWorld::tick_seasons`]): retail sends
            // both in one bundle once the client is in game, and they start its quest pins.
            if !was_spawned {
                // Whether the account is in probation, which blocks global and trade chat:
                // retail sent `accountInProbation` 1.9 to 9.4 s after every captured spawn,
                // apart from the own card.
                let in_probation = player.account_in_probation;
                nw_messages::put_account_in_probation(&mut player.extra_members, in_probation);
                // The session's start on both clocks, which sets the client's wall clock
                // (retail has the pair in the own card; Inferred: a change sets it the same).
                nw_messages::put_session_start(
                    &mut player.extra_members,
                    nw_messages::SessionStart {
                        wall_clock_ns: unix_ns(server_ms),
                        time_point_ns: server_ms.saturating_mul(nw_messages::NS_PER_MS),
                    },
                );
            }
            player.own_card_bundle = None;
        }
        // Undying (T478): a roster player that logs in while its war's instance is open gets its
        // raid invite once in game, as a late roster place does.
        let login = self.world.get::<Player>(entity).filter(|player| player.login);
        if !was_spawned
            && !self.instance_sim
            && let Some(character) = login.map(|player| player.character)
        {
            self.invite_arrived_roster_player(character);
        }
    }

    /// Moves the player of `connection` to `next`, received at `now_ms`, when the movement checks
    /// (M4 spec section 7.2 with sections 15 and 16) allow it.
    ///
    /// # Errors
    ///
    /// Returns [`MoveError`] when there is no such player, it is frozen, or a check refuses the
    /// move; then the player keeps its last good position. When moves stay refused for
    /// [`REFUSED_RESYNC_MS`] the player is moved back to its last good position on or above the
    /// terrain.
    pub fn move_to(
        &mut self,
        connection: &ConnectionRef,
        next: Position,
        now_ms: u64,
    ) -> Result<GroundCheck, MoveError> {
        let entity = *self
            .by_connection
            .get(connection)
            .ok_or(MoveError::NotInWorld)?;
        if self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.frozen)
        {
            return Err(MoveError::Frozen);
        }
        if self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.push.is_some())
        {
            return Err(MoveError::Pushed);
        }
        // A move does not end the spawn protection: on a fresh connection the client sends
        // movement before it has loaded the level (live 2026-09-22, the beach switch), so
        // only the time sync request after the own card marks the spawn
        // ([`Self::heard_from`], see [`attack::Vitals`]).
        if self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.health.is_dead())
        {
            return Err(MoveError::Dead);
        }
        let limits = self.move_limits_of(entity);
        let (result, last_good, jump) = {
            let mut body = self
                .world
                .get_mut::<Body>(entity)
                .ok_or(MoveError::NotInWorld)?;
            let jump = body.motion.jump(next, now_ms);
            (
                body.motion
                    .try_move(&limits, &*self.ground, &self.settings.bounds, next, now_ms),
                body.motion.position(),
                jump,
            )
        };
        let grounded = self
            .ground
            .height_at(next.x, next.y)
            .is_none_or(|height| next.z >= height - GROUNDED_SLACK_M);
        if let Err(refusal) = result {
            let suspect =
                if refusal == MoveRefusal::TooFast && anti_cheat::is_teleport(&limits, jump) {
                    anti_cheat::Suspect::Teleport
                } else {
                    anti_cheat::Suspect::Move(refusal)
                };
            self.note_suspect(
                entity,
                suspect,
                || serde_json::json!({ "x": next.x, "y": next.y, "z": next.z }),
                now_ms,
            );
        }
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return result.map_err(MoveError::Refused);
        };
        match result {
            Err(refusal) => {
                let since = player.refused_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(*since) < REFUSED_RESYNC_MS {
                    return Err(MoveError::Refused(refusal));
                }
                player.refused_since_ms = None;
                let back = player.last_grounded.unwrap_or(last_good);
                tracing::debug!(
                    player = player.number,
                    x = back.x,
                    y = back.y,
                    z = back.z,
                    "moves refused too long: player moved back"
                );
                self.place_player(entity, back, None, Placement::Stand, now_ms);
                Err(MoveError::Refused(refusal))
            }
            Ok(check) => {
                player.refused_since_ms = None;
                if grounded {
                    player.last_grounded = Some(next);
                }
                Ok(check)
            }
        }
    }

    /// Moves the player of `connection` by the new records of its input `records` (newest first,
    /// as the client sends them), received at `now_ms`: the server moves the body by each
    /// record's keys and holds it to the record's camera ([`nw_sim_core::TrackedBody`],
    /// [`crate::camera`]), then checks the place ([`Self::move_to`]). A record not newer than the
    /// last one read is an old copy. While the inventory camera holds the client's camera, the
    /// records move nothing (retail held the player still). A client that sends no view angles
    /// (the test client, the load-test bots, which number no records) moves the body to each of
    /// its camera points. The places the bodies stand on are walked floors (where a push may go).
    /// Gives the result and the place checked; `None` when no record was new or there is no such
    /// player.
    pub fn move_from_input(
        &mut self,
        connection: &ConnectionRef,
        records: &[InputRecord],
        now_ms: u64,
    ) -> Option<(Result<GroundCheck, MoveError>, Position)> {
        let entity = *self.by_connection.get(connection)?;
        self.travel_loaded(entity, now_ms);
        let server_at = self.world.get::<Body>(entity)?.motion.position();
        let held_left_ms = self.reaction_left_ms(entity, now_ms);
        let views = crate::camera::record_views(records);
        let combat = Arc::clone(&self.combat.data);
        let characters = self.character_bodies_near(server_at);
        let mut player = self.world.get_mut::<Player>(entity)?;
        let with_solids = player
            .solids
            .clone()
            .map(|solids| LevelGround::new(&*self.ground, solids));
        let level: &dyn Ground = match &with_solids {
            Some(ground) => ground,
            None => &*self.ground,
        };
        // The mobs' capsules stop the body as the client's ([`Self::character_bodies_near`]).
        let ground = AmongCharacters {
            ground: level,
            characters: &characters,
        };
        let held = player
            .camera_held_until_ms
            .is_some_and(|until| now_ms < until);
        // The weapon in the hand picks the slayer sequences the server starts ([`slayer`]).
        let weapon = player.gear.as_ref().and_then(|gear| {
            let (item, _) = gear.main_weapon()?;
            Some(slayer::HeldWeapon {
                stance: combat.weapon_of_item(item)?.stance,
                drawn: gear.drawn().is_some(),
                empty: gear.held_empty(),
            })
        });
        // A drawn bow or gun aims at the right-click; its camera moves to its own boom.
        let aims = weapon.is_some_and(|weapon| {
            weapon.drawn
                && combat
                    .stance(weapon.stance)
                    .is_some_and(|stance| stance.aimed.is_some())
        });
        // An ability's aim view (Penetrating Shot's aim, Rain of Arrows' targeting) moves the
        // camera to its own boom with no right-click ([`abilities::AbilityRun::aims`]).
        let ability_aims = player.abilities.aims();
        // The rider's states play its mount type's sequences ([`slayer::RideKeys`]).
        let ride = player
            .mount
            .riding()
            .and_then(|mount_id| self.content.mounts.mount(mount_id))
            .and_then(|mount| combat.player_sequences().rider(&mount.mount_type))
            .map(|plays| slayer::RideKeys {
                plays,
                dashing: player.mount.dashing(),
            });
        if let Some(load) = player.gear.as_ref().and_then(|gear| {
            self.content.equip_load(
                EQUIP_LOAD_SLOTS
                    .iter()
                    .filter_map(|slot| gear.worn_item(*slot)),
            )
        }) {
            player.tracked.set_equip_load(load);
        }
        // A held `NoSprint` effect (130 status effect rows) turns the sprint into a run.
        let no_sprint = player
            .status_effects
            .control(&self.content.status_effects)
            .no_sprint;
        player.tracked.set_no_sprint(no_sprint);
        if player.tracked.position() != server_at {
            // The server moved the player, or kept it at its last good place.
            player.tracked.stand_at(server_at);
            // Undying (skillc): a reaction that was pushed still holds the keys.
            if let Some(left_ms) = held_left_ms {
                forced_motion::hold_again(&mut player.tracked, left_ms);
            }
        }
        let mut next = None;
        let mut walked = Vec::new();
        let mut read_any = false;
        for (record, seen) in records.iter().zip(views).rev() {
            let Some(mut input) = crate::camera::track_input(record, seen) else {
                // No view angles: the test client's point, with no counter (0 in every record).
                if let Some(camera) = seen.camera {
                    read_any = true;
                    if !held {
                        player.tracked.stand_at(camera);
                        walked.push(camera);
                        next = Some(camera);
                    }
                }
                continue;
            };
            let counter = record.u16_after_mask;
            if player
                .input_counter
                .is_some_and(|last| !attack::counter_is_newer(counter, last))
            {
                continue;
            }
            player.input_counter = Some(counter);
            player.input_arrived_ms = Some(now_ms);
            player.input_clock_ms = Some(input_clock_after(
                player.input_clock_ms,
                input.character.dt_s,
                now_ms,
            ));
            read_any = true;
            // The aim of a bow or a gun moves the camera in to a 1 m boom and back out at its
            // release with no zoom key (Observed, retail tutorial musket aims: boom 1.00 m,
            // quartiles 0.99 to 1.08, in over about 0.3 s and out over about 0.6 s). The camera
            // check read the glide as body motion along the view: while the aim is held and for
            // [`AIM_CAMERA_OUT_MS`] after, the keys alone move the body (camera body study
            // 2026-11-18, retail tutorial replay: aim standing 2.46/3.99 m off, median/90th
            // percentile, to 0.41/1.39 m; aim moving 3.61/3.99 to 1.38/1.40 m; freeing the boom
            // as a zoom key does gave 2.38/7.30 and 2.50/7.26 m). An ability's aim view holds the
            // camera so too (live 2026-11-19, client trace: Penetrating Shot's aim moved the
            // camera from 7.0 to 1.03 m and back, Rain of Arrows' targeting to 4.4 m, with no
            // right-click; the camera check moved the body instead, up to 5.9 m from the still
            // client, and the next shots flew from there).
            let clock_ms = player.input_clock_ms.unwrap_or(now_ms);
            player.aim_camera_until_ms = aim_camera_hold(
                player.aim_camera_until_ms,
                camera_aims(aims, record, ability_aims),
                clock_ms,
            );
            if player.aim_camera_until_ms.is_some() {
                input.view = None;
            }
            // A cutscene's or a video's camera shows the scene, not the player: it carries nothing.
            if player.flow.camera_in_scene() {
                input.view = None;
            }
            let swimming = player.tracked.is_swimming();
            let falling = player.tracked.is_falling();
            let airborne = !player.tracked.is_grounded() && !swimming;
            let posture = player.tracked.posture();
            let dodging = player.tracked.is_dodging();
            let load = match player.tracked.equip_load() {
                nw_sim_core::EquipLoad::Fast => DodgeLoad::Fast,
                nw_sim_core::EquipLoad::Normal => DodgeLoad::Normal,
                nw_sim_core::EquipLoad::Slow | nw_sim_core::EquipLoad::Overburdened => {
                    DodgeLoad::Slow
                }
            };
            // Undying (T390): free of the hit reaction when its keys are (`end_free_reaction`).
            player.slayer.free_reaction_by(now_ms);
            player.slayer.record(
                slayer::SlayerRecord {
                    counter: own_state_counter(counter),
                    frame_s: input.character.dt_s,
                    action: record.slayer_input(),
                    intent: (!held).then_some(input.character.intent),
                    attack: if held {
                        nw_messages::AttackKeyBits::default()
                    } else {
                        record.attack_key()
                    },
                    weapon,
                    swimming,
                    falling,
                    airborne,
                    posture,
                    dodging,
                    load,
                    ride,
                },
                combat.player_sequences(),
            );
            if held {
                // The inventory camera swings round to the front of the body: its view is not
                // the player's look. Its look in the next own state turned the player at once,
                // and the client closed the inventory or the loot 40 to 60 ms after it opened
                // (run 17). Retail's first own states after an open kept the rotation; it turned
                // only from 200 ms on, in small steps (newchar 2026-09-18, the open at
                // 1792695864606: `rotation` 46e4, 46de, 46d5, ... 4603 over 450 ms).
                continue;
            }
            player.view = seen.view;
            // A pad's run faces its stick, and a still pad keeps that facing; a key's move, a
            // block or aim face the camera.
            // Undying (T370): a still body that last moved by keys keeps its facing too; only an
            // attack or an action turns it to the camera. Its look (child 12) still follows the
            // view. Live 2026-12-02: a still player's body turned with its mouse on the other
            // client's screen, not on its own.
            let intent = input.character.intent;
            let attack = record.attack_key();
            let acts = attack.pressed || attack.held || record.slayer_input().is_some();
            // Undying (T370): an aim or a lock turns a still body only past the client's
            // `Turn_InPlace` angles ([`facing`]).
            if let Some(view) = seen.view
                && let Some((yaw, from_stick)) = facing::next_facing(
                    player.facing,
                    player.facing_from_stick,
                    facing::FacingRecord {
                        camera_yaw: view.yaw,
                        stick_yaw: (intent.stick.is_some() && !intent.block)
                            .then_some(input.character.yaw),
                        keys: (intent.forward, intent.right),
                        moves: intent.moves(),
                        block: intent.block,
                        aims: camera_aims(aims, record, ability_aims),
                        locked: record.lock_target().is_some(),
                        acts,
                        strafe: player.strafe_camera,
                        attack_state: player.slayer.in_attack_state(),
                    },
                )
            {
                player.facing = Some(yaw);
                player.facing_from_stick = from_stick;
            }
            player.camera = seen.camera;
            if let Some(aim) = record.row_3_position {
                let at = Position {
                    x: aim.x,
                    y: aim.y,
                    z: aim.z(),
                };
                player.aim = Some((at, now_ms));
            }
            let intent = input.character.intent;
            let view = input.view;
            let tracked = player
                .tracked
                .record(input, &ground, self.settings.ocean_level_m);
            // One line per record: the client's keys and actions against the server's body
            // and the camera's body, to find where the two part (live 2026-11-17: other
            // players saw each other at the wrong place and with the wrong animations), with the
            // camera and the boom the check holds (live 2026-11-18: swings missed a boar the
            // player stood behind; the camera body's error along the view needs both), and the
            // record's input words, so a test can replay a live run's inputs as they came (live
            // 2026-11-19: the bow abilities' replay had to rebuild most input bits from the
            // other fields), its mask and its scaled stick bytes (live 2026-11-22: a game pad
            // player's records read no stick and no move keys while the player walked).
            tracing::debug!(
                player = player.number,
                counter,
                forward = intent.forward,
                right = intent.right,
                stick = ?intent.stick,
                jump = intent.jump,
                dodge = intent.dodge,
                block = intent.block,
                attack = ?record.attack_key(),
                action = ?record.slayer_input(),
                body = ?tracked.position,
                camera_body = ?tracked.camera_body,
                resynced = tracked.resynced,
                camera = ?view.map(|view| view.camera),
                view_yaw = view.map(|view| view.yaw),
                view_pitch = view.map(|view| view.pitch),
                boom_m = player.tracked.camera_boom_m(),
                inputs = ?record.slots.values,
                mask = record.mask,
                stick_bytes = ?record.slots.bytes,
                "input record"
            );
            if tracked.consistent && tracked.on_floor {
                walked.push(tracked.position);
            }
            next = Some(tracked.position);
        }
        if held && read_any {
            return Some((Ok(GroundCheck::Checked), server_at));
        }
        let next = next?;
        for at in walked {
            self.walked_floor.walked(at);
        }
        self.sheathe_in_deep_water(entity, next, now_ms);
        // Retail sends the lock id on row 3 of the newest input while the lock is held, including
        // movement records that are not an attack.
        if let Some(target) = records.first().and_then(InputRecord::lock_target)
            && let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
        {
            vitals.set_lock_target(Some(target));
        }
        let result = self.move_to(connection, next, now_ms);
        if let Some(footing) = self.footing_of(entity)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player.footing = footing;
        }
        Some((result, next))
    }

    /// The ground and water under player `entity`'s body where the server has it, over its
    /// ground with the solids shown to it ([`Footing`]): what its next own state tells its
    /// client when it changed.
    fn footing_of(&self, entity: Entity) -> Option<Footing> {
        let at = self.world.get::<Body>(entity)?.motion.position();
        let solids = self.world.get::<Player>(entity)?.solids.clone();
        let sea_level_m = self.settings.ocean_level_m;
        Some(match solids {
            Some(solids) => Footing::of(&LevelGround::new(&*self.ground, solids), at, sea_level_m),
            None => Footing::of(&*self.ground, at, sea_level_m),
        })
    }

    /// The server puts player `entity` at `to` at `now_ms`, facing `facing` when given: its
    /// next own state moves its client there ([`OwnTeleport`]), a push on it ends, and its body
    /// lands as `placement` says. The last grounded place is the new one when it stands there,
    /// none when it drops: a later move back never goes to where it stood before (live
    /// 2026-11-07: refused moves after a fast travel put the player back at the shrine it left).
    fn place_player(
        &mut self,
        entity: Entity,
        to: Position,
        facing: Option<f32>,
        placement: Placement,
        now_ms: u64,
    ) {
        if let Some(mut body) = self.world.get_mut::<Body>(entity) {
            body.motion = Motion::new(to, now_ms, &self.settings.limits);
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.moved = true;
            player.move_facing = facing;
            player.push = None;
            player.refused_since_ms = None;
            match placement {
                Placement::Stand => {
                    player.tracked.stand_at(to);
                    player.last_grounded = Some(to);
                }
                Placement::Drop => {
                    player.tracked.drop_at(to);
                    player.last_grounded = None;
                }
            }
        }
        self.note_placement(entity, now_ms);
    }

    /// Removes a player.
    pub fn leave(&mut self, connection: &ConnectionRef) -> Option<Departure> {
        let entity = *self.by_connection.get(connection)?;
        // A leave of a running arena match bars the queue: the saved departure holds it.
        self.arena_left_sim(entity);
        // An expedition keeps the player's place offline until it comes again.
        self.expedition_went_offline(entity);
        let departure = self.departure(entity);
        self.remove_player(connection, entity);
        departure
    }

    /// Takes the player `entity` of `connection` out of this world, with its tutorial.
    fn remove_player(&mut self, connection: &ConnectionRef, entity: Entity) {
        // Undying (T083): its last coin and item changes are logged before it goes.
        self.record_leaving_changes(entity);
        self.by_connection.remove(connection);
        if let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) {
            nw_messages::release_raw_id(self.raw_ids, number);
            self.quests.remove(&number);
            self.economy_left(number);
            if let Some(tutorial) = self.tutorials.remove(&number) {
                tutorial.end(&mut self.mobs);
            }
        }
        self.queue_left_sim(entity);
        self.arena_left_sim(entity);
        self.expedition_left_sim(entity);
        self.despawn_camp(entity);
        self.despawn_houses(entity);
        self.world.despawn(entity);
    }

    /// Removes every player of a gateway.
    pub fn leave_gateway(&mut self, gateway: &BusId) -> Vec<Departure> {
        let connections: Vec<ConnectionRef> = self
            .by_connection
            .keys()
            .filter(|connection| connection.gateway == *gateway)
            .cloned()
            .collect();
        self.leave_all(&connections)
    }

    /// Removes a player that this sim took by the handoff `handoffs` that the sender then
    /// cancelled. The sender kept the player, so nothing is saved here. A player of another
    /// attempt stays. Returns whether it was removed.
    pub fn cancel(&mut self, connection: &ConnectionRef, handoffs: u64) -> bool {
        let Some(&entity) = self.by_connection.get(connection) else {
            return false;
        };
        let same_attempt = self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.handoffs == handoffs);
        if same_attempt {
            self.remove_player(connection, entity);
        }
        same_attempt
    }

    /// The answer to the handoff of the player of `connection` at `now_ms`.
    pub fn handoff_done(
        &mut self,
        connection: &ConnectionRef,
        accepted: bool,
        now_ms: u64,
    ) -> HandoffEnd {
        let Some(&entity) = self.by_connection.get(connection) else {
            return HandoffEnd::Gone;
        };
        if accepted {
            self.remove_player(connection, entity);
            return HandoffEnd::Moved;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.frozen = false;
            player.no_handoff_before_ms = now_ms.saturating_add(self.settings.handoff_retry_ms);
        }
        HandoffEnd::Kept
    }

    /// Takes a new cell table. When it does not name this sim with its generation, the sim owns
    /// no cell and every player leaves (M5 spec section 3.6); their departures are returned.
    ///
    /// # Errors
    ///
    /// Returns [`TableError::WrongSize`] for a table that does not fit the level; the last table
    /// stays.
    pub fn set_table(&mut self, table: &CellTable) -> Result<Vec<Departure>, TableError> {
        // Undying (T060): another layer's table is not for this sim; its own layer's table names
        // the other layers' sims without cells, so neighbours, ghosts and hits stay in the layer.
        if table.layer != self.settings.layer {
            // A tutorial or instance sim keeps them for its exits to the other layers.
            if self.instance_sim || self.is_tutorial() {
                self.keep_other_table(table);
            }
            return Ok(Vec::new());
        }
        if self.applied_table.as_ref() == Some(table) {
            return Ok(Vec::new());
        }
        let departures = self.apply_table(table)?;
        self.applied_table = Some(table.clone());
        self.drop_gone_layers();
        Ok(departures)
    }

    /// Applies the new cell table `table` ([`SimWorld::set_table`]).
    fn apply_table(&mut self, table: &CellTable) -> Result<Vec<Departure>, TableError> {
        if self.instance_sim {
            // An instance sim owns its instance's spawns (its whole level, or the frame of an
            // instance on a part of the open world); from the table it needs only the
            // open-world sims its exits hand players to (looked up at each exit).
            self.spawn_instance_mobs(false);
            return Ok(Vec::new());
        }
        if self.is_tutorial() {
            // A tutorial sim owns its whole private level and is in no open-world table; from the
            // table it needs only the sim its exit hands players to.
            self.mob_changes.add(self.mobs.set_cells(|_| true));
            self.recheck_timed_spawns();
            self.exit_targets = StartBeach::ALL
                .into_iter()
                .filter_map(|beach| Some((beach, owner_in(table, beach.start())?)))
                .collect();
            return Ok(Vec::new());
        }
        let bounds = self.settings.bounds;
        let grid = CellGrid::new(bounds.max_x, bounds.max_y, table.cell_size_m)
            .ok()
            .filter(|grid| grid.columns() == table.columns && grid.rows() == table.rows)
            .ok_or(TableError::WrongSize)?;
        let owners =
            CellOwners::from_cells(grid, table.owners.clone()).ok_or(TableError::WrongSize)?;
        let me = table
            .sims
            .iter()
            .position(|slot| *slot == self.me)
            .and_then(|index| u16::try_from(index).ok());
        let Some(me) = me else {
            self.cells = None;
            self.mob_changes.add(self.mobs.set_cells(|_| false));
            self.drop_foreign_gm();
            let everyone: Vec<ConnectionRef> = self.by_connection.keys().cloned().collect();
            return Ok(self.leave_all(&everyone));
        };
        self.mob_changes.add(
            self.mobs
                .set_cells(|position| owners.owner_at(position) == Some(me)),
        );
        self.recheck_timed_spawns();
        self.cells = Some(Cells {
            owners,
            sims: table.sims.clone(),
            me,
        });
        self.drop_foreign_gm();
        Ok(Vec::new())
    }

    /// The ghosts of another sim, received at `now_ms`; positions that are not finite are left
    /// out.
    pub fn set_ghosts(&mut self, from: &BusId, entities: Vec<Ghost>, now_ms: u64) {
        if *from == self.me.id {
            return;
        }
        let entities = entities
            .into_iter()
            .filter(|ghost| ghost.position.is_finite())
            .map(|ghost| ReceivedGhost {
                entity: ghost.entity,
                position: Position::from(ghost.position),
                mob: ghost.mob,
                player: ghost.player,
            })
            .collect();
        self.ghosts.insert(
            from.clone(),
            ReceivedGhosts {
                received_ms: now_ms,
                entities,
            },
        );
    }

    /// Holds the owner's raw id of each ghost in `gde_refs` (another sim's
    /// [`nw_bus::Ghosts::gde_refs`]),
    /// so this sim's clients see the entity by the same id. A ghost whose owner gave it a new id
    /// (a respawn) gets a new card in every view.
    pub fn adopt_ghost_ids(&mut self, gde_refs: &[(u64, [u8; nw_messages::RAW_ID_LEN])]) {
        for &(entity, gde_ref) in gde_refs {
            match nw_messages::adopt_raw_id(self.raw_ids, entity, gde_ref) {
                Ok(adopted) => {
                    self.ghost_ids.insert(entity);
                    if adopted == Adopted::Renewed {
                        self.recard(entity);
                    }
                }
                Err(refusal) => tracing::warn!(entity, %refusal, "ghost id not adopted"),
            }
        }
    }

    /// Releases the ids of the ghosts that no other sim sends any more, unless the entity is this
    /// sim's own now (a player it took).
    fn release_ghost_ids(&mut self) {
        let sent: HashSet<u64> = self
            .ghosts
            .values()
            .flat_map(|ghosts| &ghosts.entities)
            .map(|ghost| ghost.entity)
            .collect();
        let gone: Vec<u64> = self
            .ghost_ids
            .iter()
            .copied()
            .filter(|entity| !sent.contains(entity))
            .collect();
        for entity in gone {
            self.ghost_ids.remove(&entity);
            let own = self.mobs.health(entity).is_some()
                || self
                    .world
                    .query::<&Player>()
                    .iter(&self.world)
                    .any(|player| player.number == entity);
            if !own {
                nw_messages::release_raw_id(self.raw_ids, entity);
            }
        }
    }

    /// The ids of the mobs that left end with them; a respawned mob is a new spawn with a new
    /// id, and every client that had its old card stops that slot and gets a new card (GDE id
    /// note, "Dynamic entities": retail gave 654 respawns a new `GdeRef` and card, and never
    /// showed a dead mob's id alive again). A mob that fell asleep starts a new timeline: when a
    /// player comes near again it shows as living, without `Spawn` (Undying T520); a respawn
    /// or a new GM or summoned mob plays `Spawn` when it is in view at once.
    fn end_mob_ids(&mut self, server_time: u64) {
        for entity in self.mobs.take_left() {
            nw_messages::release_raw_id(self.raw_ids, entity);
        }
        let mut born = self.mobs.take_born();
        for entity in self.mobs.take_respawned() {
            nw_messages::renew_raw_id(entity);
            self.recard(entity);
            born.push(entity);
        }
        self.mob_timelines.born(born, server_time);
        for entity in self.mobs.take_slept() {
            self.mob_timelines.forget(entity);
        }
    }

    /// Sends each slice trigger a mob ran (3135) to every client that has the mob's card
    /// (Inferred: the captures hold one client each, so whether retail sends it to all of them is
    /// Unknown; oquests triggers note, section 1.3).
    fn send_mob_triggers(&mut self) {
        let triggers = self.mobs.take_triggers();
        if triggers.is_empty() {
            return;
        }
        let viewers: Vec<(ConnectionRef, Vec<u64>)> = self
            .world
            .query::<&Player>()
            .iter(&self.world)
            .map(|player| {
                (
                    player.connection.clone(),
                    player.slots.assigned().keys().copied().collect(),
                )
            })
            .collect();
        for (mob, trigger) in triggers {
            let address = TriggerAddress {
                child: trigger.child,
                component: trigger.component,
            };
            let message =
                ServerMessage::SyncExecuteEntities(SyncExecuteEntitiesMsg::of(address, mob));
            for (connection, shown) in &viewers {
                if shown.contains(&mob) {
                    self.send_reliable(connection.clone(), &message);
                }
            }
        }
    }

    /// Every client that has a card of `entity` stops its slot and gets a new card in a new slot,
    /// with the entity's views shown afresh.
    fn recard(&mut self, entity: u64) {
        let mut query = self.world.query::<&mut Player>();
        for mut player in query.iter_mut(&mut self.world) {
            player.slots.restart(entity);
        }
        self.mob_timelines.forget(entity);
        self.mob_health_shown.remove(&entity);
        self.look_targets.remove(&entity);
        self.boss_phases_shown.remove(&entity);
        self.invulnerable_shown.remove(&entity);
    }

    /// The ghost `entity` and the sim it belongs to.
    fn ghost(&self, entity: u64) -> Option<(&BusId, ReceivedGhost)> {
        self.ghosts.iter().find_map(|(owner, ghosts)| {
            ghosts
                .entities
                .iter()
                .find(|ghost| ghost.entity == entity)
                .map(|ghost| (owner, *ghost))
        })
    }

    /// The admin snapshot: every player of this sim, every awake mob, and mobs by state (admin
    /// tools spec section 5).
    pub fn snapshot(&mut self) -> (Vec<SnapPlayer>, Vec<SnapMob>, [u32; MOB_STATES]) {
        let mut query = self.world.query::<(&Player, &Body, &Vitals)>();
        let players = query
            .iter(&self.world)
            .map(|(player, body, vitals)| {
                let at = body.motion.position();
                SnapPlayer {
                    entity: player.number,
                    name: player.name.clone(),
                    x: at.x,
                    y: at.y,
                    z: at.z,
                    dead: vitals.health.is_dead(),
                    frozen: player.frozen,
                    health: vitals.health.current(),
                    max_health: vitals.health.max(),
                    target_entity: None,
                }
            })
            .collect();
        let (mobs, counts) = self.mobs.snapshot();
        (players, mobs, counts)
    }

    /// Every awake mob of this sim and every mob ghost: entity number, position and state. An
    /// asleep mob has no player within its wake radius, so it is in no player's view or reach.
    pub(super) fn mob_states(&self) -> impl Iterator<Item = (u64, Position, MobGhost)> + '_ {
        self.ghosts
            .values()
            .flat_map(|ghosts| &ghosts.entities)
            .filter_map(|ghost| ghost.mob.map(|state| (ghost.entity, ghost.position, state)))
            .chain(self.mobs.awake_states())
    }

    /// Undying (loop3): [`Self::mob_states`] without the states: each mob's place and health.
    pub(super) fn mob_places(&self) -> impl Iterator<Item = (u64, Position, u32)> + '_ {
        self.ghosts
            .values()
            .flat_map(|ghosts| &ghosts.entities)
            .filter_map(|ghost| ghost.mob.map(|state| (ghost.entity, ghost.position, state.health)))
            .chain(
                self.mobs
                    .awake_with_spawns()
                    .map(|(entity, mob, _)| (entity, mob.position, mob.health.current())),
            )
    }

    /// What the cell tables did to the mobs since the last call.
    pub fn take_mob_changes(&mut self) -> MobChanges {
        std::mem::take(&mut self.mob_changes)
    }

    /// What the players did that leaderboard stats count, since the last call.
    pub fn take_stat_events(&mut self) -> Vec<StatEvent> {
        std::mem::take(&mut self.stat_events)
    }

    /// Brain steps and player wake scans of the mobs since the start.
    pub fn mob_work(&self) -> (u64, u64) {
        (self.mobs.brain_runs(), self.mobs.wake_scans())
    }

    /// Mobs by state.
    pub fn mob_counts(&self) -> [(MobState, usize); MobState::ALL.len()] {
        self.mobs.counts()
    }

    /// Ghosts of other sims.
    pub fn ghosts(&self) -> usize {
        self.ghosts
            .values()
            .map(|ghosts| ghosts.entities.len())
            .sum()
    }

    /// Every player's character and position, for the periodic save, with the items that
    /// changed since the last save.
    pub fn positions(&mut self) -> Vec<Departure> {
        self.positions_where(|_| true)
    }

    /// The departures of the players of `characters` with what changed since their last save
    /// ([`SimWorld::positions`]).
    pub fn positions_of(&mut self, characters: &[Uuid]) -> Vec<Departure> {
        self.positions_where(|character| characters.contains(&character))
    }

    /// The departures of the players whose character `picked` picks, with what changed since
    /// their last save.
    fn positions_where(&mut self, picked: impl Fn(Uuid) -> bool) -> Vec<Departure> {
        let saves = !self.is_tutorial();
        let quests = &self.quests;
        let now_ms = self.last_now_ms;
        let mut query = self.world.query::<(&mut Player, &Body)>();
        query
            .iter_mut(&mut self.world)
            .filter(|(player, _)| picked(player.character))
            .map(|(mut player, body)| {
                let items = player
                    .gear
                    .as_mut()
                    .filter(|_| saves)
                    .and_then(Gear::take_unsaved);
                let changed = saves && std::mem::take(&mut player.quests_unsaved);
                let saved_quests = changed.then(|| quests_of(quests, now_ms, &player));
                let progression = saves.then(|| player.take_unsaved_progression()).flatten();
                departure_of(&player, body, items, saved_quests, progression)
            })
            .collect()
    }

    /// Every player's departure with all its items, for the saves at shutdown.
    pub fn departures(&self) -> Vec<Departure> {
        self.by_connection
            .values()
            .filter_map(|entity| self.departure(*entity))
            .collect()
    }

    /// One tick: handoffs to start, ghost lists for other sims, a bundle for every player that
    /// is not frozen, and a `TimeSynchMsg` when one is due.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when a message cannot be encoded.
    pub fn tick(&mut self, now_ms: u64, server_time: u64) -> Result<TickOutput, MessageError> {
        self.last_now_ms = now_ms;
        // Undying (T270): a late tick holds lag-prone refusals off the flag score.
        self.anti_cheat.tick(now_ms);
        let ghosts_started = Instant::now();
        let ttl = self.settings.ghost_ttl_ms;
        self.ghosts
            .retain(|_, ghosts| now_ms.saturating_sub(ghosts.received_ms) <= ttl);
        self.release_ghost_ids();
        let handoffs = self.start_handoffs(now_ms);
        let ghosts = self.ghosts_out();
        let ghost_seconds = ghosts_started.elapsed().as_secs_f64();
        // Undying (T405): an empty instance sleeps.
        if self.instance_asleep(now_ms) {
            self.server_ms = server_time;
            return Ok(TickOutput {
                messages: self.take_messages(),
                handoffs,
                ghosts,
                deaths: std::mem::take(&mut self.deaths),
                script_log: self.take_script_log(),
                ..TickOutput::default()
            });
        }
        let mobs_started = Instant::now();
        self.hold_timed_spawns(server_time);
        let mut swings = self.tick_mobs(now_ms);
        self.end_mob_ids(server_time);
        self.send_mob_triggers();
        swings.append(&mut self.scripted_swings);
        let intents = self.swings_landing(swings, now_ms, server_time);
        let mut mob_hits = self.mob_hits(intents, now_ms);
        mob_hits.extend(self.mob_shots_due(now_ms));
        let mob_seconds = mobs_started.elapsed().as_secs_f64();
        let gameplay_started = Instant::now();
        let mut play = crate::tail_trace::PlayClock::new();
        let places: Vec<(u64, Position)> =
            self.mob_places().map(|(mob, at, _)| (mob, at)).collect();
        self.mob_trails.record(now_ms, places.into_iter());
        // Undying (T390): the players' places too, for the look-back of a PvP hit.
        let players: Vec<(u64, Position)> = self
            .world
            .query::<(&Player, &Body)>()
            .iter(&self.world)
            .map(|(player, body)| (player.number, body.motion.position()))
            .collect();
        self.player_trails.record(now_ms, players.into_iter());
        play.part(0);
        let mut player_attacks = self.player_swings_due(now_ms);
        play.part(1);
        self.tick_tutorials(now_ms);
        play.part(2);
        self.tick_quests(now_ms);
        play.part(3);
        self.detect_quest_objects(now_ms);
        play.part(4);
        self.tick_events(now_ms);
        play.part(5);
        self.tick_boss_fights(now_ms);
        self.tick_linked_bosses(now_ms);
        self.tick_boss_phases(now_ms);
        play.part(6);
        self.tick_dungeon_script(now_ms);
        self.solve_puzzles_due(now_ms);
        play.part(7);
        self.tick_scripts(now_ms);
        play.part(8);
        self.drink_due(now_ms, server_time);
        self.tick_item_effects(server_time);
        self.tick_stamina(now_ms);
        self.server_ms = server_time;
        self.hold_jailed(now_ms);
        self.tick_day_phase();
        play.part(9);
        self.tick_pvp_flags(now_ms);
        self.tick_duels();
        self.tick_camp_raids();
        self.tick_arena();
        self.tick_catacombs();
        self.tick_expedition_mode();
        self.tick_effect_areas();
        self.tick_afflictions();
        self.tick_war_fight();
        self.tick_control_points();
        self.tick_town_stations();
        self.tick_invasion();
        play.part(10);
        player_attacks.extend(self.tick_turrets(now_ms));
        self.tick_queue();
        self.tick_afk(now_ms);
        self.tick_earn(now_ms);
        self.tick_gear_attributes();
        self.tick_max_health();
        self.tick_status_effects(now_ms);
        self.tick_deaths_door(now_ms);
        self.tick_falls(now_ms);
        self.tick_mounts(now_ms);
        self.tick_quick_courses(now_ms);
        self.tick_experience_boosts();
        self.tick_hands(now_ms, server_time);
        self.tick_pushes(now_ms);
        self.tick_mob_pushes(now_ms);
        play.part(11);
        self.gathers_due(now_ms);
        self.bury_corpses(now_ms);
        let bags_gone = self.bags.tick(now_ms);
        self.dropped_views_due(bags_gone, now_ms);
        self.loot_rights_due(server_time);
        self.crafts_due(now_ms);
        self.tick_fishing(now_ms);
        self.tick_music(now_ms);
        player_attacks.extend(self.tick_abilities(now_ms));
        mob_hits.extend(self.take_spell_area_mob_hits());
        self.tick_meta_achievements();
        self.tick_seasons();
        self.tick_travel(now_ms);
        self.tick_phasing();
        play.part(12);
        let gameplay_seconds = gameplay_started.elapsed().as_secs_f64();
        let bundles_started = Instant::now();
        let mut messages = self.take_messages();
        let bundled = self.bundles(now_ms, server_time)?;
        messages.extend(bundled.outgoing);
        messages.append(&mut self.after_bundles);
        let parts = TickParts {
            ghosts: ghost_seconds,
            mobs: mob_seconds,
            gameplay: gameplay_seconds,
            cards: bundled.cards_seconds,
            bundles: bundles_started.elapsed().as_secs_f64() - bundled.cards_seconds,
        };
        Ok(TickOutput {
            messages,
            handoffs,
            ghosts,
            mob_hits,
            player_attacks,
            deaths: std::mem::take(&mut self.deaths),
            script_log: self.take_script_log(),
            parts,
            bundle_members: bundled.members,
        })
    }

    /// Runs the mobs with the living players of this sim and the player ghosts of others; each
    /// mob reads the status effects held on it, and those its tree put on it join them.
    fn tick_mobs(&mut self, now_ms: u64) -> Vec<MobAttackIntent> {
        let mut seen: Vec<Seen> = Vec::new();
        // Undying (T364): no mob sees an Outpost Rush player in its own fort.
        let sheltered = self.outpost_rush_sheltered();
        let mut query = self.world.query::<(&Player, &Body, &Vitals)>();
        for (player, body, vitals) in query.iter(&self.world) {
            // A downed player stays a target: a mob's hit finishes it (retail `NH-MSQ-5.1`).
            if (vitals.health.is_dead() && !vitals.downed()) || sheltered.contains(&player.number) {
                continue;
            }
            seen.push(Seen {
                entity: player.number,
                position: body.motion.position(),
            });
        }
        let ghosts = self.ghosts.values().flat_map(|ghosts| &ghosts.entities);
        // A ghost player that died is no one's target either.
        for ghost in ghosts.filter(|ghost| {
            ghost.mob.is_none() && ghost.player.as_ref().is_none_or(|player| player.health > 0)
        }) {
            seen.push(Seen {
                entity: ghost.entity,
                position: ghost.position,
            });
        }
        self.share_mob_effects();
        // Undying (dng-amrine2): in an expedition a killed mob stays dead.
        let expedition = self
            .instance_run
            .as_ref()
            .is_some_and(|run| run.expedition().is_some());
        self.mobs.set_no_respawns(expedition);
        let intents = self
            .mobs
            .tick(&seen, now_ms, &*self.mob_ground, self.settings.tick_threads);
        self.add_tree_statuses();
        self.cast_mob_spells(now_ms);
        intents
    }

    /// Starts the tutorial of player `number` at `now_ms`; without the quest in the content
    /// there is none, and the tutorial ends at its exit.
    fn start_tutorial(&mut self, number: u64, now_ms: u64) {
        let Some(quest) = self.content.tutorial_quest.clone() else {
            return;
        };
        let (mut tutorial, orders) = Tutorial::start(
            number,
            quest,
            &self.content.tutorial_level,
            &mut self.mobs,
            now_ms,
        );
        // The expansion is in the player's first achievement state.
        if let Some(bit) = self.achievement_rules.expansion() {
            tutorial.achievement(bit, now_ms);
        }
        if let Some(old) = self.tutorials.insert(number, tutorial) {
            old.end(&mut self.mobs);
        }
        self.carry_out(number, orders, now_ms);
    }

    /// Undying (intro1): a new character that skipped the tutorial gets what a finished
    /// tutorial leaves (retail skip, ledger `Make_Characters`): no tutorial sword, its class kit
    /// worn, two potions, the lore and `SoleSurvivor02_Check`, the tutorial done and the
    /// beach's quest.
    fn start_on_beach(&mut self, number: u64, now_ms: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let time_ns = unix_ns(self.server_ms);
        let position = self.world.get::<Body>(entity).map(|body| body.motion.position());
        let mut worn = Vec::new();
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            let player = &mut *player;
            let kits = &self.content.kits;
            let bag = player
                .backstory
                .as_deref()
                .map(|backstory| kits.bag(backstory))
                .unwrap_or_default();
            if let Some(gear) = player.gear.as_mut() {
                gear.remove(TUTORIAL_SWORD, time_ns, ItemReason::Tutorial);
                for item in bag {
                    if !gear.add(item, 1, ItemReason::Tutorial) {
                        tracing::warn!(player = number, item = %item.item_id, "kit item not given");
                    }
                }
                worn = gear.wear_class_kit();
                if let Some(potion) = kits.item(encounter::CHEST_ITEM) {
                    gear.renew(
                        potion,
                        (encounter::CHEST_QUANTITY, QUICK_SLOT_1),
                        time_ns,
                        ItemReason::Quest,
                    );
                }
            }
            for id in encounter::LEAVING_LORE
                .iter()
                .copied()
                .chain([SKIPPED_TUTORIAL_CHECK])
            {
                player.flow.set_achievement(&self.achievement_rules, id);
            }
            if !player.done_quests.iter().any(|done| done == TUTORIAL_OBJECTIVE) {
                player.done_quests.push(TUTORIAL_OBJECTIVE.to_owned());
            }
        }
        let Some(position) = position else {
            return;
        };
        let objective = StartBeach::nearest(position).objective();
        tracing::info!(player = number, objective, ?worn, "new character starts on the beach");
        if let Err(refusal) = self.start_quest(number, objective, now_ms) {
            tracing::debug!(player = number, ?refusal, "no open-world quest");
        }
    }

    /// `!ftue`: the tutorial of player `number` starts again at `now_ms` and goes to `stage`
    /// with the player's archetype bag ([`Tutorial::skip_to`]); `None` when the player has no
    /// tutorial on this sim.
    fn skip_tutorial(&mut self, number: u64, stage: FtueStage, now_ms: u64) -> Option<()> {
        if !self.tutorials.contains_key(&number) {
            return None;
        }
        let entity = self.player_by_number(number)?;
        let bag: Vec<String> = self
            .world
            .get::<Player>(entity)?
            .backstory
            .as_deref()
            .map(|backstory| {
                self.content
                    .kits
                    .bag(backstory)
                    .iter()
                    .map(|item| item.item_id.clone())
                    .collect()
            })
            .unwrap_or_default();
        self.start_tutorial(number, now_ms);
        let names: Vec<&str> = bag.iter().map(String::as_str).collect();
        let mut orders: Vec<Order> = bag.iter().map(|id| Order::GiveItem(id.clone(), 1)).collect();
        let tutorial = self.tutorials.get_mut(&number)?;
        orders.extend(tutorial.skip_to(
            stage,
            &names,
            &mut self.mobs,
            &self.content.kill_types,
            now_ms,
        ));
        self.carry_out(number, orders, now_ms);
        self.update_quest_tracker(number);
        Some(())
    }

    /// Runs the tutorials with their players' positions.
    fn tick_tutorials(&mut self, now_ms: u64) {
        let numbers: Vec<u64> = self.tutorials.keys().copied().collect();
        for number in numbers {
            let position = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Body>(entity))
                .map(|body| body.motion.position());
            let alive = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Vitals>(entity))
                .is_some_and(|vitals| !vitals.health.is_dead());
            let (Some(position), Some(tutorial)) = (position, self.tutorials.get_mut(&number))
            else {
                continue;
            };
            tutorial.player_alive(alive);
            let mut orders =
                tutorial.tick(&mut self.mobs, &self.content.kill_types, position, now_ms);
            // Items the player already holds meet the item tasks that start later.
            let carried = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Player>(entity))
                .and_then(|player| player.gear.as_ref().map(Gear::carried))
                .unwrap_or_default();
            if let Some(tutorial) = self.tutorials.get_mut(&number) {
                orders.extend(tutorial.sync_held(&held_items(&carried), &mut self.mobs, now_ms));
            }
            self.carry_out(number, orders, now_ms);
            self.update_quest_tracker(number);
            // Undying: the quest ended and the client did not ask to leave.
            let leave = self
                .tutorials
                .get_mut(&number)
                .is_some_and(|tutorial| tutorial.leave_due(now_ms));
            if leave {
                if let Some(entity) = self.player_by_number(number) {
                    if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                        if player.leave_at_ms.is_none() {
                            tracing::info!(player = number, "tutorial: leaving without the client asking");
                            player.leave_at_ms = Some(now_ms.saturating_add(LEAVE_DELAY_MS));
                            let answers = player.flow.leave();
                            let connection = player.connection.clone();
                            send_now(&mut self.combat_messages, &connection, &answers);
                        }
                    }
                }
            }
        }
    }

    /// The running quests of player `number`.
    fn quests_of_player(&self, number: u64) -> &[ActiveQuest] {
        self.quests.get(&number).map_or(&[][..], Vec::as_slice)
    }

    /// The journal of player `entity`'s client, made when it has none yet: its lists go on above
    /// the ones the client has, after the objectives the player finished.
    fn journal_of(player: &mut Player) -> &mut QuestTracker {
        let number = player.number;
        let shown = player.tracker_shown();
        let pin = player.auto_pin;
        let done: Vec<&str> = player.done_quests.iter().map(String::as_str).collect();
        let fresh = QuestTracker::new(number)
            .after(&done)
            .above(shown)
            .with_auto_pin(pin);
        player.quest.get_or_insert(fresh)
    }

    /// Gives the journal of player `number` its tutorial's or its quests' task lists; a quest
    /// that finished is completed, unless it waits for its turn-in at its NPC (retail: the
    /// client asks to complete it, 794, when the player talks to the NPC).
    fn update_quest_tracker(&mut self, number: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let lists: Vec<(String, Vec<TaskProgress>, bool)> =
            if let Some(tutorial) = self.tutorials.get(&number) {
                vec![(
                    TUTORIAL_OBJECTIVE.to_owned(),
                    tutorial.progress(),
                    tutorial.finished(),
                )]
            } else {
                self.quests_of_player(number)
                    .iter()
                    .map(|quest| {
                        let waits = quest.def.turn_in.is_some();
                        (
                            quest.def.id.clone(),
                            quest.run.progress(),
                            quest.run.finished() && !waits,
                        )
                    })
                    .collect()
            };
        if lists.is_empty() {
            return;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            let journal = Self::journal_of(&mut player);
            for (objective, tasks, finished) in &lists {
                journal.update(objective, tasks.clone(), *finished);
            }
        }
        if self.tutorials.contains_key(&number) {
            return;
        }
        for (objective, _, finished) in &lists {
            if *finished {
                self.complete_quest(number, objective);
            }
        }
    }

    /// Player `number` accepts quest `objective` at an NPC (3772): it starts when the journal
    /// holds fewer quests of its kind than the kind's limit (`javelin.objectives-max-*`, the
    /// client checks the same limit before it asks). A quest the game starts by itself, as the
    /// next step of a chain, goes through [`SimWorld::start_quest`] and is never refused by a
    /// limit, so a full journal cannot break a chain.
    pub(crate) fn accept_quest(
        &mut self,
        number: u64,
        objective: &str,
        take: Option<MissionTake>,
        now_ms: u64,
    ) -> Result<(), QuestRefusal> {
        let def = self
            .content
            .quests
            .quest(objective)
            .ok_or(QuestRefusal::NoQuest)?;
        let faction = self
            .player_by_number(number)
            .and_then(|entity| self.world.get::<Player>(entity))
            .map_or(nw_content::factions::NO_FACTION, |player| {
                player.faction.faction
            });
        if !nw_content::factions::faction_requirement_met(def.required_faction.as_deref(), faction)
        {
            return Err(QuestRefusal::Faction);
        }
        if let Some(schedule) = def.schedule.as_deref()
            && !self.schedule_admits(schedule, self.unix_now_ms())
        {
            return Err(QuestRefusal::ScheduleClosed);
        }
        if let Some(group) = def.limit_group {
            let limit = self.content.gameplay.objective_limits.limit(group);
            let running = self
                .quests_of_player(number)
                .iter()
                .filter(|quest| quest.def.limit_group == Some(group))
                .count();
            if u64::try_from(running).unwrap_or(u64::MAX) >= limit {
                return Err(QuestRefusal::Full);
            }
        }
        self.begin_quest(number, objective, take, now_ms)
    }

    /// Starts the artifact objective of item `item_id` for player `number` when the player
    /// equips it (`OnEquipObjectiveID`; Inferred from the column: every artifact ledger shows
    /// the objectives already held at login), in the artifact quests' journal limit
    /// (`javelin.objectives-max-artifact-quests`). One the player runs or finished stays as it is.
    fn start_artifact_objective(&mut self, number: u64, item_id: &str, now_ms: u64) {
        let Some(objective) = self
            .content
            .artifact_objectives
            .of_item(item_id)
            .map(str::to_owned)
        else {
            return;
        };
        match self.accept_quest(number, &objective, None, now_ms) {
            Ok(()) | Err(QuestRefusal::Active | QuestRefusal::Done) => {}
            Err(refusal) => {
                tracing::debug!(
                    player = number,
                    objective,
                    ?refusal,
                    "no artifact objective"
                );
            }
        }
    }

    /// Starts quest `objective` for player `number`, as [`SimWorld::begin_quest`] without a
    /// mission take.
    pub(crate) fn start_quest(
        &mut self,
        number: u64,
        objective: &str,
        now_ms: u64,
    ) -> Result<(), QuestRefusal> {
        self.begin_quest(number, objective, None, now_ms)
    }

    /// Starts quest or mission `objective` (a mission taken as `take`) for player `number` (admin studio spec section 6.3) next to the
    /// quests the player runs: not while the tutorial runs, not twice at once, and a finished one
    /// only again when it is repeatable.
    fn begin_quest(
        &mut self,
        number: u64,
        objective: &str,
        take: Option<MissionTake>,
        now_ms: u64,
    ) -> Result<(), QuestRefusal> {
        let entity = self
            .player_by_number(number)
            .ok_or(QuestRefusal::NoPlayer)?;
        let def = self
            .content
            .quests
            .quest(objective)
            .ok_or(QuestRefusal::NoQuest)?;
        let running = self
            .quests_of_player(number)
            .iter()
            .any(|quest| quest.def.id.eq_ignore_ascii_case(&def.id));
        if running || self.tutorials.contains_key(&number) {
            return Err(QuestRefusal::Active);
        }
        let done = self
            .world
            .get::<Player>(entity)
            .map(|player| player.done_quests.clone())
            .unwrap_or_default();
        if !def.repeatable && done.iter().any(|id| id.eq_ignore_ascii_case(&def.id)) {
            return Err(QuestRefusal::Done);
        }
        let owner = crate::objectives::RunOwner {
            player: number,
            quest: def.id.clone(),
        };
        let (mut run, effects) = ObjectiveRun::start_owned(Arc::clone(&def.tree), now_ms, owner);
        if let Some(run_of_instance) = self.instance_run.as_ref() {
            run.in_game_mode(run_of_instance.game_mode());
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            Self::journal_of(&mut player);
            // A repeated quest leaves the done list while it runs: the database keeps one row
            // per objective, active or done.
            player
                .done_quests
                .retain(|id| !id.eq_ignore_ascii_case(&def.id));
            player.quests_unsaved = true;
        }
        let id = def.id.clone();
        let record = record_of(&def, take);
        self.quests
            .entry(number)
            .or_default()
            .push(ActiveQuest { def, run, take });
        self.quest_effects(number, effects, now_ms);
        let tasks = self
            .quests_of_player(number)
            .iter()
            .find(|quest| quest.def.id == id)
            .map(|quest| quest.run.progress());
        if let Some(tasks) = tasks
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(journal) = player.quest.as_mut()
        {
            journal.accept(&id, record, tasks);
        }
        self.update_quest_tracker(number);
        Ok(())
    }

    /// Goes on with quest `objective`'s run `run` of player `number`, who came from another sim or
    /// logged in again: the first own card on this sim sends it. A run that no longer fits the
    /// quest's tree (a design change) is dropped.
    fn resume_quest(&mut self, number: u64, objective: &str, run: &QuestRun, now_ms: u64) {
        let Some(def) = self.content.quests.quest(objective) else {
            tracing::warn!(
                player = number,
                objective,
                "saved quest is not in the content"
            );
            return;
        };
        let owner = crate::objectives::RunOwner {
            player: number,
            quest: def.id.clone(),
        };
        let Some(quest) = ObjectiveRun::resume(Arc::clone(&def.tree), run, now_ms)
            .map(|quest| quest.owned_by(owner))
        else {
            tracing::warn!(
                player = number,
                objective,
                "saved quest run does not fit the quest tree"
            );
            return;
        };
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let tasks = quest.progress();
        // A finished quest's end states went out from the other sim; it does not join the
        // journal. One that waits for its turn-in goes on waiting.
        let finished = quest.finished() && def.turn_in.is_none();
        let id = def.id.clone();
        let record = record_of(&def, run.mission);
        self.quests.entry(number).or_default().push(ActiveQuest {
            def,
            run: quest,
            take: run.mission,
        });
        if finished {
            self.complete_quest(number, &id);
            return;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            Self::journal_of(&mut player).resume(&id, record, tasks);
        }
    }

    /// Starts objective `objective` for player `number` for a quest's `TaskObjective`, as a chain
    /// step; one done before (and not repeatable) is done for the task at once.
    fn start_tracked_objective(&mut self, number: u64, objective: &str, now_ms: u64) {
        match self.start_quest(number, objective, now_ms) {
            Ok(()) => {}
            Err(QuestRefusal::Done) => {
                self.quest_event(number, Event::ObjectiveDone(objective), now_ms);
            }
            Err(refusal) => {
                tracing::debug!(player = number, objective, %refusal, "tracked objective not started");
            }
        }
    }

    /// Ends the finished quest `objective` of player `number`: it joins the done list, its
    /// achievement is set, the achievements of its temporary unlocks are cleared, its rewards go
    /// to the player (the coins and experience of its success game event, its items into the bag,
    /// and the event's standing, categorical progression and achievement), and the quests that
    /// track it hear of its end.
    fn complete_quest(&mut self, number: u64, objective: &str) {
        let Some(quests) = self.quests.get_mut(&number) else {
            return;
        };
        let Some(position) = quests
            .iter()
            .position(|quest| quest.def.id.eq_ignore_ascii_case(objective))
        else {
            return;
        };
        let quest = quests.remove(position);
        if quests.is_empty() {
            self.quests.remove(&number);
        }
        let reward = quest
            .def
            .success_event
            .as_deref()
            .and_then(|event| {
                let dice = &mut self.dice;
                self.content
                    .rewards
                    .rolled(event, &mut |below| dice.below(below))
            })
            .unwrap_or_default();
        tracing::info!(player = number, objective = %quest.def.id, "quest done");
        self.scripts.push(scripts::ScriptEvent::QuestDone {
            player: number,
            objective: quest.def.id.clone(),
        });
        if let Some(entity) = self.player_by_number(number)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            if !player
                .done_quests
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&quest.def.id))
            {
                player.done_quests.push(quest.def.id.clone());
            }
            player.quests_unsaved = true;
            if let Some(achievement) = &quest.def.achievement {
                player
                    .flow
                    .set_achievement(&self.achievement_rules, achievement);
            }
            for achievement in quest.run.temporary_unlocks() {
                player
                    .flow
                    .clear_achievement(&self.achievement_rules, &achievement);
            }
            quest_objects::grant(
                &mut player,
                (&reward, wallet::CoinReason::Quest),
                &self.content.gameplay,
            );
            // The turn-in takes back the items the quest had the player bring: the count each
            // task asks for, not every stack of the item.
            if let Some(gear) = player.gear.as_mut() {
                for (item, count) in quest.def.tree.returned_items() {
                    remove_quest_item(gear, &item, count, unix_ns(self.server_ms));
                }
            }
        }
        let success_event = quest.def.success_event.clone();
        if let Some(event) = success_event.as_deref() {
            self.grant_event_standing(number, event);
            self.grant_event_progression(number, event, self.last_now_ms);
            if quest.def.mission.is_some() {
                self.gain_mission_influence(number, &quest.def.id, event);
            }
        }
        if let Some(reward) = &quest.def.progression_reward {
            self.give_progression_reward(number, &quest.def.id, reward);
        }
        if quest.def.mission.is_some() {
            self.gain_project_points(number, &quest.def.id);
        }
        let items: Vec<(String, u32)> = quest.def.reward.into_iter().chain(reward.item).collect();
        self.give_loot(number, items, ItemReason::Quest, self.last_now_ms);
        self.quest_event(
            number,
            Event::ObjectiveDone(&quest.def.id),
            self.last_now_ms,
        );
        if let Some(entity) = self.player_by_number(number) {
            let mission = quest.def.mission.is_some();
            self.season_event(entity, seasons::SeasonEvent::QuestDone { mission });
        }
        // Another quest's step can wait for this success event (`09A_S5_SavePrivateer` on
        // `09A_S5_Success`, `Mission_Success_Procurer_T1`).
        if let Some(event) = success_event.as_deref() {
            self.quest_event(number, Event::GameEvent(event), self.last_now_ms);
        }
        // The end of a quest starts its `ObjectiveReward` objective (Observed, retail
        // `12a_side_17_marketboard` and `1625_0701_challengingpharaoh`: the client sent no
        // accept for them; Inferred: this cell started them, the only one that names them).
        if let Some(next) = quest.def.next_objective.as_deref()
            && let Err(refusal) = self.start_quest(number, next, self.last_now_ms)
        {
            tracing::debug!(player = number, objective = next, %refusal, "next objective not started");
        }
    }

    /// Drops the running quest of instance `instance` of player `number` (3836): it leaves the
    /// running quests and the journal without a reward and without joining the done list, so it
    /// can be taken again; its temporary unlocks are cleared as at its end.
    fn abandon_quest(&mut self, number: u64, instance: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let Some(quests) = self.quests.get_mut(&number) else {
            return;
        };
        let Some(position) = quests
            .iter()
            .position(|quest| instance_of(&quest.def.id, number) == instance)
        else {
            tracing::debug!(player = number, instance, "drop of a quest not running");
            return;
        };
        let quest = quests.remove(position);
        if quests.is_empty() {
            self.quests.remove(&number);
        }
        tracing::info!(player = number, objective = %quest.def.id, "quest dropped");
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            for achievement in quest.run.temporary_unlocks() {
                player
                    .flow
                    .clear_achievement(&self.achievement_rules, &achievement);
            }
            if let Some(journal) = player.quest.as_mut() {
                journal.abandon(&quest.def.id);
            }
            player.quests_unsaved = true;
        }
    }

    /// Resets quest `objective` of player `number` (GM `!questreset`): a running quest leaves the
    /// running quests and the journal as at a drop, the quest leaves the done list, and the
    /// achievements of the quest and of its unlock steps are cleared, so the player can take it
    /// again from its first step. The items and rewards it gave stay with the player, and the
    /// achievements its lock steps cleared stay cleared (their state before the quest is not
    /// kept). The client's journal lists a finished quest as done until its next login.
    pub(crate) fn reset_quest(&mut self, number: u64, objective: &str) -> Result<(), QuestRefusal> {
        let entity = self
            .player_by_number(number)
            .ok_or(QuestRefusal::NoPlayer)?;
        let def = self
            .content
            .quests
            .quest(objective)
            .ok_or(QuestRefusal::NoQuest)?;
        let running = self.quests.get_mut(&number).and_then(|quests| {
            let position = quests
                .iter()
                .position(|quest| quest.def.id.eq_ignore_ascii_case(&def.id))?;
            Some(quests.remove(position))
        });
        if self.quests.get(&number).is_some_and(Vec::is_empty) {
            self.quests.remove(&number);
        }
        let mut player = self
            .world
            .get_mut::<Player>(entity)
            .ok_or(QuestRefusal::NoPlayer)?;
        let done_before = player.done_quests.len();
        player
            .done_quests
            .retain(|id| !id.eq_ignore_ascii_case(&def.id));
        let was_done = player.done_quests.len() != done_before;
        if running.is_none() && !was_done {
            return Err(QuestRefusal::NotTaken);
        }
        for achievement in def
            .achievement
            .iter()
            .map(String::as_str)
            .chain(def.tree.unlocks())
        {
            player
                .flow
                .clear_achievement(&self.achievement_rules, achievement);
        }
        if let Some(journal) = player.quest.as_mut() {
            journal.abandon(&def.id);
            journal.forget(&def.id);
        }
        player.quests_unsaved = true;
        tracing::info!(player = number, objective = %def.id, "quest reset");
        self.update_quest_tracker(number);
        Ok(())
    }

    /// Undying: finishes quest `objective` of player `number` as if it was played and turned in
    /// (GM `!questdone`, a test shortcut). A quest that does not run starts first, refused as
    /// [`Self::start_quest`] refuses it (a done one that is not repeatable is
    /// [`QuestRefusal::Done`]). The achievements its unlock steps set for good are set, each one
    /// an event of the player's quests again; then the journal shows it completed and it ends as
    /// at its turn-in ([`Self::complete_quest`]): its rewards, its achievement, its success event
    /// and its next objective. What its steps do on the way is not done: their items and game
    /// events, and their temporary unlocks.
    pub(crate) fn finish_quest(
        &mut self,
        number: u64,
        objective: &str,
        now_ms: u64,
    ) -> Result<(), QuestRefusal> {
        let entity = self
            .player_by_number(number)
            .ok_or(QuestRefusal::NoPlayer)?;
        let def = self
            .content
            .quests
            .quest(objective)
            .ok_or(QuestRefusal::NoQuest)?;
        let runs = |world: &Self| {
            world
                .quests_of_player(number)
                .iter()
                .any(|quest| quest.def.id.eq_ignore_ascii_case(&def.id))
        };
        if !runs(self) {
            self.start_quest(number, &def.id, now_ms)?;
        }
        let unlocks: Vec<Effect> = def
            .tree
            .permanent_unlocks()
            .map(|achievement| Effect::Achievement(achievement.to_owned()))
            .collect();
        self.quest_effects(number, unlocks, now_ms);
        tracing::info!(player = number, objective = %def.id, "quest finished by a GM");
        // A quest that ended at its start or at the unlocks is done already.
        let Some(tasks) = self
            .quests_of_player(number)
            .iter()
            .find(|quest| quest.def.id.eq_ignore_ascii_case(&def.id))
            .map(|quest| quest.run.progress())
        else {
            return Ok(());
        };
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            Self::journal_of(&mut player).update(&def.id, tasks, true);
        }
        self.complete_quest(number, &def.id);
        self.update_quest_tracker(number);
        Ok(())
    }

    /// Feeds game event `event` to the quests of player `number`.
    fn quest_event(&mut self, number: u64, event: Event<'_>, now_ms: u64) {
        self.quest_event_where(number, |_| true, event, now_ms);
    }

    /// Sets achievement `achievement` of player `number` and feeds it to the player's quests.
    fn earn_achievement(&mut self, number: u64, achievement: &str, now_ms: u64) {
        if let Some(entity) = self.player_by_number(number)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player
                .flow
                .set_achievement(&self.achievement_rules, achievement);
        }
        self.quest_event(number, Event::AchievementSet(achievement), now_ms);
    }

    /// Feeds game event `event` to quest `objective` of player `number` only.
    fn quest_event_for(&mut self, number: u64, objective: &str, event: Event<'_>, now_ms: u64) {
        self.quest_event_where(
            number,
            |quest| quest.def.id.eq_ignore_ascii_case(objective),
            event,
            now_ms,
        );
    }

    fn quest_event_where(
        &mut self,
        number: u64,
        wanted: impl Fn(&ActiveQuest) -> bool,
        event: Event<'_>,
        now_ms: u64,
    ) {
        let Some(quests) = self.quests.get_mut(&number) else {
            return;
        };
        let effects: Vec<Effect> = quests
            .iter_mut()
            .filter(|quest| wanted(quest))
            .flat_map(|quest| quest.run.event(event, now_ms))
            .collect();
        self.mark_quests_unsaved(number);
        self.quest_effects(number, effects, now_ms);
    }

    fn mark_quests_unsaved(&mut self, number: u64) {
        if let Some(entity) = self.player_by_number(number)
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player.quests_unsaved = true;
        }
    }

    /// Carries out the `effects` of player `number`'s quests: achievements are set or cleared (a
    /// set one is an event of every quest of the player again), items given or removed, game
    /// events fired.
    fn quest_effects(&mut self, number: u64, effects: Vec<Effect>, now_ms: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let mut pending = effects;
        while !pending.is_empty() {
            let mut set = Vec::new();
            let mut fired = Vec::new();
            let mut given = Vec::new();
            let mut started = Vec::new();
            if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                for effect in pending.drain(..) {
                    match effect {
                        Effect::Achievement(id) => {
                            player.flow.set_achievement(&self.achievement_rules, &id);
                            set.push(id);
                        }
                        Effect::LockAchievement(id) => {
                            player.flow.clear_achievement(&self.achievement_rules, &id);
                        }
                        Effect::RemoveItem(id, count) => {
                            if let Some(gear) = player.gear.as_mut() {
                                remove_quest_item(gear, &id, count, unix_ns(self.server_ms));
                            }
                        }
                        Effect::GameEvent(id) => fired.push(id),
                        Effect::GiveItem(id, count) => given.push((id, count)),
                        Effect::StartObjective(id) => started.push(id),
                        Effect::Done(_) => {}
                    }
                }
            }
            for event in fired {
                self.fire_game_event(number, &event, now_ms);
            }
            if !given.is_empty() {
                self.give_loot(number, given, ItemReason::Quest, now_ms);
            }
            for objective in started {
                self.start_tracked_objective(number, &objective, now_ms);
            }
            let Some(quests) = self.quests.get_mut(&number) else {
                return;
            };
            for id in set {
                for quest in quests.iter_mut() {
                    pending.extend(quest.run.event(Event::AchievementSet(&id), now_ms));
                }
            }
        }
    }

    /// Drops each running quest whose schedule closed and whose row says that it resets then
    /// (`ShouldResetInProgressQuestOnScheduleEnd`: the winter and spring event quests of
    /// content bundle 25810808), as a drop by its player: no reward, and it can be taken again.
    fn reset_quests_of_closed_schedules(&mut self) {
        let unix_ms = self.unix_now_ms();
        let closed: Vec<(u64, u64)> = self
            .quests
            .iter()
            .flat_map(|(number, quests)| quests.iter().map(move |quest| (*number, quest)))
            .filter(|(_, quest)| {
                quest.def.resets_at_schedule_end
                    && quest
                        .def
                        .schedule
                        .as_deref()
                        .is_some_and(|schedule| !self.schedule_admits(schedule, unix_ms))
            })
            .map(|(number, quest)| (number, instance_of(&quest.def.id, number)))
            .collect();
        for (number, instance) in closed {
            self.abandon_quest(number, instance);
        }
    }

    /// Runs the quests: their timers and the players' places.
    fn tick_quests(&mut self, now_ms: u64) {
        self.reset_quests_of_closed_schedules();
        let numbers: Vec<u64> = self.quests.keys().copied().collect();
        for number in numbers {
            let position = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Body>(entity))
                .map(|body| body.motion.position());
            let Some(position) = position else {
                continue;
            };
            let player = self
                .player_by_number(number)
                .and_then(|entity| self.world.get::<Player>(entity));
            let Some(quests) = self.quests.get_mut(&number) else {
                continue;
            };
            let mut effects = Vec::new();
            for quest in quests.iter_mut() {
                effects.extend(quest.run.tick(now_ms));
                effects.extend(quest.run.event(Event::Moved(position), now_ms));
            }
            // What the player holds, where it is and its achievements meet the tasks, also those
            // that start later.
            if let Some(player) = player {
                let carried = player.gear.as_ref().map(Gear::carried).unwrap_or_default();
                let held = held_items(&carried);
                let mut places = quest_objects::places(&self.content.poi_tags, &player.territories);
                let at = [position.x, position.y, position.z];
                places.extend(
                    self.content
                        .quest_volumes
                        .iter()
                        .filter(|volume| {
                            volume.holds_body(
                                at,
                                nw_sim_core::character::PLAYER_RADIUS_M,
                                nw_sim_core::character::PLAYER_CAPSULE_LINE_M,
                            )
                        })
                        .map(|volume| volume.tag.as_str()),
                );
                // A trigger area of the running instance's script is a place by its name
                // (`0726_0101_d_01a_AreaTrigger` waits for `AreaEntryGate`, a trigger area of the
                // DungeonShatterMtn00 script; no POI or quest volume of the level carries it).
                if let Some(run) = &self.dungeon_run {
                    places.extend(
                        run.script()
                            .trigger_areas
                            .iter()
                            .filter(|area| area.volume.contains(at))
                            .map(|area| area.name.as_str()),
                    );
                }
                let rules = &self.achievement_rules;
                let achieved = |id: &str| player.flow.has_achievement(rules, id);
                let content = &self.content;
                let level = |progression: Option<&str>, points: bool| match progression {
                    None => Some(
                        content
                            .progression
                            .level_of(player.experience)
                            .saturating_add(1),
                    ),
                    Some(id) => {
                        // Any categorical progression: a faction's (`9804_M_0001_RankUp` names
                        // `Marauder`), not only a mastery or a tradeskill.
                        let mastery = content.progression.categorical(id)?;
                        let experience = player.masteries.experience(mastery);
                        Some(if points {
                            mastery.checked_points(experience)
                        } else {
                            u32::from(mastery.rank_of(experience).0)
                        })
                    }
                };
                let territories = player_territories(content, &player.territories);
                let of_family = |item: &str, family: &str| item_of_family(content, item, family);
                let facts = Facts {
                    held: &held,
                    places: Some(&places),
                    achieved: Some(&achieved),
                    level: Some(&level),
                    territories: Some(&territories),
                    of_family: Some(&of_family),
                    houses: Some(player.travel.houses()),
                };
                for quest in quests.iter_mut() {
                    effects.extend(quest.run.sync(&facts, now_ms));
                }
            }
            if !effects.is_empty() {
                self.mark_quests_unsaved(number);
            }
            self.quest_effects(number, effects, now_ms);
            self.update_quest_tracker(number);
        }
    }

    /// Carries out the tutorial `orders` for player `number` at `now_ms`; an item it gets goes
    /// back to its tutorial as an event, whose orders are carried out too.
    /// Carries out `order` of the tutorial of player `number` (`entity`) at `now_ms` when it is a
    /// mob order: a move fragment, a scripted swing at the player, or a server move of the player
    /// from the mob. Whether it was one.
    fn mob_order(&mut self, entity: Entity, number: u64, order: &Order, now_ms: u64) -> bool {
        // A dead player is no one's target: no scripted swing, shove or pull reaches its body
        // (live 2026-09-18: Thorpe's grab pulled a body 1.25 s after its death screen).
        let alive = self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| !vitals.health.is_dead());
        let body_at = self
            .world
            .get::<Body>(entity)
            .filter(|_| alive)
            .map(|body| body.motion.position());
        match *order {
            Order::PlayMove {
                mob,
                fragment,
                length_ms,
            } => self.mob_timelines.play(mob, fragment, length_ms),
            Order::Swing { mob, mob_move } => {
                if let Some(target_at) = body_at {
                    self.scripted_swings.push(MobAttackIntent {
                        mob,
                        target: number,
                        target_at,
                        mob_move: Some(mob_move),
                        strike: None,
                    });
                }
            }
            Order::Shove {
                mob,
                shove,
                length_ms,
            } => {
                let mob_at = self.mobs.get(mob).map(|mob| mob.position);
                if let (Some(from), Some(mob_at)) = (body_at, mob_at)
                    && let Some(to) = shoved_to(from, mob_at, shove)
                    && let to = self.push_reach(entity, from, to)
                    && to != from
                    && let Some(mut player) = self.world.get_mut::<Player>(entity)
                {
                    if matches!(shove, Shove::To(_)) {
                        player.slayer.pulled(now_ms);
                    }
                    player.push = Some(Push {
                        from,
                        to,
                        start_ms: now_ms,
                        end_ms: now_ms.saturating_add(length_ms),
                        arrived: false,
                        curve: forced_motion::Curve::Even,
                    });
                }
            }
            _ => return false,
        }
        true
    }

    /// Sends each open-world player the phasing of the sectors around it when they changed.
    fn tick_phasing(&mut self) {
        let content = Arc::clone(&self.content);
        let mut query = self.world.query::<(&mut Player, &Body)>();
        for (mut player, body) in query.iter_mut(&mut self.world) {
            let at = body.motion.position();
            if let Some(update) = player.flow.phasing_at(at.x, at.y, &content.phasing_areas) {
                let connection = player.connection.clone();
                send_now(&mut self.combat_messages, &connection, &[update]);
            }
        }
    }

    /// Moves the players that the server moves at `now_ms` along their pushes; a push that got
    /// to its end stops at the next tick, after the own state that sent its end. The end goes as
    /// a server move too, which a moving client takes (live 2026-09-18: a running player
    /// followed 1 of 5 grab pulls; retail also set slayer-state children whose meaning is
    /// Unknown).
    fn tick_pushes(&mut self, now_ms: u64) {
        let limits = &self.settings.limits;
        let mut query = self.world.query::<(&mut Player, &mut Body)>();
        for (mut player, mut body) in query.iter_mut(&mut self.world) {
            let Some(push) = player.push else {
                continue;
            };
            if push.arrived {
                player.push = None;
                continue;
            }
            let length_ms = push.end_ms.saturating_sub(push.start_ms).max(1);
            let share = push
                .curve
                .share_at(now_ms.saturating_sub(push.start_ms), length_ms);
            let along = |from: f32, to: f32| from + (to - from) * share;
            let at = Position {
                x: along(push.from.x, push.to.x),
                y: along(push.from.y, push.to.y),
                z: along(push.from.z, push.to.z),
            };
            body.motion = Motion::new(at, now_ms, limits);
            let arrived = share >= 1.0;
            if arrived {
                player.moved = true;
                player.move_facing = None;
            }
            player.push = Some(Push { arrived, ..push });
        }
    }

    fn carry_out(&mut self, number: u64, orders: Vec<Order>, now_ms: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let mut pending = orders;
        while !pending.is_empty() {
            let mut gained = Vec::new();
            let mut set_bits = Vec::new();
            for order in pending.drain(..) {
                if self.mob_order(entity, number, &order, now_ms) {
                    continue;
                }
                if let Order::MoveTo(position, facing) = order {
                    self.place_player(entity, position, Some(facing), Placement::Drop, now_ms);
                    continue;
                }
                let Some(mut player) = self.world.get_mut::<Player>(entity) else {
                    return;
                };
                match order {
                    Order::Achievement(id) => {
                        player.flow.set_achievement(&self.achievement_rules, &id);
                        set_bits.extend(self.achievement_rules.bit(&id));
                    }
                    Order::Asset(asset, step) => {
                        tracing::debug!(player = number, asset, ?step, "level asset");
                        match step {
                            Step::Show => {
                                player.assets.show(asset, asset_gde_ref(number, asset));
                            }
                            Step::Cast(cast) => {
                                let gde_ref = spell_gde_ref(number, asset, cast.number);
                                player.assets.cast(asset, gde_ref, cast);
                            }
                            Step::Change(change) => player.assets.change(asset, change),
                            Step::Hide => player.assets.hide(asset),
                        }
                        player.solids = self.content.asset_solids.shown(player.assets.indices());
                    }
                    Order::RemoveItem(id, count) => {
                        if let Some(gear) = player.gear.as_mut() {
                            remove_quest_item(gear, &id, count, unix_ns(self.server_ms));
                        }
                    }
                    Order::RefillPotions(id, quantity) => {
                        let player = &mut *player;
                        if let (Some(item), Some(gear)) =
                            (self.content.kits.item(&id), player.gear.as_mut())
                        {
                            gear.renew(
                                item,
                                (quantity, QUICK_SLOT_1),
                                unix_ns(self.server_ms),
                                ItemReason::Quest,
                            );
                        }
                        player.cooldowns.clear();
                        player.cooldowns_changed = true;
                    }
                    Order::GiveItem(id, quantity) => {
                        let item = self.content.kits.item(&id);
                        let given = item.zip(player.gear.as_mut()).is_some_and(|(item, gear)| {
                            gear.add(item, quantity, ItemReason::Quest)
                        });
                        if given {
                            gained.push((id, quantity));
                        } else {
                            tracing::warn!(player = number, item = %id, "tutorial item not given");
                        }
                    }
                    Order::ShowIsland => {
                        let statics = &self.content.tutorial_level.statics;
                        player.statics.show_island(statics);
                        // Retail sends the bag's container contents ~300 ms after its card;
                        // the client refuses a take-all on an empty container.
                        let items = player
                            .backstory
                            .as_deref()
                            .map(|backstory| self.content.kits.bag(backstory))
                            .unwrap_or_default();
                        let loot = bag_loot(player.character, items);
                        player.statics.queue(statics, &BAG_PREFIX, loot);
                    }
                    Order::StaticChange(prefix, change) => {
                        player.statics.change(
                            &self.content.tutorial_level.statics,
                            &prefix,
                            change,
                        );
                    }
                    Order::HideStatic(prefix) => {
                        player
                            .statics
                            .hide(&self.content.tutorial_level.statics, &prefix);
                    }
                    Order::AcceptGather(request) => {
                        let accept = gather_answer(
                            number,
                            request,
                            INTERACTION_ACCEPTED,
                            CHEST_DISPLAY_NAME,
                        );
                        send_now(&mut self.combat_messages, &player.connection, &[accept]);
                        let started =
                            chest_gather_started(request.target_entity, &mut player.gathers);
                        player.extra_members.extend(started);
                    }
                    Order::EndGather(request) => {
                        let end = gather_end(number, request);
                        send_now(&mut self.combat_messages, &player.connection, &end);
                        let ended = chest_gather_ended(request.target_entity, &mut player.gathers);
                        player.extra_members.push(ended);
                        // The looted chest goes in the loot tracker, so the client offers it no
                        // more; without it the client opened it again with no answer and its
                        // player stayed in the open animation (live 2026-09-29).
                        player.list_version += 1;
                        let version = player.list_version;
                        let tracked = player.loot.track_opened(
                            request.target,
                            encounter::CHEST_AT,
                            self.server_ms,
                            self.server_ms.saturating_add(encounter::CHEST_LOCKOUT_MS),
                            version,
                        );
                        player.extra_members.push(tracked);
                    }
                    Order::Targeted { mob, tutorial_ai } => {
                        let messages = targeted(number, mob, tutorial_ai);
                        send_now(&mut self.combat_messages, &player.connection, &messages);
                    }
                    Order::BossPhase { mob, phase } => {
                        self.boss_phases.insert(mob, phase);
                    }
                    Order::Died { mob, collision } => {
                        let messages = died(number, mob, collision);
                        send_now(&mut self.combat_messages, &player.connection, &messages);
                    }
                    Order::LockAchievement(id) => {
                        player.flow.clear_achievement(&self.achievement_rules, &id);
                    }
                    Order::KillExperience(level) => {
                        let base = self.content.kill_experience.of(level).unwrap_or_default();
                        quest_objects::gain_experience(
                            &mut player,
                            base,
                            &self.content.gameplay.xp,
                        );
                    }
                    Order::Blow => {
                        let blow = ServerMessage::MeleeHit(MeleeHitMsg::on(number, false));
                        send_now(&mut self.combat_messages, &player.connection, &[blow]);
                    }
                    Order::MoveTo(..)
                    | Order::PlayMove { .. }
                    | Order::Swing { .. }
                    | Order::Shove { .. } => {}
                }
            }
            let Some(tutorial) = self.tutorials.get_mut(&number) else {
                break;
            };
            for bit in set_bits {
                tutorial.achievement(bit, now_ms);
            }
            for (id, quantity) in &gained {
                pending.extend(tutorial.event(
                    Event::ItemGained {
                        item: id,
                        quantity: *quantity,
                    },
                    &mut self.mobs,
                    now_ms,
                ));
            }
        }
    }

    /// The player of `connection` starts interaction `request`: the kinds that keep the hands
    /// free put its drawn weapon away ([`Gear::put_away`]): a talk, a lore note, a crafting
    /// station, a revive and a trigger for good, a gather by hand until the interaction ends.
    /// Loot bags, gathers with a tool and the exit of a dungeon keep it. Retail, 437 ledgers, the
    /// own put-away within 100 ms of the start with a weapon drawn: revive 90 of 92 (32 to 85
    /// ms; no draw came back at the end sooner than 350 ms, the player's own), trigger 20 of 24,
    /// dungeon exit 0 of 29, loot bag 1 of 1,151, tool gathers 0 of 827.
    fn stow_for_interaction(&mut self, connection: &ConnectionRef, request: &InteractionRequest) {
        self.set_interacting(connection);
        let back = match request.kind {
            TALK_KIND | LORE_KIND | CRAFTING_STATION_KIND | REVIVE_PLAYER_KIND | TRIGGER_KIND => {
                None
            }
            GATHER_KIND
                if request
                    .gatherable
                    .and_then(|crc| self.content.gatherables.get(crc))
                    .is_some_and(|gatherable| gatherable.by_hand) =>
            {
                Some(Stow::Gather)
            }
            _ => return,
        };
        self.put_weapon_away(connection, back);
    }

    /// Notes that the client of `connection` asks for an interaction.
    fn set_interacting(&mut self, connection: &ConnectionRef) {
        if let Some(entity) = self.by_connection.get(connection).copied()
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player.interacting = true;
        }
    }

    /// The input of `connection` asks for no interaction at `now_ms`: one that ran has ended,
    /// and a gather's put-away weapon comes back ([`Gear::give_back`]).
    pub fn interaction_over(&mut self, connection: &ConnectionRef, now_ms: u64) {
        let Some(entity) = self.by_connection.get(connection).copied() else {
            return;
        };
        let ended = self
            .world
            .get_mut::<Player>(entity)
            .is_some_and(|mut player| {
                player.slayer.interaction_over();
                std::mem::replace(&mut player.interacting, false)
            });
        if ended {
            self.give_weapon_back(entity, Stow::Gather, now_ms);
        }
    }

    /// The server puts the drawn weapon of the player of `connection` away now, to give it back
    /// for `back` ([`Gear::put_away`]).
    fn put_weapon_away(&mut self, connection: &ConnectionRef, back: Option<Stow>) {
        let time_ns = unix_ns(self.server_ms);
        if let Some(entity) = self.by_connection.get(connection).copied()
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
            && gear.put_away(time_ns, back)
        {
            tracing::debug!(player = player.number, ?back, "weapon put away");
        }
    }

    /// The reason `reason` of a put-away of player `entity` ends at `now_ms` ([`Gear::give_back`]).
    fn give_weapon_back(&mut self, entity: Entity, reason: Stow, now_ms: u64) {
        let time_ns = unix_ns(self.server_ms);
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
            && gear.give_back(reason, now_ms, time_ns)
        {
            tracing::debug!(player = player.number, ?reason, "weapon given back");
        }
    }

    /// The server accepted an interaction of player `entity` that plays `play` for the players
    /// who see it ([`slayer::SlayerTrack::interacted`]).
    fn play_interaction(&mut self, entity: Entity, play: Option<slayer::InteractPlay>) {
        if let Some(play) = play
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player.slayer.interacted(play);
        }
    }

    /// What an accepted interaction of `kind` plays, by the kind ([`PlayerSequences::interaction`]).
    ///
    /// [`PlayerSequences::interaction`]: nw_content::player_sequences::PlayerSequences::interaction
    fn interaction_play(&self, kind: u8) -> Option<slayer::InteractPlay> {
        self.combat
            .data
            .player_sequences()
            .interaction(kind)
            .map(|play| slayer::InteractPlay {
                state: play.state,
                sequence: play.sequence,
                crouch: false,
            })
    }

    /// The client of player `entity` ended interaction `interaction` at `now_ms`: each interact
    /// tag of its object counts for the player's `TaskInteract` tasks (retail: the vault step
    /// was done 49 ms after the storage interaction ended).
    fn interaction_ended(&mut self, entity: Entity, interaction: u64, now_ms: u64) {
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if let Some(last) = player.last_interaction.as_mut()
            && last.asked.1 == interaction
        {
            last.cancelled = true;
        }
        let number = player.number;
        let Some((open, tags)) = player.open_interaction.take() else {
            return;
        };
        if open != interaction {
            player.open_interaction = Some((open, tags));
            return;
        }
        for tag in &tags {
            tracing::debug!(player = number, tag, "interact tag");
            self.quest_event(number, Event::Interacted(tag), now_ms);
        }
        self.update_quest_tracker(number);
    }

    /// Whether this sim runs the tutorial.
    fn is_tutorial(&self) -> bool {
        self.settings.level == TUTORIAL_LEVEL
    }

    /// The client of `connection` starts interaction `request` with the object it names `name`
    /// at `now_ms` (the use of a static entity, from its input): its tutorial answers a use of
    /// the chest; in the open world it is a talk to an NPC, the use of a crafting station, the
    /// read of a lore note or a gather, by its kind, answered once per interaction.
    pub fn interact(
        &mut self,
        connection: &ConnectionRef,
        request: InteractionRequest,
        name: &[u8],
        now_ms: u64,
    ) {
        let Some(number) = self
            .by_connection
            .get(connection)
            .and_then(|entity| self.world.get::<Player>(*entity))
            .map(|player| player.number)
        else {
            return;
        };
        tracing::debug!(
            player = number,
            kind = request.kind,
            interaction = request.interaction,
            target = ?request.target,
            "interaction request"
        );
        self.stow_for_interaction(connection, &request);
        let Some(tutorial) = self.tutorials.get_mut(&number) else {
            let Some(&entity) = self.by_connection.get(connection) else {
                return;
            };
            let Some(mut player) = self.world.get_mut::<Player>(entity) else {
                return;
            };
            let asked = (request.kind, request.interaction);
            let repeat = player
                .last_interaction
                .as_ref()
                .is_some_and(|last| last.repeats(asked, now_ms));
            let cancelled = repeat
                && player
                    .last_interaction
                    .as_ref()
                    .is_some_and(|last| last.cancelled);
            player.last_interaction = Some(LastInteraction {
                asked,
                target: (request.target, request.target_entity),
                at_ms: now_ms,
                cancelled,
            });
            if repeat {
                return;
            }
            let tags = self
                .content
                .interact_tags
                .of_interaction(request.target_entity, request.gatherable);
            player.open_interaction =
                (!tags.is_empty()).then(|| (request.interaction, tags.to_vec()));
            self.mount_interaction(entity, now_ms);
            match request.kind {
                TALK_KIND => self.talk(entity, number, request, name, now_ms),
                TOWN_BOARD_KIND => self.open_board(entity, number, request, name, now_ms),
                WAR_BOARD_KIND => self.open_war_board(entity, number, request, name),
                governance::GOVERNOR_DESK_KIND | town_projects::PLANNING_BOARD_KIND => {
                    self.open_governor_desk(entity, number, request, name);
                }
                CRAFTING_STATION_KIND => self.open_station(entity, number, request),
                LORE_KIND => self.read_lore(entity, number, request, name, now_ms),
                GATHER_KIND => {
                    if !self.outpost_rush_portal_gather(entity, number, request, now_ms) {
                        self.gather_open_world(entity, number, request, name, now_ms);
                    }
                }
                WATER_GATHER_KIND => self.gather_water(number, request, now_ms),
                LOOT_KIND => self.take_loot_bag(entity, number, request, now_ms),
                REVIVE_PLAYER_KIND => self.revive_player(entity, number, request, name),
                item_calls::OPEN_STORAGE_KIND => {
                    if !self.open_outpost_rush_shed(entity, number, request, name) {
                        self.open_storage(entity, number, request, name);
                    }
                }
                economy::TRADING_POST_KIND => {
                    self.open_trading_post(entity, number, request, name);
                }
                // Retail `99B_MSQ_02_meetgalahad`: the journal's video interaction is taken at
                // once (3743 status 1); its interact tags count at the client's end after the
                // video ([`Self::interaction_ended`]).
                PLAY_CINEMATIC_VIDEO_KIND => {
                    let accepted = gather_answer(number, request, INTERACTION_ACCEPTED, name);
                    self.send_to(entity, &[accepted]);
                }
                kind => {
                    if !self.outpost_rush_interaction(entity, number, request, name)
                        && !self.outpost_rush_summoning(entity, number, request, name)
                        && !self.travel_interaction(entity, number, request, name, now_ms)
                        && !self.turret_interaction(entity, number, request, name, now_ms)
                        && !self.instance_interaction(entity, number, request, name)
                        && !self.capture_the_flag_interaction(entity, number, request, name)
                        && !self.open_mount_screen(entity, number, request, name)
                    {
                        // Undying: at info, so a use the server does not know shows live.
                        tracing::info!(
                            player = number,
                            kind,
                            target = request.target_entity,
                            name = %String::from_utf8_lossy(name),
                            "interaction of an unknown kind"
                        );
                    }
                }
            }
            return;
        };
        let orders = tutorial.interact(request, now_ms);
        self.carry_out(number, orders, now_ms);
    }

    /// Answers a lookup call of `connection`'s player (streamer groups, waiting meta achievement
    /// rewards, lobby counts) with the messages that go out at once, retail answered 25 to 60 ms
    /// after the call; the contracts lookup goes to the trading post.
    pub fn lookup(&mut self, connection: &ConnectionRef, request: &LookupRequest) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        // The waiting meta achievement rewards are the player's (meta achievements module).
        let answer = match *request {
            LookupRequest::PendingMetaAchievements { header } => {
                self.pending_meta_achievements(entity, header)
            }
            // The trading post's orders are in the world database (economy module).
            LookupRequest::Contracts {
                header,
                ref query,
                lookup,
            } => {
                self.lookup_contracts(entity, header, query, lookup);
                None
            }
            _ => request.answer(),
        };
        if let Some(answer) = answer {
            send_now(&mut self.combat_messages, connection, &[answer]);
        }
    }

    /// Answers a facet call of the client of `connection` at `now_ms` (tutorial-intro note,
    /// section 4), and gives it to the player's tutorial: videos, cutscenes, the quick-time
    /// lesson, UI screens, the beach bag and equips (live-tutorial note). In the tutorial, a
    /// request to leave (502) shows the loading screen and hands the player to the open world at
    /// the next tick, as the exit does.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when an answer cannot be encoded.
    pub fn facet_message(
        &mut self,
        connection: &ConnectionRef,
        message: ClientFacetMsg,
        now_ms: u64,
    ) -> Result<(), MessageError> {
        let Some(&entity) = self.by_connection.get(connection) else {
            return Ok(());
        };
        let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) else {
            return Ok(());
        };
        match &message {
            ClientFacetMsg::CancelInteraction { interaction, .. } => {
                self.interaction_ended(entity, *interaction, now_ms);
                self.cancel_gather(entity, *interaction, now_ms);
                self.cancel_camp_build(entity, *interaction);
                self.turret_interaction_ended(entity, *interaction);
                self.outpost_rush_shed_closed(entity, Some(*interaction));
                self.leave_station(entity, *interaction);
                self.give_weapon_back(entity, Stow::Gather, now_ms);
                self.close_container(entity);
                return Ok(());
            }
            ClientFacetMsg::SetReplicateStorage { storage, .. } => {
                if !self.show_stored_items(entity, storage) {
                    self.show_bag_items(entity, storage);
                }
                return Ok(());
            }
            ClientFacetMsg::TakeAllItems { .. }
                if self.take_generator_supply(entity, None, now_ms) =>
            {
                return Ok(());
            }
            ClientFacetMsg::TakeAllItems { .. }
                if !self.tutorials.contains_key(&number)
                    && self.take_all_open(entity, number, now_ms) =>
            {
                return Ok(());
            }
            ClientFacetMsg::AcceptObjective { objective, .. } => {
                self.accept_objective(entity, number, *objective, now_ms);
                return Ok(());
            }
            ClientFacetMsg::CompleteObjective { objective, .. } => {
                self.turn_in(entity, number, *objective);
                return Ok(());
            }
            ClientFacetMsg::SetCraftingDetails {
                header,
                recipe,
                quantity,
                fee,
                gear_score,
                perk_items,
                ingredients,
                ..
            } => {
                let choice = crafting::CraftChoice {
                    gear_score: u32::from(*gear_score),
                    perk_items: perk_items.clone(),
                    header: Some(*header),
                };
                self.craft(
                    entity,
                    number,
                    *recipe,
                    *quantity,
                    *fee,
                    ingredients,
                    &choice,
                    now_ms,
                );
                return Ok(());
            }
            ClientFacetMsg::CancelCrafting { header } => {
                self.craft_cancelled(entity, number, *header);
                return Ok(());
            }
            ClientFacetMsg::InitiateSalvage {
                bag_slot,
                instance,
                quantity,
                ..
            } => {
                let target = salvage::SalvageTarget {
                    bag_slot: *bag_slot,
                    instance: Some(*instance),
                    quantity: Some(*quantity),
                };
                self.salvage(entity, number, &[target], now_ms);
                return Ok(());
            }
            ClientFacetMsg::SalvageItems { bag_slots, .. } => {
                let targets: Vec<salvage::SalvageTarget> = bag_slots
                    .iter()
                    .map(|bag_slot| salvage::SalvageTarget {
                        bag_slot: *bag_slot,
                        instance: None,
                        quantity: None,
                    })
                    .collect();
                self.salvage(entity, number, &targets, now_ms);
                return Ok(());
            }
            ClientFacetMsg::SalvageByClass {
                class, rarities, ..
            } => {
                self.salvage_by_class(entity, number, *class, *rarities, now_ms);
                return Ok(());
            }
            // A first entry discovers a discoverable place; a later one charts it (retail: the
            // shrines 40293, 40295 and 40183 were charted at an entry after their discovery).
            ClientFacetMsg::TerritoryEntered { territory, .. } => {
                self.territory_changed(entity, *territory, true);
                self.visit_town(entity, *territory);
                if !self.discover_territory(entity, *territory) {
                    self.chart_area(entity, number, *territory, now_ms);
                }
                return Ok(());
            }
            ClientFacetMsg::TerritoryExited { territory, .. } => {
                self.territory_changed(entity, *territory, false);
                return Ok(());
            }
            // The fallback forms (6733, 6734) name the territory alone; retail sends
            // no answer, and the area form's discovery does not run.
            ClientFacetMsg::EnteredTerritoryFallback { territory, .. } => {
                self.territory_changed(entity, *territory, true);
                return Ok(());
            }
            ClientFacetMsg::ExitedTerritoryFallback { territory, .. } => {
                self.territory_changed(entity, *territory, false);
                return Ok(());
            }
            ClientFacetMsg::TogglePvpFlag { .. } => {
                self.toggle_pvp_flag(entity, now_ms);
                return Ok(());
            }
            ClientFacetMsg::SetFaction { faction, .. } => {
                self.set_faction(entity, number, *faction, now_ms);
                return Ok(());
            }
            // A cutscene and the load of a new level put the weapon away; the flow answers them.
            ClientFacetMsg::RequestCutscene { .. } | ClientFacetMsg::AckLevelInfo { .. } => {
                self.put_weapon_away(connection, None);
            }
            ClientFacetMsg::SetObjectiveAutoPin { flags, .. } => {
                if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                    let pin = flags.iter().any(|flag| *flag != 0);
                    player.auto_pin = pin;
                    if let Some(quest) = player.quest.as_mut() {
                        quest.set_auto_pin(pin);
                    }
                }
                return Ok(());
            }
            ClientFacetMsg::SetInputsThrottled { throttled, .. } => {
                if let Some(mut player) = self.world.get_mut::<Player>(entity)
                    && !player.throttle_cleared
                {
                    if *throttled {
                        player.defer_throttle_clear = true;
                    } else {
                        player.throttle_cleared = player.throttle_clear_sent_ms.is_some();
                    }
                }
                return Ok(());
            }
            ClientFacetMsg::WhisperStarted { .. } => {}
            // The pins are the client's own: it sends a clear and the new list in the same
            // millisecond at the spawn and at each new quest (retail newchar 2026-09-18: `00`,
            // `00`, `01` and the instance at 9291 ms and at 450543 ms). An untrack at the clear
            // emptied the tracked list, and the tutorial lost its markers (runs 16 and 17).
            ClientFacetMsg::UpdateTrackedObjectives { .. } => return Ok(()),
            ClientFacetMsg::AbandonObjective { instance, .. } => {
                self.abandon_quest(number, *instance);
                return Ok(());
            }
            ClientFacetMsg::LookingThroughLoadout { looking, .. } => {
                if *looking {
                    self.mount_inventory_opened(entity, now_ms);
                    self.put_weapon_away(connection, Some(Stow::Inventory));
                } else {
                    self.give_weapon_back(entity, Stow::Inventory, now_ms);
                }
                if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                    player.camera_held_until_ms = Some(if *looking {
                        u64::MAX
                    } else {
                        now_ms.saturating_add(LOADOUT_CAMERA_SETTLE_MS)
                    });
                    // The server answers the open and the close with the new
                    // `lookingThroughLoadout`; a repeated close changes nothing (retail newchar
                    // 2026-09-18: one 3935 per change, none for the closes that follow). The
                    // inventory's slayer slot starts in the newest input record (retail child 17)
                    // and its clear waits for the second close ([`slayer`]).
                    let started = own_state_counter(player.input_counter.unwrap_or(0));
                    let changed = std::mem::replace(&mut player.looking_through_loadout, *looking)
                        != *looking;
                    if changed {
                        player.loadout_change_due = true;
                    }
                    if !*looking {
                        player.slayer.close_loadout(started);
                    } else if changed {
                        player.slayer.open_loadout(started, now_ms);
                    }
                    // Undying (T370): the inventory turns the body round to the camera, and the
                    // close back (retail: 55 of 78 opens settled 180 degrees off the camera).
                    if changed && let Some(view) = player.view {
                        player.facing = Some(if *looking {
                            facing::loadout_facing(view.yaw)
                        } else {
                            view.yaw
                        });
                        player.facing_from_stick = false;
                    }
                }
                return Ok(());
            }
            _ => {}
        }
        let tutorial = self.is_tutorial();
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return Ok(());
        };
        let ended_cutscene = player.flow.cutscene();
        let mut equip_fail = None;
        let mut unlinked = false;
        let equipped = match message {
            ClientFacetMsg::EquipItem {
                header,
                bag_slot,
                equip_slot,
                quantity,
                instance,
                ..
            } => player.gear.as_mut().and_then(|gear| {
                let linked = gear.worn_is_linked(equip_slot);
                gear.equip(bag_slot, equip_slot, quantity, instance, |item_id| {
                    self.content.is_item_disabled(item_id)
                })
                .inspect(|_| unlinked = linked)
                .inspect_err(|refusal| {
                    tracing::debug!(?refusal, bag_slot, equip_slot, "equip refused");
                    // Retail answers a failed equip with its slot (3626).
                    equip_fail = Some(ServerMessage::EquipItemFail(
                        nw_messages::EquipItemFailMsg { header, equip_slot },
                    ));
                })
                .ok()
            }),
            ClientFacetMsg::SwapItems {
                slot_a,
                slot_b,
                instance_a,
                instance_b,
                ..
            } => {
                if let Some(gear) = player.gear.as_mut()
                    && let Err(refusal) = gear.swap(slot_a, slot_b, instance_a, instance_b)
                {
                    tracing::debug!(?refusal, slot_a, slot_b, "swap refused");
                }
                None
            }
            ClientFacetMsg::UnequipItem { slot, bag_slot, .. } => {
                if let Some(gear) = player.gear.as_mut() {
                    let linked = gear.worn_is_linked(slot);
                    match gear.unequip(slot, bag_slot) {
                        Ok(()) => unlinked = linked,
                        Err(refusal) => {
                            tracing::debug!(?refusal, slot, bag_slot, "unequip refused");
                        }
                    }
                }
                None
            }
            _ => None,
        };
        // Undying (T452): a confirmed equip binds a bind-on-equip item.
        if equipped.is_some()
            && let Some(gear) = player.gear.as_mut()
        {
            gear.bind_worn(|item_id| self.content.binds_on_equip(item_id));
        }
        let backstory = player.backstory.clone();
        let answers = match message {
            ClientFacetMsg::ReturnToMainWorld { .. }
                if tutorial && player.leave_at_ms.is_none() =>
            {
                player.leave_at_ms = Some(now_ms.saturating_add(LEAVE_DELAY_MS));
                player.flow.leave()
            }
            ClientFacetMsg::TimeSyncRequest { header } => {
                Self::time_request_answers(&self.ids, &mut player, header, self.server_ms)
            }
            _ => {
                let client_context = player.client_context;
                player.flow.answer(&message, client_context)
            }
        };
        send_now(&mut self.combat_messages, connection, &answers);
        if let Some(fail) = equip_fail {
            send_now(&mut self.combat_messages, connection, &[fail]);
        }
        // An item of a saved loadout left the paperdoll ([`Gear::worn_is_linked`]).
        if unlinked {
            let status = nw_messages::LoadoutStatusMsg::to(
                number,
                nw_messages::item_calls::loadout_status::UNEQUIP_UPDATE_LINKED,
                0,
            );
            send_now(
                &mut self.combat_messages,
                connection,
                &[ServerMessage::LoadoutStatus(status)],
            );
        }
        if !self.tutorials.contains_key(&number) {
            let event = match message {
                ClientFacetMsg::CinematicStarted { cinematic, .. } => {
                    Some(Event::CinematicStarted(cinematic))
                }
                ClientFacetMsg::CinematicEnded { cinematic, .. } => {
                    Some(Event::CinematicEnded(cinematic))
                }
                ClientFacetMsg::CutsceneEnded { .. } => ended_cutscene.map(Event::CutsceneEnded),
                ClientFacetMsg::UiScreenOpened { screen, .. } => {
                    Some(Event::UiScreenOpened(screen))
                }
                ClientFacetMsg::EquipItem { .. } => equipped.as_deref().map(Event::Equipped),
                _ => None,
            };
            // An artifact's objective starts before the equip counts for its equip step.
            if let Some(item_id) = equipped.as_deref() {
                self.start_artifact_objective(number, item_id, now_ms);
            }
            if let Some(event) = event {
                self.quest_event(number, event, now_ms);
            }
            return Ok(());
        }
        let Some(run) = self.tutorials.get_mut(&number) else {
            return Ok(());
        };
        run.client_message(&message, now_ms);
        let mobs = &mut self.mobs;
        let orders = match message {
            ClientFacetMsg::QteCompleted { .. } => run.lesson_done(mobs, now_ms),
            ClientFacetMsg::CinematicStarted { cinematic, .. } => {
                run.event(Event::CinematicStarted(cinematic), mobs, now_ms)
            }
            ClientFacetMsg::CinematicEnded { cinematic, .. } => {
                run.event(Event::CinematicEnded(cinematic), mobs, now_ms)
            }
            ClientFacetMsg::CutsceneEnded { .. } => ended_cutscene
                .map(|cutscene| run.event(Event::CutsceneEnded(cutscene), mobs, now_ms))
                .unwrap_or_default(),
            ClientFacetMsg::UiScreenOpened { screen, .. } => {
                run.event(Event::UiScreenOpened(screen), mobs, now_ms)
            }
            ClientFacetMsg::EquipItem { .. } => equipped
                .map(|item| run.event(Event::Equipped(&item), mobs, now_ms))
                .unwrap_or_default(),
            ClientFacetMsg::TakeAllItems { container, .. } if run.take_bag(&container, now_ms) => {
                let items = backstory
                    .as_deref()
                    .map(|backstory| self.content.kits.bag(backstory))
                    .unwrap_or_default();
                player.statics.queue(
                    &self.content.tutorial_level.statics,
                    &BAG_PREFIX,
                    bag_emptied(items.len()),
                );
                player
                    .extra_members
                    .push(interactor_target(facet_of(&BAG_PREFIX)));
                let mut orders: Vec<Order> = items
                    .iter()
                    .map(|item| Order::GiveItem(item.item_id.clone(), 1))
                    .collect();
                let item_ids: Vec<&str> = items.iter().map(|item| item.item_id.as_str()).collect();
                orders.extend(run.event(Event::ContainerLooted { items: &item_ids }, mobs, now_ms));
                orders
            }
            _ => Vec::new(),
        };
        self.carry_out(number, orders, now_ms);
        Ok(())
    }

    fn start_handoffs(&mut self, now_ms: u64) -> Vec<HandoffStart> {
        // The moves into and out of instances go first; their players are frozen then.
        let mut starts = self.instance_transfers(now_ms);
        if self.is_tutorial() {
            starts.extend(self.tutorial_exits(now_ms));
            return starts;
        }
        let Some(cells) = &self.cells else {
            return starts;
        };
        let margin = self.settings.handoff_margin_m;
        // Undying: the players with work in flight here that the taker could not finish: a
        // swing or a shot that lands later, a gather, a craft, a trade.
        let mut busy_connections: HashSet<ConnectionRef> = HashSet::new();
        busy_connections.extend(self.player_swings.iter().map(|swing| swing.attacker().clone()));
        busy_connections.extend(
            self.projectile_flights
                .iter()
                .map(|flight| flight.attacker().clone()),
        );
        let mut busy_numbers: HashSet<u64> = HashSet::new();
        busy_numbers.extend(self.open_gathers.iter().map(gathering::OpenGather::number));
        busy_numbers.extend(self.crafts.iter().map(crafting::PendingCraft::number));
        let numbers: Vec<u64> = self
            .world
            .query::<&Player>()
            .iter(&self.world)
            .map(|player| player.number)
            .collect();
        busy_numbers.extend(
            numbers
                .into_iter()
                .filter(|number| self.trading(*number) || self.in_trade(*number)),
        );
        let quests = &self.quests;
        let server_ms = self.server_ms;
        let content = Arc::clone(&self.content);
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        for (mut player, body, vitals) in query.iter_mut(&mut self.world) {
            // A dead player stays until its respawn: the next sim could not revive it.
            // t-09: a player in a move to another layer or instance crosses no border.
            if player.frozen
                || now_ms < player.no_handoff_before_ms
                || vitals.health.is_dead()
                || travel::moved_by_server(&player)
                || player.arena.in_transfer()
            {
                continue;
            }
            let position = body.motion.position();
            let target = cells
                .owners
                .handoff_target(cells.me, position, margin)
                .and_then(|owner| cells.sims.get(usize::from(owner)));
            let Some(target) = target else {
                player.crossing_wait_since_ms = None;
                continue;
            };
            // Undying: an action that runs ends here first, for a while at most: the player
            // shows on the next sim as a ghost meanwhile.
            let busy = crossing_busy(&player, vitals, now_ms)
                || busy_connections.contains(&player.connection)
                || busy_numbers.contains(&player.number);
            if busy {
                let since = *player.crossing_wait_since_ms.get_or_insert(now_ms);
                if now_ms.saturating_sub(since) < CROSSING_HOLD_MAX_MS {
                    continue;
                }
                tracing::debug!(player = player.number, "handoff: the wait for an action ran out");
            }
            player.crossing_wait_since_ms = None;
            player.frozen = true;
            let carried = quests_of(quests, now_ms, &player);
            let mut offer = handoff_offer(&player, body, vitals, now_ms, None, carried);
            let ghost = Self::replica_source(
                &player,
                vitals,
                server_ms,
                &content.progression,
                &content.status_effects,
            )
            .ghost();
            offer.crossing = Some(crossing_state(&player, vitals, ghost, now_ms));
            starts.push(HandoffStart {
                target: target.clone(),
                offer,
            });
        }
        starts
    }

    /// The tutorial players at the exit or whose client asked to leave, handed to the open-world
    /// sim that owns the start of their beach with the level change (new-player-start note). The
    /// beach is the config's (`start_beach`), else one of the beaches with a known sim, each
    /// with the same chance (retail's pick: Unknown). Only a player whose client has spawned
    /// leaves; without a known open-world sim everyone stays.
    fn tutorial_exits(&mut self, now_ms: u64) -> Vec<HandoffStart> {
        let beaches: Vec<(StartBeach, SimSlot)> = self
            .exit_targets
            .iter()
            .filter(|(beach, _)| self.settings.start_beach.is_none_or(|only| only == *beach))
            .cloned()
            .collect();
        if beaches.is_empty() {
            // Undying: a due leave with no open-world sim to take it says so, every 5 s.
            let mut query = self.world.query::<&Player>();
            for player in query.iter(&self.world) {
                if let Some(at) = player.leave_at_ms.filter(|at| now_ms >= *at)
                    && (now_ms - at) % 5_000 < 34
                {
                    tracing::warn!(
                        player = player.number,
                        start_beach = ?self.settings.start_beach,
                        "tutorial: the leave is held, no open-world sim owns a beach start"
                    );
                }
            }
            return Vec::new();
        }
        let dice = &mut self.dice;
        let tutorials = &self.tutorials;
        let other_beaches = &self.other_exit_targets;
        let kits = &self.content.kits;
        let time_ns = unix_ns(self.server_ms);
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        let mut starts = Vec::new();
        for (mut player, body, vitals) in query.iter_mut(&mut self.world) {
            // With the quest running, the client asks to leave after the last video; without
            // it, the exit area ends the tutorial.
            let at_exit =
                !tutorials.contains_key(&player.number) && at_tutorial_exit(body.motion.position());
            let leaves = player.leave_at_ms.is_some_and(|at| now_ms >= at);
            // Undying: a client that never sent its time sync stays unspawned for good (bot 532,
            // T350); its due leave goes after a grace instead of never.
            let unspawned_goes = player
                .leave_at_ms
                .is_some_and(|at| now_ms >= at.saturating_add(UNSPAWNED_LEAVE_GRACE_MS));
            if player.frozen
                || now_ms < player.no_handoff_before_ms
                || (!vitals.spawned && !unspawned_goes)
                || vitals.health.is_dead()
                || !(leaves || at_exit)
            {
                // Undying: a leave that is due and held says why, every 5 s.
                if let Some(at) = player.leave_at_ms.filter(|at| now_ms >= *at) {
                    if (now_ms - at) % 5_000 < 34 {
                        tracing::warn!(
                            player = player.number,
                            frozen = player.frozen,
                            retry_wait = now_ms < player.no_handoff_before_ms,
                            spawned = vitals.spawned,
                            dead = vitals.health.is_dead(),
                            "tutorial: the leave is held"
                        );
                    }
                }
                continue;
            }
            // The empty phasing goes first and the handoff a while later: sent in the same tick,
            // the open world's level change reached the client before it, and the client dropped
            // it (facets note; retail 6310 at 654271 ms, the level change at 654344 ms).
            if leaves {
                match player.phasing_left_ms {
                    None => {
                        if !vitals.spawned {
                            tracing::warn!(
                                player = player.number,
                                "tutorial: leaving though the client never reported in game"
                            );
                        }
                        player.phasing_left_ms = Some(now_ms);
                        let left = player.flow.left();
                        send_now(&mut self.combat_messages, &player.connection, &[left]);
                        continue;
                    }
                    Some(left_ms) if now_ms < left_ms.saturating_add(PHASING_BEFORE_HANDOFF_MS) => {
                        continue;
                    }
                    // Retail's client acknowledged the empty phasing 4 ms after it (6745).
                    Some(_) if !player.flow.phasing_acknowledged() => {
                        tracing::warn!(
                            player = player.number,
                            "handoff before the client acknowledged the empty phasing"
                        );
                    }
                    Some(_) => {}
                }
            }
            // Undying (T060): the beaches of the player's layer, while that layer is live.
            let beaches = other_beaches
                .get(&player.home_layer)
                .filter(|other| !other.is_empty())
                .unwrap_or(&beaches);
            // Two beaches at most.
            let roll = dice.below(u32::try_from(beaches.len()).unwrap_or(u32::MAX));
            let Some((beach, target)) = usize::try_from(roll)
                .ok()
                .and_then(|at| beaches.get(at))
                .cloned()
            else {
                continue;
            };
            player.frozen = true;
            // The player leaves without the tutorial's sword, with its class's bag gear: a run
            // that skipped the beach bag (a skip of the tutorial) gets it here.
            let bag_taken = tutorials
                .get(&player.number)
                .is_some_and(encounter::Tutorial::bag_taken);
            let backstory = player.backstory.clone();
            let number = player.number;
            if let Some(gear) = player.gear.as_mut() {
                gear.remove(TUTORIAL_SWORD, time_ns, ItemReason::Tutorial);
                if !bag_taken {
                    for item in backstory
                        .as_deref()
                        .map(|backstory| kits.bag(backstory))
                        .unwrap_or_default()
                    {
                        if !gear.add(item, 1, ItemReason::Tutorial) {
                            tracing::warn!(player = number, item = %item.item_id, "bag item not given");
                        }
                    }
                }
            }
            starts.push(HandoffStart {
                target,
                offer: handoff_offer(
                    &player,
                    body,
                    vitals,
                    now_ms,
                    Some(beach.start()),
                    // The quest lists the beach sends go above the tutorial's: the client drops
                    // lower versions (live run 12: beach lists at 2 after the tutorial's 0x26).
                    PlayerQuests {
                        tracker_version: player.tracker_shown(),
                        ..PlayerQuests::default()
                    },
                ),
            });
        }
        starts
    }

    /// The clock of player `player`'s ALC states at server time `server_ms`: from its first own
    /// state, or from now before it has one, numbered by its client's input when it numbers it.
    /// The life block of the own card: alive or dead since the own spawn (the server time of
    /// the first own state, else now).
    const fn own_life(vitals: &Vitals, spawned_ms: Option<u64>, server_ms: u64) -> VitalsData {
        let since = match spawned_ms {
            Some(spawned) => spawned,
            None => server_ms,
        };
        if vitals.health.is_dead() {
            VitalsData::player_dead(since)
        } else {
            VitalsData::player_alive(since)
        }
    }

    const fn alc_clock(player: &Player, server_ms: u64) -> OwnClock {
        let spawn_ms = match player.own_spawned_ms {
            Some(spawned) => spawned,
            None => server_ms,
        };
        OwnClock::at(spawn_ms, server_ms, player.state_number)
    }

    /// What other players see of `player` now ([`replica`]).
    fn replica_source(
        player: &Player,
        vitals: &Vitals,
        server_ms: u64,
        progression: &Progression,
        status_effects: &nw_content::status_effects::StatusEffectRules,
    ) -> ReplicaSource {
        let clock = Self::alc_clock(player, server_ms);
        let (items, hands, gear_version) = player.gear.as_ref().map_or_else(
            || (Vec::new(), Hands::default(), 0),
            |gear| {
                let shown = gear.visible_items().iter().map(ShownItem::of).collect();
                (shown, gear.hands(), gear.shown_version())
            },
        );
        let fallback;
        let snap = match &player.state_snapshot {
            Some(snap) => snap,
            None => {
                fallback = player.snapshot_state(Position {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                });
                &fallback
            }
        };
        ReplicaSource {
            character: *player.character.as_bytes(),
            name: GhostName::of(&player.name),
            level: progression.level_of(player.experience),
            sequence: snap.sequence,
            upper_sequence: snap.upper_sequence,
            movement: snap.movement,
            look: player.look,
            health: vitals.health.current(),
            max_health: vitals.health.max(),
            view: snap.view,
            facing: snap.facing,
            number: player.state_number,
            action: snap.action,
            upper: snap.upper,
            posture: snap.posture,
            flags: snap.flags,
            stamina_segments: snap.stamina_segments,
            movement_accuracy: snap.movement_accuracy,
            blocking: vitals.blocking(),
            // Undying: a player that crossed keeps the spawn its viewers have.
            spawned_ms: player.remote_spawned_ms.unwrap_or(clock.spawn_ms),
            gear_version,
            items,
            hands,
            in_combat: player.combat.in_combat(),
            target: vitals.lock_target(),
            looking_through_loadout: player.looking_through_loadout,
            data_bits_high: player.data_bits_high,
            mount: player.mount.remote(),
            social: player.shown_social(),
            group: player.social.shown_group(),
            faction: player.public_faction(),
            remote_effects: player.status_effects.remote_entries(status_effects),
        }
    }

    fn ghosts_out(&mut self) -> Vec<(BusId, Vec<Ghost>)> {
        let mut lists: BTreeMap<BusId, Vec<Ghost>> = BTreeMap::new();
        if let Some(cells) = &self.cells {
            let radius = self.settings.interest_radius_m;
            let mut query = self.world.query::<(&Player, &Body, &Vitals)>();
            // A dead player is no ghost: the mobs of other sims forget it too.
            for (player, body, vitals) in query
                .iter(&self.world)
                .filter(|(_, _, vitals)| !vitals.health.is_dead())
            {
                let position = body.motion.position();
                // Undying (loop3): the ghost state only for a player near another sim's cells.
                let mut ghost = None;
                for owner in cells.owners.others_within(cells.me, position, radius) {
                    if let Some(sim) = cells.sims.get(usize::from(owner)) {
                        let ghost = *ghost.get_or_insert_with(|| {
                            Self::replica_source(
                                player,
                                vitals,
                                self.server_ms,
                                &self.content.progression,
                                &self.content.status_effects,
                            )
                            .ghost()
                        });
                        lists.entry(sim.id.clone()).or_default().push(Ghost {
                            entity: player.number,
                            position: Point::from(position),
                            mob: None,
                            player: Some(ghost),
                        });
                    }
                }
            }
            // Undying (loop3): a mob's ghost state only for a mob near another sim's cell.
            let ai = self.mobs.ai();
            for (entity, mob, spawn) in self.mobs.awake_with_spawns() {
                let position = mob.position;
                let mut state = None;
                for owner in cells.owners.others_within(cells.me, position, radius) {
                    if let Some(sim) = cells.sims.get(usize::from(owner)) {
                        let state = *state.get_or_insert_with(|| ghost_state(ai, mob, spawn));
                        lists.entry(sim.id.clone()).or_default().push(Ghost {
                            entity,
                            position: Point::from(position),
                            mob: Some(state),
                            player: None,
                        });
                    }
                }
            }
        }
        for target in &self.ghost_targets {
            lists.entry(target.clone()).or_default();
        }
        self.ghost_targets = lists
            .iter()
            .filter(|(_, ghosts)| !ghosts.is_empty())
            .map(|(target, _)| target.clone())
            .collect();
        lists.into_iter().collect()
    }

    /// Moves the player's state on to its client's newest record at `now_ms` (server time
    /// `server_time`), and its slayer state with it: one step for each own state. The body is at
    /// `place` then: every ALC field of this state number is frozen in [`Player::state_snapshot`].
    fn step_state(player: &mut Player, place: Position, now_ms: u64, server_time: u64) {
        // Undying: a player that crossed shows as the giver's viewers had it until its client's
        // next record here.
        if player.hold_snapshot {
            if !player.has_new_number() {
                return;
            }
            player.hold_snapshot = false;
        }
        if let Some(counter) = player.input_counter {
            // The state's time is its record's on the client's clock, as retail stamps it.
            let record_time = player.input_clock_ms.map_or(server_time, |clock| {
                server_time.saturating_sub(now_ms.saturating_sub(clock))
            });
            player.state_number = Some(StateNumber::after(
                player.state_number,
                own_state_counter(counter),
                record_time,
            ));
        }
        let clock = Self::alc_clock(player, server_time);
        // Undying (T374): the slayer's timers (reaction, pull, loadout) are on the sim clock, so
        // it steps on that clock; ms since the own spawn kept a reaction on for the sim's uptime.
        player.slayer.advance(clock.stamp().id, now_ms);
        player.state_snapshot = Some(player.snapshot_state(place));
    }

    /// A bundle for every player that is not frozen, on `tick_threads` threads for a large world.
    fn bundles(&mut self, now_ms: u64, server_time: u64) -> Result<Bundled, MessageError> {
        let started = Instant::now();
        let mut bodies = self.world.query::<(&Player, &Body)>();
        let mut everyone: Vec<(u64, Position)> = bodies
            .iter(&self.world)
            .map(|(player, body)| (player.number, body.motion.position()))
            .collect();
        let own: FxHashSet<u64> = everyone.iter().map(|(number, _)| *number).collect();
        // Undying (T389): maps of server entity numbers (never a client value) with the fast hash.
        let mut cards: FxHashMap<u64, MobCard> = FxHashMap::default();
        // The state numbers and the actions move on to this tick: the own state and the players
        // who see it get the same. A state that moved on at the half tick is this tick's: its
        // own state goes now.
        // Undying (T363): when that own state already went at the half tick, a newer record is
        // stepped at this tick, after the viewers' states below (they get it at the next half
        // tick, as before).
        let mut late: Vec<u64> = Vec::new();
        for (mut player, body) in self
            .world
            .query::<(&mut Player, &Body)>()
            .iter_mut(&mut self.world)
        {
            let stepped = std::mem::take(&mut player.state_stepped);
            let own_sent = std::mem::take(&mut player.own_state_sent);
            if !stepped {
                Self::step_state(&mut player, body.motion.position(), now_ms, server_time);
            } else if own_sent && player.has_new_number() {
                late.push(player.number);
            }
        }
        // Every player as the players who see it get it this tick: ours at the place of their
        // state's number ([`Player::state_place`]), then the ghosts' at theirs.
        let mut sources: Vec<(u64, ReplicaSource, Option<Position>)> = self
            .world
            .query::<(&Player, &Vitals)>()
            .iter(&self.world)
            .map(|(player, vitals)| {
                (
                    player.number,
                    Self::replica_source(
                        player,
                        vitals,
                        server_time,
                        &self.content.progression,
                        &self.content.status_effects,
                    ),
                    player.state_place(),
                )
            })
            .collect();
        // Undying (T363): the own state of this tick carries the newer record's step.
        if !late.is_empty() {
            for (mut player, body) in self
                .world
                .query::<(&mut Player, &Body)>()
                .iter_mut(&mut self.world)
            {
                if late.contains(&player.number) {
                    Self::step_state(&mut player, body.motion.position(), now_ms, server_time);
                    player.remote_behind = true;
                }
            }
        }
        for ghost in self.ghosts.values().flat_map(|ghosts| &ghosts.entities) {
            if ghost.mob.is_none() && !own.contains(&ghost.entity) {
                everyone.push((ghost.entity, ghost.position));
                if let Some(player) = &ghost.player {
                    sources.push((ghost.entity, ReplicaSource::of_ghost(player), None));
                }
            }
        }
        let mut replicas: FxHashMap<u64, Replica> =
            FxHashMap::with_capacity_and_hasher(sources.len(), Default::default());
        let mut memory =
            FxHashMap::with_capacity_and_hasher(sources.len(), Default::default());
        let places: FxHashMap<u64, Position> = everyone.iter().copied().collect();
        for (number, source, state_place) in sources {
            let Some(position) = state_place.or_else(|| places.get(&number).copied()) else {
                continue;
            };
            let seen = self.replica_memory.get(&number);
            let (replica, now_seen) = Replica::new(source, position, seen, server_time);
            replicas.insert(number, replica);
            memory.insert(number, now_seen);
        }
        self.replica_memory = memory;
        // A dead mob is sent only with a prefab, whose death states play its death; without one
        // it is not sent (M6-B spec section 5.6).
        let content = Arc::clone(&self.content);
        let shown = |state: &MobGhost| {
            state.health > 0 || content.mob_looks.look(state.vitals_id, None).is_some()
        };
        let mobs: Vec<(u64, Position, MobGhost)> = self
            .mob_states()
            .filter(|(_, _, state)| shown(state))
            .collect();
        // A personal mob's timeline starts when its owner's client can see it: the first state
        // then carries the spawn fragment, as on retail (live 2026-09-12: a sailor whose first
        // state came after the spawn fragment ended stayed invisible).
        let spawned: FxHashSet<u64> = self
            .world
            .query::<(&Player, &Vitals)>()
            .iter(&self.world)
            .filter(|(_, vitals)| vitals.spawned)
            .map(|(player, _)| player.number)
            .collect();
        // Where each player is, for the facing of the mobs that fight it.
        let positions: FxHashMap<u64, Position> = everyone.iter().copied().collect();
        // Undying (loop3): the cards in three passes. In mob order the ids and the timelines
        // are taken; each card's read-only part (its fields, effects, tree pose and timeline
        // frame) runs in chunks on the tick threads; in mob order the shown maps, the mobs and
        // the timelines take the results. Pass 2 reads only the mob's own entries, and pass 3
        // writes only those; a mob listed twice goes through the passes alone, as before.
        let unique = {
            let mut listed: FxHashSet<u64> =
                FxHashSet::with_capacity_and_hasher(mobs.len(), Default::default());
            mobs.iter().all(|(entity, _, _)| listed.insert(*entity))
        };
        let threads = self
            .settings
            .tick_threads
            .min(mobs.len() / self.card_chunk_min.max(1))
            .max(1);
        let batch = if unique { mobs.len().max(1) } else { 1 };
        for group in mobs.chunks(batch) {
            let mut takes: Vec<CardTake<'_>> = Vec::with_capacity(group.len());
            for &(entity, position, state) in group {
                everyone.push((entity, position));
                if self.mobs.health(entity).is_some() {
                    nw_messages::hold_raw_id(self.raw_ids, entity);
                }
                let owner = self.mobs.owner(entity);
                let asset = self.mobs.asset(entity);
                let unseen = owner.is_some_and(|owner| !spawned.contains(&owner));
                let look = content
                    .mob_looks
                    .look(state.vitals_id, asset)
                    .filter(|look| look.alc.is_some() && !unseen);
                let slot = look.map(|_| {
                    self.mob_timelines
                        .take_in_view(entity, server_time, position, owner.is_some())
                });
                takes.push(CardTake {
                    entity,
                    position,
                    state,
                    owner,
                    asset,
                    look,
                    slot,
                });
            }
            let read = CardRead {
                mobs: &self.mobs,
                content: &content,
                animations: &self.creature_animations,
                mob_effects: &self.mob_effects,
                boss_phases: &self.boss_phases,
                skinned: &self.skinned,
                positions: &positions,
                server_time,
            };
            let drafts = read.drafts(takes, threads);
            for draft in drafts {
                let card = self.finish_card(draft, now_ms);
                cards.insert(card.entity, card);
            }
        }
        let shown: FxHashSet<u64> = cards.keys().copied().collect();
        self.mob_timelines.keep_only(&shown);
        self.mob_health_shown
            .retain(|entity, _| shown.contains(entity));
        self.invulnerable_shown
            .retain(|entity, _| shown.contains(entity));
        self.boss_phases_shown
            .retain(|entity, _| shown.contains(entity));
        self.mob_effects_shown
            .retain(|entity, _| shown.contains(entity));
        self.look_targets.retain(|entity, _| shown.contains(entity));
        let mobs = &self.mobs;
        self.boss_phases
            .retain(|entity, _| mobs.health(*entity).is_some());
        self.boss_engaged_ms
            .retain(|entity, _| mobs.health(*entity).is_some());
        // A corpse leaves the skinned ones when its mob lives again or is gone.
        self.skinned
            .retain(|entity, _| mobs.health(*entity) == Some(0));
        let skinned = &self.skinned;
        self.skinned_shown
            .retain(|entity| skinned.contains_key(entity));
        self.blocks_shown
            .retain(|entity, _| mobs.health(*entity).is_some());
        self.unnumbered_actions
            .retain(|(entity, _)| mobs.health(*entity).is_some());
        self.guard_segments_shown
            .retain(|entity, _| mobs.health(*entity).is_some());
        // The radius is checked at start to be a finite number above 0.
        let Some(mut grid) = SpatialGrid::new(self.settings.interest_radius_m) else {
            return Ok(Bundled::default());
        };
        for (number, position) in &everyone {
            grid.insert(*number, *position);
        }
        let cards_seconds = started.elapsed().as_secs_f64();
        let near = Neighbourhood {
            grid: &grid,
            positions: everyone.iter().copied().collect(),
            cards,
            mob_looks: &content.mob_looks,
            level: &content.tutorial_level,
            nodes: &self.nodes,
            encounter_roots: &self.encounter_roots,
            encounter_objects: &self.encounter_objects,
            stations: (!self.is_tutorial()).then_some(&self.stations),
            quest_objects: &content.quest_objects,
            locked_doors: &content.locked_doors,
            view_radius_m: self.settings.interest_radius_m,
            bags: &self.bags,
            performances: &self.performances,
            progression: &content.progression,
            cooldown_abilities: &content.cooldown_abilities,
            store: &content.store,
            entitlement_indexes: &content.entitlement_indexes,
            mutation_week: mutations::schedule_week(&content.mutations, self.unix_s()),
            territories: &self.territories,
            charting: &content.charting,
            territory_projects: &content.territory_projects,
            wars: &self.wars,
            war_unix_ms: self.unix_ms(),
            replicas,
            world_id: self.settings.world_id,
            share_remote_steps: self.share_remote_steps,
            now_ms,
            server_time,
        };
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        let mut players: Vec<(Mut<Player>, &Body, &Vitals)> =
            query.iter_mut(&mut self.world).collect();
        let threads = self
            .settings
            .tick_threads
            .min(players.len() / self.settings.bundle_min_players.max(1))
            .max(1);
        if threads == 1 {
            return near.bundles_of(&mut players).map(|bundled| Bundled {
                cards_seconds,
                ..bundled
            });
        }
        if crate::tick_pool::on() {
            // Undying (t-04): small runs of players to whichever thread is free, the loop thread
            // among them; the bundles in the players' order.
            let site = crate::tail_trace::JOIN_BUNDLES;
            let piece = crate::tick_pool::piece(site, players.len(), threads);
            let parts = crate::tick_pool::map_pieces(site, players, threads, piece, |mut part| {
                near.bundles_of(&mut part)
            });
            let mut bundled = Bundled {
                cards_seconds,
                ..Bundled::default()
            };
            for part in parts {
                let part = part?;
                bundled.outgoing.extend(part.outgoing);
                bundled.members += part.members;
            }
            return Ok(bundled);
        }
        let chunk = players.len().div_ceil(threads);
        let parts: Vec<Result<Bundled, MessageError>> = std::thread::scope(|scope| {
            let mut chunks = players.chunks_mut(chunk);
            let first = chunks.next();
            let spawning = Instant::now();
            let handles: Vec<_> = chunks
                .map(|part| {
                    scope.spawn(|| {
                        crate::tail_trace::pin(crate::tail_trace::Role::Work);
                        near.bundles_of(part)
                    })
                })
                .collect();
            crate::tail_trace::spawned(spawning);
            // Undying (T389): the tick thread builds the first chunk itself while the others run,
            // in place of waiting idle: one thread fewer to start and to wait for.
            let mut parts = vec![first.map_or_else(|| Ok(Bundled::default()), |part| near.bundles_of(part))];
            let waiting = Instant::now();
            parts.extend(handles.into_iter().map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            }));
            crate::tail_trace::join_wait(crate::tail_trace::JOIN_BUNDLES, waiting);
            parts
        });
        let mut bundled = Bundled {
            cards_seconds,
            ..Bundled::default()
        };
        for part in parts {
            let part = part?;
            bundled.outgoing.extend(part.outgoing);
            bundled.members += part.members;
        }
        Ok(bundled)
    }

    /// Undying (loop3): the shown maps, the mobs and the timelines take a card's read part
    /// ([`CardRead::draft`]), in mob order: the steps of the one card loop that wrote.
    fn finish_card(&mut self, draft: CardDraft, now_ms: u64) -> MobCard {
        let CardDraft {
            mut card,
            target,
            boss_phase,
            effects,
            unnumbered,
            slot,
        } = draft;
        let (entity, owner, state) = (card.entity, card.owner, card.state);
        // Only the tutorial's own mobs: every retail tutorial creature has its look target on
        // component 4; other prefabs use that component for other states.
        if let Some(target) = target.filter(|_| owner.is_some()) {
            card.look_target_changed = self.look_targets.insert(entity, target) != Some(target);
        }
        card.look_target = self.look_targets.get(&entity).copied().map(facet_entity);
        let previous = self.mob_health_shown.insert(entity, state.health);
        card.health_changed = previous != Some(state.health);
        card.first_damage = card.health_changed
            && previous == Some(state.max_health)
            && state.health < state.max_health;
        card.invulnerable_changed = self
            .invulnerable_shown
            .insert(entity, card.invulnerable)
            .is_some_and(|shown| shown != card.invulnerable);
        if let Some(phase) = boss_phase {
            let shown = self.boss_phases_shown.insert(entity, phase);
            card.boss_phase = Some(phase);
            card.boss_phase_changed = shown != Some(phase);
        }
        let shown = self.mob_effects_shown.get(&entity);
        if shown.is_some_and(|(_, entries)| *entries != effects)
            || (shown.is_none() && !effects.is_empty())
        {
            let version = shown.map_or(0, |(version, _)| *version) + 1;
            self.mob_effects_shown.insert(entity, (version, effects));
            card.remote_effects_changed = true;
        }
        card.remote_effects = self.mob_effects_shown.get(&entity).cloned();
        card.skinned_changed = card.skinned && self.skinned_shown.insert(entity);
        let was_blocking = self.blocks_shown.insert(entity, card.blocking);
        card.blocking_changed = was_blocking.map_or(card.blocking, |was| was != card.blocking);
        card.affiliations = self
            .outpost_rush_summon_team(entity)
            .map(members::summon_affiliations);
        if let Some(action) = unnumbered {
            log_unnumbered(&self.mobs, &mut self.unnumbered_actions, entity, action);
        }
        if let Some(slot) = slot {
            let alert_started = card.alc.as_ref().is_some_and(|frame| frame.alert_started);
            self.mob_timelines.put(entity, slot, card.server_ms);
            if alert_started {
                self.mobs.freeze(entity, now_ms + ALERT_STAND_MS);
            }
            if let Some(length_ms) = self.mob_timelines.take_reaction(entity) {
                self.mobs.react(entity, now_ms, length_ms);
            }
        }
        // The guard's segments go with the card and with the next state after each change;
        // a change waits for a state.
        card.guard_segments = self.guard_segments(entity);
        card.guard_segments_changed = card.guard_segments.is_some()
            && card.guard_segments != self.guard_segments_shown.get(&entity).copied();
        let stepped = card.alc.as_ref().is_some_and(|frame| frame.step.is_some());
        if let Some(segments) = card.guard_segments.filter(|_| stepped) {
            self.guard_segments_shown.insert(entity, segments);
        }
        card
    }

    /// Refuses a new player that would break a world rule.
    fn check(&mut self, arrival: &Arrival) -> Result<(), WorldError> {
        if self.by_connection.contains_key(&arrival.connection) {
            return Err(WorldError::AlreadyJoined(arrival.connection.clone()));
        }
        if self.player_of(arrival.character).is_some() {
            return Err(WorldError::CharacterInWorld(arrival.character));
        }
        if self.players() >= self.settings.max_players as usize {
            return Err(WorldError::Full);
        }
        let position = arrival.position;
        if WorldPosition::from_metres(position.x, position.y, position.z).is_none() {
            return Err(WorldError::NotFinite);
        }
        if !self.may_enter(arrival.character) {
            return Err(WorldError::NotInInstance(arrival.character));
        }
        Ok(())
    }

    fn spawn(
        &mut self,
        mut arrival: Arrival,
        motion: Motion,
        replication: Replication,
        last_time_synch_ms: u64,
        handoffs: u64,
        no_handoff_before_ms: u64,
    ) {
        nw_messages::hold_raw_id(self.raw_ids, arrival.number);
        let kept_effects = std::mem::take(&mut arrival.progression.status_effects);
        // A player that comes in at health 0 is dead: it respawns as any dead player does.
        let mut vitals = Vitals::new(arrival.health, arrival.spawned);
        if arrival.health.is_dead() {
            vitals.dead_since_ms = Some(self.last_now_ms);
        }
        let mut abilities = abilities::AbilityRun::default();
        if let Some(saved) = arrival.progression.vitals {
            abilities.mana.restore(from_milli(saved.mana_milli));
        }
        abilities.restore_cooldowns(
            &arrival.progression.ability_cooldowns,
            (self.last_now_ms, self.server_ms),
        );
        let arrival_masteries = tradeskill::arrival_masteries(
            &arrival.progression.masteries,
            arrival.backstory.as_deref(),
            &self.content,
        );
        let season = seasons::SeasonPass::arrive(
            &arrival.progression.season,
            &self.content.seasons,
            unix_ns(self.server_ms),
            &mut self.dice,
        );
        let entity = self
            .world
            .spawn((
                Player {
                    connection: arrival.connection.clone(),
                    character: arrival.character,
                    name: arrival.name,
                    look: arrival.look,
                    gear: match &arrival.items {
                        Some(items) => {
                            let mut gear = Gear::carried_in(
                                &self.content.kits,
                                arrival.character,
                                items,
                                arrival.drawn_weapon,
                                arrival.active_weapon,
                            );
                            gear.restore_inventory(&self.content.kits, &arrival.inventory);
                            // Undying (T452): worn bind-on-equip items from before T452 bind now.
                            gear.bind_worn(|item_id| self.content.binds_on_equip(item_id));
                            if !arrival.saved {
                                gear.mark_unsaved();
                            }
                            Some(gear)
                        }
                        // Undying (T390): a character with no archetype pick saved (its creation
                        // params had no `backstory`) and no saved items arrives with an empty bag
                        // and nothing worn, not without gear: without gear it had no bag, no
                        // worn slot and no weapon to draw, and nothing could give it one ("the
                        // player has no bag"; the loadbot characters, live 2026-12-03).
                        None => Some(
                            Gear::starter(
                                &self.content.kits,
                                arrival.character,
                                arrival.backstory.as_deref(),
                            )
                            .unwrap_or_else(|| {
                                Gear::carried_in(&self.content.kits, arrival.character, &[], None, None)
                            })
                            .with_tools(&self.content.kits, &self.content.start_tools),
                        ),
                    },
                    item_changes: storage_search::ItemChanges::default(),
                    backstory: arrival.backstory,
                    number: arrival.number,
                    bundles_sent: replication.bundles_sent,
                    bundled_ticks: 0,
                    last_time_synch_ms,
                    day_phase: arrival.spawned.then(|| {
                        (
                            nw_messages::FacetHeader::of(
                                nw_messages::facet::component::TIME,
                                arrival.number,
                            ),
                            None,
                        )
                    }),
                    interest: Interest::new(
                        self.settings.interest_radius_m,
                        self.settings.max_visible_players,
                    ),
                    slots: replication.slots,
                    own_card_sent: false,
                    own_card_due_ms: arrival.own_card_due_ms,
                    own_card_bundle: None,
                    login: arrival.login,
                    own_card_sent_ms: 0,
                    others_due_ms: if arrival.spawned { Some(0) } else { None },
                    client_context: arrival.client_context,
                    flow: arrival.flow,
                    leave_at_ms: None,
                    phasing_left_ms: None,
                    moved: false,
                    move_facing: None,
                    push: None,
                    tracked: TrackedBody::new(motion.position()),
                    input_counter: None,
                    input_clock_ms: None,
                    aim_camera_until_ms: None,
                    state_number: None,
                    state_stepped: false,
                    own_state_sent: false,
                    remote_behind: false,
                    input_arrived_ms: None,
                    state_snapshot: None,
                    view: None,
                    facing: None,
                    facing_from_stick: false,
                    facing_sent: None,
                    strafe_camera: true,
                    camera: None,
                    aim: None,
                    view_sent: None,
                    slayer: slayer::SlayerTrack::default(),
                    remote_plan: replica::RemotePlan::default(),
                    throttle_cleared: false,
                    throttle_clear_sent_ms: None,
                    defer_throttle_clear: false,
                    auto_pin: arrival.auto_pin,
                    holds: arrival.holds,
                    home_layer: arrival.home_layer,
                    pvp_flagged: arrival.pvp_flagged,
                    fort_experience_bonus: false,
                    territory_experience_share: 0.0,
                    effect_experience_share: 0.0,
                    afflictions: afflictions::AfflictionMeters::default(),
                    pvp_wait: faction::PvpFlagWait::wanted(
                        arrival.progression.pvp_wanted && !arrival.pvp_flagged,
                        arrival.pvp_flag_left_ms,
                    ),
                    ffa: faction::FfaWatch::default(),
                    own_places: OwnPlaces::default(),
                    footing: Footing::SPAWN,
                    footing_sent: Footing::SPAWN,
                    teleport_step: None,
                    refused_since_ms: None,
                    last_grounded: Some(motion.position()),
                    camera_held_until_ms: None,
                    looking_through_loadout: false,
                    data_bits_high: PLAYER_DATA_BITS_HIGH,
                    own_bits_echoes: 0,
                    arrived_ms: None,
                    loadout_change_due: false,
                    own_spawned_ms: None,
                    teleports: 0,
                    quest: None,
                    done_quests: arrival.quests.done.clone(),
                    quests_unsaved: !arrival.saved,
                    tracker_floor: arrival.quests.tracker_version,
                    experience: arrival.progression.experience,
                    experience_changed: false,
                    rested: rested::RestedPool::at_join(
                        &self.content.progression,
                        arrival.progression.experience,
                        arrival.progression.rested_experience,
                        arrival.progression.away_ns,
                    ),
                    coins: arrival.progression.coins,
                    coins_changed: false,
                    coin_changes: Vec::new(),
                    loot: loot_bag::PlayerLoot::with_limits(&arrival.progression.loot_limits),
                    progression_saved: arrival.saved.then(|| arrival.progression.clone()),
                    masteries: progression::Masteries::of(
                        &arrival_masteries,
                        &self.content.progression,
                        arrival.mastery_versions,
                    )
                    .with_points(
                        &arrival.progression.weapon_points,
                        &self.content.progression,
                    )
                    .with_territory_points(&arrival.progression.territory_points)
                    .with_slots(
                        &arrival.progression.ability_slots,
                        &self.content.progression,
                    )
                    .with_presets(&arrival.progression.mastery_presets),
                    map_markers: arrival.progression.map_markers.clone(),
                    map_routes: arrival.progression.map_routes.clone(),
                    route_offers: Vec::new(),
                    attributes: points::Attributes::of(
                        &arrival.progression.attributes,
                        arrival.attribute_version,
                    ),
                    meta: meta_achievements::MetaState::of(
                        &arrival.progression.meta_counters,
                        &arrival.progression.meta_completed,
                    ),
                    title: arrival.progression.title,
                    // The card carries both ([`Player::shown_social`]).
                    title_changed: false,
                    pronoun: arrival.progression.pronoun,
                    pronoun_changed: false,
                    look_change: None,
                    look_flag: nw_messages::appearance::LOOK_UNCHANGED,
                    afk: afk::AfkWatch::carried(arrival.afk_idle_ms),
                    level_sent: None,
                    game_master: arrival.game_master,
                    account_in_probation: arrival.account_in_probation,
                    account: arrival.account,
                    entitlements: arrival.entitlements.clone(),
                    balances: arrival.balances.clone(),
                    entitlements_changed: false,
                    station: None,
                    station_interaction: None,
                    faction: arrival.progression.faction,
                    course: quick_course::PlayerCourse::default(),
                    recipe_cooldowns: RecipeCooldownCounts::from_counts(
                        arrival
                            .progression
                            .recipe_cooldowns
                            .iter()
                            .map(|count| CooldownCount {
                                recipe: count.recipe_id.clone(),
                                count: count.count,
                                ends_ns: count.ends_ns,
                            }),
                    ),
                    last_interaction: None,
                    open_interaction: None,
                    open_board: None,
                    board_version: 0,
                    faction_offers: None,
                    interacting: false,
                    territories: Vec::new(),
                    last_zone: None,
                    travel: travel::TravelState::of(arrival.progression.travel.clone()),
                    strikes: quest_objects::Strikes::default(),
                    detected: HashSet::new(),
                    // The client gets the running ones with the first bundles.
                    cooldowns: arrival
                        .progression
                        .consumable_cooldowns
                        .iter()
                        .map(|cooldown| ConsumableCooldown {
                            consumable: cooldown.consumable,
                            end_us: cooldown.end_us,
                            group: cooldown.group,
                        })
                        .collect(),
                    cooldowns_changed: !arrival.progression.consumable_cooldowns.is_empty(),
                    item_effects: item_calls::ItemEffects::default(),
                    status_effects: status_effects::StatusEffects::default(),
                    passives: passives::PassiveReady::default(),
                    fall: fall_damage::FallTrack::default(),
                    health_sent: None,
                    deaths_door_sent: false,
                    health_max_sent: None,
                    life_ms: 0,
                    stamina: arrival
                        .progression
                        .vitals
                        .map_or_else(Stamina::default, |saved| {
                            Stamina::restored(from_milli(saved.stamina_milli))
                        }),
                    abilities,
                    attack_playing: None,
                    // The clock of the last tick: a sim ticks before its first admit.
                    mount: mount::PlayerMount::of(
                        &arrival.progression.mounts,
                        self.last_now_ms,
                        self.server_ms,
                    ),
                    fishing: fishing::PlayerFishing::continuing(
                        arrival.fishing_sequence,
                        arrival.progression.fishing_bait.clone(),
                    ),
                    music: music::PlayerMusicState::of(&arrival.progression.music),
                    notifications: notifications::ShownNotifications::of(
                        &arrival.progression.notifications,
                    ),
                    combat: CombatTimer::default(),
                    list_version: FIRST_VERSION,
                    extra_members: Vec::new(),
                    game_events: game_event_log::GameEventLog::default(),
                    social: social_states::PlayerSocial::default(),
                    gathers: GatherCounters::default(),
                    cyclic_turns: arrival
                        .progression
                        .cyclic_turns
                        .iter()
                        .map(|(stone, turns)| (stone.clone(), *turns))
                        .collect(),
                    node_versions: HashMap::new(),
                    encounter_root_versions: HashMap::new(),
                    encounter_object_versions: HashMap::new(),
                    bag_versions: HashMap::new(),
                    ended_gather: None,
                    statics: StaticViews::default(),
                    assets: AssetViews::default(),
                    solids: None,
                    arena: instances::ArenaPlayer::of(arrival.progression.arena.clone()),
                    season,
                    war: wars::WarView::default(),
                    queue: queue::QueuePlayer::default(),
                    mutation_view: mutations::ScheduleView::default(),
                    claims_sent: None,
                    map_sent: None,
                    map_floor: 0,
                    desk: governance::PlayerDesk::default(),
                    frozen: false,
                    handoffs,
                    no_handoff_before_ms,
                    remote_spawned_ms: None,
                    crossed: false,
                    hold_snapshot: false,
                    crossing_wait_since_ms: None,
                },
                Body { motion },
                vitals,
            ))
            .id();
        if self.settings.shared_storage
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
        {
            gear.share_storages(true);
        }
        self.by_connection.insert(arrival.connection, entity);
        self.camp_arrived(entity);
        self.restore_consumable_effects(entity, &kept_effects);
    }

    fn leave_all(&mut self, connections: &[ConnectionRef]) -> Vec<Departure> {
        connections
            .iter()
            .filter_map(|connection| self.leave(connection))
            .collect()
    }

    fn player_of(&mut self, character: Uuid) -> Option<Entity> {
        let mut query = self.world.query::<(Entity, &Player)>();
        query
            .iter(&self.world)
            .find(|(_, player)| player.character == character)
            .map(|(entity, _)| entity)
    }

    /// The departure of `entity` with all its items (outside the tutorial).
    fn departure(&self, entity: Entity) -> Option<Departure> {
        let player = self.world.get::<Player>(entity)?;
        let body = self.world.get::<Body>(entity)?;
        let saves = !self.is_tutorial();
        let items = player.gear.as_ref().filter(|_| saves).map(Gear::carried);
        let saved_quests = saves.then(|| quests_of(&self.quests, self.last_now_ms, player));
        let progression = saves.then(|| player.progression());
        Some(departure_of(player, body, items, saved_quests, progression))
    }
}

/// Where `shove` moves a player at `from` away from or toward a mob at `mob_at`, on the line
/// between them: away at the player's height, toward the mob at the mob's (it lands on the
/// mob's floor); `None` when they stand on one spot.
fn shoved_to(from: Position, mob_at: Position, shove: Shove) -> Option<Position> {
    let distance = from.horizontal_distance(mob_at);
    if distance <= f32::EPSILON {
        return None;
    }
    let (east, north) = (
        (from.x - mob_at.x) / distance,
        (from.y - mob_at.y) / distance,
    );
    let (base, metres) = match shove {
        Shove::To(metres) => (mob_at, metres),
        Shove::Away(metres) => (from, metres),
    };
    Some(Position {
        x: base.x + east * metres,
        y: base.y + north * metres,
        z: base.z,
    })
}

/// Queues `messages` for the client of `connection` on the reliable message channel; a message
/// that cannot be encoded is logged and left out.
pub(crate) fn send_now(
    outgoing: &mut Vec<Outgoing>,
    connection: &ConnectionRef,
    messages: &[ServerMessage],
) {
    let envelopes: Vec<Vec<u8>> = messages
        .iter()
        .filter_map(|message| {
            message
                .envelope()
                .inspect_err(|error| tracing::warn!(%error, "message not sent"))
                .ok()
        })
        .collect();
    if !envelopes.is_empty() {
        outgoing.push(Outgoing {
            connection: connection.clone(),
            channel: MESSAGE_CHANNEL,
            reliable: true,
            envelopes,
        });
    }
}

/// The messages when mob `mob` picks player `number` as its target (2415); a sailor's tutorial
/// AI also saw the player (955; live-tutorial note, section 7). No 1790 homing clear: retail
/// sent 22,226 2415 in 841 ledgers, 786 of those ledgers hold no 1790, and 61 of 12,577 2415
/// had a 1790 within 100 ms (`reports/recordings/unsent-messages.md`).
fn targeted(number: u64, mob: u64, tutorial_ai: bool) -> Vec<ServerMessage> {
    use nw_messages::facet::component;
    let mut messages = vec![ServerMessage::SelectedAsTarget(SelectedAsTargetMsg(TargetMsg {
        header: nw_messages::FacetHeader::of(component::AI_TARGETABLE, number),
        creature: facet_entity(mob),
    }))];
    if tutorial_ai {
        messages.push(ServerMessage::PlayerSeenByAi(PlayerSeenByAiMsg {
            header: nw_messages::FacetHeader::of_child(
                component::TUTORIAL_AI,
                component::TUTORIAL_AI_CHILD,
                mob,
            ),
        }));
    }
    messages
}

/// The messages when mob `mob`, whose `CharacterComponent` is `collision`, dies near player
/// `number`: it drops the player as its target (3916) and stops colliding (1793).
fn died(number: u64, mob: u64, collision: u64) -> [ServerMessage; 2] {
    use nw_messages::facet::component;
    [
        ServerMessage::UnselectedAsTarget(UnselectedAsTargetMsg(TargetMsg {
            header: nw_messages::FacetHeader::of(component::AI_TARGETABLE, number),
            creature: facet_entity(mob),
        })),
        ServerMessage::DisableCollision(DisableCollisionMsg {
            header: nw_messages::FacetHeader::of(collision, mob),
        }),
    ]
}

/// The display name string id of the ruin chest (the retail answer).
const CHEST_DISPLAY_NAME: &[u8] = b"@LootContainer_AncientSmall_DisplayName";
/// The validation result of an accepted interaction.
const INTERACTION_ACCEPTED: u8 = 1;

/// The entity number whose facet entity is that of the static entity `target` (its first eight
/// bytes reversed, as for a player).
fn facet_number(target: &[u8; nw_messages::wire::RAW_ID_LEN]) -> u64 {
    let mut first = [0; 8];
    first.copy_from_slice(&target[..8]);
    u64::from_be_bytes(first)
}

/// The answer to player `number`'s gather `request` (3743; ftue-static-entities note, section
/// 5): `status` 1 accepts it, 2 refuses a busy one; the chest's accept names it (`name`), an
/// open-world node's names nothing.
fn gather_answer(
    number: u64,
    request: InteractionRequest,
    status: u8,
    name: &[u8],
) -> ServerMessage {
    ServerMessage::InteractionValidated(InteractionValidatedMsg {
        header: nw_messages::FacetHeader::of(nw_messages::facet::component::INTERACTOR, number),
        target: request.target,
        target_entity: request.target_entity,
        interaction: request.interaction,
        kind: request.kind,
        status,
        name: name.to_vec(),
        extra: 0,
        // An id of unknown meaning: one per player and interaction.
        id: *Uuid::new_v5(
            &Uuid::from_u64_pair(number, request.interaction),
            &request.target,
        )
        .as_bytes(),
    })
}

/// The end of player `number`'s gather `request`: the interaction ends (3746) and the chest's
/// gathering stops (2724).
fn gather_end(number: u64, request: InteractionRequest) -> [ServerMessage; 2] {
    [
        ServerMessage::InteractionEnded(InteractionEndedMsg {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::INTERACTOR, number),
        }),
        gather_interrupted(request),
    ]
}

/// The gathering of the object of `request` stops (2724, to its gatherable controller).
fn gather_interrupted(request: InteractionRequest) -> ServerMessage {
    ServerMessage::GatheringInterrupted(GatheringInterruptedMsg {
        header: nw_messages::FacetHeader::of(
            nw_messages::facet::component::CHEST_GATHERABLE_CONTROLLER,
            facet_number(&request.target),
        ),
    })
}

fn departure_of(
    player: &Player,
    body: &Body,
    items: Option<Vec<CarriedItem>>,
    quests: Option<PlayerQuests>,
    progression: Option<PlayerProgression>,
) -> Departure {
    let inventory = items
        .as_ref()
        .and(player.gear.as_ref())
        .map(Gear::inventory);
    Departure {
        connection: player.connection.clone(),
        character: player.character,
        account: player.account,
        position: body.motion.position(),
        moved_at_ms: body.motion.moved_ms(),
        quests,
        items,
        inventory,
        progression,
        female: player.look.is_some_and(|look| look.is_female()),
    }
}

/// The quests of `player` to save or carry: its running quests (from `quests`, at `now_ms`) and
/// its done list.
fn quests_of(
    quests: &HashMap<u64, Vec<ActiveQuest>>,
    now_ms: u64,
    player: &Player,
) -> PlayerQuests {
    PlayerQuests {
        active: quests
            .get(&player.number)
            .into_iter()
            .flatten()
            .map(|quest| {
                let run = QuestRun {
                    mission: quest.take,
                    ..quest.run.export(now_ms)
                };
                (quest.def.id.clone(), run)
            })
            .collect(),
        done: player.done_quests.clone(),
        tracker_version: player.tracker_shown(),
    }
}

impl SimWorld {
    /// How far a push of player `entity` from `from` toward `to` goes: over the floor the
    /// players walked, to the first wall of its ground (the level's and the solids it sees).
    fn push_reach(&self, entity: Entity, from: Position, to: Position) -> Position {
        let solids = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.solids.clone());
        match solids {
            Some(solids) => {
                self.walked_floor
                    .reach(from, to, &LevelGround::new(&*self.ground, solids))
            }
            None => self.walked_floor.reach(from, to, &*self.ground),
        }
    }
}

/// What mob `entity` of the creature slice `asset` shows from its tree, when it runs one: the
/// numbers of the action it plays in the creature's files (`table`), its tag state, and its
/// facing once it turned.
///
/// An action that the creature's files do not number goes out as a numbered action of the same
/// fragment ([`crate::mob_ai::MobAi::action_of_fragment`]). With none of those, or with a fragment that has no
/// number, nothing can go to the client: the mob shows its idle ([`mob_timeline`]), and the
/// first time for each mob and action (`logged`) a debug line says so. Live 2026-11-26 05:28:32 UTC on: the knife priest
/// (archetype 932) ran with the unnumbered `Move_Combat_Blocking` and glided in the idle pose
/// (the grid rule of `content-tool ai-data` now resolves its run to `Move_Combat`).
///
/// Undying (loop3): with the shown action that has no client number, for [`log_unnumbered`].
fn tree_pose(
    mobs: &Mobs,
    table: &CreatureAnimations,
    (entity, asset): (u64, [u8; ASSET_ID_LEN]),
) -> (Option<TreePose>, Option<u32>) {
    let Some(mind) = mobs.tree(entity) else {
        return (None, None);
    };
    let creature = table.get(&asset);
    let mut unnumbered = None;
    let entry =
        mobs.shown(entity)
            .zip(creature)
            .and_then(|((shown, action, fragment), creature)| {
                // An action without a client number shows as a numbered action of its fragment.
                let numbered = creature.action(action).or_else(|| {
                    mobs.ai()
                        .action_of_fragment(mind.archetype(), fragment, |name| {
                            creature.action(name).is_some()
                        })
                        .and_then(|name| creature.action(name))
                });
                let numbers = creature.fragment(fragment).zip(numbered);
                if numbers.is_none() {
                    unnumbered = Some(shown.action);
                }
                let (fragment, action) = numbers?;
                Some(TreeEntry {
                    fragment,
                    action,
                    serial: shown.serial,
                })
            });
    let tag_names: Vec<&str> = mind.tags().iter().map(|tag| mobs.ai().name(*tag)).collect();
    let pose = TreePose {
        entry,
        tags: creature.map_or([0; FRAG_TAGS_LEN], |creature| {
            creature.tag_state(&[], &tag_names)
        }),
        facing: mind.turned().then_some(mind.yaw()),
    };
    (Some(pose), unnumbered)
}

/// Undying (loop3): the ghost state of an awake mob, as [`Mobs::awake_states`] gives it.
fn ghost_state(ai: &crate::mob_ai::MobAi, mob: &Mob, spawn: &VitalsSpawn) -> MobGhost {
    MobGhost {
        health: mob.health.current(),
        max_health: mob.health.max(),
        returning: mob.returning(ai),
        vitals_id: spawn.vitals_id,
        category_id: spawn.category_id,
        level: spawn.level,
    }
}

/// Logs once per mob and action that mob `entity`'s shown action `action` has no client number.
fn log_unnumbered(mobs: &Mobs, logged: &mut FxHashSet<(u64, u32)>, entity: u64, action: u32) {
    if logged.insert((entity, action))
        && let (Some(mind), Some((_, action, fragment))) = (mobs.tree(entity), mobs.shown(entity))
    {
        tracing::debug!(
            mob = entity,
            archetype = mind.archetype(),
            action,
            fragment,
            "mob action without a client number"
        );
    }
}

/// Undying (loop3): the fewest shown mobs per tick thread for the cards' read part; fewer run
/// on the loop thread alone (a chunk of a few hundred is about a millisecond).
const CARD_CHUNK_MIN: usize = 256;

/// A shown mob as pass 1 of the cards takes it.
struct CardTake<'c> {
    entity: u64,
    position: Position,
    state: MobGhost,
    owner: Option<u64>,
    asset: Option<[u8; ASSET_ID_LEN]>,
    look: Option<&'c crate::player_content::MobLook>,
    slot: Option<TimelineSlot>,
}

/// A card's read part and what pass 3 writes from it.
struct CardDraft {
    card: MobCard,
    target: Option<u64>,
    boss_phase: Option<u32>,
    effects: Vec<(u16, nw_messages::RemoteEffect)>,
    unnumbered: Option<u32>,
    slot: Option<TimelineSlot>,
}

/// What pass 2 of the cards reads.
struct CardRead<'a> {
    mobs: &'a Mobs,
    content: &'a PlayerContent,
    animations: &'a HashMap<[u8; ASSET_ID_LEN], Animations>,
    mob_effects: &'a HashMap<u64, status_effects::StatusEffects>,
    boss_phases: &'a HashMap<u64, u32>,
    skinned: &'a HashMap<u64, u64>,
    positions: &'a FxHashMap<u64, Position>,
    server_time: u64,
}

impl CardRead<'_> {
    /// The drafts of `takes` in their order, in chunks on `threads` threads (this one the first).
    fn drafts(&self, takes: Vec<CardTake<'_>>, threads: usize) -> Vec<CardDraft> {
        crate::tail_trace::CARDS.fetch_add(takes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        if threads <= 1 || takes.len() < 2 {
            return takes.into_iter().map(|take| self.draft(take)).collect();
        }
        if crate::tick_pool::on() {
            // Undying (t-04): small runs of cards to whichever thread is free, in their order.
            let site = crate::tail_trace::JOIN_CARDS;
            let piece = crate::tick_pool::piece(site, takes.len(), threads);
            return crate::tick_pool::map_pieces(site, takes, threads, piece, |part| {
                part.into_iter()
                    .map(|take| self.draft(take))
                    .collect::<Vec<_>>()
            })
            .into_iter()
            .flatten()
            .collect();
        }
        let chunk = takes.len().div_ceil(threads);
        let mut parts: Vec<Vec<CardTake<'_>>> = Vec::with_capacity(threads);
        let mut rest = takes;
        while rest.len() > chunk {
            let tail = rest.split_off(chunk);
            parts.push(rest);
            rest = tail;
        }
        parts.push(rest);
        std::thread::scope(|scope| {
            let mut parts = parts.into_iter();
            let first = parts.next().unwrap_or_default();
            let spawning = Instant::now();
            let handles: Vec<_> = parts
                .map(|part| {
                    scope.spawn(move || {
                        crate::tail_trace::pin(crate::tail_trace::Role::Work);
                        part.into_iter()
                            .map(|take| self.draft(take))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            crate::tail_trace::spawned(spawning);
            let mut drafts: Vec<CardDraft> =
                first.into_iter().map(|take| self.draft(take)).collect();
            let waiting = Instant::now();
            for handle in handles {
                drafts.extend(
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                );
            }
            crate::tail_trace::join_wait(crate::tail_trace::JOIN_CARDS, waiting);
            drafts
        })
    }

    /// The read part of one card: what the card loop read before it wrote.
    fn draft(&self, take: CardTake<'_>) -> CardDraft {
        let CardTake {
            entity,
            position,
            state,
            owner,
            asset,
            look,
            mut slot,
        } = take;
        let mut card = card_of(entity, position, state, owner);
        card.asset = asset;
        card.server_ms = self.server_time;
        let target = self.mobs.target(entity);
        card.invulnerable = self.mobs.invulnerable(entity);
        let boss_phase = self.boss_phases.get(&entity).copied();
        let effects = self
            .mob_effects
            .get(&entity)
            .map(|held| held.remote_entries(&self.content.status_effects))
            .unwrap_or_default();
        card.skinned = self.skinned.contains_key(&entity);
        card.blocking = self.mobs.blocking(entity);
        card.guard = self.mobs.guard(entity);
        let mut unnumbered = None;
        if let (Some(look), Some(slot)) = (look, slot.as_mut()) {
            let (tree, missing) = tree_pose(
                self.mobs,
                &self.content.creature_animations,
                (entity, look.asset.id),
            );
            unnumbered = missing;
            let pose = MobPose {
                position,
                fighting: self.mobs.fighting(entity).unwrap_or(false),
                dead: state.health == 0,
                target: target.and_then(|target| self.positions.get(&target).copied()),
                phase_two: self.mobs.phase_two(entity).is_some(),
                tree,
            };
            let frame: MobFrame =
                slot.advance(self.server_time, &pose, self.animations.get(&look.asset.id));
            card.alc = Some(frame);
        }
        CardDraft {
            card,
            target,
            boss_phase,
            effects,
            unnumbered,
            slot,
        }
    }
}

/// Undying (T389): a remote player's state group built for one viewer sight, and the sight after
/// it ([`Neighbourhood::share_remote_steps`]).
struct SharedStep {
    before: replica::ViewerSight,
    group: Option<BundleGroup>,
    after: replica::ViewerSight,
}

/// What the bundle step of one tick reads: everyone's position, in a grid, and the cards of the
/// living mobs.
struct Neighbourhood<'a> {
    grid: &'a SpatialGrid<u64>,
    /// Undying (T389): by server entity number, with the fast hash (also `cards`, `replicas`).
    positions: FxHashMap<u64, Position>,
    cards: FxHashMap<u64, MobCard>,
    mob_looks: &'a MobLooks,
    /// The tutorial level's static and asset entities.
    level: &'a FtueLevel,
    /// The open world's gather nodes.
    nodes: &'a Nodes,
    /// The open world's encounter roots.
    encounter_roots: &'a encounter_roots::EncounterRoots,
    /// The open world encounters' start objects.
    encounter_objects: &'a encounter_roots::EncounterObjects,
    /// The level's crafting stations; none in the tutorial.
    stations: Option<&'a crafting::Stations>,
    /// The level's quest objects that the client knows by GDE id.
    quest_objects: &'a QuestObjects,
    /// The doors of the level's locked plots.
    locked_doors: &'a locked_doors::LockedDoors,
    /// How near a player a node, station or loot bag is shown: the interest radius.
    view_radius_m: f32,
    /// The loot bags.
    bags: &'a loot_bag::LootBags,
    /// The musical performances.
    performances: &'a music::Performances,
    /// The level table and the weapon masteries.
    progression: &'a Progression,
    /// The abilities of each key's whole cooldown map ([`PlayerContent::cooldown_abilities`]).
    cooldown_abilities: &'a [u32],
    /// The store table and the bit of each entitlement, for the entitlement state.
    store: &'a StoreTable,
    entitlement_indexes: &'a EntitlementIndexes,
    /// Undying (T389): the mutation week of this tick ([`mutations::schedule_week`]), read once
    /// a tick and not once a player.
    mutation_week: Option<nw_content::mutations::MutationWeek>,
    /// The territory claims and their owners.
    territories: &'a land_claims::Territories,
    /// The area map of the content, for the claim a player is in.
    charting: &'a crate::charting::ChartRules,
    /// The town projects of the content, for the planning boards.
    territory_projects: &'a nw_content::territory_projects::TerritoryProjects,
    /// The territory wars.
    wars: &'a wars::Wars,
    /// Unix ms of this tick, for the wars' phases.
    war_unix_ms: u64,
    /// Every player as the players who see it get it this tick.
    replicas: FxHashMap<u64, Replica>,
    /// Undying (T389): a remote player's state group (no card) depends only on the player and
    /// on the viewer's sight of it ([`replica::ViewerSight`]), apart from the viewer's slot
    /// number: it is built once for each sight in a chunk and copied to the other viewers.
    share_remote_steps: bool,
    /// The world this sim serves: every player's home world.
    world_id: Uuid,
    now_ms: u64,
    server_time: u64,
}

impl Neighbourhood<'_> {
    /// The bundles and time messages of `players`, in their order.
    fn bundles_of(
        &self,
        players: &mut [(Mut<Player>, &Body, &Vitals)],
    ) -> Result<Bundled, MessageError> {
        let mut outgoing = Vec::new();
        let mut counted = 0_u64;
        // Undying (T389): each remote player's state group by the sight it was built for, and the
        // sight after it ([`Self::share_remote_steps`]).
        let mut shared_steps: FxHashMap<u64, Vec<SharedStep>> = FxHashMap::default();
        // Undying (T389): the lists of each viewer (the numbers it sees, its remote candidates
        // and the remote players it gets) are kept for the whole chunk and emptied per viewer,
        // not made anew for each.
        let mut numbers: Vec<u64> = Vec::new();
        let mut remote: Vec<RemoteCandidate<'_>> = Vec::new();
        let mut shown_players: FxHashSet<u64> = FxHashSet::default();
        for (player, body, vitals) in players.iter_mut() {
            if player.frozen {
                continue;
            }
            let own = player.number;
            let own_position = body.motion.position();
            let viewer = self.replicas.get(&own);
            let others = self
                .grid
                .near(own_position)
                .filter(|(number, _)| *number != own)
                .map(|(number, position)| {
                    let pinned = viewer
                        .zip(self.replicas.get(&number))
                        .is_some_and(|(viewer, other)| other.fights(number, own, viewer));
                    (number, position, pinned)
                });
            let seen = player.interest.update(own_position, others);
            // Until the client has spawned, other entities share the offline cache with the
            // own player (local-player-check note). After the time-sync they still wait
            // [`OTHER_ENTITY_SETTLE_MS`] so the first InGame bundle is only the own group
            // (live 2026-09-24: 20 beach first-cards 17 ms after InGame failed
            // StateReplication 4585).
            let just_in_game = player.others_due_ms == Some(OTHER_ENTITY_SETTLE_PENDING);
            if just_in_game {
                player.others_due_ms = Some(self.now_ms.saturating_add(OTHER_ENTITY_SETTLE_MS));
            }
            let hold_others = others_held(vitals.spawned, player.others_due_ms, self.now_ms);
            // The first InGame bundle stays own-only. Live 2026-09-24 dumped
            // statics and nodes 33 ms after InGame and failed StateReplication
            // 6077. Bags and nodes go on later ticks; mobs wait the settle.
            let hold_world = !vitals.spawned || just_in_game;
            numbers.clear();
            if !(positions_only() || hold_others) {
                numbers.extend(
                    seen.entered
                        .into_iter()
                        .chain(seen.stayed)
                        .filter(|number| {
                            self.cards.get(number).is_none_or(|card| card.seen_by(own))
                        }),
                );
            }
            if !positions_only() && vitals.spawned && !hold_world {
                numbers.extend(player.statics.numbers());
                numbers.extend(player.assets.numbers());
                numbers.extend(self.nodes.numbers_near(own_position, self.view_radius_m));
                numbers.extend(
                    self.encounter_roots
                        .numbers_near(own_position, self.view_radius_m),
                );
                numbers.extend(
                    self.encounter_objects
                        .numbers_near(own_position, self.view_radius_m),
                );
                if let Some(stations) = self.stations {
                    numbers.extend(stations.numbers_near(own_position, self.view_radius_m));
                }
                numbers.extend(quest_objects::numbers_near(
                    self.quest_objects,
                    own_position,
                    self.view_radius_m,
                ));
                numbers.extend(
                    self.locked_doors
                        .numbers_near(own_position, self.view_radius_m),
                );
                numbers.extend(player.social.entity_numbers());
                let desk_player = &mut **player;
                // A board view in a level entity's slot is in the list as that entity.
                numbers.extend(
                    desk_player
                        .desk
                        .number_in(governance::claim_of(
                            &desk_player.territories,
                            self.charting,
                        ))
                        .filter(|number| *number >= governance::DESK_ENTITY_BASE),
                );
                numbers.extend(
                    self.performances
                        .numbers_near(own_position, self.view_radius_m),
                );
            }
            // A bag is born at the kill. It must card on that tick (retail).
            if !positions_only() && vitals.spawned {
                let shown = player.slots.assigned();
                numbers.extend(self.bags.numbers_near(own_position, self.view_radius_m, |number| {
                    shown.contains_key(&number)
                }));
            }
            numbers.sort_unstable();
            player.slots.keep_only(&numbers);
            // The other players this viewer gets this tick, by priority ([`replica`]).
            remote.clear();
            remote.extend(numbers.iter().filter_map(|number| {
                let replica = self.replicas.get(number)?;
                let position = self.positions.get(number)?;
                Some(RemoteCandidate {
                    number: *number,
                    distance_m: own_position.horizontal_distance(*position),
                    replica,
                    // A player without a slot yet gets one, and its card, below.
                    new: !player.slots.assigned().contains_key(number),
                })
            }));
            player.bundled_ticks = player.bundled_ticks.saturating_add(1);
            let step = player.bundled_ticks;
            shown_players.clear();
            shown_players.extend(player.remote_plan.pick(step, &remote));
            // Until its client spawned the player, the client keeps the own states in its
            // offline portrayal cache and merges every later record of the slot into the cached
            // one; such a merge crashes it (player-component note, crashes 2 and 3). So until
            // then the own group goes out whole, with the card, and the same bundle goes
            // out again on the resend interval below (a fresh build each tick would merge
            // new records into the cached card); after the spawn only the position and the
            // changes go, every tick. Retail sent the own card again only until the client
            // spawned and on a level change, never after the spawn
            // (newchar-retail-2026-09-18: 27 cards in the 9 s before the spawn, 6 at the
            // tutorial exit, none in the 17.5 min after).
            let first_card = !player.own_card_sent && self.now_ms >= player.own_card_due_ms;
            if first_card {
                player.own_card_sent = true;
                player.own_spawned_ms = Some(self.server_time);
                player.life_ms = self.server_time;
                // Undying: a player that crossed keeps its keys, posture, movement and ride.
                if std::mem::take(&mut player.crossed) {
                    player.slayer.spawned_keeping();
                } else {
                    player.slayer.spawned();
                }
            }
            let own_sent = first_card || vitals.spawned;
            let own_card = if first_card {
                OwnCard::Spawn
            } else {
                OwnCard::Without
            };
            // A move by the server goes once the client has spawned, in three states, one per
            // bundle (retail; [`TeleportStep`]).
            let can_move = own_card != OwnCard::Spawn && vitals.spawned;
            let step = if can_move && std::mem::take(&mut player.moved) {
                player.teleports = player.teleports.wrapping_add(1);
                Some(TeleportStep::Place)
            } else if can_move {
                player.teleport_step.take()
            } else {
                None
            };
            let clock = SimWorld::alc_clock(player, self.server_time);
            let teleport = step.map(|step| {
                player.teleport_step = step.next();
                tracing::debug!(
                    player = own,
                    teleports = player.teleports,
                    since_spawn_ms = clock.since_spawn_ms,
                    ?step,
                    "own teleport"
                );
                OwnTeleport::of(player.teleports, clock, player.move_facing, step)
            });
            let mut groups: Vec<BundleGroup> = Vec::new();
            // The slot-2 entity's groups go last: the claims state is larger than a datagram
            // and takes a bundle of its own (retail sends it over several chunks).
            let mut slot_2_groups: Vec<BundleGroup> = Vec::new();
            if own_sent {
                // The whole gear and achievements go with the first card; later the
                // achievements send their changes, and the gear its whole states again after a
                // change.
                let first = own_card == OwnCard::Spawn;
                let achievements = if first {
                    Some(player.flow.first_achievements())
                } else {
                    player.flow.take_achievement_changes()
                };
                let gear = player.gear.as_mut().and_then(|gear| {
                    if first {
                        Some(gear.first_states())
                    } else {
                        gear.take_change()
                    }
                });
                // Retail sends one storage search items (7048) per changed item before the
                // bundle of the change, with the player's last search ([`storage_search`]).
                let item_changes = match (&gear, &player.gear) {
                    (Some(_), Some(held)) => {
                        let carried = held.carried();
                        let stored = held.stored_stacks();
                        let totals = player.item_changes.search_totals(held);
                        player
                            .item_changes
                            .messages(own, &carried, &stored, &totals)
                    }
                    _ => Vec::new(),
                };
                if !item_changes.is_empty() {
                    outgoing.push(Outgoing {
                        connection: player.connection.clone(),
                        channel: MESSAGE_CHANNEL,
                        reliable: true,
                        envelopes: item_changes
                            .iter()
                            .map(ServerMessage::envelope)
                            .collect::<Result<_, _>>()?,
                    });
                }
                // The quest tracker: the whole quest with the first card, then its changes.
                let objectives = player.quest.as_mut().and_then(|quest| {
                    if first {
                        Some(quest.take_first_state())
                    } else {
                        quest.take_change()
                    }
                });
                // The experience and the level: whole with the first card, then after each
                // change; a change of level sends the new level with the experience (retail
                // 899 at each level up, progression-and-gm-mode note section 3), and the camp
                // tiers of the level go in the same bundle's 911 list. The rested pool goes
                // with the first card and with each change of it.
                let rested_changed = player.rested.take_change();
                let progression = if first {
                    let level = self.progression.level_of(player.experience);
                    player.level_sent = Some(level);
                    player.masteries.reach_camp_tiers(self.progression, level);
                    Some(
                        ProgressionState::login_at_level(level, player.experience)
                            .with_rested(player.rested.experience()),
                    )
                } else if std::mem::take(&mut player.experience_changed) {
                    let level = self.progression.level_of(player.experience);
                    let leveled = player.level_sent != Some(level);
                    player.level_sent = Some(level);
                    let state = if leveled {
                        player.masteries.reach_camp_tiers(self.progression, level);
                        // A level up refreshes the game mode schedule before the bundle (6426;
                        // retail Playthrough_Part_01 to 09: 57 of 57 level ups, 2 to 53 ms
                        // before it, with or without a turn-in).
                        let refreshed = ServerMessage::GameModeSchedulerRefreshed(
                            nw_messages::GameModeSchedulerRefreshedMsg::to(own),
                        );
                        outgoing.push(Outgoing {
                            connection: player.connection.clone(),
                            channel: MESSAGE_CHANNEL,
                            reliable: true,
                            envelopes: vec![refreshed.envelope()?],
                        });
                        ProgressionState::level_up(level, player.experience)
                    } else {
                        ProgressionState::experience(player.experience)
                    };
                    Some(if rested_changed {
                        state.with_rested(player.rested.experience())
                    } else {
                        state
                    })
                } else {
                    None
                };
                // The weapon masteries and their point pools: whole with the first card, then
                // after each change.
                let (categorical_progression, progression_points) = if first {
                    let (masteries, pools) = player.masteries.first_states(self.progression);
                    (Some(masteries), Some(pools))
                } else {
                    player.masteries.take_change(self.progression)
                };
                // The attribute points and the mapped abilities (progression note, section 6):
                // whole with the first card, then after a change.
                let player_level = self.progression.level_of(player.experience);
                let point_members = [
                    player
                        .attributes
                        .take_state(&self.progression.points, player_level, first)
                        .map(|state| BundleMember {
                            component: ATTRIBUTE_COMPONENT,
                            state: MemberState::Attributes(state),
                        }),
                    player
                        .masteries
                        .take_abilities(self.progression, first)
                        .map(|state| BundleMember {
                            component: ABILITY_COMPONENT,
                            state: MemberState::Abilities(state),
                        }),
                    // The shown title (2474; title choice module).
                    std::mem::take(&mut player.title_changed).then(|| BundleMember {
                        component: nw_messages::SOCIAL_COMPONENT,
                        state: nw_messages::title_state(player.title.unwrap_or_default()),
                    }),
                    // The chosen pronoun type (4751; title choice module).
                    std::mem::take(&mut player.pronoun_changed).then(|| BundleMember {
                        component: nw_messages::SOCIAL_COMPONENT,
                        state: nw_messages::pronoun_state(player.pronoun),
                    }),
                    // A barber change of the look (6420; barber module).
                    player.look_change.take().map(|change| BundleMember {
                        component: nw_messages::appearance::PLAYER_APPEARANCE_COMPONENT,
                        state: MemberState::Appearance(change),
                    }),
                ];
                // The coins: whole with the first card, then after each change (retail own c60
                // with each quest reward, beach-quests note).
                let currency = (first || std::mem::take(&mut player.coins_changed))
                    .then(|| CurrencyState::of(player.coins));
                // The cooldowns and a heal after a potion; an ability's cooldown goes in the map of
                // the key that started it, as one changed entry (ability-use-wire note).
                let consumables = std::mem::take(&mut player.cooldowns_changed).then(|| {
                    player.list_version += 1;
                    FullList {
                        version: Some(player.list_version),
                        elements: player.cooldowns.clone(),
                    }
                });
                // A first own state carries each key's whole map, as retail's login and level
                // cards do ([`super::abilities::AbilityRun::whole_cooldown_maps`]).
                let mut keys: [Option<CooldownMap>; nw_messages::MAX_MAPPED_SLOTS] = if first {
                    player
                        .abilities
                        .whole_cooldown_maps(self.cooldown_abilities, self.server_time)
                        .map(|elements| {
                            player.list_version += 1;
                            Some(CooldownMap::Full(FullList {
                                version: Some(player.list_version),
                                elements,
                            }))
                        })
                } else {
                    Default::default()
                };
                for (key, cooldown) in player.abilities.take_cooldown_changes() {
                    player.list_version += 1;
                    let change = CooldownChange {
                        cooldown,
                        version: player.list_version,
                    };
                    match keys.get_mut(key) {
                        Some(Some(CooldownMap::Changes(changes))) => changes.push(change),
                        Some(slot) => *slot = Some(CooldownMap::Changes(vec![change])),
                        None => {}
                    }
                }
                let cooldowns = (consumables.is_some() || keys.iter().any(Option::is_some))
                    .then_some(CooldownsState { keys, consumables });
                // What the account holds: whole with the first card, then whole again after each
                // change (retail sent the whole lists 0.3 s after each store purchase).
                let entitlements = (first || std::mem::take(&mut player.entitlements_changed))
                    .then(|| {
                        player.list_version += 1;
                        store_purchase::entitlement_state(
                            player.list_version,
                            self.store,
                            self.entitlement_indexes,
                            &player.entitlements,
                            &player.balances,
                        )
                    });
                // The health goes with each card; between cards, a change of it goes as its own
                // vitals change (retail: 40 to 110 ms after each damaging 3601, flags 3 on the
                // first damage from full health).
                let health = vitals.health.current();
                // A death and a new life go even with a card: the client shows its death screen
                // and takes its moves again only on them (open-world note).
                // Death's door goes first with its own block, then its end with the dead block
                // and the time spent in it (status effects note 2026-10-31).
                // The incapacitated state is on at death's door and off when it ends, by death or
                // by a revive ([`HealthChange::incapacitated`]).
                let was_at_door = player.deaths_door_sent;
                let life = match player.health_sent {
                    // A player that comes in dead (a saved death, or a dead one handed over):
                    // its client shows the death screen and asks for a respawn.
                    None if health == 0 => Some(VitalsData::player_dead(player.life_ms)),
                    Some(sent) if sent > 0 && health == 0 => {
                        player.deaths_door_sent = vitals.downed();
                        Some(if vitals.downed() {
                            VitalsData::player_at_deaths_door(player.life_ms)
                        } else {
                            VitalsData::player_dead(player.life_ms)
                        })
                    }
                    Some(0) if health == 0 && player.deaths_door_sent && !vitals.downed() => {
                        player.deaths_door_sent = false;
                        Some(VitalsData::player_dead_after_door(
                            player.life_ms,
                            vitals.deaths_door_ms.unwrap_or_default(),
                        ))
                    }
                    Some(0) if health > 0 => {
                        player.deaths_door_sent = false;
                        player.life_ms = self.server_time;
                        Some(VitalsData::player_alive(self.server_time))
                    }
                    _ => None,
                };
                // A new max goes as its own vitals change too (retail: `healthMax` alone after a
                // level up or a Constitution spend).
                let health_max = vitals.health.max();
                let max = (own_card == OwnCard::Without
                    && player
                        .health_max_sent
                        .is_some_and(|sent| sent != health_max))
                .then_some(health_max);
                let health_change = ((own_card == OwnCard::Without
                    && player.health_sent != Some(health))
                    || life.is_some()
                    || max.is_some())
                .then(|| HealthChange {
                    health,
                    first_damage: player.health_sent.is_some()
                        && player.health_sent == player.health_max_sent,
                    life,
                    max,
                    incapacitated: (was_at_door != player.deaths_door_sent)
                        .then_some(player.deaths_door_sent),
                });
                player.health_sent = Some(health);
                player.health_max_sent = Some(health_max);
                let stamina = player.stamina.take_change();
                if let Some(percent) = player.abilities.charge.take_change() {
                    player.extra_members.push(abilities::charge_member(percent));
                }
                player.combat.tick(self.now_ms);
                let combat_status = player.combat.take_change(self.now_ms, self.server_time);
                if let Some(state) = objectives.as_ref() {
                    tracing::debug!(
                        player = player.number,
                        first,
                        tracked = ?state.tracked.as_ref().map(|list| (list.version, list.elements.len())),
                        active = ?state.active.as_ref().map(|list| (list.version, list.elements.len())),
                        tasks = ?state.tasks.as_ref().map(|list| (list.version, list.elements.len())),
                        "objectives sent"
                    );
                }
                if let Some(state) = progression.as_ref() {
                    tracing::debug!(player = player.number, first, ?state, "progression sent");
                }
                let card_name = first.then(|| player.name.clone());
                let social = player.shown_social();
                let life = SimWorld::own_life(vitals, player.own_spawned_ms, self.server_time);
                let states = PlayerStates {
                    character_id: *player.character.as_bytes(),
                    identity: card_name.as_deref().map(|name| PlayerIdentity {
                        name,
                        home_world: *self.world_id.as_bytes(),
                        life,
                        social,
                    }),
                    look: player.look,
                    health: Some((vitals.health.current(), vitals.health.max())),
                    gear: gear.as_ref(),
                    achievements: achievements.as_ref(),
                    objectives: objectives.as_ref(),
                    progression,
                    categorical_progression: categorical_progression.as_ref(),
                    progression_points: progression_points.as_ref(),
                    currency,
                    health_change,
                    cooldowns: cooldowns.as_ref(),
                    entitlements: entitlements.as_ref(),
                    stamina,
                    combat_status,
                    mana: player.abilities.mana.take_change(),
                };
                // Every own state carries the own clock, and the place whenever it changed, moving
                // or not, as retail's ([`OwnPlaces`]); not
                // while its moves are refused: that body is the last good one, behind the client
                // (live 2026-09-18: 529 refused moves while running and dodging). The client
                // needs the place: without it (run 22, 2026-09-26) it could not move on the ship and
                // hung in the air after the drop into the sea. The place is only this server's
                // estimate of the body, so the patched client does not correct itself toward it
                // (`scripts/patch-client.py`, own-movement correction): every correction pulled the
                // client and moved the camera the estimate follows (run 21).
                let plain_tick = own_card != OwnCard::Spawn && teleport.is_none();
                let hold_throttle = std::mem::take(&mut player.defer_throttle_clear);
                let slayer = player.slayer.take_due();
                if slayer.state.is_some() || slayer.slots.is_some() {
                    // Undying (T363): the newest record and how long ago it came.
                    tracing::debug!(
                        player = player.number,
                        half = false,
                        number = ?clock.number,
                        counter = ?player.input_counter,
                        since_input_ms = ?player.since_input_ms(self.now_ms),
                        state = ?slayer.state,
                        time = ?slayer.time,
                        slots = ?slayer.slots,
                        "own slayer state"
                    );
                }
                let tick = OwnTick {
                    clock,
                    with_position: player.refused_since_ms.is_none() || player.push.is_some(),
                    clear_throttle: plain_tick
                        && !player.throttle_cleared
                        && !hold_throttle
                        && player.throttle_clear_sent_ms.is_none_or(|sent_ms| {
                            self.now_ms.saturating_sub(sent_ms) >= THROTTLE_CLEAR_RESEND_MS
                        }),
                    slayer,
                    // Retail sent `rotation` and `lookDir` in most own states; the lock holds
                    // only while the client has a current look (lock-on note, section 15.2).
                    view: player.view.filter(|view| Some(*view) != player.view_sent),
                    // Undying (T370): the body, not the camera; held while the inventory camera
                    // is (run 17: an own turn at the open closed the inventory).
                    facing: player
                        .facing
                        .filter(|facing| Some(*facing) != player.facing_sent)
                        .filter(|_| {
                            player
                                .camera_held_until_ms
                                .is_none_or(|until| self.now_ms >= until)
                        }),
                    // Retail's server moves carry no slot 1: a change waits for a plain state.
                    footing: if plain_tick {
                        player.footing.change_since(player.footing_sent)
                    } else {
                        (None, None)
                    },
                };
                if tick.view.is_some() {
                    player.view_sent = tick.view;
                }
                if tick.facing.is_some() {
                    player.facing_sent = tick.facing;
                }
                if tick.clear_throttle {
                    player.throttle_clear_sent_ms = Some(self.now_ms);
                }
                if let Some(mut group) = own_group(
                    own,
                    states,
                    own_position,
                    own_card,
                    teleport,
                    tick,
                    &mut player.own_places,
                )? {
                    if plain_tick {
                        player.footing_sent = player.footing;
                    }
                    // Undying: a change of `dataBitsHigh` ([`travel`]), in a state without slot 1.
                    if player.own_bits_echoes > 0
                        && let Some(alc) = group.members.iter_mut().rev().find_map(|member| {
                            match &mut member.state {
                                MemberState::Alc(alc) => Some(alc),
                                _ => None,
                            }
                        })
                        && let Some(with_bits) = alc.with_data_bits_high(player.data_bits_high)?
                    {
                        *alc = with_bits;
                        player.own_bits_echoes -= 1;
                    }
                    for member in point_members.into_iter().flatten() {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.status_effects.take_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(lists) = player.afflictions.take_lists() {
                        afflictions::put_afflictions(&mut group.members, lists);
                    }
                    if let Some(member) = player.mount.take_own_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.abilities.instances.take_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.fishing.take_own_member(first) {
                        put_member(&mut group.members, member);
                    }
                    if let Some(member) = player.music.take_own_member(first, self.server_time) {
                        put_member(&mut group.members, member);
                    }
                    // The card carries the faction, as retail's (a change sent before the
                    // client took the player as its own was lost: live 2026-11-15).
                    if first {
                        put_member(
                            &mut group.members,
                            player
                                .own_faction_card(self.now_ms, self.server_time)
                                .member()?,
                        );
                    }
                    if achievements.is_some() {
                        player.mount.achievements_changed();
                    }
                    if std::mem::take(&mut player.loadout_change_due) {
                        put_looking_through_loadout(
                            &mut group.members,
                            player.looking_through_loadout,
                        );
                    }
                    // Before the position, one member per component: appended after it, a
                    // second arena state (2406) followed the own ALC of the open-world arrival
                    // and the client failed to read the bundle (run 17, beach: stateSequence 9).
                    for member in player.extra_members.drain(..) {
                        put_member(&mut group.members, member);
                    }
                    if player.game_events.has_change() {
                        player.list_version += 1;
                        let version = player.list_version;
                        if let Some(member) = player.game_events.take_member(version) {
                            put_member(&mut group.members, member);
                        }
                    }
                    groups.push(group);
                }
                // The slot-2 world entity, once the client spawned and the other entities may
                // go out (its card is another entity's card; retail sends it 9 s after the first
                // bundle): the weekly mutations (again at each new week), and once its card,
                // position and territory claims.
                if vitals.spawned && !hold_others {
                    let mut slot_2 = mutations::schedule_group_of(
                        self.mutation_week.as_ref(),
                        &mut player.mutation_view,
                    )?;
                    let spawned = player.claims_sent.is_some();
                    if let Some(mut spawn) =
                        self.territories.members_due(&mut player.claims_sent)?
                    {
                        // Undying: above the version another sim's lists gave the client.
                        if player.map_floor > 0 {
                            self.territories
                                .raise_map_member(&mut spawn, player.map_floor)?;
                        }
                        slot_2 = Some(land_claims::with_slot_2_members(slot_2, spawn));
                    }
                    // The spawn carries the map points; a later change goes alone.
                    if !spawned {
                        player.map_sent = Some(self.territories.map_version());
                    } else if let Some(map) = {
                        let floor = player.map_floor;
                        self.territories
                            .map_member_due(&mut player.map_sent, floor)?
                    } {
                        slot_2 = Some(land_claims::with_slot_2_members(slot_2, vec![map]));
                    }
                    if let Some(wars) = self.wars.member_due(
                        &mut player.war,
                        self.war_unix_ms,
                        self.territories.influence_races(),
                    ) {
                        slot_2 = Some(land_claims::with_slot_2_members(slot_2, vec![wars]));
                    }
                    slot_2_groups.extend(slot_2);
                }
            }
            if let Some(level_info) = player.flow.level_info_due(self.now_ms) {
                outgoing.push(Outgoing {
                    connection: player.connection.clone(),
                    channel: MESSAGE_CHANNEL,
                    reliable: true,
                    envelopes: vec![level_info.envelope()?],
                });
            }
            let statics_ids = player.flow.phase_id().map(|phase_id| {
                let player_gde_ref = raw_id_of_entity(own);
                let mut player_facet = [0; FACET_LEN];
                player_facet.copy_from_slice(&player_gde_ref[..FACET_LEN]);
                player_facet.reverse();
                ftue_entities::SessionIds {
                    player_gde_ref,
                    player_facet,
                    phase_id,
                }
            });
            for &number in &numbers {
                if (music::PERFORMANCE_ENTITY_BASE..crafting::STATION_ENTITY_BASE).contains(&number)
                {
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.performances.group(
                            number,
                            slot,
                            own,
                            own_position,
                            &mut player.music.seen,
                        ));
                    }
                    continue;
                }
                if (social_states::GROUP_ENTITY_BASE..music::PERFORMANCE_ENTITY_BASE)
                    .contains(&number)
                {
                    let player = &mut **player;
                    if let Some(slot) = player.slots.slot(number) {
                        groups.extend(player.social.entity_group(number, slot));
                    }
                    continue;
                }
                if (crafting::STATION_ENTITY_BASE..loot_bag::BAG_ENTITY_BASE).contains(&number) {
                    let Some(slot) = player.slots.slot(number) else {
                        continue;
                    };
                    let station = self
                        .stations
                        .and_then(|stations| stations.group(number, slot));
                    // A board the player uses shows its data in the board's own slot
                    // ([`governance::BoardKind::TownBoard`]).
                    let board = player.desk.group(
                        number,
                        slot,
                        self.territories,
                        self.territory_projects,
                        nw_common::time::unix_ms(),
                    );
                    let group = match (station, board) {
                        (Some(mut station), Some(board)) => {
                            station.members.extend(board.members);
                            Some(station)
                        }
                        (station, board) => station.or(board),
                    };
                    if group.is_some() {
                        tracing::debug!(player = player.number, station = number, "station shown");
                    }
                    groups.extend(group);
                    continue;
                }
                if (loot_bag::BAG_ENTITY_BASE..GATHERABLE_ENTITY_BASE).contains(&number) {
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.bags.group(number, slot, &mut player.bag_versions));
                    }
                    continue;
                }
                if (GATHERABLE_ENTITY_BASE..STATIC_ENTITY_BASE).contains(&number) {
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.nodes.group(number, slot, &mut player.node_versions));
                    }
                    continue;
                }
                if number >= locked_doors::LOCKED_DOOR_ENTITY_BASE {
                    groups.extend(
                        player
                            .slots
                            .slot(number)
                            .and_then(|slot| self.locked_doors.group(number, slot)),
                    );
                    continue;
                }
                if number >= governance::DESK_ENTITY_BASE {
                    if let Some(slot) = player.slots.slot(number) {
                        groups.extend(player.desk.group(
                            number,
                            slot,
                            self.territories,
                            self.territory_projects,
                            nw_common::time::unix_ms(),
                        ));
                    }
                    continue;
                }
                if number >= encounter_roots::ENCOUNTER_OBJECT_ENTITY_BASE {
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.encounter_objects.group(
                            number,
                            slot,
                            &mut player.encounter_object_versions,
                        ));
                    }
                    continue;
                }
                if number >= encounter_roots::ENCOUNTER_ROOT_ENTITY_BASE {
                    if let Some(slot) = player.slots.slot(number) {
                        let player = &mut **player;
                        groups.extend(self.encounter_roots.group(
                            number,
                            slot,
                            &mut player.encounter_root_versions,
                        ));
                    }
                    continue;
                }
                if number >= quest_objects::QUEST_OBJECT_ENTITY_BASE {
                    groups.extend(
                        player.slots.slot(number).and_then(|slot| {
                            quest_objects::group(self.quest_objects, number, slot)
                        }),
                    );
                    continue;
                }
                if number >= STATIC_ENTITY_BASE {
                    let (Some(ids), Some(slot)) = (statics_ids, player.slots.slot(number)) else {
                        continue;
                    };
                    groups.extend(if number >= ASSET_ENTITY_BASE {
                        player.assets.group(number, slot, self.level, &ids)
                    } else {
                        player
                            .statics
                            .group(number, slot, &self.level.statics, &ids)
                    });
                    continue;
                }
                let seen = match (self.cards.get(&number), self.positions.get(&number)) {
                    (Some(card), _) => Ok(card),
                    (None, Some(position)) => Err(*position),
                    (None, None) => continue,
                };
                // Every slot in use: the entity is not sent until one is free.
                let Some(slot) = player.slots.slot(number) else {
                    continue;
                };
                // A mob card, else a player's position.
                groups.extend(match seen {
                    Ok(card) => {
                        let look = self.mob_looks.look(card.state.vitals_id, card.asset);
                        // A mob with a prefab gets its card once, as on retail: the card makes
                        // the client load the creature slice, and a card again starts that
                        // load over, so the mob never shows (live 2026-09-12). A mob without
                        // one sends its card again, staggered by the entity number, so the
                        // cards of a crowd do not all come in one bundle.
                        let carded = slot.new
                            || (look.is_none()
                                && player.bundled_ticks.wrapping_add(number)
                                    % CARD_REFRESH_BUNDLES
                                    == 0);
                        let group = mob_group(slot.interest, card, look, carded)?;
                        if let Some(group) = &group {
                            log_mob_group(number, carded, group);
                        }
                        group
                    }
                    // Another player gets its card once too. Retail sends it when the player
                    // comes into view and then only its states (general-other-01: one card in a
                    // slot, then up to 7,368 groups without one); a card again starts the load
                    // of the player slice over, as it does a mob's (live 2026-11-09: while the
                    // card went every second, two players 2 m apart did not see each other).
                    Err(position) => match self.replicas.get(&number) {
                        Some(replica) if shown_players.contains(&number) => {
                            let sight = player.remote_plan.sight(number);
                            let group = if slot.new || !self.share_remote_steps {
                                replica.group(
                                    slot.interest,
                                    number,
                                    position,
                                    slot.new,
                                    *self.world_id.as_bytes(),
                                    sight,
                                )?
                            } else {
                                let built = shared_steps.entry(number).or_default();
                                match built.iter().find(|step| step.before == *sight) {
                                    Some(step) => {
                                        *sight = step.after;
                                        step.group.clone().map(|mut group| {
                                            group.interest = u64::from(slot.interest);
                                            group
                                        })
                                    }
                                    None => {
                                        let before = *sight;
                                        let group = replica.group(
                                            slot.interest,
                                            number,
                                            position,
                                            false,
                                            *self.world_id.as_bytes(),
                                            sight,
                                        )?;
                                        built.push(SharedStep {
                                            before,
                                            group: group.clone(),
                                            after: *sight,
                                        });
                                        group
                                    }
                                }
                            };
                            if let Some(group) = &group {
                                if slot.new {
                                    log_player_card(own, number, group);
                                } else {
                                    log_player_state(own, number, group);
                                }
                            }
                            group
                        }
                        Some(_) => None,
                        None => remote_group(
                            slot.interest,
                            number,
                            EntityKind::REMOTE_PLAYER,
                            position,
                            slot.new,
                        )?,
                    },
                });
            }
            groups.append(&mut slot_2_groups);
            counted += groups
                .iter()
                .map(|group| group.members.len() as u64)
                .sum::<u64>();
            let envelopes = sequenced_bundles(player, groups)?;
            // The own spawn card goes reliably, as retail's first bundle does, and is
            // kept: until the client spawns, the same bundle goes out again every
            // [`OWN_CARD_RESEND_MS`], because the client drops the bundles that reach
            // it while its level context is down (live 2026-09-22, the beach switch).
            if first_card {
                player.own_card_bundle = Some(envelopes.clone());
                player.own_card_sent_ms = self.now_ms;
            }
            let reliable = reliable_bundles() || first_card;
            outgoing.extend(replication_outgoing(
                &player.connection,
                reliable,
                envelopes,
            ));
            let resend_due = player.login
                && !vitals.spawned
                && player.own_card_bundle.is_some()
                && self.now_ms.saturating_sub(player.own_card_sent_ms) >= OWN_CARD_RESEND_MS;
            if resend_due {
                player.own_card_sent_ms = self.now_ms;
                let card = player.own_card_bundle.clone().unwrap_or_default();
                outgoing.extend(replication_outgoing(&player.connection, true, card));
            }
            if self.now_ms.saturating_sub(player.last_time_synch_ms) >= TIME_SYNCH_INTERVAL_MS {
                player.last_time_synch_ms = self.now_ms;
                outgoing.push(Outgoing {
                    connection: player.connection.clone(),
                    channel: MESSAGE_CHANNEL,
                    reliable: true,
                    envelopes: vec![
                        ServerMessage::TimeSynch(TimeSynchMsg::at_server_ms(self.server_time))
                            .envelope()?,
                    ],
                });
            }
        }
        Ok(Bundled {
            outgoing,
            members: counted,
            ..Bundled::default()
        })
    }
}

/// Whether a player's client gets no other entities yet: until its client spawned (`spawned`)
/// from its own spawn card, and for the settle after ([`Player::others_due_ms`]) at `now_ms`.
fn others_held(spawned: bool, others_due_ms: Option<u64>, now_ms: u64) -> bool {
    let settling = others_due_ms.is_some_and(|due| due > 0 && now_ms < due);
    !spawned || settling
}

/// The bundle envelopes of `groups` for `player`, numbered on from its last bundle
/// ([`members::bundles`]).
fn sequenced_bundles(
    player: &mut Player,
    groups: Vec<BundleGroup>,
) -> Result<Vec<Vec<u8>>, MessageError> {
    let envelopes = bundles(
        player.bundles_sent,
        player.client_context,
        &mut player.slots,
        groups,
    )?;
    player.bundles_sent = player.bundles_sent.saturating_add(envelopes.len() as u64);
    Ok(envelopes)
}

/// One replication message to `connection` for each bundle of `envelopes`.
fn replication_outgoing(
    connection: &ConnectionRef,
    reliable: bool,
    envelopes: Vec<Vec<u8>>,
) -> impl Iterator<Item = Outgoing> + '_ {
    envelopes.into_iter().map(move |bundle| Outgoing {
        connection: connection.clone(),
        channel: REPLICATION_CHANNEL,
        reliable,
        envelopes: vec![bundle],
    })
}

/// The offer that hands `player` to another sim, with its run of its open-world `quest`.
/// `enter_at` is `Some` for a player that leaves this level for another one (the end of the
/// tutorial): it appears there at that position, the taker sends the level change, and the
/// client's entity slots start empty.
fn handoff_offer(
    player: &Player,
    body: &Body,
    vitals: &Vitals,
    now_ms: u64,
    enter_at: Option<Position>,
    quests: PlayerQuests,
) -> HandoffOffer {
    let state = body.motion.export(now_ms);
    let enters = enter_at.is_some();
    HandoffOffer {
        connection: player.connection.clone(),
        character: player.character,
        name: player.name.clone(),
        entity: player.number,
        gde_ref: raw_id_of_entity(player.number),
        position: Point::from(enter_at.unwrap_or(state.position)),
        move_age_ms: state.move_age_ms,
        budget_m: state.budget_m,
        bundles_sent: player.bundles_sent,
        slots: if enters {
            Vec::new()
        } else {
            player
                .slots
                .assigned()
                .iter()
                .map(|(entity, interest)| (*entity, *interest))
                .collect()
        },
        pending_stops: if enters {
            Vec::new()
        } else {
            player.slots.pending_stops().to_vec()
        },
        time_synch_age_ms: now_ms.saturating_sub(player.last_time_synch_ms),
        handoffs: player.handoffs.saturating_add(1),
        health: vitals.health.current(),
        look: player.look.map(|look| look.choices()),
        backstory: player.backstory.clone(),
        phasing_sequence: player.flow.phasing_sequence(),
        client_context: player.client_context,
        enter_level: enters,
        items: player.gear.as_ref().map(Gear::carried),
        inventory: player
            .gear
            .as_ref()
            .map(Gear::inventory)
            .unwrap_or_default(),
        drawn_weapon: player.gear.as_ref().and_then(Gear::drawn),
        active_weapon: player.gear.as_ref().map(Gear::active),
        mastery_versions: player.masteries.versions(),
        attribute_version: player.attributes.version(),
        fishing_sequence: player.fishing.next_sequence(),
        game_master: player.game_master,
        afk_idle_ms: player.afk.idle_ms(),
        account_in_probation: player.account_in_probation,
        account: player.account,
        entitlements: player.entitlements.iter().cloned().collect(),
        balances: player.balances.clone(),
        quests,
        progression: player.progression(),
        achievement_version: player.flow.achievement_version(),
        pvp_flagged: player.pvp_flagged,
        pvp_flag_left_ms: player.pvp_wait.left_ms(now_ms),
        auto_pin: player.auto_pin,
        holds: player.holds,
        // Undying: what the client has of this sim's lists, above what it came with.
        map_version: player
            .map_floor
            .saturating_add(player.map_sent.unwrap_or_default()),
        areas: if enters {
            Vec::new()
        } else {
            player.territories.clone()
        },
        zone: player.last_zone.filter(|_| !enters),
        layer_move: false,
        block_key: vitals.held_block().0,
        guard_broken: vitals.held_block().1,
        crossing: None,
    }
}

/// Undying: the longest an action holds a handoff at a sim border; past it the player goes
/// over with its action cut.
const CROSSING_HOLD_MAX_MS: u64 = 3_000;

/// Undying: an action of `player` runs that a sim border would cut ([`CROSSING_HOLD_MAX_MS`]).
fn crossing_busy(player: &Player, vitals: &Vitals, now_ms: u64) -> bool {
    vitals.crossing_busy(now_ms)
        || player.slayer.crossing_busy()
        || player.abilities.crossing_busy()
        || player.mount.crossing_busy()
        || player.fishing.crossing_busy()
        || player.music.performing()
        || player.station.is_some()
        || player.open_interaction.is_some()
}

/// Undying: what a walk over a sim border carries beyond the offer's saved state: the live
/// state the taker went on from fresh, and the player as the giver's viewers have it (`ghost`).
fn crossing_state(
    player: &Player,
    vitals: &Vitals,
    ghost: PlayerGhost,
    now_ms: u64,
) -> nw_bus::CrossingState {
    nw_bus::CrossingState {
        input_counter: player.input_counter,
        list_version: player.list_version,
        stamina: player.stamina.carried(now_ms),
        mana: player.abilities.carried_mana(),
        combat: player.combat.carried(now_ms),
        effects: player.status_effects.carried(),
        remote: Some(nw_bus::CarriedRemote {
            ghost,
            facing_from_stick: player.facing_from_stick,
        }),
        slayer: player.slayer.carried(),
        keys: vitals.carried_keys(now_ms),
        mount: player.mount.carried_ride(),
        afflictions: player.afflictions.carried(),
        passives: player.passives.carried(),
        fall_apex_z: player.fall.apex(),
    }
}

/// The items of `carried` as item tasks read them: item id, quantity and whether it is worn.
/// The territories (zones) of each area or point of interest the client named (`areas`).
fn player_territories(content: &PlayerContent, areas: &[u16]) -> Vec<u32> {
    let mut territories: Vec<u32> = areas
        .iter()
        .filter_map(|id| content.charting.territory_of(u32::from(*id)))
        .collect();
    territories.sort_unstable();
    territories.dedup();
    territories
}

/// The families of item `item_id`: its `ItemClass` tags and its weapon mastery
/// (`SwordAbilityTable`), for the family tasks of quests.
fn item_families(content: &PlayerContent, item_id: &str) -> Vec<String> {
    content
        .item_rolls
        .item(item_id)
        .map(|row| row.classes.clone())
        .unwrap_or_default()
        .into_iter()
        .chain(
            content
                .kill_rewards
                .weapon_mastery(item_id)
                .map(str::to_owned),
        )
        .collect()
}

/// Whether item `item_id` is of family `family` ([`item_families`]).
fn item_of_family(content: &PlayerContent, item_id: &str, family: &str) -> bool {
    item_families(content, item_id)
        .iter()
        .any(|seen| seen.eq_ignore_ascii_case(family))
}

fn held_items(carried: &[CarriedItem]) -> Vec<(&str, u32, bool)> {
    carried
        .iter()
        .map(|item| {
            (
                item.item_id.as_str(),
                item.quantity,
                matches!(item.place, ItemPlace::Worn(_)),
            )
        })
        .collect()
}

/// Takes `count` of `item_id` (any case) from `gear` at time `time_ns` for a quest's
/// `TaskRemoveItem` (its `TargetQty`). When the player holds no more than that, every stack goes
/// ([`Gear::remove`]: a worn weapon is put away as retail's tutorial sword). Else the bag gives
/// first and worn stacks give the rest one at a time (Inferred: retail's only capture of the task,
/// the tutorial sword, held one worn item and none in the bag).
fn remove_quest_item(gear: &mut Gear, item_id: &str, count: u32, time_ns: u64) {
    let carried: Vec<CarriedItem> = gear
        .carried()
        .into_iter()
        .filter(|item| item.item_id.eq_ignore_ascii_case(item_id))
        .collect();
    let held: u32 = carried.iter().map(|item| item.quantity).sum();
    if held <= count {
        let mut ids: Vec<&str> = carried.iter().map(|item| item.item_id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            gear.remove(id, time_ns, ItemReason::Quest);
        }
        return;
    }
    let from_bag = gear.bag_count(item_id).min(count);
    gear.take(item_id, from_bag, ItemReason::Quest);
    let mut left = count - from_bag;
    for item in &carried {
        let ItemPlace::Worn(slot_id) = item.place else {
            continue;
        };
        let from_slot = left.min(item.quantity);
        for _ in 0..from_slot {
            gear.use_one(slot_id, ItemReason::Quest);
        }
        left -= from_slot;
    }
}

/// The sim of `table` that owns the cell at `position`; `None` when the table does not fit its
/// own size or no live sim owns that cell.
fn owner_in(table: &CellTable, position: Position) -> Option<SimSlot> {
    let cell = table.cell_size_m;
    let grid = CellGrid::new(table.columns as f32 * cell, table.rows as f32 * cell, cell).ok()?;
    let owners = CellOwners::from_cells(grid, table.owners.clone())?;
    let index = owners.owner_at(position)?;
    table.sims.get(usize::from(index)).cloned()
}

/// Undying (intro1): the achievement retail sets when a player skips the tutorial (ledger
/// `Make_Characters`, at each 502).
const SKIPPED_TUTORIAL_CHECK: &str = "SoleSurvivor02_Check";

/// Undying (intro1): whether `admit` is a character that never played: no saved items, quests,
/// achievements or experience, and an archetype pick.
fn is_fresh_character(admit: &Admit) -> bool {
    admit.items.is_none()
        && admit.backstory.is_some()
        && admit.progression.experience == 0
        && admit.progression.achievements.is_empty()
        && admit.quests.active.is_empty()
        && admit.quests.done.is_empty()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nw_bus::CellTable;
    use nw_carrier::sender::MAX_CHUNK_PAYLOAD;
    use nw_content::gathering::{Gatherable, Gatherables};
    use nw_content::loot::{LootContext, LootRow, LootSource, LootTables, MobLoot, MobLootRow};
    use nw_messages::{
        ALC_TYPE_INDEX, GDE_METADATA_TYPE_INDEX, InputPosition, LOCAL_PLAYER_INTEREST,
        LOGIN_MESSAGE_TYPES, LOOK_CHOICES, MemberState, OPEN_WORLD_LEVEL, PAPERDOLL_TYPE_INDEX,
        PLAYER_APPEARANCE_TYPE_INDEX, PLAYER_COMPONENT_TYPE_INDEX, PLAYER_EMPTY_COMPONENTS,
        POS_REL_CHILD, PlayerAppearanceState, REMOTE_PLAYER_CARD_CLASSES, ReplicatedStateBundle,
        SlotRead, SlotUpdate, VITALS_TYPE_INDEX, VitalsState,
    };
    use nw_reflect::{Envelope, encode_server_messages};
    use nw_sim_core::test_support::{FlatGround, NoGround};
    use nw_sim_core::{
        CellGrid, CellOwners, GroundCheck, MoveLimits, MoveRefusal, TUTORIAL_EXIT, TUTORIAL_START,
    };

    use super::*;

    /// A mob that picks the player sends its 2415 alone: retail sends no 1790 homing clear with
    /// it (61 of 12,577 2415 had a 1790 within 100 ms).
    #[test]
    fn a_mob_picking_the_player_sends_no_homing_clear_as_retail() {
        let messages = targeted(7, 9, false);
        assert!(
            matches!(messages.as_slice(), [ServerMessage::SelectedAsTarget(_)]),
            "{messages:?}"
        );
        assert!(
            !targeted(7, 9, true)
                .iter()
                .any(|message| matches!(message, ServerMessage::HomingOverride(_)))
        );
    }

    /// The cost of the players' input records on the real open world: `PLAYERS` players in the
    /// town of Monarch's Bluffs walk by records (each message holds the new record and the last,
    /// as the client sends), and the measure prints the time of one record and the records a
    /// second one core takes. Run with `NW_CONTENT_DIR=local-data/content cargo test -p sim
    /// --release --features local-data input_records_cost -- --ignored --nocapture`.
    #[cfg(feature = "local-data")]
    #[test]
    #[ignore = "a measure on the real level: it prints, it checks nothing"]
    #[allow(clippy::print_stdout, reason = "a measure")]
    fn input_records_cost_on_the_real_open_world() {
        use nw_messages::{FrameMove, InputPosition, InputRecord, MoveKeys};
        const PLAYERS: u64 = 100;
        const FRAMES: u16 = 225;
        const FRAME_S: f32 = 1.0 / 22.5;
        const TOWN: [f32; 2] = [7380.0, 3700.0];
        const SPACING_M: f32 = 3.0;
        const BOOM_M: f32 = 4.0;
        const CAMERA_UP_M: f32 = 1.8;
        let layout = nw_content::layout::repo_layout();
        let (ground, _) =
            nw_sim_core::player_level_ground(&layout, nw_world::dungeon_scripts::OPEN_WORLD_LEVEL)
                .expect("the open world");
        let ground: Arc<dyn Ground + Send + Sync> = Arc::new(ground);
        let max_players = u32::try_from(PLAYERS + 1).expect("players");
        let mut world = world_with_spawns_in(settings(MANY, max_players), Vec::new());
        world.ground = Arc::clone(&ground);
        let mut places = Vec::new();
        for number in 1..=PLAYERS {
            #[allow(clippy::cast_precision_loss, reason = "a hundred players")]
            let (x, y) = (
                TOWN[0] + (number % 10) as f32 * SPACING_M,
                TOWN[1] + (number / 10) as f32 * SPACING_M,
            );
            let z = ground.floor_at(x, y, 200.0).unwrap_or(100.0);
            let admit = Admit {
                position: Point { x, y, z },
                ..admit_at(number, x, true)
            };
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
            places.push(Position { x, y, z });
        }
        world.take_messages();
        let forward = FrameMove::Keys(MoveKeys {
            forward: true,
            ..MoveKeys::default()
        });
        let mut last: Vec<Option<InputRecord>> = vec![None; places.len()];
        let started = std::time::Instant::now();
        let mut records = 0_u64;
        for counter in 1..=FRAMES {
            for (index, number) in (1..=PLAYERS).enumerate() {
                let at = places[index];
                let camera = InputPosition::from_metres(at.x, at.y - BOOM_M, at.z + CAMERA_UP_M)
                    .expect("camera");
                let record = InputRecord::frame(counter, FRAME_S, [0.0, 0.3], camera, forward);
                let sent: Vec<InputRecord> = std::iter::once(record.clone())
                    .chain(last[index].replace(record))
                    .collect();
                let now = NOW + u64::from(counter) * 44;
                if let Some((_, next)) = world.move_from_input(&connection(number), &sent, now) {
                    places[index] = next;
                }
                records += 1;
            }
        }
        let elapsed = started.elapsed();
        #[allow(clippy::cast_precision_loss, reason = "a measure")]
        let per_record_us = elapsed.as_secs_f64() * 1e6 / records as f64;
        println!(
            "{records} input records of {PLAYERS} players in {elapsed:?}: {per_record_us:.1} us a record, {:.0} records a second on one core",
            1e6 / per_record_us
        );
    }
    use crate::combat::test_support::{TEST_LEVEL, TEST_MOB};
    use crate::combat::tests::test_combat;

    /// How many of `item_id` `gear` holds in the bag and worn.
    fn bag_and_worn(gear: &Gear, item_id: &str) -> (u32, u32) {
        gear.carried()
            .iter()
            .filter(|item| item.item_id == item_id)
            .fold((0, 0), |(bag, worn), item| match item.place {
                ItemPlace::Bag(_) => (bag + item.quantity, worn),
                ItemPlace::Worn(_) => (bag, worn + item.quantity),
            })
    }

    #[test]
    fn a_quest_removal_takes_its_target_quantity_from_the_bag_first() {
        const IN_BAG: u32 = 2;
        const IN_QUICK_SLOT: u32 = 3;
        const TARGET_QTY: u32 = 4;
        let items = [
            CarriedItem {
                item_id: gear::tests::FLINT.to_owned(),
                quantity: TARGET_QTY,
                place: ItemPlace::Bag(0),
                state: nw_bus::ItemState::default(),
            },
            CarriedItem {
                item_id: gear::tests::POTION.to_owned(),
                quantity: IN_BAG,
                place: ItemPlace::Bag(1),
                state: nw_bus::ItemState::default(),
            },
            CarriedItem {
                item_id: gear::tests::POTION.to_owned(),
                quantity: IN_QUICK_SLOT,
                place: ItemPlace::Worn(QUICK_SLOT_1),
                state: nw_bus::ItemState::default(),
            },
        ];
        let mut gear = Gear::carried_in(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            &items,
            None,
            None,
        );
        // One of a stack (the `TargetQty` 1 of each `BearUrine_Gift` task), in any case.
        remove_quest_item(
            &mut gear,
            &gear::tests::FLINT.to_lowercase(),
            1,
            SERVER_TIME,
        );
        assert_eq!(bag_and_worn(&gear, gear::tests::FLINT), (TARGET_QTY - 1, 0));
        // The bag gives its two, the quick slot the rest.
        remove_quest_item(&mut gear, gear::tests::POTION, TARGET_QTY, SERVER_TIME);
        assert_eq!(
            bag_and_worn(&gear, gear::tests::POTION),
            (0, IN_BAG + IN_QUICK_SLOT - TARGET_QTY)
        );
        // A count above what is held takes what there is.
        remove_quest_item(&mut gear, gear::tests::FLINT, TARGET_QTY, SERVER_TIME);
        assert_eq!(bag_and_worn(&gear, gear::tests::FLINT), (0, 0));
    }

    #[test]
    fn a_quest_removal_of_all_the_player_holds_takes_the_worn_sword() {
        let mut gear = Gear::starter(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            Some(gear::tests::BACKSTORY),
        )
        .expect("gear");
        assert_eq!(bag_and_worn(&gear, gear::tests::SWORD), (0, 1));
        // `01_SoleSurvivor2_Tutorial_RemoveLongsword`: `TargetQty` 1 of the worn sword.
        remove_quest_item(&mut gear, gear::tests::SWORD, 1, SERVER_TIME);
        assert_eq!(bag_and_worn(&gear, gear::tests::SWORD), (0, 0));
    }

    /// The largest entity number that fits the 5-byte prefix code (35 bits).
    const LARGEST_NUMBER_SHIFT: u32 = 29;

    const RADIUS: f32 = 100.0;
    pub(super) const NOW: u64 = 10_000;
    pub(super) const SERVER_TIME: u64 = 7;
    /// A saved look: male, face05, skin01, hairstyle65m (player-appearance note).
    const SAVED_LOOK: [u8; LOOK_CHOICES] = [0, 5, 0, 65, 44, 4, 4, 11, 0, 6, 26, 14];
    /// 5 m/s with no margin and a burst of 1 s: at most 5 m in one move.
    const SPEED_MPS: f32 = 5.0;
    const BURST_SECONDS: f32 = 1.0;
    const GROUND_TOLERANCE_M: f32 = 2.0;
    const MAX_ABOVE_GROUND_M: f32 = 150.0;
    const LEVEL_M: f32 = 14_336.0;
    pub(super) const CELL_M: f32 = 2048.0;
    /// The first column of the second sim of two (columns 3 to 6).
    pub(super) const BORDER_X: f32 = 3.0 * CELL_M;
    const MARGIN_M: f32 = 5.0;
    const RETRY_MS: u64 = 1000;
    const GHOST_TTL_MS: u64 = 1000;
    pub(super) const MAX_PLAYERS: u32 = 3;
    pub(super) const MANY: usize = 1000;
    const TWO: usize = 2;
    const ONE_SECOND_MS: u64 = 1000;
    const A_BIT_LATER_MS: u64 = 100;
    const CLOSE_M: f32 = 0.01;
    const GENERATION: u64 = 5;
    const BUNDLES_BEFORE: u64 = 900;
    const GHOST_NUMBER: u64 = 99;
    const RESUME_BASE: u64 = 1 << 32;

    pub(super) fn slot(name: &str) -> SimSlot {
        SimSlot {
            id: BusId::try_from(name.to_owned()).expect("id"),
            generation: GENERATION,
        }
    }

    /// The sea height of the test level: below the test players.
    pub(super) const OCEAN_LEVEL_M: f32 = 20.0;

    /// The world of the test sims.
    pub(super) const TEST_WORLD_ID: Uuid =
        Uuid::from_u128(0x8d0f_4c2e_0000_4000_8000_0000_0000_0001);

    pub(super) fn settings(max_visible_players: usize, max_players: u32) -> WorldSettings {
        WorldSettings {
            world_id: TEST_WORLD_ID,
            mark_folder: None, // Undying (T259)
            interest_radius_m: RADIUS,
            max_visible_players,
            max_players,
            limits: MoveLimits::new(
                SPEED_MPS,
                0.0,
                BURST_SECONDS,
                GROUND_TOLERANCE_M,
                MAX_ABOVE_GROUND_M,
            )
            .expect("limits"),
            bounds: grid().bounds(),
            handoff_margin_m: MARGIN_M,
            handoff_retry_ms: RETRY_MS,
            ghost_ttl_ms: GHOST_TTL_MS,
            tick_threads: 1,
            bundle_min_players: MIN_PLAYERS_PER_THREAD,
            level: OPEN_WORLD_LEVEL,
            ocean_level_m: OCEAN_LEVEL_M,
            instance_role: false,
            world_events: false,
            instance_request_timeout_ms: INSTANCE_REQUEST_TIMEOUT_MS,
            max_gm_spawn: MAX_GM_SPAWN,
            closed_modes: crate::config::ClosedModes::default(),
            closed_mode_message: crate::config::CLOSED_MODE_MESSAGE,
            start_beach: Some(StartBeach::MonarchsBluffs),
            skip_kit: false,
            duel: crate::config::DuelConfig::default(),
            stats_for_everyone: false,
            shared_storage: false,
            afk_kick: None,
            instance_sleep_after_ms: 0,
            small_group_entry: false,
            layer: nw_bus::FIRST_LAYER,
            layer_overflow: true,
        }
    }

    /// The GM spawn limit of the test worlds (the committed config's).
    pub(super) const MAX_GM_SPAWN: u32 = 50;

    /// The instance request wait of the test worlds.
    const INSTANCE_REQUEST_TIMEOUT_MS: u64 = 3000;

    fn world_of(name: &str, settings: WorldSettings) -> SimWorld {
        SimWorld::new(
            settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot(name),
            test_combat(),
            Arc::default(),
        )
    }

    pub(super) fn world() -> SimWorld {
        world_of("sim-a", settings(MANY, MAX_PLAYERS))
    }

    /// A spawn of the test mob type at (`x`, 10).
    pub(super) fn test_spawn(x: f32) -> VitalsSpawn {
        VitalsSpawn {
            vitals_id: nw_formats::objectstream::lowercase_crc32(TEST_MOB),
            level: TEST_LEVEL,
            position: [x, 10.0, 50.0],
            ..VitalsSpawn::default()
        }
    }

    /// A world of `sim-a` with the test mob spawns `spawns`.
    pub(super) fn world_with_spawns(spawns: Vec<VitalsSpawn>) -> SimWorld {
        world_with_spawns_in(settings(MANY, MAX_PLAYERS), spawns)
    }

    /// [`world_with_spawns`] with `settings`.
    pub(super) fn world_with_spawns_in(
        settings: WorldSettings,
        spawns: Vec<VitalsSpawn>,
    ) -> SimWorld {
        let mut combat = test_combat();
        combat.spawns = spawns.into();
        world_with_combat(settings, combat)
    }

    /// A world of `sim-a` with `settings` and the combat settings `combat` (its rows and
    /// spawns).
    pub(super) fn world_with_combat(settings: WorldSettings, combat: CombatSettings) -> SimWorld {
        SimWorld::new(
            settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::default(),
        )
    }

    fn grid() -> CellGrid {
        CellGrid::new(LEVEL_M, LEVEL_M, CELL_M).expect("grid")
    }

    /// The table of `names` in column stripes.
    pub(super) fn table(names: &[&str]) -> CellTable {
        let indexes: Vec<u16> = (0..).take(names.len()).collect();
        let owners = CellOwners::columns(grid(), &indexes);
        CellTable {
            version: 1,
            cell_size_m: CELL_M,
            columns: grid().columns(),
            rows: grid().rows(),
            sims: names.iter().map(|name| slot(name)).collect(),
            owners: owners.cells().to_vec(),
            layer: 1,
        }
    }

    pub(super) fn connection(number: u64) -> ConnectionRef {
        ConnectionRef {
            gateway: BusId::try_from("gw-1".to_owned()).expect("id"),
            connection: number,
        }
    }

    fn at(x: f32) -> Position {
        Position {
            x,
            y: 10.0,
            z: 50.0,
        }
    }

    /// The character name of test player `number`.
    fn player_name(number: u64) -> String {
        format!("Player{number}")
    }

    pub(super) fn admit_at(number: u64, x: f32, login: bool) -> Admit {
        Admit {
            connection: connection(number),
            account: Uuid::new_v4(),
            character: Uuid::new_v4(),
            name: player_name(number),
            entity: number,
            position: Point {
                x,
                y: 10.0,
                z: 50.0,
            },
            login,
            handoffs: 0,
            bundles_sent: 0,
            look: None,
            backstory: None,
            items: None,
            inventory: PlayerInventory::default(),
            quests: PlayerQuests::default(),
            progression: PlayerProgression::default(),
            game_master: false,
            account_in_probation: false,
            entitlements: Vec::new(),
            balances: nw_bus::AccountBalances::default(),
            holds: nw_bus::StaffHolds::default(),
            layer: nw_bus::FIRST_LAYER,
        }
    }

    pub(super) fn join(world: &mut SimWorld, number: u64, x: f32) {
        world
            .admit(&admit_at(number, x, true), NOW, SERVER_TIME)
            .expect("admit");
        // The combat tests treat a joined player as already in the world, so end its spawn
        // protection (a real client does this with its first time sync request).
        let entity = world.player_by_number(number).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
    }

    #[test]
    fn a_shove_moves_the_player_and_holds_its_client_moves() {
        const MOB_X: f32 = CELL_M / 2.0;
        const SHOVE_MS: u64 = 200;
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 4.0);
        tick(&mut world, NOW);
        let entity = world.player_by_number(1).expect("player");
        let at = |world: &SimWorld| {
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let start = at(&world);
        let pull = Order::Shove {
            mob: crate::mobs::mob_entity(0),
            shove: Shove::To(2.0),
            length_ms: SHOVE_MS,
        };
        assert!(world.mob_order(entity, 1, &pull, NOW));
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .push
                .is_none(),
            "no push over floor nobody walked on"
        );
        // The players walked between the mob and the player: open floor.
        for step in 0..=16 {
            #[allow(clippy::cast_precision_loss, reason = "a few steps")]
            let x = MOB_X + step as f32 / 4.0;
            world.walked_floor.walked(Position { x, ..start });
        }
        assert!(world.mob_order(entity, 1, &pull, NOW));
        assert!(matches!(
            world.move_to(&connection(1), start, NOW + 1),
            Err(MoveError::Pushed)
        ));
        world.tick_pushes(NOW + SHOVE_MS / 2);
        assert!((at(&world).x - (MOB_X + 3.0)).abs() < 1e-3, "halfway");
        world.tick_pushes(NOW + SHOVE_MS);
        assert!((at(&world).x - (MOB_X + 2.0)).abs() < 1e-3, "2 m in front");
        assert!(
            world.world.get::<Player>(entity).expect("player").moved,
            "the end goes as a server move"
        );
        world.tick_pushes(NOW + SHOVE_MS + 1);
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .push
                .is_none()
        );
        assert!(!matches!(
            world.move_to(&connection(1), at(&world), NOW + SHOVE_MS + 2),
            Err(MoveError::Pushed)
        ));
    }

    #[test]
    fn a_dead_player_is_not_shoved_or_swung_at() {
        const MOB_X: f32 = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 4.0);
        tick(&mut world, NOW);
        let entity = world.player_by_number(1).expect("player");
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        for step in 0..=16 {
            #[allow(clippy::cast_precision_loss, reason = "a few steps")]
            let x = MOB_X + step as f32 / 4.0;
            world.walked_floor.walked(Position { x, ..start });
        }
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .health
            .take(max);
        let mob = crate::mobs::mob_entity(0);
        let pull = Order::Shove {
            mob,
            shove: Shove::To(2.0),
            length_ms: 200,
        };
        assert!(world.mob_order(entity, 1, &pull, NOW));
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .push
                .is_none(),
            "no pull of a body"
        );
        let swings_before = world.scripted_swings.len();
        let swing = Order::Swing {
            mob,
            mob_move: encounter::tests::any_mob_move(),
        };
        assert!(world.mob_order(entity, 1, &swing, NOW));
        assert_eq!(
            world.scripted_swings.len(),
            swings_before,
            "no swing at a body"
        );
    }

    #[test]
    fn a_push_away_goes_further_from_the_mob() {
        let mob = Position {
            x: 0.0,
            y: 0.0,
            z: 22.0,
        };
        let player = Position {
            x: 3.0,
            y: 4.0,
            z: 22.5,
        };
        let pushed = shoved_to(player, mob, Shove::Away(5.0)).expect("pushed");
        assert!((pushed.horizontal_distance(mob) - 10.0).abs() < 1e-4);
        assert_eq!(pushed.z, player.z);
        assert_eq!(shoved_to(mob, mob, Shove::To(2.0)), None);
    }

    /// The entity numbers in the replication bundles of one connection this tick.
    fn seen_by(world: &SimWorld, outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<u64> {
        positions_seen_by(world, outgoing, who)
            .into_iter()
            .map(|(number, _)| number)
            .collect()
    }

    /// The reliable messages of player `number` among `outgoing`.
    pub(super) fn messages_to(outgoing: &[Outgoing], number: u64) -> Vec<ServerMessage> {
        outgoing
            .iter()
            .filter(|out| {
                out.connection == connection(number)
                    && out.reliable
                    && out.channel == MESSAGE_CHANNEL
            })
            .flat_map(|out| &out.envelopes)
            .map(|bytes| {
                let envelope = Envelope::decode(bytes).expect("envelope");
                ServerMessage::from_envelope(&envelope)
                    .expect("known")
                    .expect("decodes")
            })
            .collect()
    }

    fn bundle_of(outgoing: &[Outgoing], who: &ConnectionRef) -> Option<ReplicatedStateBundle> {
        let message = outgoing
            .iter()
            .find(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)?;
        Some(bundle_in(&message.envelopes[0]))
    }

    fn bundle_in(bytes: &[u8]) -> ReplicatedStateBundle {
        let envelope = Envelope::decode(bytes).expect("envelope");
        let Some(Ok(ServerMessage::Bundle(bundle))) = ServerMessage::from_envelope(&envelope)
        else {
            panic!("expected a bundle");
        };
        bundle
    }

    /// The entity in slot `interest` of `who`, as this sim gave the slots.
    fn entity_in_slot(world: &SimWorld, who: &ConnectionRef, interest: u16) -> Option<u64> {
        let player = world.world.get::<Player>(*world.by_connection.get(who)?)?;
        if interest == LOCAL_PLAYER_INTEREST {
            return Some(player.number);
        }
        player
            .slots
            .assigned()
            .iter()
            .find(|(_, slot)| **slot == interest)
            .map(|(entity, _)| *entity)
    }

    /// The groups of `bundle` of `who`, each with the entity of its slot; the never-carded
    /// slot-2 entity (the mutations and the territory claims) is left out.
    fn groups_in(
        world: &SimWorld,
        who: &ConnectionRef,
        bundle: &ReplicatedStateBundle,
    ) -> Vec<(u64, SlotUpdate)> {
        SlotRead::of(bundle)
            .expect("read")
            .updates
            .into_iter()
            .filter(|update| u64::from(update.interest) != nw_messages::LAND_CLAIM_MANAGER_INTEREST)
            .map(|update| {
                let entity = update
                    .entity
                    .or_else(|| entity_in_slot(world, who, update.interest))
                    .expect("every slot is tied");
                (entity, update)
            })
            .collect()
    }

    /// The entity numbers and x positions in every replication bundle of one connection this tick.
    fn positions_seen_by(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
    ) -> Vec<(u64, f32)> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| {
                out.envelopes.iter().flat_map(|bytes| {
                    groups_in(world, who, &bundle_in(bytes))
                        .into_iter()
                        .filter_map(|(entity, update)| Some((entity, update.position?.x)))
                })
            })
            .collect()
    }

    pub(super) fn tick(world: &mut SimWorld, now: u64) -> TickOutput {
        world.tick(now, SERVER_TIME).expect("tick")
    }

    /// The mob's spawn card in the bundle of `who`: its slot and `GdeRef`.
    fn mob_card(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        mob: u64,
    ) -> Option<(u16, [u8; nw_messages::RAW_ID_LEN])> {
        let bundle = bundle_of(outgoing, who)?;
        groups_in(world, who, &bundle)
            .into_iter()
            .find(|(entity, update)| *entity == mob && update.card.is_some())
            .and_then(|(_, update)| Some((update.interest, update.card?.gde_ref?)))
    }

    /// The slots that the bundle of `who` stops.
    fn stops_of(outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<u16> {
        bundle_of(outgoing, who)
            .and_then(|bundle| bundle.index_block)
            .map(|block| {
                let stops = usize::try_from(block.stop_count).expect("count");
                block.indexes.into_iter().take(stops).collect()
            })
            .unwrap_or_default()
    }

    /// A world whose one mob, of spawn `index`, respawns `respawn_ms` after its death, with
    /// player 1 beside it. The spawns before it lie in the other sim's cells; each test takes its
    /// own index, so no other test's world gives its mob number another id.
    fn respawn_world(index: u32, respawn_ms: u64) -> SimWorld {
        let mut combat = test_combat();
        combat.mob_respawn_ms = respawn_ms;
        let elsewhere = LEVEL_M - CELL_M / 2.0;
        let mut spawns: Vec<VitalsSpawn> = (0..index).map(|_| test_spawn(elsewhere)).collect();
        spawns.push(test_spawn(CELL_M / 2.0));
        combat.spawns = spawns.into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::default(),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CELL_M / 2.0 + 2.0);
        world
    }

    #[test]
    fn a_respawned_mob_is_a_new_spawn_with_a_new_id_and_card() {
        const RESPAWN_MS: u64 = 1_000;
        const TICK_MS: u64 = 33;
        const LETHAL: u32 = 100_000;
        const INDEX: u32 = 301;
        let mob = crate::mobs::mob_entity(INDEX);
        let who = connection(1);
        let mut world = respawn_world(INDEX, RESPAWN_MS);
        let first = tick(&mut world, NOW);
        let (slot_before, id_before) = mob_card(&world, &first.messages, &who, mob).expect("card");
        assert!(nw_messages::is_dynamic_raw_id(&id_before));
        world.apply_hit(mob, 1, LETHAL, 0, NOW);
        let mut now = NOW;
        let mut stops = Vec::new();
        let card = loop {
            now += TICK_MS;
            let output = tick(&mut world, now);
            stops.extend(stops_of(&output.messages, &who));
            if let Some(card) = mob_card(&world, &output.messages, &who, mob) {
                break card;
            }
            assert!(now < NOW + 2 * RESPAWN_MS, "the mob respawns with a card");
        };
        assert!(world.mobs.health(mob).is_some_and(|health| health > 0));
        let id_after = nw_messages::raw_id_of_entity(mob);
        assert_ne!(id_after, id_before, "a new id per spawn");
        assert_eq!(nw_messages::entity_of_raw_id(&id_before), None);
        assert!(stops.contains(&slot_before), "the old card's slot stops");
        // A stopped slot may serve the new spawn once its stop has gone out.
        let (_, card_id) = card;
        assert_eq!(card_id, id_after, "the new card names the new id");
    }

    #[test]
    fn players_and_mobs_that_leave_take_their_ids_along() {
        const CYCLES: u64 = 20;
        const INDEX: u32 = 302;
        /// Player numbers of this test only.
        const FIRST_PLAYER: u64 = 0x3f00_0000_0100;
        let mob = crate::mobs::mob_entity(INDEX);
        let mut world = respawn_world(INDEX, crate::config::DEFAULT_MOB_RESPAWN_MS);
        tick(&mut world, NOW);
        let mob_id = nw_messages::raw_id_of_entity(mob);
        let mut player_ids = Vec::new();
        for cycle in 0..CYCLES {
            let number = FIRST_PLAYER + cycle;
            join(&mut world, number, CELL_M / 2.0 + 3.0);
            tick(&mut world, NOW + cycle);
            player_ids.push(nw_messages::raw_id_of_entity(number));
            world.leave(&connection(number));
        }
        for id in &player_ids {
            assert_eq!(
                nw_messages::entity_of_raw_id(id),
                None,
                "a player's id goes with it"
            );
        }
        assert_eq!(nw_messages::entity_of_raw_id(&mob_id), Some(mob));
        assert!(nw_messages::holds_raw_id(world.raw_ids, mob));
        // The mob's cell goes to another sim: the mob leaves with its id. The registry is
        // process-wide and mob numbers come from spawn indexes, so another test's world may
        // hold the same mob's entry: this world's hold is what goes.
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        tick(&mut world, NOW + CYCLES);
        assert!(
            !nw_messages::holds_raw_id(world.raw_ids, mob),
            "a mob's id goes with it"
        );
    }

    #[test]
    fn a_ghosts_id_is_held_while_it_is_sent_and_a_new_one_recards_it() {
        /// A player number of this test only.
        const GHOST: u64 = 0x3_f000_0001;
        let who = connection(1);
        let mut world = world();
        join(&mut world, 1, 0.0);
        let id = nw_messages::as_dynamic_raw_id([0x5c; nw_messages::RAW_ID_LEN]);
        let ghost = Ghost {
            entity: GHOST,
            position: Point {
                x: 10.0,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: None,
        };
        world.adopt_ghost_ids(&[(GHOST, id)]);
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW);
        let first = tick(&mut world, NOW);
        assert_eq!(nw_messages::entity_of_raw_id(&id), Some(GHOST));
        let seen = seen_by(&world, &first.messages, &who);
        assert!(seen.contains(&GHOST), "{seen:?}");
        // Its owner respawned it: a new id, and a new card here.
        let renewed = nw_messages::as_dynamic_raw_id([0x6e; nw_messages::RAW_ID_LEN]);
        world.adopt_ghost_ids(&[(GHOST, renewed)]);
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW + 33);
        let again = tick(&mut world, NOW + 33);
        assert_eq!(nw_messages::entity_of_raw_id(&id), None);
        assert!(
            !stops_of(&again.messages, &who).is_empty(),
            "the old slot stops"
        );
        // The other sim stops sending it: the id goes.
        world.set_ghosts(&slot("sim-b").id, Vec::new(), NOW + 66);
        tick(&mut world, NOW + 66);
        assert_eq!(nw_messages::entity_of_raw_id(&renewed), None);
    }

    #[test]
    fn the_cell_table_spawns_the_mobs_of_this_sims_cells() {
        let west = CELL_M / 2.0;
        let east = LEVEL_M - CELL_M / 2.0;
        let spawns = [west, west + 1.0, east].map(test_spawn).to_vec();
        let mut world = world_with_spawns(spawns);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let changes = world.take_mob_changes();
        assert_eq!((changes.spawned, changes.removed), (2, 0));
        let total: usize = world.mob_counts().iter().map(|(_, count)| count).sum();
        assert_eq!(total, 2);
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        let changes = world.take_mob_changes();
        assert_eq!((changes.spawned, changes.removed), (1, 2));
    }

    #[test]
    fn a_border_mob_is_a_ghost_next_door() {
        let mut world = world_with_spawns(vec![test_spawn(BORDER_X - 20.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 60.0);
        tick(&mut world, NOW);
        let ghosts = tick(&mut world, NOW + 33).ghosts;
        let (target, entities) = &ghosts[0];
        assert_eq!(target, &slot("sim-b").id);
        let mob = entities
            .iter()
            .find(|ghost| ghost.mob.is_some())
            .expect("the mob is a ghost");
        assert_eq!(mob.entity, crate::mobs::mob_entity(0));
        assert_eq!(mob.mob.map(|state| state.returning), Some(false));
    }

    /// The member classes of `entity` in every bundle of `who`, in order.
    fn classes_of(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        entity: u64,
    ) -> Vec<u64> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .filter(|(number, _)| *number == entity)
            .flat_map(|(_, update)| update.members)
            .map(|member| member.state.type_index())
            .collect()
    }

    /// [`classes_of`] the bundles of the next tick.
    fn next_classes_of(
        world: &mut SimWorld,
        now: u64,
        who: &ConnectionRef,
        entity: u64,
    ) -> Vec<u64> {
        let messages = tick(world, now).messages;
        classes_of(world, &messages, who, entity)
    }

    const CARD_CLASSES: [u64; 2] = [GDE_METADATA_TYPE_INDEX, ALC_TYPE_INDEX];

    #[test]
    fn a_mob_entering_view_sends_its_card_and_alc_once() {
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        let mob = crate::mobs::mob_entity(0);
        assert_eq!(
            next_classes_of(&mut world, NOW, &connection(1), mob),
            CARD_CLASSES
        );
        assert_eq!(
            next_classes_of(&mut world, NOW + 33, &connection(1), mob),
            [ALC_TYPE_INDEX]
        );
    }

    #[test]
    fn an_open_world_mob_sends_no_look_target() {
        const TICKS: u64 = 10;
        let x = CELL_M / 2.0;
        // A prefab look, so its groups go the prefab way.
        let prefab = format!(
            r#"[{{"vitals_id":{},"vitals_name":null,"asset":"{SAILOR_ASSET_HEX}","sub_id":2,
                "alc_component":5,"vitals_component":9,"first_members":[],"death_members":[],
                "seen":1}}]"#,
            nw_formats::objectstream::lowercase_crc32(TEST_MOB)
        );
        let prefabs = nw_content::mob_prefabs::MobPrefabs::parse(&prefab).expect("table");
        let (mob_looks, _) = crate::player_content::MobLooks::of(&prefabs);
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(x)].into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                mob_looks,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        let mob = crate::mobs::mob_entity(0);
        let mut classes = Vec::new();
        for step in 0..TICKS {
            classes.extend(next_classes_of(
                &mut world,
                NOW + 33 * step,
                &connection(1),
                mob,
            ));
        }
        assert_eq!(world.mobs.target(mob), Some(1), "it fights the player");
        assert!(
            !classes.contains(&nw_messages::LOOK_TARGETING_TYPE_INDEX),
            "its prefab's component 4 may hold another state: {classes:?}"
        );
    }

    #[test]
    fn the_world_snapshot_has_players_and_awake_mobs() {
        const FAR_M: f32 = 500.0;
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x), test_spawn(x + FAR_M)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        tick(&mut world, NOW);
        let (players, mobs, counts) = world.snapshot();
        assert_eq!(players.len(), 1);
        assert_eq!((players[0].entity, players[0].dead), (1, false));
        assert_eq!(players[0].name, player_name(1));
        assert_eq!(
            mobs.iter().map(|mob| mob.entity).collect::<Vec<_>>(),
            vec![crate::mobs::mob_entity(0)],
            "only the awake mob"
        );
        assert_eq!(counts[0], 1, "the far mob sleeps and is only counted");
        assert_eq!(counts.iter().sum::<u32>(), 2);
    }

    #[test]
    fn a_dead_player_is_marked() {
        const LETHAL: u32 = 100_000;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CELL_M / 2.0);
        world.apply_hit(1, crate::mobs::mob_entity(0), LETHAL, 0, NOW);
        assert!(world.snapshot().0[0].dead);
    }

    #[test]
    fn bundle_members_count_self_and_others() {
        const PLAYERS: u64 = 3;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        for number in 1..=PLAYERS {
            join(&mut world, number, CELL_M / 2.0 + number as f32);
        }
        // The world has no weekly mutations, so no scheduler group, but each client gets the
        // slot-2 entity once: its position, card, claims, global map data (3780) and war data
        // (1739), as in the retail spawn group (wars study 2026-11-12: 1739 goes in the same
        // group as 3780 and 3086); the arrival's arena state takes the place of the card's own.
        const SLOT_2_SPAWN_MEMBERS: u64 = 5;
        assert_eq!(
            tick(&mut world, NOW + OWN_CARD_DELAY_MS).bundle_members,
            PLAYERS * (2 + PLAYER_EMPTY_COMPONENTS.len() as u64)
                + PLAYERS * (PLAYERS - 1) * (2 + REMOTE_PLAYER_CARD_CLASSES.len() as u64)
                + PLAYERS * SLOT_2_SPAWN_MEMBERS,
            "3 bundles of 3 groups: the own player's card, its empty player components and its \
             position, each other player's card, the states retail shows of it and its \
             position, and the slot-2 entity of each player"
        );
    }

    #[test]
    fn a_map_points_change_reaches_every_spawned_client_and_a_later_one_gets_the_list() {
        use nw_messages::global_map_data::{GlobalMapData, MapPoint};
        const TICK_MS: u64 = 33;
        let maps_of = |world: &mut SimWorld, now: u64, who: u64| -> Vec<GlobalMapData> {
            let who = connection(who);
            tick(world, now)
                .messages
                .iter()
                .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
                .flat_map(|out| SlotRead::of(&bundle_in(&out.envelopes[0])).expect("read").updates)
                .filter(|update| {
                    u64::from(update.interest) == nw_messages::LAND_CLAIM_MANAGER_INTEREST
                })
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Recorded { class: 3780, body } => {
                        Some(GlobalMapData::decode(&body).expect("decode"))
                    }
                    _ => None,
                })
                .collect()
        };
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CELL_M / 2.0);
        let mut now = NOW + OWN_CARD_DELAY_MS;
        let first = maps_of(&mut world, now, 1);
        assert_eq!(first.len(), 1, "with the spawn");
        assert!(first[0].points.is_empty());
        now += TICK_MS;
        assert!(maps_of(&mut world, now, 1).is_empty(), "nothing changed");
        let point = MapPoint {
            key: 1,
            x: 9207.8,
            y: 9453.0,
            kind: 8001,
            number: 4,
            flag: 0,
        };
        world.territories.set_map_points(vec![point]);
        now += TICK_MS;
        let changed = maps_of(&mut world, now, 1);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].points, vec![point]);
        assert!(changed[0].version > first[0].version);
        join(&mut world, 2, CELL_M / 2.0 + 1.0);
        let mut later = Vec::new();
        for _ in 0..3 {
            now += OWN_CARD_DELAY_MS;
            later.extend(maps_of(&mut world, now, 2));
        }
        assert_eq!(later.len(), 1, "once, with its spawn");
        assert_eq!(later[0].points, vec![point]);
    }

    #[test]
    fn another_player_gets_its_card_once_with_only_what_retail_shows() {
        const TICK_MS: u64 = 33;
        const VIEWER: u64 = 1;
        const OTHER: u64 = 2;
        const APART_M: f32 = 2.0;
        const REFRESH_PERIODS: u64 = 3;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, VIEWER, CELL_M / 2.0);
        join(&mut world, OTHER, CELL_M / 2.0 + APART_M);
        let viewer = connection(VIEWER);
        let mut cards: Vec<BTreeSet<u64>> = Vec::new();
        let mut first_states: Vec<nw_messages::AlcState> = Vec::new();
        let mut card_states: Vec<MemberState> = Vec::new();
        for step in 0..=CARD_REFRESH_BUNDLES * REFRESH_PERIODS {
            let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS + step * TICK_MS).messages;
            for out in messages
                .iter()
                .filter(|out| out.connection == viewer && out.channel == REPLICATION_CHANNEL)
            {
                for bytes in &out.envelopes {
                    for (entity, update) in groups_in(&world, &viewer, &bundle_in(bytes)) {
                        if entity == OTHER && update.card.is_some() {
                            cards.push(
                                update
                                    .members
                                    .iter()
                                    .map(|member| member.state.type_index())
                                    .collect(),
                            );
                            card_states
                                .extend(update.members.iter().map(|member| member.state.clone()));
                            first_states.extend(update.members.iter().filter_map(|member| {
                                match &member.state {
                                    MemberState::Alc(alc) => Some(alc.clone()),
                                    _ => None,
                                }
                            }));
                        }
                    }
                }
            }
        }
        assert_eq!(
            cards.len(),
            1,
            "one card while the other player stays in view, as on retail (general-other-01)"
        );
        let retail: BTreeSet<u64> = [GDE_METADATA_TYPE_INDEX, ALC_TYPE_INDEX]
            .into_iter()
            .chain(REMOTE_PLAYER_CARD_CLASSES)
            .collect();
        assert_eq!(
            cards[0], retail,
            "the states retail shows of another player, never its coins, bags or progression \
             points"
        );
        /// The ALC slot byte of slot 0 alone.
        const ALC_SLOT_0: u8 = 0x01;
        let mut alc = nw_messages::Writer::new();
        first_states[0].write(&mut alc);
        assert_eq!(
            alc.finish()[0],
            ALC_SLOT_0,
            "its first state without the own client's slot 1 (retail: 40 of 40 first cards)"
        );
        let player = card_states
            .iter()
            .find_map(|state| match state {
                MemberState::PlayerComponent(player) => Some(player.clone()),
                _ => None,
            })
            .expect("3935");
        assert_eq!(
            player.character_name.as_deref(),
            Some(player_name(OTHER).as_bytes()),
            "its name (retail: every other player's first card)"
        );
        assert_eq!(player.home_world_id, Some(*TEST_WORLD_ID.as_bytes()));
        assert_eq!(player.looking_through_loadout, Some(false));
        assert!(
            card_states.iter().any(|state| matches!(
                state,
                MemberState::Progression(ProgressionState {
                    level: Some(_),
                    experience: None,
                    rested: None,
                })
            )),
            "its level alone: {card_states:?}"
        );
        assert!(
            card_states.iter().any(|state| matches!(
                state,
                MemberState::Vitals(vitals)
                    if vitals.slot_0.is_some_and(|slot| slot.vitals_data.is_some_and(|life| !life.is_dead()))
            )),
            "its life block: alive"
        );
    }

    /// The `Camping` entry of the own 911 list in the bundle of `who`: its rank and points as that
    /// bundle sends them (`None` for a list it leaves out), or `None` without a 911 or without
    /// the entry. `ids` keeps the list's ids across bundles.
    fn camping_in(
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        ids: &mut Vec<u32>,
    ) -> Option<(Option<u16>, Option<u64>)> {
        use nw_messages::list_delta::ReplicatedList;
        let bundle = bundle_of(outgoing, who)?;
        let known = nw_messages::BundlePayload::decode_known(&bundle.payload).expect("payload");
        let state = known
            .members
            .iter()
            .find_map(|(member, _)| match &member.state {
                MemberState::CategoricalProgression(state) => Some(state.clone()),
                _ => None,
            })?;
        match &state.progression_ids {
            Some(ReplicatedList::Full(list)) => ids.clone_from(&list.elements),
            Some(ReplicatedList::Changes(changes)) => {
                for change in changes {
                    let index = usize::try_from(change.index).expect("index");
                    if index >= ids.len() {
                        ids.resize(index + 1, 0);
                    }
                    ids[index] = change.value;
                }
            }
            None => {}
        }
        let camping =
            nw_formats::objectstream::lowercase_crc32(nw_content::progression::CAMPING_PROGRESSION);
        let index = ids.iter().position(|id| *id == camping)?;
        fn at<T: Copy>(list: Option<&ReplicatedList<T>>, index: usize) -> Option<T> {
            match list? {
                ReplicatedList::Full(list) => list.elements.get(index).copied(),
                ReplicatedList::Changes(changes) => changes
                    .iter()
                    .find(|change| usize::try_from(change.index).is_ok_and(|at| at == index))
                    .map(|change| change.value),
            }
        }
        let sent = (
            at(state.ranks.as_ref(), index),
            at(state.points.as_ref(), index),
        );
        (sent != (None, None)).then_some(sent)
    }

    /// A world whose players level up by 100 experience a level and whose camp tiers open at
    /// the retail milestone levels, with one player.
    fn camping_world(number: u64) -> SimWorld {
        use nw_content::progression::{CAMPING_PROGRESSION, Progression, ProgressionSource};
        const LEVEL_EXPERIENCE: u32 = 100;
        const LEVELS: u32 = 60;
        /// `Camping`: `MaxLevel` 5, one point a rank (content bundle 25810808).
        const CAMPING_TOP: i64 = 5;
        /// `MilestoneLevel` of `CampingT1` to `CampingT5` (content bundle 25810808).
        const CAMP_TIER_LEVELS: [u32; 5] = [10, 15, 25, 40, 55];
        let progression = Progression::build(
            (0..LEVELS).map(|level| (i64::from(level), i64::from(level * LEVEL_EXPERIENCE))),
            std::iter::empty(),
            std::iter::empty::<(&str, i64)>(),
        )
        .with_progressions([ProgressionSource {
            id: CAMPING_PROGRESSION.to_owned(),
            max_level: CAMPING_TOP,
            auto_rank_up: true,
            ranks: (0..=CAMPING_TOP).map(|rank| (rank, 1)).collect(),
        }])
        .with_camp_tier_levels(CAMP_TIER_LEVELS);
        let mut world = world_with_spawns(Vec::new());
        world.content = Arc::new(crate::player_content::PlayerContent {
            progression,
            ..crate::player_content::PlayerContent::default()
        });
        join(&mut world, number, CELL_M / 2.0);
        world
    }

    /// Sets the level (zero-based) of player `number`.
    fn set_level(world: &mut SimWorld, number: u64, level: u32) {
        let command = nw_bus::AdminCommand {
            request: Uuid::from_u128(1),
            actor: None,
            action: nw_bus::AdminAction::SetLevel {
                entity: number,
                level,
            },
        };
        assert_eq!(world.admin(&command, NOW), nw_bus::AdminReply::Done);
    }

    #[test]
    fn a_level_up_opens_its_camp_tier_in_the_same_bundle_as_retail() {
        const PLAYER: u64 = 1;
        let mut world = camping_world(PLAYER);
        let who = connection(PLAYER);
        let mut ids = Vec::new();
        let mut now = NOW + OWN_CARD_DELAY_MS;
        let mut next = |world: &mut SimWorld, ids: &mut Vec<u32>| {
            let outgoing = tick(world, now);
            now += crate::config::TICK_MS;
            camping_in(&outgoing.messages, &who, ids)
        };
        assert_eq!(next(&mut world, &mut ids), None, "no camp tier at level 1");
        set_level(&mut world, PLAYER, 8);
        assert_eq!(next(&mut world, &mut ids), None, "none at level 9");
        // Retail `Playthrough_Part_01` 1,606.863 s: a new entry, rank 1 and 0 points, with the
        // level 10 level up.
        set_level(&mut world, PLAYER, 9);
        assert_eq!(next(&mut world, &mut ids), Some((Some(1), Some(0))));
        // 2,361.837 s: rank 2 alone with the level 15 level up.
        set_level(&mut world, PLAYER, 14);
        assert_eq!(next(&mut world, &mut ids), Some((Some(2), None)));
        set_level(&mut world, PLAYER, 13);
        assert_eq!(
            next(&mut world, &mut ids),
            None,
            "a lower level keeps the tier"
        );
    }

    #[test]
    fn a_level_up_refreshes_the_game_mode_schedule_before_its_bundle() {
        const PLAYER: u64 = 1;
        let mut world = camping_world(PLAYER);
        let who = connection(PLAYER);
        let refreshed = |outgoing: &[Outgoing]| -> Option<usize> {
            outgoing.iter().position(|out| {
                out.connection == who
                    && out.channel == MESSAGE_CHANNEL
                    && out.envelopes.iter().any(|bytes| {
                        let envelope = Envelope::decode(bytes).expect("envelope");
                        matches!(
                            ServerMessage::from_envelope(&envelope),
                            Some(Ok(ServerMessage::GameModeSchedulerRefreshed(_)))
                        )
                    })
            })
        };
        let mut now = NOW + OWN_CARD_DELAY_MS;
        let first = tick(&mut world, now).messages;
        assert_eq!(refreshed(&first), None, "none with the first card");
        set_level(&mut world, PLAYER, 4);
        now += crate::config::TICK_MS;
        let leveled = tick(&mut world, now).messages;
        let bundle = leveled
            .iter()
            .position(|out| out.connection == who && out.channel == REPLICATION_CHANNEL);
        let at = refreshed(&leveled).expect("retail: 57 of 57 level ups");
        assert!(bundle.is_some_and(|bundle| at < bundle), "before the bundle");
        now += crate::config::TICK_MS;
        assert_eq!(refreshed(&tick(&mut world, now).messages), None, "once");
    }

    #[test]
    fn a_character_past_a_camp_tier_has_it_in_its_first_card() {
        const PLAYER: u64 = 1;
        /// Level 16, zero-based (the live player of 2026-11-15 had no tier at level 16).
        const LEVEL: u32 = 15;
        let mut world = camping_world(PLAYER);
        set_level(&mut world, PLAYER, LEVEL);
        let mut ids = Vec::new();
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        assert_eq!(
            camping_in(&outgoing.messages, &connection(PLAYER), &mut ids),
            Some((Some(2), Some(0))),
            "the whole list holds the tier of the level"
        );
        let entity = world.player_by_number(PLAYER).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(
            player.masteries.rank(
                &world.content.progression,
                nw_content::progression::CAMPING_PROGRESSION
            ),
            2,
            "a tier 2 camp may be placed"
        );
    }

    #[test]
    fn a_tick_times_each_of_its_parts_in_run_order() {
        let mut world = world_with_spawns(Vec::new());
        join(&mut world, 1, CELL_M / 2.0);
        let parts = tick(&mut world, NOW + OWN_CARD_DELAY_MS).parts;
        let labelled = parts.labelled();
        let labels: Vec<&str> = labelled.iter().map(|(label, _)| *label).collect();
        assert_eq!(
            labels,
            [
                TickParts::GHOSTS,
                TickParts::MOBS,
                TickParts::GAMEPLAY,
                TickParts::CARDS,
                TickParts::BUNDLES
            ]
        );
        assert!(
            labelled.iter().all(|(_, seconds)| *seconds >= 0.0),
            "{parts:?}"
        );
        assert!(parts.bundles > 0.0, "the bundle of a player takes time");
    }

    #[test]
    fn before_its_client_spawned_the_own_player_goes_out_only_whole() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let own_groups = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .map(|update| update.card.is_some())
                .collect::<Vec<bool>>()
        };
        assert!(
            own_groups(&mut world, NOW).is_empty(),
            "no card on the login tick: the client has not applied LevelInfoChanged yet"
        );
        let card_at = NOW + OWN_CARD_DELAY_MS;
        assert_eq!(
            own_groups(&mut world, card_at),
            vec![true],
            "the whole card once the login has settled"
        );
        // The same card bundle goes out again every OWN_CARD_RESEND_MS until the spawn
        // (retail resends its first bundle; live 2026-09-22), and nothing else: not a
        // fresh build, not even a card refresh.
        let mut last_card_ms = card_at;
        for step in 1..=CARD_REFRESH_BUNDLES {
            let now = card_at + 33 * step;
            let groups = own_groups(&mut world, now);
            if now.saturating_sub(last_card_ms) >= OWN_CARD_RESEND_MS {
                assert_eq!(groups, vec![true], "the card again on the resend interval");
                last_card_ms = now;
            } else {
                assert!(
                    groups.is_empty(),
                    "nothing more for the own slot before the spawn, not even a card refresh"
                );
            }
        }
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        assert_eq!(
            own_groups(&mut world, card_at + 33 * (CARD_REFRESH_BUNDLES + 1)),
            vec![false],
            "the position every tick after the spawn"
        );
        // Retail never sent the own card again after the spawn (newchar-retail-2026-09-18).
        let after_spawn = card_at + 33 * (CARD_REFRESH_BUNDLES + 1);
        let carded = (1..=CARD_REFRESH_BUNDLES * 3)
            .flat_map(|step| own_groups(&mut world, after_spawn + 33 * step))
            .filter(|carded| *carded)
            .count();
        assert_eq!(carded, 0, "no own card again after the spawn");
    }

    #[test]
    fn each_changed_item_sends_an_empty_storage_search_before_its_bundle() {
        let mut world = world_with_kit_player(settings(MANY, MAX_PLAYERS).level, CELL_M / 2.0);
        let entity = world.player_by_number(1).expect("player");
        // The places of the storage searches and of the bundle among the outgoing messages.
        let sent = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            let mut searches = Vec::new();
            let mut first_bundle = None;
            for (index, out) in messages.iter().enumerate() {
                if out.connection != connection(1) {
                    continue;
                }
                if out.channel == REPLICATION_CHANNEL {
                    first_bundle.get_or_insert(index);
                }
                if out.channel == MESSAGE_CHANNEL {
                    let count = messages_to(std::slice::from_ref(out), 1)
                        .iter()
                        .filter(|message| matches!(message, ServerMessage::StorageSearchItems(_)))
                        .count();
                    searches.extend(std::iter::repeat_n(index, count));
                }
            }
            (searches, first_bundle)
        };
        let mut worn: Vec<String> = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref())
            .map(Gear::carried)
            .unwrap_or_default()
            .into_iter()
            .map(|stack| stack.item_id)
            .collect();
        worn.sort_unstable();
        worn.dedup();
        assert!(!worn.is_empty(), "the starter gear");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let (searches, bundle) = sent(&mut world, card_at);
        assert_eq!(searches.len(), worn.len(), "one per item of the first card");
        let bundle = bundle.expect("the card's bundle");
        assert!(searches.iter().all(|at| *at < bundle), "before the bundle");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let (searches, _) = sent(&mut world, card_at + 33);
        assert!(searches.is_empty(), "no change, no search");
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let gear = player.gear.as_mut().expect("gear");
            assert!(gear.remove(&worn[0], 0, ItemReason::GmGive), "worn");
        }
        let (searches, _) = sent(&mut world, card_at + 66);
        assert_eq!(searches.len(), 1, "one removed item");
    }

    #[test]
    fn a_hit_on_the_player_sends_its_new_health_with_the_next_own_state() {
        const HIT: u32 = 10;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let health_changes = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Vitals(vitals) => vitals
                        .slot_0
                        .map(|slot| (slot.health_amount, slot.health_change_flags)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(
            health_changes(&mut world, card_at + 33).is_empty(),
            "no change"
        );
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        world.apply_hit(1, crate::mobs::mob_entity(0), HIT, 0, card_at + 34);
        let left = attack::amount_of(max - HIT);
        assert_eq!(
            health_changes(&mut world, card_at + 66),
            vec![(Some(left), Some(nw_messages::FIRST_DAMAGE_FLAGS))],
            "the first damage from full health"
        );
        world.apply_hit(1, crate::mobs::mob_entity(0), HIT, 0, card_at + 67);
        assert_eq!(
            health_changes(&mut world, card_at + 99),
            vec![(Some(attack::amount_of(max - 2 * HIT)), None)]
        );
        assert!(
            health_changes(&mut world, card_at + 132).is_empty(),
            "sent once"
        );
    }

    #[test]
    fn the_own_state_carries_back_a_new_view_once() {
        /// The own `rotation` and `lookDir` children (retail sends them back in own states).
        const ROTATION_CHILD: usize = 11;
        const LOOK_DIR_CHILD: usize = 12;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&connection(1));
        let own_children = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Alc(alc) => alc.slot0_children().ok(),
                    _ => None,
                })
                .flatten()
                .map(|(child, _)| child)
                .collect::<Vec<_>>()
        };
        own_children(&mut world, card_at + 33);
        let view = LookDir {
            yaw: 0.5,
            pitch: 0.1,
        };
        world.world.get_mut::<Player>(entity).expect("player").view = Some(view);
        let first = own_children(&mut world, card_at + 66);
        // Undying (T370): the camera alone turns no body (ledger 1516426369221791866).
        assert!(
            !first.contains(&ROTATION_CHILD) && first.contains(&LOOK_DIR_CHILD),
            "the new view goes back as the look alone: {first:?}"
        );
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .facing = Some(0.5);
        let turned = own_children(&mut world, card_at + 99);
        assert!(
            turned.contains(&ROTATION_CHILD) && !turned.contains(&LOOK_DIR_CHILD),
            "a new facing goes back as the rotation: {turned:?}"
        );
        let next = own_children(&mut world, card_at + 132);
        assert!(
            !next.contains(&ROTATION_CHILD) && !next.contains(&LOOK_DIR_CHILD),
            "an unchanged view and facing are not sent again: {next:?}"
        );
    }

    #[test]
    fn the_kneel_goes_out_in_the_next_own_state() {
        /// The own `slayerStateIdStarted` and `slayerSequenceId` children.
        const STARTED_CHILD: usize = 14;
        const SEQUENCE_CHILD: usize = 15;
        /// The kneel's sequence on the wire (retail unstuck `15=b247`).
        const KNEEL_SEQUENCE_BYTES: [u8; 2] = [0xb2, 0x47];
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&connection(1));
        tick(&mut world, card_at + 33);
        tick(&mut world, card_at + 66);
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .slayer
            .kneel();
        let messages = tick(&mut world, card_at + 99).messages;
        let children: Vec<(usize, Vec<u8>)> = bundle_of(&messages, &connection(1))
            .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
            .unwrap_or_default()
            .into_iter()
            .filter(SlotUpdate::is_local_player)
            .flat_map(|update| update.members)
            .filter_map(|member| match member.state {
                MemberState::Alc(alc) => alc.slot0_children().ok(),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            children
                .iter()
                .any(|(child, bytes)| *child == SEQUENCE_CHILD && *bytes == KNEEL_SEQUENCE_BYTES),
            "{children:?}"
        );
        assert!(children.iter().any(|(child, _)| *child == STARTED_CHILD));
    }

    #[test]
    fn an_extra_member_goes_before_the_own_position_once_per_component() {
        // Run 17, the beach: the arrival's arena state followed the own ALC as a second 2406
        // member of the card, and the client failed to read the bundle.
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let arena = nw_messages::PlayerArenaState::default()
            .member()
            .expect("arena state");
        let arena_component = arena.component;
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .extra_members
            .push(arena);
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let bundle = bundle_of(&outgoing.messages, &a).expect("the own card");
        let known = nw_messages::BundlePayload::decode_known(&bundle.payload).expect("payload");
        assert_eq!(
            (&known.stopped_at, &known.failed),
            (&None, &None),
            "every member reads"
        );
        let own_alc = known
            .members
            .iter()
            .position(|(member, _)| member.state.type_index() == ALC_TYPE_INDEX)
            .expect("the own ALC");
        let arenas: Vec<usize> = known
            .members
            .iter()
            .enumerate()
            .filter(|(_, (member, _))| member.component == arena_component)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(arenas.len(), 1, "one arena state: {arenas:?}");
        assert!(
            arenas[0] < own_alc,
            "before the own ALC: {arenas:?} {own_alc}"
        );
    }

    #[test]
    fn a_held_player_sends_no_new_view() {
        // Run 17: the inventory camera's look turned the player at once and the client closed
        // its inventory; retail kept the rotation after an open.
        /// The own `rotation` and `lookDir` children.
        const ROTATION_CHILD: usize = 11;
        const LOOK_DIR_CHILD: usize = 12;
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .camera_held_until_ms = Some(NOW + ONE_SECOND_MS);
        let view = LookDir {
            yaw: 0.5,
            pitch: 0.1,
        };
        let _ = world.move_from_input(
            &a,
            &[camera_record(1, at, view, [0.0; 2], STANDING_SLOTS)],
            NOW,
        );
        let outgoing = tick(&mut world, NOW + 33);
        let children = alc_children(&states_of(&world, &outgoing.messages, &a, 1));
        let child = |index| children.iter().any(|(found, _)| *found == index);
        assert!(
            !child(ROTATION_CHILD) && !child(LOOK_DIR_CHILD),
            "the hold sends no look: {children:?}"
        );
    }

    #[test]
    fn a_blocked_mob_hit_sends_the_stamina_change_in_the_own_update() {
        // Live 2026-11-01: the server blocked (stamina 100 to 76), the stamina bar did not move.
        const MOB_X: f32 = CELL_M / 2.0;
        const TICK_MS: u64 = 33;
        const LONG_MS: u64 = 60_000;
        /// Slot value 1 bit 62: the block key (`InputRecord::blocking`).
        const BLOCK_BIT: u32 = 62;
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 1.5);
        let block = nw_messages::InputRecord {
            slots: nw_messages::InputSlots {
                count: 19,
                values: vec![0, 1 << BLOCK_BIT],
                ..nw_messages::InputSlots::default()
            },
            ..nw_messages::InputRecord::default()
        };
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let mut now = card_at;
        let mut sent = Vec::new();
        while now < card_at + LONG_MS && sent.is_empty() {
            world.attack_input(&connection(1), std::slice::from_ref(&block), now);
            let messages = tick(&mut world, now).messages;
            sent = bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Stamina(stamina) => stamina.cur,
                    _ => None,
                })
                .filter(|cur| *cur < 100.0)
                .collect();
            now += TICK_MS;
        }
        assert!(!sent.is_empty(), "no stamina change went to the client");
    }

    #[test]
    fn a_death_and_a_respawn_go_to_the_own_vitals() {
        const LETHAL: u32 = 100_000;
        /// Far beyond the committed `min_respawn_ms`.
        const RESPAWN_AFTER_MS: u64 = 60_000;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let lives = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Vitals(vitals) => {
                        let slot = vitals.slot_0?;
                        Some((slot.health_amount, slot.vitals_data?.head))
                    }
                    // The respawn cooldown as a health, with head 0xff.
                    MemberState::PlayerComponent(state) => state
                        .on_death_respawn_cooldown
                        .map(|cooldown| (Some(cooldown), u8::MAX)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        world.apply_hit(1, crate::mobs::mob_entity(0), LETHAL, 0, card_at + 1);
        assert_eq!(
            lives(&mut world, card_at + 33),
            vec![(Some(0.0), u8::MAX), (Some(0.0), 1)],
            "the respawn cooldown and the dead block open the death screen"
        );
        let respawn_at = card_at + RESPAWN_AFTER_MS;
        world
            .request_respawn(&connection(1), None, respawn_at)
            .expect("respawn");
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        assert_eq!(
            lives(&mut world, respawn_at + 33),
            vec![
                (Some(attack::amount_of(max)), 0),
                (Some(nw_messages::RESPAWNED_COOLDOWN_S), u8::MAX),
            ],
            "alive again at full health, the cooldown at -1 (retail)"
        );
    }

    #[test]
    fn a_refused_move_holds_the_own_position_until_a_move_is_taken() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        let own_positions = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Alc(alc) => Some(
                        alc.slot0_children()
                            .expect("walk")
                            .iter()
                            .any(|(child, _)| *child == POS_REL_CHILD),
                    ),
                    _ => None,
                })
                .collect::<Vec<bool>>()
        };
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let far = Position {
            x: start.x + 1_000.0,
            ..start
        };
        assert!(world.move_to(&connection(1), far, card_at + 1).is_err());
        assert_eq!(own_positions(&mut world, card_at + 33), vec![false]);
        let near = Position {
            x: start.x + 0.5,
            ..start
        };
        assert!(world.move_to(&connection(1), near, card_at + 300).is_ok());
        assert_eq!(own_positions(&mut world, card_at + 333), vec![true]);
    }

    #[test]
    fn other_entities_wait_until_the_client_spawned() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        world
            .admit(&admit_at(2, CELL_M / 2.0 + 1.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let updates = SlotRead::of(&bundle).expect("read").updates;
        assert_eq!(updates.len(), 1, "only the own player before spawn");
        assert!(
            updates.iter().all(SlotUpdate::is_local_player),
            "other entities share the offline cache until spawn"
        );
    }

    fn tutorial_world() -> SimWorld {
        let mut tutorial = settings(MANY, MAX_PLAYERS);
        tutorial.level = TUTORIAL_LEVEL;
        world_of("tut-1", tutorial)
    }

    fn level_info_in(outgoing: &Outgoing) -> nw_messages::LevelInfoChangedMsg {
        outgoing
            .envelopes
            .iter()
            .find_map(|bytes| {
                match ServerMessage::from_envelope(&Envelope::decode(bytes).expect("envelope")) {
                    Some(Ok(ServerMessage::LevelInfoChanged(level))) => Some(level),
                    _ => None,
                }
            })
            .expect("a level message")
    }

    /// A world of `settings` whose level has one crafting station at `at`, with players 1 (beside
    /// it) and 2 (beyond the interest radius) admitted at `x`s near it.
    fn station_world(settings: WorldSettings, at: [f32; 3]) -> SimWorld {
        let station = nw_world::stations::CraftingStation {
            id: STATION_ID,
            position: at,
            components: nw_world::stations::StationSlice {
                station_type: "Camp1".to_owned(),
                buildable: Some((1, 5)),
                ..nw_world::stations::StationSlice::default()
            },
            ..nw_world::stations::CraftingStation::default()
        };
        let mut world = SimWorld::new(
            settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                stations: vec![station],
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        join(&mut world, 1, at[0] + 2.0);
        join(&mut world, 2, at[0] + RADIUS + 10.0);
        world
    }

    /// The MB campfire's GDE id.
    const STATION_ID: u64 = 0x4d80_5a8c_13e7_21ff;

    /// The station groups in the bundle of `who`: their card `GdeRef`s.
    fn station_cards(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
    ) -> Vec<Option<[u8; nw_messages::RAW_ID_LEN]>> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .filter(|(number, _)| *number == crafting::STATION_ENTITY_BASE)
            .map(|(_, update)| update.card.and_then(|card| card.gde_ref))
            .collect()
    }

    #[test]
    fn a_station_group_goes_out_once_to_the_players_that_see_it() {
        let mut station_ref = [0; nw_messages::RAW_ID_LEN];
        station_ref[..8].copy_from_slice(&STATION_ID.to_le_bytes());
        let mut world = station_world(settings(MANY, MAX_PLAYERS), [CELL_M / 2.0, 10.0, 50.0]);
        let first = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        assert_eq!(
            station_cards(&world, &first.messages, &connection(1)),
            [Some(station_ref)],
            "a player beside the station gets its card"
        );
        assert!(
            station_cards(&world, &first.messages, &connection(2)).is_empty(),
            "a player beyond the interest radius gets none"
        );
        let second = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 33);
        assert!(
            station_cards(&world, &second.messages, &connection(1)).is_empty(),
            "the group goes out once while the station stays in view"
        );
    }

    #[test]
    fn the_tutorial_sends_no_station() {
        let mut tutorial = settings(MANY, MAX_PLAYERS);
        tutorial.level = TUTORIAL_LEVEL;
        let start = nw_sim_core::TUTORIAL_START;
        let mut world = station_world(tutorial, [start.x, start.y, start.z]);
        let output = tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        assert!(station_cards(&world, &output.messages, &connection(1)).is_empty());
    }

    #[test]
    fn a_tutorial_sim_logs_players_into_the_tutorial_level() {
        let mut world = tutorial_world();
        let login = world
            .admit(
                &admit_at(1, nw_sim_core::TUTORIAL_START.x, true),
                NOW,
                SERVER_TIME,
            )
            .expect("admit")
            .expect("login messages");
        let level = level_info_in(&login);
        assert_eq!(level.level, TUTORIAL_LEVEL);
        assert_eq!(level.client_context, LOGIN_CLIENT_CONTEXT);
    }

    /// The messages of `outgoing` for `who` on the message channel.
    pub(super) fn messages_for(outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<ServerMessage> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == MESSAGE_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .filter_map(|bytes| {
                ServerMessage::from_envelope(&Envelope::decode(bytes).expect("envelope"))
            })
            .map(|message| message.expect("message"))
            .collect()
    }

    #[test]
    fn the_tutorial_quest_unlocks_the_intro_the_level_is_answered_and_leaving_works() {
        const INTRO_UNLOCK_BIT: u32 = 14_804;
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            test_combat(),
            Arc::new(PlayerContent {
                achievements: nw_content::achievements::AchievementIndexes::build([(
                    "FTUE_Intro2_Cinematic_Unlock".to_owned(),
                    INTRO_UNLOCK_BIT,
                )]),
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        world
            .admit(
                &admit_at(1, nw_sim_core::TUTORIAL_START.x, true),
                NOW,
                SERVER_TIME,
            )
            .expect("admit");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let bundle = bundle_of(&tick(&mut world, card_at).messages, &who).expect("card");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let achievements = own.members.iter().find_map(|member| match &member.state {
            MemberState::Achievement(state) => state.bits.clone(),
            _ => None,
        });
        let Some(nw_messages::AchievementBits::Full(bits)) = achievements else {
            panic!("the whole bitset with the card: {achievements:?}");
        };
        assert_ne!(
            bits.elements[(INTRO_UNLOCK_BIT / 8) as usize] & 1 << (INTRO_UNLOCK_BIT % 8),
            0,
            "the intro is unlocked"
        );
        world.heard_from(&who);

        let again = tick(&mut world, NOW + level_flow::LEVEL_INFO_AGAIN_MS).messages;
        assert!(
            messages_for(&again, &who)
                .iter()
                .any(|message| matches!(message, ServerMessage::LevelInfoChanged(_))),
            "the level message again"
        );
        let header = nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1);
        world
            .facet_message(
                &who,
                ClientFacetMsg::AckLevelInfo {
                    header,
                    client_context: LOGIN_CLIENT_CONTEXT,
                },
                NOW,
            )
            .expect("ack");
        world
            .facet_message(
                &who,
                ClientFacetMsg::ReturnToMainWorld { header, flag: 0 },
                NOW,
            )
            .expect("leave");
        let staying = tick(&mut world, NOW + LEAVE_DELAY_MS - 1);
        assert!(staying.handoffs.is_empty(), "the last states go out first");
        let types = |output: &TickOutput| -> Vec<u64> {
            messages_for(&output.messages, &who)
                .iter()
                .map(ServerMessage::type_index)
                .collect()
        };
        assert_eq!(
            types(&staying),
            [
                nw_messages::facet::UPDATE_PHASING_TYPE_INDEX,
                nw_messages::facet::TELEPORT_WITH_LOADING_SCREEN_TYPE_INDEX,
            ],
            "the answer to the level, then the loading screen at once"
        );
        let left_at = NOW + level_flow::LEVEL_INFO_AGAIN_MS + 33;
        let output = tick(&mut world, left_at);
        let left = messages_for(&output.messages, &who);
        let [ServerMessage::UpdatePhasing(empty)] = left.as_slice() else {
            panic!("the empty phasing before the handoff: {left:?}");
        };
        assert!(empty.entries.is_empty());
        assert!(output.handoffs.is_empty(), "the phasing goes first");
        let output = tick(&mut world, left_at + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(output.handoffs.len(), 1, "a request leaves from anywhere");
        let offer = &output.handoffs[0].offer;
        assert!(offer.enter_level);
        assert_eq!(
            offer.phasing_sequence, 2,
            "the level change goes on from it"
        );
    }

    /// Undying (T350): a client that never sent its time sync (a bot) is never spawned; its due
    /// leave was held for good. It now goes after [`UNSPAWNED_LEAVE_GRACE_MS`].
    #[test]
    fn a_due_tutorial_leave_of_a_never_spawned_client_goes_after_the_grace() {
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            test_combat(),
            Arc::new(PlayerContent {
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        world
            .admit(
                &admit_at(1, nw_sim_core::TUTORIAL_START.x, true),
                NOW,
                SERVER_TIME,
            )
            .expect("admit");
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        // No heard_from: the client never reports in game.
        let header = nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1);
        world
            .facet_message(
                &who,
                ClientFacetMsg::ReturnToMainWorld { header, flag: 0 },
                NOW,
            )
            .expect("leave");
        let mut handoffs = 0;
        let mut first_ms = None;
        let mut now = NOW + LEAVE_DELAY_MS;
        while now < NOW + LEAVE_DELAY_MS + UNSPAWNED_LEAVE_GRACE_MS + 1_000 {
            let output = tick(&mut world, now);
            if !output.handoffs.is_empty() {
                handoffs += output.handoffs.len();
                first_ms.get_or_insert(now);
            }
            now += 33;
        }
        assert_eq!(handoffs, 1, "the leave goes once");
        assert!(
            first_ms.is_some_and(|at| at >= NOW + LEAVE_DELAY_MS + UNSPAWNED_LEAVE_GRACE_MS),
            "not before the grace: {first_ms:?}"
        );
    }

    /// The sailor asset of the prefab table (mob-cards note, section 1.3).
    const SAILOR_ASSET_HEX: &str = "b7e33b294bcf57b8a476abdc3a31fae7";

    /// The mobs whose cards name `asset` in the bundles of `outgoing` for `who`.
    fn cards_of(
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        asset: nw_messages::AssetId,
    ) -> Vec<u64> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| SlotRead::of(&bundle_in(bytes)).expect("read").updates)
            .flat_map(|update| update.members)
            .filter_map(|member| match member.state {
                MemberState::GdeMetadata(card) if card.asset == Some(asset) => card.entity_number(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_chest_gather_sends_its_own_gather_states() {
        const GATHER_LIMIT_MS: u64 = 3_000;
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            encounter::tests::sailor_combat(),
            Arc::new(PlayerContent {
                kill_types: encounter::tests::kill_types(),
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        // The player stands at the chest it opens: the looted entry stays listed within the
        // loot container's 80 m (finding D11, retail newchar 2026-09-18 216.86 s to 282.33 s).
        let mut admit = admit_at(1, encounter::CHEST_AT.x, true);
        admit.position = Point::from(encounter::CHEST_AT);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let pressed_at = spawn_at + 33;
        let mut target = [0; nw_messages::wire::RAW_ID_LEN];
        target[..nw_content::ftue_entities::GDE_REF_PREFIX_LEN]
            .copy_from_slice(&encounter::CHEST_PREFIX);
        let request = InteractionRequest {
            target,
            target_entity: facet_of(&encounter::CHEST_PREFIX),
            interaction: 7,
            kind: 14,
            gatherable: None,
        };
        world.interact(&who, request, &[], pressed_at);
        // The own states of the next tick (a card refresh also carries empty ones).
        let own_states = |world: &mut SimWorld, now: u64| -> Vec<MemberState> {
            let messages = tick(world, now).messages;
            messages
                .iter()
                .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
                .flat_map(|out| &out.envelopes)
                .flat_map(|bytes| groups_in(world, &who, &bundle_in(bytes)))
                .filter(|(number, _)| *number == 1)
                .flat_map(|(_, update)| update.members)
                .map(|member| member.state)
                .collect()
        };
        let gathering = |states: &[MemberState], running: bool| {
            states.iter().any(|state| {
                matches!(state, MemberState::Gathering(gather) if gather.is_gathering == Some(running))
            })
        };
        let started = own_states(&mut world, pressed_at + 33);
        assert!(
            started.contains(&interactor_target(request.target_entity).state),
            "the accept names the chest: {started:?}"
        );
        assert!(gathering(&started, true), "and runs the gather");
        for class in [
            nw_messages::seasons::SEASONS_REWARDS_TYPE_INDEX,
            nw_messages::seasons::SEASONS_TRACKED_STATS_TYPE_INDEX,
        ] {
            assert!(
                started.iter().any(|state| state.type_index() == class),
                "the client in game gets the season states that start its quest pins"
            );
        }
        let after: Vec<MemberState> = (2..GATHER_LIMIT_MS / 33)
            .flat_map(|step| own_states(&mut world, pressed_at + 33 * step))
            .collect();
        assert!(
            gathering(&after, false),
            "the end sends the done gather state"
        );
        let looted = after.iter().find_map(|state| match state {
            MemberState::LootTracker(tracker) => tracker
                .loot
                .as_ref()?
                .elements
                .iter()
                .find(|loot| loot.bag == request.target)
                .cloned(),
            _ => None,
        });
        let looted = looted.expect("the loot tracker lists the looted chest");
        assert_eq!(
            (looted.state, looted.kind, looted.privileged),
            (2, 0, false),
            "retail: taken, point-of-interest loot, not privileged"
        );
        let entity = world.by_connection[&who];
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(player.gathers.gathers(), 1, "one gather made");
    }

    #[test]
    fn interactions_and_the_inventory_put_the_drawn_weapon_away_and_give_it_back() {
        use nw_messages::client_input::{GATHER_KIND, TALK_KIND};
        use nw_messages::paperdoll::slot::MAIN_HAND_OPTION_1;
        /// Retail flint (`GatheringType` None) and an iron vein (`Mining`): by hand and with a
        /// tool.
        const FLINT_CRC: u32 = 0xa417_137f;
        const VEIN: &str = "IronVeinSmall";
        const NPC: [u8; nw_messages::wire::RAW_ID_LEN] = [0x6e; nw_messages::wire::RAW_ID_LEN];
        let gatherable = |id: &str, by_hand| Gatherable {
            id: id.to_owned(),
            gather_ms: ONE_SECOND_MS,
            respawn_ms: (ONE_SECOND_MS, ONE_SECOND_MS),
            loot_table: None,
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand,
            game_event: None,
            animation: None,
        };
        let gatherables =
            Gatherables::build([gatherable("SingleStone", true), gatherable(VEIN, false)]);
        let vein_crc = nw_formats::objectstream::lowercase_crc32(VEIN);
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                gatherables,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.by_connection[&who];
        let drawn = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref()?.drawn())
        };
        let draw = |world: &mut SimWorld| {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            assert!(player.gear.as_mut().expect("gear").draw_to_attack(1));
        };
        let request = |interaction, kind, gatherable| InteractionRequest {
            target: NPC,
            target_entity: interaction,
            interaction,
            kind,
            gatherable,
        };
        // A gather by hand: put away, back at the end of the interaction.
        draw(&mut world);
        world.interact(&who, request(1, GATHER_KIND, Some(FLINT_CRC)), &[], NOW);
        assert_eq!(drawn(&world), None, "the flint is taken by hand");
        world.interaction_over(&who, NOW);
        assert_eq!(drawn(&world), Some(MAIN_HAND_OPTION_1), "given back");
        // A gather with a tool keeps the weapon.
        world.interact(&who, request(2, GATHER_KIND, Some(vein_crc)), &[], NOW);
        assert_eq!(drawn(&world), Some(MAIN_HAND_OPTION_1));
        world.interaction_over(&who, NOW);
        // A talk puts it away for good.
        world.interact(&who, request(3, TALK_KIND, None), &[], NOW);
        assert_eq!(drawn(&world), None);
        world.interaction_over(&who, NOW);
        assert_eq!(drawn(&world), None, "a talk gives nothing back");
        // A revive and a trigger put it away for good; the exit of a dungeon keeps it.
        for (interaction, kind) in [(4, REVIVE_PLAYER_KIND), (5, TRIGGER_KIND)] {
            draw(&mut world);
            world.interact(&who, request(interaction, kind, None), &[], NOW);
            assert_eq!(drawn(&world), None, "kind {kind}");
            world.interaction_over(&who, NOW);
            assert_eq!(drawn(&world), None, "kind {kind} gives nothing back");
        }
        draw(&mut world);
        world.interact(
            &who,
            request(6, nw_messages::client_input::EXIT_DUNGEON_KIND, None),
            &[],
            NOW,
        );
        assert_eq!(drawn(&world), Some(MAIN_HAND_OPTION_1), "the exit keeps it");
        world.interaction_over(&who, NOW);
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        assert!(player.gear.as_mut().expect("gear").put_away(0, None));
        // The inventory: put away while open, back when it closes.
        draw(&mut world);
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        world.facet_message(&who, loadout(true), NOW).expect("open");
        assert_eq!(drawn(&world), None);
        world
            .facet_message(&who, loadout(false), NOW)
            .expect("closed");
        assert_eq!(drawn(&world), Some(MAIN_HAND_OPTION_1));
    }

    #[test]
    fn an_open_world_flint_gather_fills_the_bag_and_depletes_the_node() {
        /// Retail flint: `SingleStone` (CRC-32 of its lowercase id `a417137f`), 0.25 s, back
        /// after 60 to 90 s, one `FlintT1`.
        const FLINT: &str = "SingleStone";
        const FLINT_CRC: u32 = 0xa417_137f;
        const FLINT_GATHER_MS: u64 = 250;
        const FLINT_RESPAWN_MS: (u64, u64) = (60_000, 90_000);
        const ALWAYS: i64 = 100_000;
        /// The 0.25 s gather rounded up to the 33 ms tick, plus one tick.
        const GATHER_END_MS: u64 = 297;
        const INTERACTION: u64 = 7;
        const FLINT_ENTITY: u64 = 0x5b;
        const ACCEPTED: u8 = 1;
        const BUSY: u8 = 2;
        const DEPLETED: u8 = 8;
        const HEALTHY: u8 = 4;
        const TICK_MS: u64 = 33;
        let loot = |id: &str, cells: &[(u32, &str)], and_or: Option<&str>, max_roll| LootRow {
            id: id.to_owned(),
            and_or: and_or.map(str::to_owned),
            conditions: None,
            max_roll,
            trigger_limit_on_visit: false,
            cells: cells
                .iter()
                .map(|(index, cell)| (*index, (*cell).to_owned()))
                .collect(),
            ..LootRow::default()
        };
        let gatherables = Gatherables::build([Gatherable {
            id: FLINT.to_owned(),
            gather_ms: FLINT_GATHER_MS,
            respawn_ms: FLINT_RESPAWN_MS,
            loot_table: Some(FLINT.to_owned()),
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: None,
            animation: None,
        }]);
        let loot = LootTables::build(LootSource {
            rows: vec![
                loot(FLINT, &[(1, gear::tests::FLINT)], Some("AND"), None),
                loot(&format!("{FLINT}_Qty"), &[(1, "1")], None, None),
                loot(&format!("{FLINT}_Probs"), &[(1, "0")], None, Some(ALWAYS)),
            ],
            bucket_items: Vec::new(),
        });
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                gatherables,
                loot,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        gathering::tests::place_nodes(&mut world, 1, &[FLINT]);
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let request = InteractionRequest {
            target: [0x5b; nw_messages::wire::RAW_ID_LEN],
            target_entity: FLINT_ENTITY,
            interaction: INTERACTION,
            kind: nw_messages::client_input::GATHER_KIND,
            gatherable: Some(FLINT_CRC),
        };
        let answers = |messages: &[Outgoing]| -> Vec<(u8, Vec<u8>)> {
            messages_to(messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::InteractionValidated(answer) => {
                        Some((answer.status, answer.name))
                    }
                    _ => None,
                })
                .collect()
        };
        let flint_in_bag = |world: &SimWorld| -> u32 {
            let entity = world.by_connection[&who];
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|item| item.item_id == gear::tests::FLINT)
                .map(|item| item.quantity)
                .sum()
        };
        let node_states = |world: &SimWorld, messages: &[Outgoing]| -> Vec<u8> {
            bundle_of(messages, &who)
                .map(|bundle| groups_in(world, &who, &bundle))
                .unwrap_or_default()
                .into_iter()
                .filter(|(number, _)| *number >= gathering::GATHERABLE_ENTITY_BASE)
                .flat_map(|(_, update)| update.members)
                .filter_map(|member| match member.state {
                    MemberState::GatherableController(state) => state.gatherable_state,
                    _ => None,
                })
                .collect()
        };

        let pressed_at = spawn_at + TICK_MS;
        world.interact(&who, request, &[], pressed_at);
        world.interact(&who, request, &[], pressed_at + TICK_MS);
        let accepted = tick(&mut world, pressed_at + TICK_MS).messages;
        assert_eq!(
            answers(&accepted),
            [(ACCEPTED, Vec::new())],
            "one accept with an empty name: a repeat starts nothing"
        );
        tick(&mut world, pressed_at + GATHER_END_MS - 1);
        assert_eq!(flint_in_bag(&world), 0, "the gather still runs");
        let ended = tick(&mut world, pressed_at + GATHER_END_MS).messages;
        assert!(
            messages_to(&ended, 1)
                .iter()
                .any(|message| matches!(message, ServerMessage::InteractionEnded(_))),
            "the end goes to the client"
        );
        assert_eq!(flint_in_bag(&world), 1, "one flint");
        let after_end = pressed_at + GATHER_END_MS + TICK_MS;
        assert_eq!(
            node_states(&world, &ended),
            [DEPLETED],
            "the node's card goes with the end"
        );
        // Inputs sent before the client took the end still hold the gather (retail: its cancel
        // came 2 to 23 ms after the 3746); they get no refusal (live run 9: 38 status-2 answers).
        world.interact(&who, request, &[], after_end);
        assert!(
            answers(&tick(&mut world, after_end).messages).is_empty(),
            "the ended gather is not refused"
        );

        world.interact(
            &who,
            InteractionRequest {
                interaction: INTERACTION + 1,
                ..request
            },
            &[],
            after_end,
        );
        let refused = tick(&mut world, after_end + TICK_MS).messages;
        assert_eq!(
            answers(&refused),
            [(BUSY, Vec::new())],
            "a depleted node is busy"
        );

        let grown_at = pressed_at + GATHER_END_MS + FLINT_RESPAWN_MS.1;
        let grown = tick(&mut world, grown_at).messages;
        assert_eq!(node_states(&world, &grown), [HEALTHY], "it grows back");
    }

    #[test]
    fn a_crate_gives_its_variants_loot_and_a_cancel_after_the_end_keeps_it() {
        use nw_content::gathering::{CrateLoot, CrateVariant};
        /// The retail start-beach armour chest (loot note): gatherable `LootLargeT1` (5 s,
        /// `FinalLootTable` `Empty`), its capital, the facet entity and name of the retail
        /// request, and its variant's table.
        const CHEST: &str = "LootLargeT1";
        const CHEST_GATHER_MS: u64 = 5_000;
        const CHEST_GUID: &str = "aabcf082-9526-2edf-760b-043d3db212c4";
        const CHEST_FACET: u64 = 0xdcb7_f4bf_a894_3c1b;
        const CHEST_TARGET: [u8; nw_messages::wire::RAW_ID_LEN] = [
            0x1b, 0x3c, 0x94, 0xa8, 0xbf, 0xf4, 0xb7, 0xdc, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        const CHEST_NAME: &[u8] = b"@LootContainer_ArmorChestBeach_DisplayName";
        const VARIANT: &str = "WeaponsChest_StarterBeach_1";
        const VARIANT_TABLE: &str = "BeachChestMB1";
        const EMPTY: &str = "Empty";
        /// The 5 s gather rounded up to the 33 ms tick, plus one tick.
        const GATHER_END_MS: u64 = 5_049;
        const INTERACTION: u64 = 11;
        const TICK_MS: u64 = 33;
        let gatherables = Gatherables::build([Gatherable {
            id: CHEST.to_owned(),
            gather_ms: CHEST_GATHER_MS,
            respawn_ms: (0, 0),
            loot_table: Some(EMPTY.to_owned()),
            loot_container: true,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: None,
            animation: None,
        }]);
        let mut rows = loot_rows(VARIANT_TABLE, &[(gear::tests::POTION, "0")]);
        rows.extend(loot_rows(EMPTY, &[]));
        let crates = CrateLoot::build(
            vec![CrateVariant {
                variant_id: VARIANT.to_owned(),
                gatherable: CHEST.to_owned(),
                name: String::from_utf8(CHEST_NAME.to_vec()).expect("name"),
                table: VARIANT_TABLE.to_owned(),
            }],
            [(CHEST_GUID, VARIANT)],
            [],
        );
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                gatherables,
                loot: LootTables::build(LootSource {
                    rows,
                    bucket_items: Vec::new(),
                }),
                crates,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let who = connection(1);
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        gathering::tests::place_nodes(&mut world, 1, &[CHEST]);
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let potions = |world: &SimWorld| -> u32 {
            world
                .world
                .get::<Player>(world.by_connection[&who])
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|item| item.item_id == gear::tests::POTION)
                .map(|item| item.quantity)
                .sum()
        };
        let request = InteractionRequest {
            target: CHEST_TARGET,
            target_entity: CHEST_FACET,
            interaction: INTERACTION,
            kind: GATHER_KIND,
            gatherable: Some(nw_formats::objectstream::lowercase_crc32(CHEST)),
        };
        let pressed_at = spawn_at + TICK_MS;
        world.interact(&who, request, CHEST_NAME, pressed_at);
        tick(&mut world, pressed_at);
        let before = potions(&world);
        tick(&mut world, pressed_at + GATHER_END_MS);
        assert_eq!(
            potions(&world),
            before + 1,
            "the variant's table, not Empty"
        );
        let cancel = ClientFacetMsg::CancelInteraction {
            header: nw_messages::FacetHeader::of(0, 1),
            target: CHEST_TARGET,
            target_entity: CHEST_FACET,
            interaction: INTERACTION,
        };
        let cancelled_at = pressed_at + GATHER_END_MS + TICK_MS;
        world
            .facet_message(&who, cancel.clone(), cancelled_at)
            .expect("cancel");
        let interrupted = tick(&mut world, cancelled_at).messages;
        assert_eq!(
            messages_to(&interrupted, 1)
                .iter()
                .filter(|message| matches!(message, ServerMessage::GatheringInterrupted(_)))
                .count(),
            1,
            "retail answers the cancel after the end with 2724"
        );
        assert_eq!(potions(&world), before + 1, "the cancel keeps the loot");
        world
            .facet_message(&who, cancel, cancelled_at + TICK_MS)
            .expect("cancel again");
        let again = tick(&mut world, cancelled_at + TICK_MS).messages;
        assert!(
            !messages_to(&again, 1)
                .iter()
                .any(|message| matches!(message, ServerMessage::GatheringInterrupted(_))),
            "once"
        );
    }

    /// The beach quests' items (item id, class), recipes, rewards and gatherables.
    const KNIFE: &str = "1hSkinningKnifeT1";
    const WOOD: &str = "WoodT1";
    const PORK: &str = "PorkT1";
    const RATION: &str = "FoodHealthRecoveryT1";
    const MEAT_POUCH: &str = "QuestReward_MB_Meat_Pouch";
    const MYSTIC_FEET: &str = "MysticArchetypeFeet_Upgrade";
    const RATION_RECIPE: &str = "Procedural_HealthRecoveryT1";
    /// The objectives (retail rows of build 25810808, with their quest-chain cells).
    const SKINNING_KNIFE: &str = "12_skinningknife";
    const BOAR_FEAST: &str = "12_boarfeast";
    const BOAR_FEAST_MYSTIC: &str = "12_boarfeast_mystic";

    /// A world with the beach quests, their content, one boar (the test mob) at `CELL_M / 2`
    /// and player 1 (a mystic, so it has `Archetype_Theurgist`) next to it, spawned, who turned
    /// in `12_getoffbeach`.
    fn beach_world() -> SimWorld {
        use crate::objectives::{KillTypes, TaskBook};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        use nw_content::crafting::{Ingredient, IngredientKind, Recipe, Recipes};
        use nw_content::rewards::{Reward, Rewards};
        const ACHIEVEMENTS: [&str; 6] = [
            "S_getoffbeach_mb",
            "S_skinningknife_mb",
            "S_boarfeast_mb",
            "Archetype_Theurgist",
            "SwapActive_01_AelstromMB_01",
            "SwapActive_01_AelstromMB_03",
        ];
        let objective = |id: &str, root: &str, requirement: &str, event: &str| ObjectiveRow {
            id: id.to_owned(),
            root: root.to_owned(),
            requirement: Some(requirement.to_owned()),
            achievement: Some(if root.starts_with("12_skinning") {
                "S_skinningknife_mb".to_owned()
            } else {
                "S_boarfeast_mb".to_owned()
            }),
            turn_in: Some("01_UrdaMB_01".to_owned()),
            success_event: Some(event.to_owned()),
            ..ObjectiveRow::default()
        };
        let quests = QuestBook::build(
            [
                objective(
                    SKINNING_KNIFE,
                    "12_skinningknife_container",
                    "S_getoffbeach_mb",
                    "01_skinningknife_success",
                ),
                objective(
                    BOAR_FEAST,
                    "12_boarfeast_container",
                    "S_skinningknife_mb && !Archetype_Theurgist",
                    "01_boarfeast_success",
                ),
                ObjectiveRow {
                    reward_item: Some(gear::tests::POTION.to_owned()),
                    reward_quantity: Some(5),
                    ..objective(
                        BOAR_FEAST_MYSTIC,
                        "12_boarfeast_container",
                        "S_skinningknife_mb && Archetype_Theurgist",
                        "01_boarfeast_success_mystic",
                    )
                },
            ],
            TaskBook::new(crate::objectives::tests::beach_rows()),
        );
        let reward = |coins, experience, item: &str| Reward {
            coins,
            experience,
            item: Some((item.to_owned(), 1)),
            whisper: None,
        };
        let item = |name: &str| Ingredient {
            kind: IngredientKind::Item(name.to_owned()),
            quantity: 1,
        };
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(CELL_M / 2.0)].into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits_with(&[
                    (WOOD, "Resource+Wood"),
                    (KNIFE, "EquippableTool+Axe+SkinningKnife"),
                    (PORK, "Consumable+RawFood"),
                    (RATION, "Consumable+Food"),
                    (MEAT_POUCH, "Resource+LootContainer"),
                    (MYSTIC_FEET, "EquippableFeet+Armor+Light"),
                ]),
                achievements: AchievementIndexes::build(
                    (100..)
                        .zip(ACHIEVEMENTS)
                        .map(|(bit, id)| (id.to_owned(), bit)),
                ),
                archetype_unlocks: vec![(
                    gear::tests::BACKSTORY.to_owned(),
                    "Archetype_Theurgist".to_owned(),
                )],
                kill_types: KillTypes::build([(TEST_MOB.to_owned(), "Boar,Hostile".to_owned())]),
                quests,
                gatherables: Gatherables::build([Gatherable {
                    id: "Boar".to_owned(),
                    gather_ms: 15_000,
                    respawn_ms: (1_260_000, 1_800_000),
                    loot_table: None,
                    loot_container: false,
                    tradeskill: Some("Skinning".to_owned()),
                    tool_required: true,
                    by_hand: false,
                    game_event: None,
                    animation: None,
                }]),
                // The T1 skinning knife's gathering efficiency range (2 to 2): retail skinned
                // the boar in 7.5 s of its 15 s.
                tools: nw_content::gathering::ToolEfficiencies::build([(
                    KNIFE.to_owned(),
                    nw_content::gathering::ToolEfficiency {
                        efficiency: (2.0, 2.0),
                        gear_score: (0, 0),
                    },
                )]),
                recipes: Recipes::build(
                    [
                        Recipe {
                            id: KNIFE.to_owned(),
                            item: KNIFE.to_owned(),
                            quantity: 1,
                            ingredients: vec![item(gear::tests::FLINT), item(WOOD)],
                            stations: vec!["camp1".to_owned()],
                        },
                        Recipe {
                            id: RATION_RECIPE.to_owned(),
                            item: RATION.to_owned(),
                            quantity: 1,
                            ingredients: vec![Ingredient {
                                kind: IngredientKind::Category("FoodIngredientT1".to_owned()),
                                quantity: 1,
                            }],
                            stations: vec!["camp1".to_owned()],
                        },
                    ],
                    [(PORK.to_owned(), "Meats,FoodIngredientT1".to_owned())],
                ),
                rewards: Rewards::build([
                    (
                        "01_skinningknife_success".to_owned(),
                        reward(225, 275, MEAT_POUCH),
                    ),
                    (
                        "01_boarfeast_success_mystic".to_owned(),
                        reward(250, 350, MYSTIC_FEET),
                    ),
                ]),
                // Urda's Campfire (its retail GDE id, the beach-quests note's `GdeRef`).
                stations: vec![nw_world::stations::CraftingStation {
                    id: 0x4d80_5a8c_13e7_21ff,
                    components: nw_world::stations::StationSlice {
                        station_type: "Camp1".to_owned(),
                        name: "@ui_watcherscampfire".to_owned(),
                        ..nw_world::stations::StationSlice::default()
                    },
                    ..nw_world::stations::CraftingStation::default()
                }],
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0 + 1.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        world.heard_from(&connection(1));
        let entity = world.by_connection[&connection(1)];
        let rules = world.achievement_rules.clone();
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .flow
            .set_achievement(&rules, "S_getoffbeach_mb");
        world
    }

    #[test]
    fn the_skinning_knife_and_boar_feast_quests_run_from_talk_to_turn_in() {
        use nw_formats::objectstream::lowercase_crc32;
        use nw_messages::FacetHeader;
        /// Retail Urda's Campfire and the talk name (beach-quests note).
        const CAMPFIRE: [u8; nw_messages::wire::RAW_ID_LEN] =
            0xff21_e713_8c5a_804d_0000_0000_0000_0000_u128.to_be_bytes();
        const NPC: [u8; nw_messages::wire::RAW_ID_LEN] = [0x27; nw_messages::wire::RAW_ID_LEN];
        const KNIFE_SLOT: u32 = 35;
        const CRAFT_MS: u64 = 1_057;
        const TICK_MS: u64 = 33;
        const SKIN_MS: u64 = 7_500;
        const LETHAL: u32 = 100_000;
        let mut world = beach_world();
        let who = connection(1);
        let entity = world.by_connection[&who];
        let mut now = NOW + OWN_CARD_DELAY_MS;
        let step = |world: &mut SimWorld, now: &mut u64, ms: u64| {
            *now += ms;
            tick(world, *now).messages
        };
        let request = |target, kind, interaction| InteractionRequest {
            target,
            target_entity: 0x1234,
            interaction,
            kind,
            gatherable: (kind == nw_messages::client_input::GATHER_KIND)
                .then(|| lowercase_crc32("Boar")),
        };
        let answers = |messages: &[Outgoing]| -> Vec<(u8, u8, Vec<u8>)> {
            messages_to(messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::InteractionValidated(answer) => {
                        Some((answer.kind, answer.status, answer.name))
                    }
                    _ => None,
                })
                .collect()
        };
        let crafted = |messages: &[Outgoing]| -> Vec<(Vec<u8>, u32)> {
            messages_to(messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::CraftProgress(progress) => {
                        Some((progress.recipe, progress.quantity))
                    }
                    _ => None,
                })
                .collect()
        };
        let header = FacetHeader::of(0, 1);
        let holds = |world: &SimWorld, item: &str| -> u32 {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|stack| stack.item_id == item)
                .map(|stack| stack.quantity)
                .sum()
        };
        let has = |world: &SimWorld, achievement: &str| {
            world.world.get::<Player>(entity).is_some_and(|player| {
                player
                    .flow
                    .has_achievement(&world.achievement_rules, achievement)
            })
        };
        let wallet = |world: &SimWorld| {
            let player = world.world.get::<Player>(entity).expect("player");
            (player.coins, player.experience)
        };
        let facet = |world: &mut SimWorld, message: ClientFacetMsg, at: u64| {
            world.facet_message(&who, message, at).expect("facet");
        };
        let accept = |objective: &str| ClientFacetMsg::AcceptObjective {
            header,
            objective: lowercase_crc32(objective),
        };
        let complete = |objective: &str| ClientFacetMsg::CompleteObjective {
            header,
            objective: lowercase_crc32(objective),
        };
        let craft = |recipe: &str, items: &[&str]| ClientFacetMsg::SetCraftingDetails {
            header,
            recipe: lowercase_crc32(recipe),
            quantity: 1,
            fee: 0,
            gear_score: 0,
            perk_items: Vec::new(),
            unknown: 0,
            ingredients: items
                .iter()
                .map(|item| nw_messages::CraftIngredient {
                    kind: nw_messages::facet::INGREDIENT_ITEM,
                    quantity: 1,
                    item: lowercase_crc32(item),
                })
                .collect(),
        };

        // Aelstrom: the talk is accepted, then the quest.
        // The client repeats the request in each input; retail answers it once.
        let talk_request = request(NPC, nw_messages::client_input::TALK_KIND, 1);
        world.interact(&who, talk_request, &[], now);
        world.interact(&who, talk_request, &[], now);
        let talk = step(&mut world, &mut now, TICK_MS);
        world.interact(&who, talk_request, &[], now);
        assert_eq!(
            answers(&talk),
            [(
                nw_messages::client_input::TALK_KIND,
                1,
                b"@01_Reese".to_vec()
            )]
        );
        assert!(
            answers(&step(&mut world, &mut now, TICK_MS)).is_empty(),
            "a held talk is answered once"
        );
        facet(&mut world, accept(SKINNING_KNIFE), now);
        assert_eq!(
            world
                .quests_of_player(1)
                .first()
                .map(|quest| quest.def.id.as_str()),
            Some(SKINNING_KNIFE)
        );
        assert!(has(&world, "SwapActive_01_AelstromMB_01"), "its first task");
        let accepted = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.quest.clone()?.take_change())
            .expect("the accept state");
        assert!(
            accepted
                .active
                .is_some_and(|active| active.elements.len() == 1),
            "the journal gets the quest as active"
        );

        // Flint and wood, then the knife at Urda's Campfire.
        world.give_loot(
            1,
            vec![(gear::tests::FLINT.to_owned(), 1), (WOOD.to_owned(), 1)],
            ItemReason::GmGive,
            now,
        );
        step(&mut world, &mut now, TICK_MS);
        let station = nw_messages::client_input::CRAFTING_STATION_KIND;
        world.interact(&who, request(CAMPFIRE, station, 2), &[], now);
        world.interact(&who, request(CAMPFIRE, station, 2), &[], now);
        let opened = step(&mut world, &mut now, TICK_MS);
        assert_eq!(
            answers(&opened),
            [(station, 1, b"@ui_watcherscampfire".to_vec())]
        );
        facet(&mut world, craft(KNIFE, &[gear::tests::FLINT, WOOD]), now);
        assert_eq!(
            holds(&world, gear::tests::FLINT),
            1,
            "the request takes nothing (retail: the bag changes with the result)"
        );
        assert_eq!(holds(&world, KNIFE), 0, "not yet made");
        let made = step(&mut world, &mut now, CRAFT_MS);
        assert_eq!(
            holds(&world, gear::tests::FLINT),
            0,
            "taken with the result"
        );
        assert_eq!(
            crafted(&made),
            [(KNIFE.as_bytes().to_vec(), 1), (Vec::new(), 0)],
            "the craft, then idle"
        );
        assert_eq!(holds(&world, KNIFE), 1);
        step(&mut world, &mut now, TICK_MS);
        assert!(
            world
                .quests_of_player(1)
                .first()
                .is_some_and(|quest| quest.run.finished()),
            "the knife ends the tasks"
        );
        assert!(world.quests.contains_key(&1), "it waits for its turn-in");
        facet(&mut world, ClientFacetMsg::CancelCrafting { header }, now);

        // The turn-in at Urda: achievement, coins, experience and the meat pouch.
        facet(&mut world, complete(BOAR_FEAST), now);
        assert!(
            world.quests.contains_key(&1),
            "another quest's turn-in does nothing"
        );
        facet(&mut world, complete(SKINNING_KNIFE), now);
        assert!(!world.quests.contains_key(&1));
        assert!(has(&world, "S_skinningknife_mb"));
        assert_eq!(wallet(&world), (225, 275));
        assert_eq!(holds(&world, MEAT_POUCH), 1);

        // The boar feast: the mystic's variant only.
        facet(&mut world, accept(BOAR_FEAST), now);
        assert!(!world.quests.contains_key(&1), "not offered to a mystic");
        facet(&mut world, accept(BOAR_FEAST_MYSTIC), now);
        assert!(world.quests.contains_key(&1));
        let boar = crate::mobs::mob_entity(0);
        world.apply_hit(boar, 1, LETHAL, 0, now);
        let corpse = raw_id_of_entity(boar);
        let gather = nw_messages::client_input::GATHER_KIND;
        world.interact(&who, request(corpse, gather, 3), &[], now);
        let refused = step(&mut world, &mut now, TICK_MS);
        assert_eq!(
            answers(&refused),
            [(gather, 2, Vec::new())],
            "no knife equipped"
        );
        let knife = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref())
            .map(Gear::carried)
            .unwrap_or_default()
            .into_iter()
            .find_map(|stack| match stack.place {
                ItemPlace::Bag(bag_slot) if stack.item_id == KNIFE => Some(u32::from(bag_slot)),
                _ => None,
            })
            .expect("the knife in the bag");
        let character = world.world.get::<Player>(entity).expect("player").character;
        facet(
            &mut world,
            ClientFacetMsg::EquipItem {
                header,
                bag_slot: knife,
                equip_slot: KNIFE_SLOT,
                quantity: 1,
                instance: gear::instance_id(character, KNIFE),
                flag: 0,
            },
            now,
        );
        // The same equip again, as a retail client sent it: the knife left the bag, so the
        // equip fails and the answer names its slot (3626).
        world.take_messages();
        facet(
            &mut world,
            ClientFacetMsg::EquipItem {
                header,
                bag_slot: knife,
                equip_slot: KNIFE_SLOT,
                quantity: 1,
                instance: gear::instance_id(character, KNIFE),
                flag: 0,
            },
            now,
        );
        assert!(
            messages_to(&world.take_messages(), 1).contains(&ServerMessage::EquipItemFail(
                nw_messages::EquipItemFailMsg {
                    header,
                    equip_slot: KNIFE_SLOT,
                }
            )),
            "a failed equip is answered"
        );
        world.interact(&who, request(corpse, gather, 4), &[], now);
        let accepted = step(&mut world, &mut now, TICK_MS);
        assert_eq!(answers(&accepted), [(gather, 1, Vec::new())]);
        step(&mut world, &mut now, SKIN_MS);
        assert_eq!(holds(&world, PORK), 1, "the quest drop");
        let shown = |world: &SimWorld| world.mobs.corpses().any(|(mob, _)| mob == boar);
        assert!(shown(&world), "a skinned corpse stays a while");
        step(
            &mut world,
            &mut now,
            nw_content::corpse_times::SKINNED_CORPSE_MS,
        );
        assert!(!shown(&world), "then it goes");

        // The Light Ration at the campfire, then the turn-in at Aelstrom.
        world.interact(&who, request(CAMPFIRE, station, 5), &[], now);
        facet(&mut world, craft(RATION_RECIPE, &[PORK]), now);
        step(&mut world, &mut now, CRAFT_MS);
        assert_eq!(holds(&world, PORK), 0, "the pork is cooked");
        assert_eq!(holds(&world, RATION), 1);
        step(&mut world, &mut now, TICK_MS);
        facet(&mut world, complete(BOAR_FEAST_MYSTIC), now);
        assert!(!world.quests.contains_key(&1));
        assert!(has(&world, "S_boarfeast_mb"));
        assert_eq!(wallet(&world), (225 + 250, 275 + 350));
        assert_eq!(holds(&world, gear::tests::POTION), 5);
        assert_eq!(holds(&world, MYSTIC_FEET), 1);
        let done = world
            .world
            .get::<Player>(entity)
            .map(|player| player.done_quests.clone())
            .unwrap_or_default();
        assert_eq!(done, [SKINNING_KNIFE, BOAR_FEAST_MYSTIC]);
    }

    #[test]
    fn the_wreck_steps_run_from_the_accept_to_the_turn_in() {
        use crate::objectives::TaskBook;
        use crate::objectives::tests::{
            MANIFEST_LORE, NODULE_EVENT, TREASURE, TREASURE_GATHERABLE, WHISPER_EVENT, WRECK_POI,
            WRECK_ROOT, wreck_rows,
        };
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        use nw_content::poi_tags::PoiTags;
        use nw_content::rewards::{Reward, Rewards};
        use nw_formats::objectstream::lowercase_crc32;
        use nw_messages::FacetHeader;
        use nw_messages::client_input::GATHER_KIND;
        use nw_world::records::GatherablePoint;
        const QUEST: &str = "12_pillageship";
        const WRECK_TERRITORY: u16 = 30_129;
        const WHISPER: &str = "01_IsabellasFirstWhisper_Isabella_01";
        const NODULE: &str = "MSQ_Grace_CorruptedNodule_1";
        const NODULE_LOOT: &str = "IO_MSQ_Grace_CorruptedNodule_1";
        /// Retail nodule A: its capital and GDE id (newchar 2026-09-18).
        const NODULE_CAPITAL: &str = "64f2702e-9c3b-a5a5-1dae-1b0d80c5666b";
        const NODULE_ID: u64 = 0x795c_6b23_1cfe_c3cb;
        /// Its variant, whose tag is its tracker entry's, and its slice's `m_aoiRadius`
        /// (`io_custom_msq_corruptednodule_a`: instanced, `m_instancedLootType` 4, 100 m).
        const NODULE_VARIANT: &str = "MSQ_Grace_CorruptedNodule_1";
        const NODULE_AOI_RADIUS_M: f32 = 100.0;
        const MANIFEST: &[u8] = b"@00_Aeternum_Title_31_01";
        const TREASURE_GATHER_MS: u64 = 1_000;
        const NODULE_RESPAWN_MS: u64 = 33_000;
        const TICK_MS: u64 = 33;
        const SWING_GAP_MS: u64 = 800;
        const X: f32 = CELL_M / 2.0 + 1.0;
        const BLUNDERBUSS: &str = "BlunderbussT2";
        const BLUNDERBUSS_STANCE: &str = "2H_Ranged,Blunderbuss";
        /// The input counters of the two swings.
        const FIRST_PRESS: u16 = 10;
        const SECOND_PRESS: u16 = 20;
        let gatherable = |id: &str, event: &str, gather_ms, respawn_ms| Gatherable {
            id: id.to_owned(),
            gather_ms,
            respawn_ms: (respawn_ms, respawn_ms),
            loot_table: None,
            loot_container: false,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: Some(event.to_owned()),
            animation: None,
        };
        let gatherables = Gatherables::build([
            gatherable(
                TREASURE_GATHERABLE,
                "MSQ_Treasure_A_interact",
                TREASURE_GATHER_MS,
                0,
            ),
            Gatherable {
                loot_table: Some(NODULE_LOOT.to_owned()),
                ..gatherable(NODULE, NODULE_EVENT, 0, NODULE_RESPAWN_MS)
            },
        ]);
        // The nodule stands where the player stands.
        let nodule = GatherablePoint {
            gatherable_id: lowercase_crc32(NODULE),
            position: [X, 10.0, 50.0],
            ..GatherablePoint::default()
        };
        let capital = nw_world::records::Capital {
            id: NODULE_CAPITAL.to_owned(),
            position: nodule.position,
            variant_name: Some(NODULE_VARIANT.to_owned()),
            ..nw_world::records::Capital::default()
        };
        let interact_tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::from([(
                NODULE_VARIANT.to_lowercase(),
                nw_content::interact_tags::VariantTag {
                    tag: NODULE_LOOT.to_owned(),
                    only_on_quest: true,
                },
            )]),
            [(NODULE_CAPITAL, Some(NODULE_VARIANT), &[][..])],
            [],
        );
        let instanced_gathers = nw_content::gathering::InstancedGathers::build(
            [(
                NODULE_CAPITAL,
                nw_content::gathering::InstancedObject {
                    loot_type: nw_messages::LOOT_QUEST_OBJECT,
                    aoi_radius_m: Some(NODULE_AOI_RADIUS_M),
                },
            )],
            [],
        );
        let quest_objects = QuestObjects::build(
            &[nodule],
            &gatherables,
            &nw_content::gathering::DetectionSpheres::default(),
            &crate::objectives::counted_game_events(&wreck_rows()),
            &[capital],
        );
        // The kit sword shoots as the retail blunderbuss: its stance's hit scan reaches 14 m.
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            BLUNDERBUSS.to_owned(),
            nw_content::combat::WeaponRow {
                spread_shot: true,
                stance: nw_content::player_attacks::stance_key(BLUNDERBUSS_STANCE),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), BLUNDERBUSS.to_owned()));
        let shooting = nw_content::combat::CombatData::build(
            source,
            &nw_content::combat::CombatRows::default(),
        )
        .expect("data")
        .with_player_attacks(crate::combat::test_support::test_player_attacks());
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            crate::config::tests::committed().combat_settings(
                Arc::new(shooting),
                Arc::from([]),
                crate::combat::tests::test_mob_ai(),
            ),
            Arc::new(PlayerContent {
                kits: gear::tests::kits_with(&[(TREASURE, "Resource")]),
                achievements: AchievementIndexes::build([(MANIFEST_LORE.to_owned(), 100)]),
                quests: QuestBook::build(
                    [ObjectiveRow {
                        id: QUEST.to_owned(),
                        root: WRECK_ROOT.to_owned(),
                        turn_in: Some("01_GraceMB_02".to_owned()),
                        ..ObjectiveRow::default()
                    }],
                    TaskBook::new(wreck_rows()),
                ),
                gatherables,
                rewards: Rewards::build([(
                    WHISPER_EVENT.to_owned(),
                    Reward {
                        whisper: Some(WHISPER.to_owned()),
                        ..Reward::default()
                    },
                )]),
                poi_tags: PoiTags::build([(u32::from(WRECK_TERRITORY), WRECK_POI.to_owned())]),
                quest_objects,
                interact_tags,
                instanced_gathers,
                ..PlayerContent::default()
            }),
        );
        // The reset clock that the nodule's lock needs.
        let mut content = (*world.content).clone();
        gathering::tests::with_resets(&mut content);
        world.content = Arc::new(content);
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, X, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let who = connection(1);
        let entity = world.by_connection[&who];
        let mut now = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, now);
        world.heard_from(&who);
        world.start_quest(1, QUEST, now).expect("accepted");
        let mut step = |world: &mut SimWorld, ms: u64| {
            now += ms;
            (tick(world, now).messages, now)
        };
        let header = FacetHeader::of(0, 1);
        let territory = |entered| {
            let (area, area_entity, extra, territory) = ([0; 16], 0, 0, WRECK_TERRITORY);
            if entered {
                ClientFacetMsg::TerritoryEntered {
                    header,
                    area,
                    area_entity,
                    extra,
                    territory,
                    unknown: 0,
                }
            } else {
                ClientFacetMsg::TerritoryExited {
                    header,
                    area,
                    area_entity,
                    extra,
                    territory,
                }
            }
        };
        let done = |world: &SimWorld, task: &str| {
            world
                .quests_of_player(1)
                .first()
                .is_some_and(|quest| quest.run.is_done(task))
        };
        let holds = |world: &SimWorld, item: &str| -> u32 {
            world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|stack| stack.item_id == item)
                .map(|stack| stack.quantity)
                .sum()
        };
        let request = |kind, interaction, gatherable| InteractionRequest {
            target: [0x31; nw_messages::wire::RAW_ID_LEN],
            target_entity: 0x1234,
            interaction,
            kind,
            gatherable,
        };

        let (_, at) = step(&mut world, TICK_MS);
        assert!(!done(&world, "GoToWreck"), "not at the wreck yet");
        world
            .facet_message(&who, territory(true), at)
            .expect("facet");
        let (_, at) = step(&mut world, TICK_MS);
        assert!(done(&world, "GoToWreck"), "the client says it is in");

        // The manifest: the read is accepted with its title, and its lore fires the whisper. Its
        // lore point lies at the player.
        let reader_at = world
            .player_by_number(1)
            .and_then(|entity| world.world.get::<Body>(entity))
            .map(|body| body.motion.position())
            .expect("reader");
        let manifest = crate::player_content::LoreNote::of(
            "00_Aeternum_31_01",
            &String::from_utf8_lossy(MANIFEST),
            Some(MANIFEST_LORE),
        );
        world.content = Arc::new(PlayerContent {
            lore_points: crate::placed_points::PlacedPoints::of([(manifest.id, reader_at)]),
            lore_notes: crate::player_content::LoreNotes::build([manifest]),
            ..(*world.content).clone()
        });
        world.interact(&who, request(LORE_KIND, 1, None), MANIFEST, at);
        let (read, at) = step(&mut world, TICK_MS);
        let read = messages_to(&read, 1);
        assert!(
            read.iter().any(|message| matches!(message,
                ServerMessage::InteractionValidated(answer)
                    if answer.kind == LORE_KIND && answer.status == 1 && answer.name == MANIFEST)),
            "{read:?}"
        );
        assert!(done(&world, "ShipsManifest"));
        assert!(
            read.iter().any(|message| matches!(message,
                ServerMessage::StartWhisper(start) if start.whisper == lowercase_crc32(WHISPER))),
            "the whisper plays: {read:?}"
        );

        // Two swings break the nodule; a shot breaks it again once it is back. The client
        // repeats the first press in its next input: it does not count again.
        let here = InputPosition::from_metres(X, 10.0, 50.0).expect("finite");
        let press = |counter| nw_messages::ClientInputMsg::attack(here, counter).records;
        world.swing_at_quest_objects(&who, &press(FIRST_PRESS), at);
        world.swing_at_quest_objects(&who, &press(FIRST_PRESS), at + TICK_MS);
        assert!(
            world.quests_of_player(1)[0]
                .run
                .counts_game_event(NODULE_EVENT)
        );
        assert!(!done(&world, "Nodules"), "one swing so far");
        let (hit, at) = step(&mut world, SWING_GAP_MS);
        let hit = messages_to(&hit, 1);
        assert!(
            hit.iter().any(|message| matches!(message,
                ServerMessage::DamageDealt(dealt) if dealt.u64_c == NODULE_ID)),
            "the swing's 2071 names the nodule: {hit:?}"
        );
        assert!(
            hit.iter().any(|message| matches!(message,
            ServerMessage::GatheringInterrupted(ended) if ended.header
                == FacetHeader {
                    target: 0x21a8_8912_921f_9348,
                    entity: NODULE_ID,
                })),
            "the retail 2724 of nodule A: {hit:?}"
        );
        world.swing_at_quest_objects(&who, &press(SECOND_PRESS), at);
        let tracked = world
            .world
            .get::<Player>(entity)
            .map(|player| player.loot.opened_kind(&crafting::gde_ref_of(NODULE_ID)))
            .expect("player");
        assert_eq!(
            tracked,
            Some((nw_messages::LOOT_QUEST_OBJECT, lowercase_crc32(NODULE_LOOT))),
            "the break lists it in the loot tracker"
        );
        let names_the_nodule = world
            .world
            .get::<Player>(entity)
            .expect("player")
            .extra_members
            .iter()
            .any(|member| {
                matches!(&member.state, MemberState::Gathering(state)
                    if state.gatherable == Some(NODULE_ID) && state.status.is_none())
            });
        assert!(
            names_the_nodule,
            "retail 12-5: the break's gather state names the nodule"
        );
        let (_, at) = step(&mut world, SWING_GAP_MS);
        world.shoot_at_quest_objects(&who, at);
        assert!(!done(&world, "Nodules"), "broken until it grows back");
        let (_, at) = step(&mut world, NODULE_RESPAWN_MS);
        world.shoot_at_quest_objects(&who, at);
        assert!(done(&world, "Nodules"));

        // The treasure: a gather of its quest object drops it.
        gathering::tests::place_nodes(&mut world, 1, &[TREASURE_GATHERABLE]);
        let crc = Some(lowercase_crc32(TREASURE_GATHERABLE));
        world.interact(&who, request(GATHER_KIND, 2, crc), &[], at);
        step(&mut world, TICK_MS);
        step(&mut world, TREASURE_GATHER_MS + TICK_MS);
        assert_eq!(holds(&world, TREASURE), 1);
        assert!(done(&world, "Treasure"));

        let (_, at) = step(&mut world, TICK_MS);
        assert!(done(&world, "LeaveTrigger"), "far from the area");
        assert!(
            !world.quests_of_player(1)[0].run.finished(),
            "still at the wreck"
        );
        world
            .facet_message(&who, territory(false), at)
            .expect("facet");
        let (_, at) = step(&mut world, TICK_MS);
        assert!(world.quests_of_player(1)[0].run.finished());

        // The turn-in takes the treasure back; the schedule is refreshed only by a level up.
        let level = |world: &SimWorld| {
            let experience = world.world.get::<Player>(entity).expect("player").experience;
            world.content.progression.level_of(experience)
        };
        let before = level(&world);
        let complete = ClientFacetMsg::CompleteObjective {
            header,
            objective: lowercase_crc32(QUEST),
        };
        world.facet_message(&who, complete, at).expect("facet");
        let (turned_in, _) = step(&mut world, TICK_MS);
        assert!(!world.quests.contains_key(&1));
        assert_eq!(holds(&world, TREASURE), 0, "given back");
        assert_eq!(
            messages_to(&turned_in, 1)
                .iter()
                .any(|message| matches!(message, ServerMessage::GameModeSchedulerRefreshed(_))),
            level(&world) != before
        );
    }

    #[test]
    fn the_coins_go_out_with_the_card_and_after_a_change() {
        let mut world = beach_world();
        let entity = world.by_connection[&connection(1)];
        let coins_sent = |world: &mut SimWorld, now: u64| -> Vec<u64> {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| groups_in(world, &connection(1), &bundle))
                .unwrap_or_default()
                .into_iter()
                .filter(|(number, _)| *number == 1)
                .flat_map(|(_, update)| update.members)
                .filter_map(|member| match member.state {
                    MemberState::Currency(state) => state.coins,
                    _ => None,
                })
                .collect()
        };
        let later = NOW + 2 * OWN_CARD_DELAY_MS;
        assert!(
            coins_sent(&mut world, later).is_empty(),
            "no change, no coins"
        );
        if let Some(mut player) = world.world.get_mut::<Player>(entity) {
            player.coins = 375;
            player.coins_changed = true;
        }
        assert_eq!(coins_sent(&mut world, later + 33), [375]);
        let player = world.world.get::<Player>(entity).expect("player");
        let body = world.world.get::<Body>(entity).expect("body");
        let vitals = world.world.get::<Vitals>(entity).expect("vitals");
        let offer = handoff_offer(player, body, vitals, later, None, PlayerQuests::default());
        assert_eq!(offer.progression.coins, 375, "a handoff carries them");
    }

    #[test]
    fn the_ship_fight_shows_its_sailors_to_their_player_and_brings_two_more() {
        let prefab = format!(
            r#"[{{"vitals_id":{},"vitals_name":null,"asset":"{SAILOR_ASSET_HEX}","sub_id":2,
                "alc_component":5,"vitals_component":9,"first_members":[],"death_members":[],
                "seen":1}}]"#,
            encounter::tests::sailor_vitals()
        );
        let prefabs = nw_content::mob_prefabs::MobPrefabs::parse(&prefab).expect("table");
        let (mob_looks, _) = crate::player_content::MobLooks::of(&prefabs);
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("tut-1"),
            encounter::tests::sailor_combat(),
            Arc::new(PlayerContent {
                mob_looks,
                kill_types: encounter::tests::kill_types(),
                tutorial_quest: Some(encounter::tests::tree()),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let asset = world
            .content
            .mob_looks
            .look(encounter::tests::sailor_vitals(), None)
            .expect("sailor look")
            .asset;
        let sailor_cards =
            |outgoing: &[Outgoing], who: &ConnectionRef| cards_of(outgoing, who, asset);
        let (owner, other) = (connection(1), connection(2));
        for number in [1, 2] {
            let mut admit = admit_at(number, TUTORIAL_START.x, true);
            admit.position = Point::from(nw_sim_core::TUTORIAL_START);
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        }
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&owner);
        world.heard_from(&other);
        let output = tick(&mut world, spawn_at + 33);
        assert!(
            sailor_cards(&output.messages, &owner).is_empty(),
            "the first sailor comes later, as on retail"
        );
        let card_at = NOW + encounter::FIRST_SAILOR_DELAY_MS;
        let output = tick(&mut world, card_at + 33);
        let first = sailor_cards(&output.messages, &owner);
        assert_eq!(first.len(), 1, "the owner sees its waiting sailor");
        assert!(
            sailor_cards(&output.messages, &other)
                .iter()
                .all(|sailor| !first.contains(sailor)),
            "another player does not see it"
        );
        let mut again = 0;
        for step in 2..=CARD_REFRESH_BUNDLES + 1 {
            let output = tick(&mut world, card_at + 33 * step);
            again += sailor_cards(&output.messages, &owner)
                .iter()
                .filter(|sailor| **sailor == first[0])
                .count();
        }
        assert_eq!(again, 0, "a mob with a prefab gets its card once");
        let card_at = card_at + 33 * CARD_REFRESH_BUNDLES;
        let header = nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1);
        world
            .facet_message(
                &owner,
                ClientFacetMsg::QteCompleted {
                    header,
                    sequence: 0,
                },
                card_at,
            )
            .expect("lesson done");
        let sailor = world.mobs.get_mut(first[0]).expect("sailor");
        let max = sailor.health.max();
        sailor.health.take(max);
        let mut seen = Vec::new();
        let last_step = 5 + encounter::LAST_SAILOR_DELAY_MS / 33;
        for step in 2..last_step {
            let output = tick(&mut world, card_at + 33 * step);
            seen.extend(sailor_cards(&output.messages, &owner));
        }
        seen.retain(|sailor| *sailor != first[0]);
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 2, "two more sailors come to their owner");
    }

    /// Undying (T060): the tutorial's exit goes to the beach of the layer the director gave the
    /// player at its join; a layer the tutorial sim has no table of gives its own layer's.
    #[test]
    fn the_tutorial_exit_goes_to_the_players_layer() {
        let mut tutorial = tutorial_world();
        let mut first = table(&["sim-a", "sim-b"]);
        first.sims.extend([slot("l2-sim-a"), slot("l2-sim-b")]);
        let mut second = table(&["l2-sim-a", "l2-sim-b"]);
        second.layer = 2;
        second.sims.extend([slot("sim-a"), slot("sim-b")]);
        tutorial.set_table(&first).expect("table");
        tutorial.set_table(&second).expect("other layer");
        for (number, layer, target) in [(1, 1, "sim-b"), (2, 2, "l2-sim-b"), (3, 3, "sim-b")] {
            let at_exit = nw_bus::Admit {
                position: Point::from(TUTORIAL_EXIT),
                layer,
                ..admit_at(number, TUTORIAL_EXIT.x, true)
            };
            let admitted = NOW + number * 1_000;
            tutorial.admit(&at_exit, admitted, SERVER_TIME).expect("admit");
            let card_at = admitted + OWN_CARD_DELAY_MS;
            assert!(tick(&mut tutorial, card_at).handoffs.is_empty());
            tutorial.heard_from(&connection(number));
            let handoffs = tick(&mut tutorial, card_at + 33).handoffs;
            assert_eq!(handoffs.len(), 1, "layer {layer}");
            assert_eq!(handoffs[0].target, slot(target), "layer {layer}");
            assert_eq!(handoffs[0].offer.entity, number);
        }
    }

    #[test]
    fn the_tutorial_exit_moves_a_spawned_player_into_the_open_world() {
        let mut tutorial = tutorial_world();
        assert!(
            tutorial
                .set_table(&table(&["sim-a", "sim-b"]))
                .expect("table")
                .is_empty(),
            "a tutorial sim keeps its players whatever the open-world table says"
        );
        /// The tracker version the tutorial left (live run 12: 0x26).
        const TUTORIAL_TRACKER_VERSION: u64 = 0x26;
        let mut at_exit = admit_at(1, TUTORIAL_EXIT.x, true);
        at_exit.position = Point::from(TUTORIAL_EXIT);
        at_exit.quests = PlayerQuests {
            tracker_version: TUTORIAL_TRACKER_VERSION,
            ..PlayerQuests::default()
        };
        tutorial.admit(&at_exit, NOW, SERVER_TIME).expect("admit");
        let card_at = NOW + OWN_CARD_DELAY_MS;
        assert!(
            tick(&mut tutorial, card_at).handoffs.is_empty(),
            "a player whose client has not spawned stays"
        );
        tutorial.heard_from(&connection(1));
        let handoffs = tick(&mut tutorial, card_at + 33).handoffs;
        assert_eq!(handoffs.len(), 1);
        let start = &handoffs[0];
        assert_eq!(start.target, slot("sim-b"), "the owner of the beach start");
        let offer = &start.offer;
        assert!(offer.enter_level);
        assert_eq!(
            offer.position,
            Point::from(StartBeach::MonarchsBluffs.start())
        );
        assert_eq!(offer.client_context, LOGIN_CLIENT_CONTEXT);
        assert!(offer.slots.is_empty());
        assert_eq!(
            offer.quests.tracker_version, TUTORIAL_TRACKER_VERSION,
            "the beach lists go above the tutorial's"
        );

        let mut open = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        open.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let change = open
            .take(offer, card_at, SERVER_TIME)
            .expect("take")
            .expect("level change messages");
        assert_eq!(
            open.positions()[0].moved_at_ms,
            card_at,
            "the player arrives now: newer than the tutorial's save of its admission at {NOW}"
        );
        let level = level_info_in(&change);
        assert_eq!(level.level, OPEN_WORLD_LEVEL);
        assert_eq!(level.client_context, LOGIN_CLIENT_CONTEXT + 1);
        let messages = tick(&mut open, card_at + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("the new spawn card");
        assert_eq!(
            bundle.byte_3,
            LOGIN_CLIENT_CONTEXT + 1,
            "bundles carry the new context"
        );
        assert_eq!(
            bundle.leading,
            Some(FIRST_LOGIN_BUNDLE_SEQUENCE),
            "a new level starts the bundle sequence as a login does"
        );
        assert!(
            SlotRead::of(&bundle)
                .expect("read")
                .updates
                .iter()
                .any(|update| update.is_local_player() && update.card.is_some()),
            "the player spawns again in the new level"
        );
    }

    /// Retail has two start beaches (newchar capture of 2026-09-18: `06_getoffbeach` at the
    /// Windsward beach). The exit hands a player to the beach the config names, with no beach
    /// named the players go to both, and the open world starts the quest of the beach a player
    /// arrives on.
    #[test]
    fn the_tutorial_exit_puts_a_player_on_a_start_beach_with_its_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        const PLAYERS: u64 = 16;
        const ITEM: &str = "NeverHeld";
        let exits = |beach: Option<StartBeach>| {
            let mut tutorial_settings = settings(MANY, PLAYERS as u32);
            tutorial_settings.level = TUTORIAL_LEVEL;
            tutorial_settings.start_beach = beach;
            let mut tutorial = world_of("tut-1", tutorial_settings);
            tutorial
                .set_table(&table(&["sim-a", "sim-b"]))
                .expect("table");
            for number in 1..=PLAYERS {
                let mut at_exit = admit_at(number, TUTORIAL_EXIT.x, true);
                at_exit.position = Point::from(TUTORIAL_EXIT);
                tutorial.admit(&at_exit, NOW, SERVER_TIME).expect("admit");
            }
            let card_at = NOW + OWN_CARD_DELAY_MS;
            tick(&mut tutorial, card_at);
            for number in 1..=PLAYERS {
                tutorial.heard_from(&connection(number));
            }
            tick(&mut tutorial, card_at + 33).handoffs
        };
        let windsward = Point::from(StartBeach::Windsward.start());
        let named = exits(Some(StartBeach::Windsward));
        assert_eq!(named.len(), PLAYERS as usize);
        for start in &named {
            assert_eq!(start.offer.position, windsward);
            assert_eq!(
                Some(&start.target),
                owner_in(&table(&["sim-a", "sim-b"]), StartBeach::Windsward.start()).as_ref(),
                "the owner of the Windsward start"
            );
        }
        let random = exits(None);
        assert_eq!(random.len(), PLAYERS as usize);
        for beach in StartBeach::ALL {
            assert!(
                random
                    .iter()
                    .any(|start| start.offer.position == Point::from(beach.start())),
                "{beach:?}"
            );
        }

        let quest = |beach: StartBeach, root: &str| ObjectiveRow {
            id: beach.objective().to_owned(),
            root: root.to_owned(),
            ..ObjectiveRow::default()
        };
        let task = |id: &str| TaskRow {
            task_id: id.to_owned(),
            kind: "TaskHaveItems".to_owned(),
            item_name: Some(ITEM.to_owned()),
            target_qty: Some(1),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [
                quest(StartBeach::MonarchsBluffs, "mb_root"),
                quest(StartBeach::Windsward, "ww_root"),
            ],
            TaskBook::new(vec![task("mb_root"), task("ww_root")]),
        );
        let mut open = SimWorld::new(
            settings(MANY, PLAYERS as u32),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            named[0].target.clone(),
            test_combat(),
            Arc::new(PlayerContent {
                quests,
                ..PlayerContent::default()
            }),
        );
        open.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let offer = &named[0].offer;
        open.take(offer, NOW + OWN_CARD_DELAY_MS, SERVER_TIME)
            .expect("take");
        let running: Vec<&str> = open
            .quests_of_player(offer.entity)
            .iter()
            .map(|quest| quest.def.id.as_str())
            .collect();
        assert_eq!(running, [StartBeach::Windsward.objective()]);
    }

    /// Undying (intro1): a new character that skipped the tutorial arrives on the beach as a
    /// finished tutorial leaves it; a character that saved items does not.
    #[test]
    fn a_fresh_character_starts_on_the_beach_with_the_tutorials_kit() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use gear::tests::{BACKSTORY, POTION, STAFF, SWORD, kits};
        let beach = StartBeach::MonarchsBluffs;
        let quests = QuestBook::build(
            [ObjectiveRow {
                id: beach.objective().to_owned(),
                root: "mb_root".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![TaskRow {
                task_id: "mb_root".to_owned(),
                kind: "TaskHaveItems".to_owned(),
                item_name: Some("NeverHeld".to_owned()),
                target_qty: Some(1),
                ..TaskRow::default()
            }]),
        );
        let mut world = world();
        world.settings.skip_kit = true;
        world.content = Arc::new(PlayerContent {
            quests,
            kits: kits(),
            ..PlayerContent::default()
        });
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut fresh = admit_at(1, CELL_M / 2.0, true);
        fresh.backstory = Some(BACKSTORY.to_owned());
        fresh.position = Point::from(beach.start());
        world.admit(&fresh, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(1).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        let gear = player.gear.as_ref().expect("gear");
        assert_eq!(gear.worn_item(nw_messages::paperdoll::slot::MAIN_HAND_OPTION_1), Some(STAFF), "the class weapon worn");
        assert_eq!(gear.worn_item(QUICK_SLOT_1), Some(POTION), "the potions");
        assert_eq!(gear.bag_count(SWORD), 0);
        assert!(!gear.worn_items().iter().any(|(_, id)| id == SWORD), "no tutorial sword");
        assert!(player.done_quests.iter().any(|done| done == TUTORIAL_OBJECTIVE));
        let running: Vec<&str> = world
            .quests_of_player(1)
            .iter()
            .map(|quest| quest.def.id.as_str())
            .collect();
        assert_eq!(running, [beach.objective()]);

        let mut saved = admit_at(2, CELL_M / 2.0, true);
        saved.backstory = Some(BACKSTORY.to_owned());
        saved.position = Point::from(beach.start());
        saved.progression.experience = 10;
        world.admit(&saved, NOW, SERVER_TIME).expect("admit");
        assert!(world.quests_of_player(2).is_empty(), "an old character starts nothing");
    }

    #[test]
    fn a_client_message_after_the_card_ends_the_hold() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let own_updates = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .iter()
                .filter(|update| update.is_local_player())
                .count()
        };
        world.heard_from(&connection(1));
        let card_at = NOW + OWN_CARD_DELAY_MS;
        assert_eq!(own_updates(&mut world, card_at), 1, "the card");
        assert_eq!(
            own_updates(&mut world, card_at + 33),
            0,
            "a message before the card does not end the hold"
        );
        world.heard_from(&connection(1));
        for step in 2..=4 {
            assert_eq!(
                own_updates(&mut world, card_at + 33 * step),
                1,
                "the position every tick once the client spawned"
            );
        }
    }

    #[test]
    fn a_move_before_the_spawn_keeps_the_hold_and_the_card_goes_again() {
        // Live 2026-09-22 (the beach switch): the client sent movement on the new
        // connection before the level had loaded; the move ended the hold, the mob cards
        // reached a client with no level context, and the first bundle it read after the
        // load failed. A move is not the spawn: the card bundle goes again until the
        // time sync request, and no other entity goes before it.
        let mut world = world_with_spawns(vec![test_spawn(CELL_M / 2.0 + 5.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let who = connection(1);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let first = tick(&mut world, card_at);
        let card_bundle = bundle_of(&first.messages, &who).expect("the card bundle");
        assert!(
            first
                .messages
                .iter()
                .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
                .all(|out| out.reliable),
            "the card bundle goes reliably"
        );
        let entity = world.by_connection[&who];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let point = nw_messages::ClientInputMsg::position(
            InputPosition::from_metres(at.x, at.y, at.z).expect("finite"),
        );
        let _ = world.move_from_input(&who, &point.records, card_at + 33);
        let held = tick(&mut world, card_at + 33);
        assert_eq!(held.bundle_members, 0, "a move does not end the hold");
        let resent = tick(&mut world, card_at + OWN_CARD_RESEND_MS);
        assert_eq!(
            bundle_of(&resent.messages, &who).expect("the card again"),
            card_bundle,
            "the same card bundle goes out again"
        );
        world.heard_from(&who);
        let just_spawned = tick(&mut world, card_at + OWN_CARD_RESEND_MS + 33);
        let carded_at_spawn = just_spawned
            .messages
            .iter()
            .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| SlotRead::of(&bundle_in(bytes)).expect("read").updates)
            .any(|update| !update.is_local_player() && update.card.is_some());
        assert!(
            !carded_at_spawn,
            "other entities wait after the time sync (live 2026-09-24: \
             statics 33 ms after InGame failed StateReplication 6077; \
             20 first-cards failed 4585)"
        );
        let streamed = tick(
            &mut world,
            card_at + OWN_CARD_RESEND_MS + 33 + OTHER_ENTITY_SETTLE_MS,
        );
        let carded = streamed
            .messages
            .iter()
            .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| SlotRead::of(&bundle_in(bytes)).expect("read").updates)
            .any(|update| !update.is_local_player() && update.card.is_some());
        assert!(carded, "the mob card goes after the settle");
    }

    #[test]
    fn the_own_card_names_the_login_character() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let admit = admit_at(1, CELL_M / 2.0, true);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let character_id = own.members.iter().find_map(|member| match &member.state {
            MemberState::PlayerComponent(state) => state.character_id,
            _ => None,
        });
        assert_eq!(
            character_id,
            Some(*admit.character.as_bytes()),
            "the client sees its local player only when characterId is its login character"
        );
    }

    #[test]
    fn the_own_card_carries_the_saved_faction() {
        use crate::trading_post::{Settlement, Settlements};
        use nw_messages::faction_state::FACTION_TYPE_INDEX;
        const SYNDICATE: u8 = 1;
        const TOWN_ID: u64 = 1;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        // A login in a town: its first sanctuary check goes with the card.
        Arc::make_mut(&mut world.content).settlements = Settlements::of(vec![Settlement {
            id: TOWN_ID,
            x: admit.position.x,
            y: admit.position.y,
        }]);
        admit.progression.faction.faction = SYNDICATE;
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let faction = own.members.iter().find_map(|member| match &member.state {
            MemberState::Recorded { class, body } if *class == FACTION_TYPE_INDEX => {
                Some(body.clone())
            }
            _ => None,
        });
        assert_eq!(
            faction,
            Some(vec![
                0x06, 0x41, 0x00, 0x00, 0x0f, SYNDICATE, 0x00, 0x01, 0x00
            ]),
            "retail's login body (general-other-01) with the sanctuary: the client takes the \
             faction from the card, and no change takes the card's place"
        );
    }

    #[test]
    fn a_barber_change_goes_with_the_next_own_bundle() {
        use nw_messages::appearance::{AppearanceChangeRequest, LOOK_CHANGED};
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.look = Some(SAVED_LOOK);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(1).expect("player");
        // A player at the barber has spawned: only then do the own changes go each tick.
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let mut changed = SAVED_LOOK;
        changed[2] += 1;
        world.barber_change(
            entity,
            &AppearanceChangeRequest {
                header: nw_messages::FacetHeader {
                    target: 0,
                    entity: 0,
                },
                look: PlayerLook::of_choices(changed),
            },
        );
        let grants = world.take_store_grants();
        let [grant] = &grants[..] else {
            panic!("one token use");
        };
        let held = nw_db::AccountConsumable {
            entitlement: grant.entitlement.clone(),
            amount: 0,
            purchases: 1,
            updated_at_ms: 0,
        };
        assert!(world.store_answered(grant, store_purchase::GrantAnswer::Barber(Ok(Some(held)))));
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 33).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let change = PlayerAppearanceState::change(
            &PlayerLook::of_choices(SAVED_LOOK),
            &PlayerLook::of_choices(changed),
            LOOK_CHANGED,
        );
        assert!(
            own.members
                .iter()
                .any(|member| member.state == MemberState::Appearance(change)),
            "the skin tone, the icon and the flag: {:?}",
            own.members
        );
    }

    #[test]
    fn the_own_client_gets_what_its_account_holds_with_the_card_and_after_a_purchase() {
        use nw_content::store::EntitlementIndexes;
        use nw_formats::objectstream::lowercase_crc32;
        use nw_protocol::store_api::{STORE_CURRENCY, StoreEntitlement, StoreMount, StoreTable};

        const EXPANSION: &str = "Ent_Xpack_RiseOfTheAngryEarth_Owner";
        const BEAR: &str = "Ent_Mount_MTX_7_bear_Ronin";
        const WOLF: &str = "Ent_Mount_MTX_1_wolf";
        const TOKEN: &str = "Ent_Barbershop_Token";
        /// The `EntitlementIndex` of each in build 25810808.
        const EXPANSION_BIT: u32 = 1_484;
        const BEAR_BIT: u32 = 2_256;
        const WOLF_BIT: u32 = 1_500;
        const MARKS: i64 = 100_000;
        const PRICE: u32 = 20_000;
        const TOKENS: i64 = 2;
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let content = Arc::make_mut(&mut world.content);
        content.entitlement_indexes = EntitlementIndexes::build([
            (EXPANSION, EXPANSION_BIT),
            (BEAR, BEAR_BIT),
            (WOLF, WOLF_BIT),
        ]);
        content.store = StoreTable {
            mounts: vec![StoreMount {
                unlock: StoreEntitlement {
                    entitlement: BEAR.to_owned(),
                    name: "Ronin Bear Mount".to_owned(),
                },
                mount: "Mount_MTX_7_bear_Ronin".to_owned(),
                product: "Mount_Bear_MTX7_Ronin".to_owned(),
            }],
            tokens: Vec::new(),
            held_by_all: vec![StoreEntitlement {
                entitlement: EXPANSION.to_owned(),
                name: "Rise of the Angry Earth".to_owned(),
            }],
            cosmetics: Vec::new(),
            locked: Vec::new(),
            offers: Vec::new(),
            unlisted: Vec::new(),
        };
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.entitlements = vec![WOLF.to_owned()];
        admit.balances = nw_bus::AccountBalances {
            marks: MARKS,
            consumables: BTreeMap::from([(TOKEN.to_owned(), TOKENS)]),
        };
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(1).expect("player");
        let held = |world: &mut SimWorld, now: u64| {
            let messages = tick(world, now).messages;
            bundle_of(&messages, &connection(1))
                .map(|bundle| SlotRead::of(&bundle).expect("read").updates)
                .unwrap_or_default()
                .into_iter()
                .filter(SlotUpdate::is_local_player)
                .flat_map(|update| update.members)
                .find_map(|member| match member.state {
                    MemberState::Entitlements(state) if state.received.is_some() => Some(state),
                    _ => None,
                })
        };
        tick(&mut world, NOW);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        let first = held(&mut world, card_at).expect("the state goes with the own card");
        assert_eq!(first.received, Some(true));
        assert!(
            first.owns(EXPANSION_BIT),
            "every account holds the expansion"
        );
        assert!(first.owns(WOLF_BIT), "a mount the account got before");
        assert!(!first.owns(BEAR_BIT));
        assert_eq!(
            first.balance_of(lowercase_crc32(STORE_CURRENCY)),
            Some(100_000)
        );
        assert_eq!(first.balance_of(lowercase_crc32(TOKEN)), Some(2));
        assert_eq!(
            first.balance_of(lowercase_crc32(nw_protocol::store_api::TRANSMOG_TOKEN)),
            Some(0)
        );
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        assert_eq!(held(&mut world, card_at + 33), None, "no change, no state");
        world.store_purchase(
            entity,
            nw_messages::FacetHeader {
                target: 0,
                entity: 0,
            },
            &nw_messages::store::StorePurchase {
                language: b"en-US".to_vec(),
                currency: b"USD".to_vec(),
                country: b"US".to_vec(),
                word_a: 1,
                transaction: [7; nw_messages::RAW_ID_LEN],
                offer: BEAR.as_bytes().to_vec(),
                offer_again: BEAR.as_bytes().to_vec(),
                byte_b: 0,
                product: STORE_CURRENCY.as_bytes().to_vec(),
                price: PRICE,
                byte_c: 1,
            },
        );
        let grants = world.take_store_grants();
        let [grant] = &grants[..] else {
            panic!("one grant");
        };
        assert_eq!(grant.price, PRICE, "the retail price, not a free store");
        world.store_granted(
            grant,
            Ok(nw_db::Purchase::Bought {
                held: nw_db::AccountEntitlement {
                    entitlement: BEAR.to_owned(),
                    instance: Uuid::from_u128(7),
                    granted_at_ms: 0,
                },
                wallet: nw_db::Wallet {
                    marks: MARKS - i64::from(PRICE),
                    updated_at_ms: 0,
                },
            }),
        );
        let after = held(&mut world, card_at + 66).expect("the whole state after the purchase");
        assert!(after.owns(BEAR_BIT) && after.owns(EXPANSION_BIT) && after.owns(WOLF_BIT));
        assert_eq!(
            after.balance_of(lowercase_crc32(STORE_CURRENCY)),
            Some(80_000)
        );
        let version = |state: &nw_messages::EntitlementState| {
            state.entitlements.as_ref().and_then(|set| set.version)
        };
        assert!(version(&after) > version(&first), "a newer list version");
        assert_eq!(held(&mut world, card_at + 99), None, "sent once");
    }

    #[test]
    fn the_own_card_carries_the_saved_look_and_the_health() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.look = Some(SAVED_LOOK);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let max = world.combat.data.player_base_health();
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let state_of = |class: u64| {
            own.members
                .iter()
                .find(|member| member.state.type_index() == class)
                .map(|member| member.state.clone())
        };
        assert_eq!(
            state_of(PLAYER_APPEARANCE_TYPE_INDEX),
            Some(MemberState::Appearance(PlayerAppearanceState::of(
                PlayerLook::of_choices(SAVED_LOOK)
            ))),
            "the saved look, not the default mesh"
        );
        let Some(MemberState::Vitals(vitals)) = state_of(VITALS_TYPE_INDEX) else {
            panic!("vitals");
        };
        let life = vitals
            .slot_0
            .and_then(|slot| slot.vitals_data)
            .expect("the life block (retail: every own card)");
        assert!(!life.is_dead());
        assert_eq!(
            vitals,
            VitalsState::player(max, max).with_life(life),
            "full health of the player vitals row, so the bar is not 00/00"
        );
        let Some(MemberState::PlayerComponent(player)) = state_of(PLAYER_COMPONENT_TYPE_INDEX)
        else {
            panic!("3935");
        };
        assert_eq!(
            player.character_name.as_deref(),
            Some(admit.name.as_bytes()),
            "its name (retail: the own card)"
        );
        assert_eq!(player.home_world_id, Some(*TEST_WORLD_ID.as_bytes()));
    }

    /// The states that `who` got of entity `entity` in every replication bundle of `outgoing`.
    fn states_of(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
        entity: u64,
    ) -> Vec<MemberState> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .filter(|(number, _)| *number == entity)
            .flat_map(|(_, update)| update.members)
            .map(|member| member.state)
            .collect()
    }

    /// The slot-0 ALC children of the remote states among `states`.
    fn alc_children(states: &[MemberState]) -> Vec<(usize, Vec<u8>)> {
        states
            .iter()
            .filter_map(|state| match state {
                MemberState::Alc(alc) => alc.slot0_children().ok(),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// Undying: an observer of a fast traveller gets the channel's kneel (T451: `13=19 14 15`;
    /// retail sent `14 15=05` alone, ledger 1522539908676321300, which this client does not
    /// play), then `42=53` in its state before it goes, as retail.
    #[test]
    fn another_player_sees_a_fast_travel_channel_and_departure() {
        const STATE: usize = 13;
        const STARTED: usize = 14;
        const SEQUENCE: usize = 15;
        const DATA_BITS_HIGH: usize = 42;
        let mut world = two_players();
        let (a, b) = (connection(1), connection(2));
        let entity = world.by_connection[&a];
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .slayer
            .kneel();
        let mut channel = Vec::new();
        for step in 1..=3 {
            let outgoing = tick(&mut world, NOW + step * 33);
            channel.extend(alc_children(&states_of(&world, &outgoing.messages, &b, 1)));
        }
        assert!(
            channel
                .iter()
                .any(|(child, bytes)| *child == STATE && *bytes == [0x19]),
            "13=19: {channel:?}"
        );
        assert!(channel.iter().any(|(child, _)| *child == STARTED));
        assert!(channel.iter().any(|(child, _)| *child == SEQUENCE));
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .data_bits_high = nw_messages::alc::TRAVEL_DATA_BITS_HIGH;
        let outgoing = tick(&mut world, NOW + 5 * 33);
        let leaving = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
        assert!(
            leaving
                .iter()
                .any(|(child, bytes)| *child == DATA_BITS_HIGH && *bytes == [0x53]),
            "42=53: {leaving:?}"
        );
    }

    /// Two players 5 m apart, both past their cards.
    fn two_players() -> SimWorld {
        let mut world = world();
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 5.0);
        tick(&mut world, NOW);
        world
    }

    /// Camera body study 2026-11-18: a bow's or a gun's aim moves the camera to a 1 m boom and
    /// back; while it is held and for [`AIM_CAMERA_OUT_MS`] after, the keys alone move the body.
    /// The right-click and a controller's block button set the same block bit.
    #[test]
    fn an_aim_holds_the_camera_off_the_body_until_its_glide_out_ends() {
        const AIM_AT_MS: u64 = 1_000;
        const RELEASE_AT_MS: u64 = 1_500;
        let pad_block = InputRecord {
            slots: nw_messages::client_input::InputSlots {
                count: 19,
                values: vec![0, 1 << 62, 1 << 40],
                bytes: [128; 4],
            },
            ..InputRecord::default()
        };
        for (device, record) in [("keys", block_record(1)), ("pad", pad_block)] {
            let held = aim_camera_hold(None, record.blocking(), AIM_AT_MS);
            assert_eq!(
                held,
                Some(AIM_AT_MS + AIM_CAMERA_OUT_MS),
                "{device}: the aim holds it"
            );
        }
        let held = aim_camera_hold(None, true, RELEASE_AT_MS);
        let gliding = aim_camera_hold(held, false, RELEASE_AT_MS + AIM_CAMERA_OUT_MS - 1);
        assert!(gliding.is_some(), "the glide out");
        assert_eq!(
            aim_camera_hold(gliding, false, RELEASE_AT_MS + AIM_CAMERA_OUT_MS),
            None,
            "the camera carries the body again"
        );
        assert_eq!(aim_camera_hold(None, false, AIM_AT_MS), None, "no aim");
    }

    /// Live 2026-11-19, client trace: Penetrating Shot's aim and Rain of Arrows' targeting moved
    /// the camera to their own booms with no right-click, and the body slid up to 5.9 m from the
    /// still client. An ability's aim view holds the camera as the right-click does.
    #[test]
    fn an_ability_aim_holds_the_camera_as_the_right_click_does() {
        let plain = InputRecord::default();
        assert!(
            camera_aims(true, &block_record(1), false),
            "the right-click"
        );
        assert!(camera_aims(true, &plain, true), "an ability's aim view");
        assert!(!camera_aims(true, &plain, false), "no aim");
        assert!(
            !camera_aims(false, &block_record(1), true),
            "no drawn bow or gun: a block, not an aim"
        );
    }

    /// An input record with block held.
    fn block_record(counter: u16) -> InputRecord {
        const BLOCK: u64 = 1 << 62;
        InputRecord {
            u16_after_mask: counter,
            slots: nw_messages::client_input::InputSlots {
                count: 19,
                values: vec![0, BLOCK],
                bytes: [128; 4],
            },
            ..InputRecord::default()
        }
    }

    #[test]
    fn a_player_in_a_fight_stays_in_sight_over_nearer_players() {
        const ONE: usize = 1;
        let mut world = world_of("sim-a", settings(ONE, MAX_PLAYERS));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 5.0);
        join(&mut world, 3, 40.0);
        let first = tick(&mut world, NOW);
        assert_eq!(
            seen_by(&world, &first.messages, &connection(1)),
            [1, 2],
            "the nearest"
        );
        for number in [1, 3] {
            let entity = world.player_by_number(number).expect("player");
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .combat
                .hit(NOW + 1, false);
        }
        // The own player's later places are offsets: only the others carry a pos10 now.
        let fight = tick(&mut world, NOW + 33);
        assert_eq!(
            seen_by(&world, &fight.messages, &connection(1)),
            [3],
            "the one it fights"
        );
    }

    #[test]
    fn another_player_sees_the_stance_facing_and_block_in_the_next_tick() {
        /// The ALC children of facing, look direction and slayer state (replication note).
        const FACING: usize = 11;
        const LOOK_DIR: usize = 12;
        const SLAYER_STATE: usize = 13;
        /// The slayer state of a move from standing still (movement study).
        const START_STATE: u8 = 0x1a;
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        let mut world = two_players();
        let (a, b) = (connection(1), connection(2));
        let input_at = NOW + 33;
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let _ = world.move_from_input(
            &a,
            &[camera_record(1, at, VIEW, [0.0; 2], FORWARD_SLOTS)],
            input_at,
        );
        world.attack_input(&a, &[block_record(1)], input_at);
        let outgoing = tick(&mut world, input_at);
        let seen = states_of(&world, &outgoing.messages, &b, 1);
        let alc = alc_children(&seen);
        let child = |index| {
            alc.iter()
                .find(|(c, _)| *c == index)
                .map(|(_, b)| b.clone())
        };
        assert_eq!(
            child(SLAYER_STATE),
            Some(vec![START_STATE]),
            "the start of its move"
        );
        assert_eq!(
            child(FACING),
            Some(nw_messages::alc::rotation_bytes(VIEW.yaw)),
            "the facing"
        );
        assert_eq!(
            child(LOOK_DIR),
            Some(VIEW.bytes()),
            "where it looks, with the pitch"
        );
        assert!(
            seen.iter().any(|state| matches!(
                state,
                MemberState::DamageReceiver(receiver) if receiver.is_block_active == Some(true)
            )),
            "the block: {seen:?}"
        );
    }

    /// Undying (T370): a still keyboard player that turns only its camera keeps its facing for
    /// the others; its look direction follows the camera.
    #[test]
    fn another_player_sees_a_still_body_keep_its_facing_when_only_the_camera_turns() {
        const FACING: usize = 11;
        const LOOK_DIR: usize = 12;
        const FIRST: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        const TURNED: LookDir = LookDir {
            yaw: 2.5,
            pitch: 0.3,
        };
        let mut world = two_players();
        let (a, b) = (connection(1), connection(2));
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let first_at = NOW + 33;
        let _ = world.move_from_input(
            &a,
            &[camera_record(1, at, FIRST, [0.0; 2], STANDING_SLOTS)],
            first_at,
        );
        let outgoing = tick(&mut world, first_at);
        let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
        assert!(
            alc.iter()
                .any(|(c, v)| *c == FACING && *v == nw_messages::alc::rotation_bytes(FIRST.yaw)),
            "the first facing: {alc:?}"
        );
        let turned_at = first_at + 33;
        let _ = world.move_from_input(
            &a,
            &[camera_record(2, at, TURNED, [0.0; 2], STANDING_SLOTS)],
            turned_at,
        );
        let outgoing = tick(&mut world, turned_at);
        let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
        assert!(
            !alc.iter()
                .any(|(c, v)| *c == FACING && *v == nw_messages::alc::rotation_bytes(TURNED.yaw)),
            "the body kept its facing: {alc:?}"
        );
        assert!(
            alc.iter().any(|(c, v)| *c == LOOK_DIR && *v == TURNED.bytes()),
            "the look follows the camera: {alc:?}"
        );
    }

    /// Undying (T370): the body of a back run faces the camera with the strafe camera (2515
    /// `97c9`, the default) and the run without it (`96c9`): retail ledger 1524410496550436874.
    #[test]
    fn another_player_sees_a_back_run_face_the_camera_or_the_run_by_the_settings() {
        const FACING: usize = 11;
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        // The back key (input value 6, bit 5).
        let mut back = STANDING_SLOTS;
        back[6] |= 1 << 5;
        let facing_seen = |bits: Option<u32>| {
            let mut world = two_players();
            let (a, b) = (connection(1), connection(2));
            if let Some(bits) = bits {
                world.client_option(
                    &a,
                    &nw_messages::ClientOptionMsg::Settings {
                        header: nw_messages::FacetHeader::of(
                            nw_messages::facet::component::PLAYER,
                            1,
                        ),
                        bits,
                    },
                );
            }
            let entity = world.by_connection[&a];
            let at = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let _ = world.move_from_input(
                &a,
                &[camera_record(1, at, VIEW, [0.0; 2], STANDING_SLOTS)],
                NOW + 33,
            );
            let input_at = NOW + 66;
            let _ =
                world.move_from_input(&a, &[camera_record(2, at, VIEW, [0.0; 2], back)], input_at);
            let outgoing = tick(&mut world, input_at);
            alc_children(&states_of(&world, &outgoing.messages, &b, 1))
                .into_iter()
                .find(|(child, _)| *child == FACING)
                .map(|(_, value)| value)
        };
        let turned = (VIEW.yaw + std::f32::consts::TAU).rem_euclid(std::f32::consts::TAU)
            - std::f32::consts::PI;
        assert_eq!(
            facing_seen(None),
            Some(nw_messages::alc::rotation_bytes(VIEW.yaw))
        );
        assert_eq!(
            facing_seen(Some(0x97c9)),
            Some(nw_messages::alc::rotation_bytes(VIEW.yaw))
        );
        assert_eq!(
            facing_seen(Some(0x96c9)),
            Some(nw_messages::alc::rotation_bytes(turned))
        );
    }

    /// Undying (T370): the inventory turns the body round to the camera and the close back
    /// (retail: 55 of 78 opens settled 180 degrees off the camera).
    #[test]
    fn the_inventory_turns_the_body_round_to_the_camera_and_back() {
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        let mut world = two_players();
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let _ = world.move_from_input(
            &a,
            &[camera_record(1, at, VIEW, [0.0; 2], STANDING_SLOTS)],
            NOW + 33,
        );
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        let facing = |world: &SimWorld| world.world.get::<Player>(entity).expect("player").facing;
        world
            .facet_message(&a, loadout(true), NOW + 66)
            .expect("open");
        let open = facing(&world).expect("a facing");
        assert!(
            (open - (VIEW.yaw - std::f32::consts::PI)).abs() < 1e-5,
            "open: {open}"
        );
        world
            .facet_message(&a, loadout(false), NOW + 99)
            .expect("closed");
        assert_eq!(facing(&world), Some(VIEW.yaw));
    }

    /// Live 2026-11-17: a controller player turned round on its own screen and ran; the others
    /// saw it walk backwards, facing the camera.
    #[test]
    fn another_player_sees_a_pad_run_face_the_stick_and_start_forward() {
        const FACING: usize = 11;
        const SLAYER_STATE: usize = 13;
        /// The slayer state of a forward start from standing still (a back start is `1b`).
        const START_STATE: u8 = 0x1a;
        /// The left stick pulled back: right at rest, forward 0.
        const STICK_BACK: [u8; 4] = [128, 0, 128, 128];
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        let mut world = two_players();
        let (a, b) = (connection(1), connection(2));
        let input_at = NOW + 33;
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut record = camera_record(1, at, VIEW, [0.0; 2], STANDING_SLOTS);
        record.slots.bytes = STICK_BACK;
        let _ = world.move_from_input(&a, &[record], input_at);
        let outgoing = tick(&mut world, input_at);
        let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
        let child = |index| {
            alc.iter()
                .find(|(c, _)| *c == index)
                .map(|(_, b)| b.clone())
        };
        assert_eq!(
            child(SLAYER_STATE),
            Some(vec![START_STATE]),
            "a forward start"
        );
        assert_eq!(
            child(FACING),
            Some(nw_messages::alc::rotation_bytes(
                VIEW.yaw - std::f32::consts::PI
            )),
            "facing the camera's back"
        );
    }

    /// Live 2026-11-18: a keyboard player crouched and the other player saw it about a second
    /// later. Retail (the four posture captures, 16 toggles): the state of the change's sequence
    /// carries the posture in child 43, 28 to 68 ms after the toggle (`43=40` at a crouch,
    /// `43=00` at the stand-up), and other players get it with that sequence. Live 2026-11-20:
    /// a pad's crouch press sets its own input (298, slot value 4 bit 42), not the keys' (277,
    /// value 4 bit 21), and no other player saw it; each device's press also sets
    /// `crouch_toggle_virtual` (543, value 8 bit 31), as the records below do.
    #[test]
    fn another_player_sees_a_crouch_and_its_stand_up_one_record_after_the_toggle() {
        const POSTURE: usize = 43;
        const SEQUENCE: usize = 15;
        /// The record bits of a crouch press: each device's input in slot value 4 (keys 277,
        /// pad 298) and the virtual input in value 8.
        const DEVICE_VALUE: usize = 4;
        const KEYS_CROUCH: u64 = 1 << 21;
        const PAD_CROUCH: u64 = 1 << 42;
        const VIRTUAL_VALUE: usize = 8;
        const VIRTUAL_CROUCH: u64 = 1 << 31;
        const CROUCH_BYTE: u8 = 0x40;
        const STAND_BYTE: u8 = 0x00;
        /// The left stick pushed forward: right at rest, forward 1.
        const STICK_FORWARD: [u8; 4] = [128, 255, 128, 128];
        /// The records of each toggle: the crouch, then the stand-up after the crouch's 0.433 s
        /// hold (`Crouch+FromStand`).
        const TOGGLES: [(u16, u8); 2] = [(4, CROUCH_BYTE), (24, STAND_BYTE)];
        const LAST_RECORD: u16 = 30;
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        /// No stick: both at rest.
        const STICKS_AT_REST: [u8; 4] = [128; 4];
        for (device, slots, stick, crouch) in [
            ("keys standing", STANDING_SLOTS, STICKS_AT_REST, KEYS_CROUCH),
            ("keys moving", FORWARD_SLOTS, STICKS_AT_REST, KEYS_CROUCH),
            ("pad moving", STANDING_SLOTS, STICK_FORWARD, PAD_CROUCH),
        ] {
            let mut world = two_players();
            let (a, b) = (connection(1), connection(2));
            let entity = world.by_connection[&a];
            let mut shown = Vec::new();
            for counter in 1..=LAST_RECORD {
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let at = world
                    .world
                    .get::<Body>(entity)
                    .expect("body")
                    .motion
                    .position();
                let mut values = slots;
                if TOGGLES.iter().any(|(toggle, _)| *toggle == counter) {
                    values[DEVICE_VALUE] |= crouch;
                    values[VIRTUAL_VALUE] |= VIRTUAL_CROUCH;
                }
                let mut record = camera_record(counter, at, VIEW, [0.0; 2], values);
                record.slots.bytes = stick;
                let _ = world.move_from_input(&a, &[record], input_at);
                let outgoing = tick(&mut world, input_at);
                let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
                let child = |index| alc.iter().find(|(c, _)| *c == index).map(|(_, v)| v);
                if let Some(posture) = child(POSTURE) {
                    shown.push((counter, posture[0], child(SEQUENCE).is_some()));
                }
            }
            let firsts: Vec<(u16, u8, bool)> = TOGGLES
                .iter()
                .filter_map(|(toggle, byte)| {
                    shown
                        .iter()
                        .find(|(counter, shown, _)| *counter > *toggle && shown == byte)
                        .copied()
                })
                .collect();
            assert_eq!(
                firsts,
                TOGGLES
                    .map(|(toggle, byte)| (toggle + 1, byte, true))
                    .to_vec(),
                "{device}: the posture with the change's sequence, one record after each toggle: \
                 {shown:?}"
            );
            let echo = u16::from(replica::REMOTE_ACTION_ECHO_STATES);
            assert!(
                shown.iter().all(|(counter, _, _)| TOGGLES
                    .iter()
                    .any(|(toggle, _)| (toggle + 1..=toggle + echo).contains(counter))),
                "{device}: {echo} states carry each change, then no more: {shown:?}"
            );
        }
    }

    /// Undying (movement study, T104): a dodge as another player sees it goes on to its end and
    /// never steps back. Retail (28 ledgers): 5,497 dodges of other players (`13=07`, 5 or more
    /// states, at least 1 m): their farthest place along the dodge was their last, 0.00 m at the
    /// median and the 99th percentile (largest 0.35 m), with no step back of more than 0.05 m at
    /// the 99th percentile; 646 own dodges the same. The others saw ours step back about 0.4 m at
    /// its end (tracker T104).
    #[test]
    fn another_player_sees_a_dodge_go_on_and_never_step_back() {
        use nw_sim_core::{CharacterInput, Intent};
        const DODGE_VALUE: usize = 1;
        const DODGE_KEY: u64 = 1 << 3;
        const DODGE_RECORD: u16 = 40;
        const LAST_RECORD: u16 = 80;
        const GROUND_M: f32 = 50.0;
        /// Retail's largest step back at the 99th percentile, with the offset's step.
        const BACK_M: f32 = 0.05;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let run = Intent::of_keys(true, false, false, false);
        for (case, slots, intent) in [
            ("running forward", FORWARD_SLOTS, run),
            ("standing back", STANDING_SLOTS, Intent::default()),
        ] {
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                Arc::new(FlatGround(GROUND_M)),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            join(&mut world, 1, 0.0);
            join(&mut world, 2, 5.0);
            let first = tick(&mut world, NOW);
            let (a, b) = (connection(1), connection(2));
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            // The card's anchor: a still player's states send no place.
            let mut anchor = states_of(&world, &first.messages, &b, 1)
                .iter()
                .find_map(|state| match state {
                    MemberState::Alc(alc) => alc.pos10,
                    _ => None,
                });
            let mut seen: Vec<(u16, f32, f32)> = Vec::new();
            for counter in 1..=LAST_RECORD {
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let dodges = counter == DODGE_RECORD;
                client.step(
                    CharacterInput {
                        intent: Intent {
                            dodge: dodges,
                            ..intent
                        },
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &FlatGround(GROUND_M),
                    OCEAN_LEVEL_M,
                );
                let mut values = slots;
                if dodges {
                    values[DODGE_VALUE] |= DODGE_KEY;
                }
                let record =
                    camera_record(counter, client.position(), VIEW, client.velocity(), values);
                let _ = world.move_from_input(&a, &[record], input_at);
                let outgoing = tick(&mut world, input_at);
                for state in states_of(&world, &outgoing.messages, &b, 1) {
                    let MemberState::Alc(alc) = state else {
                        continue;
                    };
                    anchor = alc.pos10.or(anchor);
                    if let Some(at) = alc.place(anchor) {
                        seen.push((counter, at.x, at.y));
                    }
                }
            }
            let from = (0, start.x, start.y);
            let dodge: Vec<(u16, f32, f32)> = seen
                .iter()
                .copied()
                .filter(|(counter, ..)| *counter >= DODGE_RECORD)
                .collect();
            let last = *dodge.last().expect("places in the dodge");
            let (dx, dy) = (last.1 - from.1, last.2 - from.2);
            let length = dx.hypot(dy);
            assert!(length > 1.0, "{case}: the dodge moved {length} m");
            let along = |place: &(u16, f32, f32)| {
                ((place.1 - from.1) * dx + (place.2 - from.2) * dy) / length
            };
            let mut farthest = 0.0_f32;
            let mut before = 0.0_f32;
            for place in &dodge {
                let now = along(place);
                assert!(
                    now > before - BACK_M,
                    "{case}: record {} stepped back {} m",
                    place.0,
                    before - now
                );
                farthest = farthest.max(now);
                before = now;
            }
            assert!(
                farthest - along(&last) < BACK_M,
                "{case}: ended {} m behind its farthest place",
                farthest - along(&last)
            );
        }
    }

    /// Live 2026-11-18: other players floated after jumps and dodges. Retail other players
    /// (1,195 ledgers): child 41 clears its floor bit (`0x10`, `f3` to `e3`) in the jump and the
    /// fall and sets it at the landing, in the state of the change and 1 to 3 more; ours sent
    /// `f3` in the first state only. The client here moves its own body as the server does and
    /// shows it to its camera; a pad runs by its left stick and jumps by the same input action
    /// as the keys (input record slot value 1 bit 9: `defaultprofile.xml` binds `jump` to the
    /// space key and the pad's `az_a`).
    #[test]
    fn another_player_sees_a_jump_leave_the_floor_and_land() {
        use nw_sim_core::{CharacterInput, Intent};
        const DATA_BITS: usize = 41;
        const JUMP_VALUE: usize = 1;
        const JUMP_KEY: u64 = 1 << 9;
        const AIRBORNE_BITS: u8 = 0xe3;
        const GROUNDED_BITS: u8 = 0xf3;
        const JUMP_RECORD: u16 = 4;
        const LAST_RECORD: u16 = 60;
        /// The floor of the test world, at the test players' height.
        const GROUND_M: f32 = 50.0;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        /// The left stick pushed forward: right at rest, forward 1.
        const STICK_FORWARD: [u8; 4] = [128, 255, 128, 128];
        const STICKS_AT_REST: [u8; 4] = [128; 4];
        let still = Intent::default();
        let keys_run = Intent::of_keys(true, false, false, false);
        let pad_run = Intent::default().with_stick(Some([0.0, 1.0]));
        for (device, slots, stick, intent) in [
            ("keys standing", STANDING_SLOTS, STICKS_AT_REST, still),
            ("keys running", FORWARD_SLOTS, STICKS_AT_REST, keys_run),
            ("pad running", STANDING_SLOTS, STICK_FORWARD, pad_run),
        ] {
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                Arc::new(FlatGround(GROUND_M)),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            join(&mut world, 1, 0.0);
            join(&mut world, 2, 5.0);
            tick(&mut world, NOW);
            let (a, b) = (connection(1), connection(2));
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            let mut shown = Vec::new();
            for counter in 1..=LAST_RECORD {
                let input_at = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
                let jumps = counter == JUMP_RECORD;
                client.step(
                    CharacterInput {
                        intent: Intent {
                            jump: jumps,
                            ..intent
                        },
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &FlatGround(GROUND_M),
                    OCEAN_LEVEL_M,
                );
                let mut values = slots;
                if jumps {
                    values[JUMP_VALUE] |= JUMP_KEY;
                }
                let mut record =
                    camera_record(counter, client.position(), VIEW, client.velocity(), values);
                record.slots.bytes = stick;
                let _ = world.move_from_input(&a, &[record], input_at);
                let outgoing = tick(&mut world, input_at);
                let alc = alc_children(&states_of(&world, &outgoing.messages, &b, 1));
                if let Some((_, bits)) = alc.iter().find(|(child, _)| *child == DATA_BITS) {
                    shown.push((counter, bits[0]));
                }
            }
            let mut runs: Vec<(u8, usize)> = Vec::new();
            for (_, bits) in &shown {
                match runs.last_mut() {
                    Some((last, count)) if last == bits => *count += 1,
                    _ => runs.push((*bits, 1)),
                }
            }
            assert_eq!(
                runs,
                [
                    (
                        AIRBORNE_BITS,
                        usize::from(replica::REMOTE_ACTION_ECHO_STATES)
                    ),
                    (
                        GROUNDED_BITS,
                        usize::from(replica::REMOTE_ACTION_ECHO_STATES)
                    ),
                ],
                "{device}: off the floor after the jump, on it at the landing, each in three \
                 states: {shown:?}"
            );
            assert!(
                shown
                    .first()
                    .is_some_and(|(counter, _)| *counter >= JUMP_RECORD),
                "{device}: from the jump key on (a running jump lifts at once): {shown:?}"
            );
        }
    }

    /// Player 1 of `world` sends input record `counter` at `input_at`, between two ticks, and the
    /// half tick then sends its new state to its viewers ([`SimWorld::states_now`]).
    fn input_between_ticks(world: &mut SimWorld, counter: u16, input_at: u64) -> Vec<Outgoing> {
        const VIEW: LookDir = LookDir {
            yaw: 0.5,
            pitch: 0.2,
        };
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let record = camera_record(counter, at, VIEW, [0.0; 2], STANDING_SLOTS);
        let _ = world.move_from_input(&a, &[record], input_at);
        world.states_now(input_at, SERVER_TIME).expect("states")
    }

    /// The low byte of the state numbers of player 1 that `who` got among `outgoing`.
    fn remote_ids(world: &SimWorld, outgoing: &[Outgoing], who: &ConnectionRef) -> Vec<u8> {
        /// The ALC child of the low byte of the state number.
        const ID_REL: usize = 0;
        alc_children(&states_of(world, outgoing, who, 1))
            .into_iter()
            .filter(|(child, _)| *child == ID_REL)
            .map(|(_, bytes)| bytes[0])
            .collect()
    }

    /// The entity of every group that `who` got among `outgoing`.
    fn entities_in_groups(
        world: &SimWorld,
        outgoing: &[Outgoing],
        who: &ConnectionRef,
    ) -> Vec<u64> {
        outgoing
            .iter()
            .filter(|out| out.connection == *who && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(world, who, &bundle_in(bytes)))
            .map(|(number, _)| number)
            .collect()
    }

    /// Retail timing study 2026-11-18: states of another player came on a 16 ms beat; ours came
    /// once a tick.
    #[test]
    fn a_new_state_goes_to_the_viewers_at_the_half_tick() {
        const COUNTER: u16 = 40;
        let mut world = two_players();
        tick(&mut world, NOW + 33);
        let outgoing = input_between_ticks(&mut world, COUNTER, NOW + 40);
        let [_, low] = own_state_counter(COUNTER).to_be_bytes();
        assert_eq!(
            remote_ids(&world, &outgoing, &connection(2)),
            vec![low],
            "the new state, at the half tick"
        );
        // Undying (T363): the own state of the step goes with it.
        let own_now: Vec<u8> = alc_children(&states_of(&world, &outgoing, &connection(1), 1))
            .into_iter()
            .filter(|(child, _)| *child == 0)
            .map(|(_, bytes)| bytes[0])
            .collect();
        assert_eq!(own_now, vec![low], "the own state goes at the half tick too");
        // The own state of the tick carries the same number, and the tick steps it no more.
        let next = tick(&mut world, NOW + 66);
        let own: Vec<u8> = alc_children(&states_of(&world, &next.messages, &connection(1), 1))
            .into_iter()
            .filter(|(child, _)| *child == 0)
            .map(|(_, bytes)| bytes[0])
            .collect();
        assert_eq!(own, vec![low], "the own state's number");
        assert_eq!(
            remote_ids(&world, &next.messages, &connection(2)),
            vec![low],
            "the tick sends it again"
        );
        assert!(
            input_between_ticks(&mut world, COUNTER, NOW + 70).is_empty(),
            "an old record is no new state"
        );
    }

    /// Each state number carries the place of its own record to the players who see it, with
    /// keys and with a pad. Live 2026-11-21 (two moving players, 04:26:36.97 to 37.03): record
    /// 1453 came, the half tick sent its number with place A; record 1454 came before the tick,
    /// and the tick sent the same number with place B, in 24 % and 35 % of the moving states
    /// (retail, `retail-2026-11-19-towns-duels`: 2 of 57,297 moving numbers). The viewer's
    /// client took B for the old stamp, and the other player ran in a saw-tooth.
    #[test]
    fn a_state_number_keeps_its_records_place_when_the_next_record_comes_before_the_tick() {
        use nw_sim_core::{CharacterInput, Intent};
        /// The floor of the test world, at the test players' height.
        const GROUND_M: f32 = 50.0;
        const VIEW: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        /// The left stick pushed forward: right at rest, forward 1.
        const STICK_FORWARD: [u8; 4] = [128, 255, 128, 128];
        const STICKS_AT_REST: [u8; 4] = [128; 4];
        /// Records run before the checked pair, so the body runs at full speed.
        const RUN_UP_RECORDS: u16 = 20;
        /// Milliseconds from the half tick's record to the next one, both before the tick.
        const NEXT_RECORD_MS: u64 = 12;
        /// Milliseconds from the half tick to the tick.
        const HALF_TICK_MS: u64 = 16;
        let keys_run = Intent::of_keys(true, false, false, false);
        let pad_run = Intent::default().with_stick(Some([0.0, 1.0]));
        for (device, slots, stick, intent) in [
            ("keys", FORWARD_SLOTS, STICKS_AT_REST, keys_run),
            ("pad", STANDING_SLOTS, STICK_FORWARD, pad_run),
        ] {
            let mut world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                Arc::new(FlatGround(GROUND_M)),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            join(&mut world, 1, 0.0);
            join(&mut world, 2, 5.0);
            tick(&mut world, NOW);
            let (a, b) = (connection(1), connection(2));
            let entity = world.by_connection[&a];
            let start = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            let mut client = nw_sim_core::Character::new(start);
            let mut send = |world: &mut SimWorld, counter: u16, input_at: u64| {
                client.step(
                    CharacterInput {
                        intent,
                        yaw: VIEW.yaw,
                        dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                    },
                    &FlatGround(GROUND_M),
                    OCEAN_LEVEL_M,
                );
                let mut record =
                    camera_record(counter, client.position(), VIEW, client.velocity(), slots);
                record.slots.bytes = stick;
                let _ = world.move_from_input(&a, &[record], input_at);
            };
            let record_ms = u64::from(attack::INPUT_RECORD_MS);
            for counter in 1..=RUN_UP_RECORDS {
                let input_at = NOW + u64::from(counter) * record_ms;
                send(&mut world, counter, input_at);
                tick(&mut world, input_at);
            }
            // The place a state of player 1 carries: its group's `pos10` (when sent) and its
            // `worldPosRel` offset from it.
            let places = |world: &SimWorld, outgoing: &[Outgoing]| {
                outgoing
                    .iter()
                    .filter(|out| out.connection == b && out.channel == REPLICATION_CHANNEL)
                    .flat_map(|out| &out.envelopes)
                    .flat_map(|bytes| groups_in(world, &b, &bundle_in(bytes)))
                    .filter(|(number, _)| *number == 1)
                    .map(|(_, update)| {
                        let offset = alc_children(
                            &update
                                .members
                                .iter()
                                .map(|member| member.state.clone())
                                .collect::<Vec<_>>(),
                        )
                        .into_iter()
                        .find(|(child, _)| *child == nw_messages::alc::POS_REL_CHILD)
                        .map(|(_, bytes)| bytes);
                        (update.position.map(|at| (at.x, at.y)), offset)
                    })
                    .collect::<Vec<_>>()
            };
            let half_at = NOW + u64::from(RUN_UP_RECORDS + 1) * record_ms;
            send(&mut world, RUN_UP_RECORDS + 1, half_at);
            let half = world.states_now(half_at, SERVER_TIME).expect("states");
            let half_places = places(&world, &half);
            assert!(
                half_places.len() == 1 && half_places[0].1.is_some(),
                "{device}: the half tick's state and its place: {half_places:?}"
            );
            send(&mut world, RUN_UP_RECORDS + 2, half_at + NEXT_RECORD_MS);
            let ticked = tick(&mut world, half_at + HALF_TICK_MS);
            assert_eq!(
                remote_ids(&world, &half, &b),
                remote_ids(&world, &ticked.messages, &b),
                "{device}: the tick sends the half tick's number again"
            );
            let seq_rel = |world: &SimWorld, outgoing: &[Outgoing]| {
                alc_children(&states_of(world, outgoing, &b, 1))
                    .into_iter()
                    .find(|(child, _)| *child == 2)
                    .map(|(_, bytes)| bytes)
            };
            assert_eq!(
                places(&world, &ticked.messages),
                half_places,
                "{device}: the number keeps its record's place"
            );
            assert_eq!(
                seq_rel(&world, &ticked.messages),
                seq_rel(&world, &half),
                "{device}: the number keeps its record's sequence time too (no torn state)"
            );
        }
    }

    #[test]
    fn at_the_half_tick_only_the_players_states_go() {
        const MOB_X: f32 = CELL_M / 2.0;
        const COUNTER: u16 = 42;
        const INPUT_AT: u64 = NOW + 40;
        let mob = crate::mobs::mob_entity(0);
        let b = connection(2);
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 2.0);
        join(&mut world, 2, MOB_X + 4.0);
        tick(&mut world, NOW);
        let ticked = tick(&mut world, NOW + 33);
        assert!(
            entities_in_groups(&world, &ticked.messages, &b).contains(&mob),
            "the tick sends the mob"
        );
        let half = input_between_ticks(&mut world, COUNTER, INPUT_AT);
        assert!(!half.is_empty(), "the player's state goes");
        let seen = entities_in_groups(&world, &half, &b);
        // Undying (T363): the player gets its own state too, and no mob.
        let a = connection(1);
        assert!(
            half.iter().all(|out| out.connection == b || out.connection == a)
                && !seen.is_empty()
                && seen.iter().all(|number| *number == 1),
            "the player alone: {seen:?}"
        );
        assert!(
            !entities_in_groups(&world, &half, &a).contains(&mob),
            "no mob in the own state's bundle"
        );
    }

    /// Undying (T363): live 2026-12-03, the own state that named a new attack left 27 to 50 ms
    /// (median 43) after its record: a record that came after the half tick's step waited for
    /// the next half tick, and its own state for the tick after that. Now the own state of a
    /// step goes with it, and a newer record is stepped at the tick; the viewers get what they
    /// got before.
    #[test]
    fn a_record_after_the_half_tick_step_gets_its_own_state_at_the_tick() {
        /// The ALC children of the number's low byte, the slayer state and its start record.
        const ID_REL: usize = 0;
        const SLAYER_STATE: usize = 13;
        const SLAYER_STARTED: usize = 14;
        /// The slayer state of a move from standing still (movement study).
        const START_STATE: u8 = 0x1a;
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        const FIRST: u16 = 1;
        const SECOND: u16 = 2;
        const HALF_AT: u64 = NOW + 50;
        /// Just after the half tick's step.
        const SECOND_AT: u64 = HALF_AT + 2;
        const TICK_AT: u64 = NOW + 66;
        const NEXT_HALF_AT: u64 = NOW + 83;
        let mut world = two_players();
        tick(&mut world, NOW + 33);
        let (a, b) = (connection(1), connection(2));
        let entity = world.by_connection[&a];
        let body = |world: &SimWorld| {
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let child = |states: &[MemberState], index: usize| -> Vec<Vec<u8>> {
            alc_children(states)
                .into_iter()
                .filter(|(child, _)| *child == index)
                .map(|(_, bytes)| bytes)
                .collect()
        };
        let at = body(&world);
        let _ = world.move_from_input(
            &a,
            &[camera_record(FIRST, at, VIEW, [0.0; 2], STANDING_SLOTS)],
            HALF_AT - 5,
        );
        let half = world.states_now(HALF_AT, SERVER_TIME).expect("states");
        let [_, first_low] = own_state_counter(FIRST).to_be_bytes();
        assert_eq!(
            child(&states_of(&world, &half, &a, 1), ID_REL),
            vec![vec![first_low]],
            "the own state of the half tick's step goes with it"
        );
        let at = body(&world);
        let _ = world.move_from_input(
            &a,
            &[camera_record(SECOND, at, VIEW, [0.0; 2], FORWARD_SLOTS)],
            SECOND_AT,
        );
        let ticked = tick(&mut world, TICK_AT).messages;
        let own = states_of(&world, &ticked, &a, 1);
        let second = own_state_counter(SECOND);
        let [_, second_low] = second.to_be_bytes();
        assert_eq!(
            child(&own, ID_REL),
            vec![vec![second_low]],
            "the tick's own state is the newer record's"
        );
        assert_eq!(
            child(&own, SLAYER_STATE),
            vec![vec![START_STATE]],
            "with the start of its move, {} ms after the record",
            TICK_AT - SECOND_AT
        );
        assert_eq!(
            child(&own, SLAYER_STARTED),
            vec![second.to_be_bytes().to_vec()],
            "started in that record"
        );
        // The viewer, as before: the half tick's number again at the tick, the newer one at the
        // next half tick.
        assert_eq!(
            remote_ids(&world, &ticked, &b),
            vec![first_low],
            "the viewer: the half tick's number again"
        );
        let next_half = world.states_now(NEXT_HALF_AT, SERVER_TIME).expect("states");
        assert_eq!(
            remote_ids(&world, &next_half, &b),
            vec![second_low],
            "the viewer: the newer number at the next half tick"
        );
        assert!(
            states_of(&world, &next_half, &a, 1).is_empty(),
            "no own state without a new step"
        );
    }

    /// Undying (T363): each own state carries one step of the slayer state, at the half tick or
    /// at the tick: a start goes in the state that starts it and in one echo (slayer
    /// `ECHO_STATES`), never overwritten by a second step before an own state went.
    #[test]
    fn own_states_at_the_half_tick_and_the_tick_carry_one_step_each() {
        const ID_REL: usize = 0;
        const SLAYER_STARTED: usize = 14;
        /// The own states that carry one slayer change (slayer `ECHO_STATES`).
        const ECHO_STATES: usize = 2;
        const VIEW: LookDir = LookDir {
            yaw: 1.0,
            pitch: 0.3,
        };
        /// The record whose forward key starts the move.
        const START: u16 = 3;
        /// Records (counter, arrival) and the half ticks and ticks between them: records just
        /// before and just after each half tick and tick.
        enum Event {
            Record(u16, u64),
            Half(u64),
            Tick(u64),
        }
        let events = [
            Event::Record(1, NOW + 38),
            Event::Half(NOW + 49),
            Event::Record(2, NOW + 51),
            Event::Tick(NOW + 66),
            Event::Record(START, NOW + 69),
            Event::Half(NOW + 82),
            Event::Record(4, NOW + 84),
            Event::Tick(NOW + 99),
            Event::Record(5, NOW + 104),
            Event::Half(NOW + 116),
            Event::Record(6, NOW + 118),
            Event::Tick(NOW + 132),
            Event::Half(NOW + 149),
            Event::Tick(NOW + 166),
        ];
        let mut world = two_players();
        tick(&mut world, NOW + 33);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let mut own_alc: Vec<Vec<(usize, Vec<u8>)>> = Vec::new();
        for event in events {
            let outgoing = match event {
                Event::Record(counter, at_ms) => {
                    let at = world
                        .world
                        .get::<Body>(entity)
                        .expect("body")
                        .motion
                        .position();
                    let slots = if counter >= START {
                        FORWARD_SLOTS
                    } else {
                        STANDING_SLOTS
                    };
                    let record = camera_record(counter, at, VIEW, [0.0; 2], slots);
                    let _ = world.move_from_input(&a, &[record], at_ms);
                    continue;
                }
                Event::Half(at_ms) => world.states_now(at_ms, SERVER_TIME).expect("states"),
                Event::Tick(at_ms) => tick(&mut world, at_ms).messages,
            };
            for state in states_of(&world, &outgoing, &a, 1) {
                if matches!(state, MemberState::Alc(_)) {
                    own_alc.push(alc_children(&[state]));
                }
            }
        }
        let started = own_state_counter(START).to_be_bytes().to_vec();
        let carrying = own_alc
            .iter()
            .filter(|children| {
                children
                    .iter()
                    .any(|(child, bytes)| *child == SLAYER_STARTED && *bytes == started)
            })
            .count();
        assert_eq!(
            carrying, ECHO_STATES,
            "the start and its echo, each in one own state: {own_alc:?}"
        );
        let numbers: Vec<u8> = own_alc
            .iter()
            .filter_map(|children| {
                children
                    .iter()
                    .find(|(child, _)| *child == ID_REL)
                    .map(|(_, bytes)| bytes[0])
            })
            .collect();
        assert!(
            numbers.windows(2).all(|pair| pair[0] <= pair[1]),
            "the own numbers never go back: {numbers:?}"
        );
    }

    /// The per-tick budget of remote states ([`replica::REMOTE_GROUPS_PER_TICK`]) holds for the
    /// states sent at the half tick and the tick together.
    #[test]
    fn states_at_the_half_tick_and_the_tick_share_the_budget() {
        const CROWD: u64 = 40;
        let mut world = world_of("sim-a", settings(MANY, CROWD as u32));
        for number in 1..=CROWD {
            #[allow(clippy::cast_precision_loss, reason = "a small crowd")]
            join(&mut world, number, number as f32 * 0.2);
        }
        tick(&mut world, NOW);
        tick(&mut world, NOW + 33);
        let viewer = connection(1);
        let others_of = |world: &SimWorld, outgoing: &[Outgoing]| {
            entities_in_groups(world, outgoing, &viewer)
                .into_iter()
                .filter(|number| *number != 1)
                .count()
        };
        // Each of the crowd moves on to a new state between two ticks, twice: the first time
        // its slayer state starts (a change, which always goes), the second time nothing
        // changes.
        for (round, input_at) in [(1_u16, NOW + 40), (2, NOW + 73)] {
            let mut between = Vec::new();
            for number in 2..=CROWD {
                let who = connection(number);
                let entity = world.by_connection[&who];
                let at = world
                    .world
                    .get::<Body>(entity)
                    .expect("body")
                    .motion
                    .position();
                let view = LookDir {
                    yaw: 0.0,
                    pitch: 0.0,
                };
                let record = camera_record(round, at, view, [0.0; 2], STANDING_SLOTS);
                let _ = world.move_from_input(&who, &[record], input_at);
            }
            between.extend(world.states_now(input_at, SERVER_TIME).expect("states"));
            let ticked = tick(&mut world, input_at + 26).messages;
            if round == 2 {
                let sent = others_of(&world, &between) + others_of(&world, &ticked);
                assert!(
                    sent <= replica::REMOTE_GROUPS_PER_TICK,
                    "{sent} remote states in one tick"
                );
                assert!(
                    others_of(&world, &between) > 0,
                    "some went at the half tick"
                );
            }
        }
    }

    #[test]
    fn own_states_take_the_number_of_the_newest_input_record_ahead_of_the_client() {
        // Retail newchar capture (243164 to 243197 ms): records 6497 and 6498 went together, and
        // the next own state was `0=62` (6498), skipping 6497; it repeated unchanged until the
        // next record. Ours is that record's number [`OWN_STATE_LEAD`] ahead.
        const RECORDS: [u16; 2] = [6497, 6498];
        let own_id = own_state_counter(RECORDS[1]).to_be_bytes();
        /// The ALC children of the number and time (sailor-movement note).
        const ID_REL: usize = 0;
        const TIME_REL: usize = 1;
        const ID_ABS: usize = 25;
        const TIME_ABS: usize = 26;
        let mut world = two_players();
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let newest_first: Vec<InputRecord> = RECORDS
            .iter()
            .rev()
            .map(|counter| camera_record(*counter, at, view, [0.0; 2], STANDING_SLOTS))
            .collect();
        let _ = world.move_from_input(&a, &newest_first, NOW + 33);
        let stamp_of = |world: &SimWorld, outgoing: &TickOutput| {
            let own = alc_children(&states_of(world, &outgoing.messages, &a, 1));
            let child = |index| {
                own.iter()
                    .find(|(child, _)| *child == index)
                    .map(|(_, bytes)| bytes.clone())
                    .expect("child")
            };
            (
                [child(ID_ABS)[0], child(ID_REL)[0]],
                [child(TIME_ABS)[0], child(TIME_REL)[0]],
            )
        };
        let first = tick(&mut world, NOW + 33);
        let (id, time) = stamp_of(&world, &first);
        assert_eq!(id, own_id, "the newest record's number");
        let again = tick(&mut world, NOW + 66);
        assert_eq!(
            stamp_of(&world, &again),
            (id, time),
            "no new record: the same state"
        );
        let next = camera_record(RECORDS[1] + 1, at, view, [0.0; 2], STANDING_SLOTS);
        let _ = world.move_from_input(&a, &[next], NOW + 99);
        let later = tick(&mut world, NOW + 99);
        assert_eq!(
            stamp_of(&world, &later).0,
            own_state_counter(RECORDS[1] + 1).to_be_bytes(),
            "the next record's"
        );
    }

    #[test]
    fn a_client_that_numbers_no_records_gets_numbers_on_the_clock() {
        // The test client and the load-test bots send counter 0 and no view angles.
        let mut world = two_players();
        let a = connection(1);
        let spawned = NOW + OWN_CARD_DELAY_MS;
        world
            .tick(spawned, SERVER_TIME + OWN_CARD_DELAY_MS)
            .expect("spawn");
        let id_of = |world: &SimWorld, outgoing: &TickOutput| {
            alc_children(&states_of(world, &outgoing.messages, &a, 1))
                .into_iter()
                .find(|(child, _)| *child == 0)
                .map(|(_, bytes)| bytes[0])
                .expect("id")
        };
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let point = nw_messages::ClientInputMsg::position(
            InputPosition::from_metres(at.x, at.y, at.z).expect("finite"),
        );
        let _ = world.move_from_input(&a, &point.records, spawned + 33);
        let first = world
            .tick(spawned + 33, SERVER_TIME + OWN_CARD_DELAY_MS + 33)
            .expect("tick");
        let later = world
            .tick(spawned + 99, SERVER_TIME + OWN_CARD_DELAY_MS + 99)
            .expect("tick");
        assert_eq!(
            id_of(&world, &later).wrapping_sub(id_of(&world, &first)),
            2,
            "one number per 33 ms"
        );
    }

    /// Heavy hold study 2026-11-29: the bundles go unreliable, and a lost clear of the spawn's
    /// input throttle left the client at 20 Hz; the clear goes again until the client reports
    /// the throttle off (998 `00`).
    #[test]
    fn the_throttle_clear_goes_again_until_the_client_reports_it_off() {
        /// The ALC child of `dataBits`.
        const DATA_BITS_CHILD: usize = 41;
        const TICK_MS: u64 = 33;
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let card_ms = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_ms);
        let clears = |world: &mut SimWorld, at_ms: u64| {
            let out = tick(world, at_ms);
            alc_children(&states_of(world, &out.messages, &a, 1))
                .contains(&(DATA_BITS_CHILD, vec![nw_messages::DATA_BITS_ACTIVE]))
        };
        let first_ms = card_ms + TICK_MS;
        assert!(
            clears(&mut world, first_ms),
            "the first plain state clears it"
        );
        assert!(
            !clears(&mut world, first_ms + TICK_MS),
            "not again within the resend time"
        );
        let again_ms = first_ms + THROTTLE_CLEAR_RESEND_MS;
        assert!(
            clears(&mut world, again_ms),
            "again: the client said nothing"
        );
        let reported_off = ClientFacetMsg::SetInputsThrottled {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            throttled: false,
        };
        world
            .facet_message(&a, reported_off, again_ms)
            .expect("998 00");
        assert!(
            !clears(&mut world, again_ms + THROTTLE_CLEAR_RESEND_MS),
            "the client reported it off"
        );
    }

    #[test]
    fn the_first_own_state_takes_the_input_number_and_the_sequence_time_runs_on() {
        // Retail: every own state is numbered with the client's newest record, the first one
        // too (2 in most logins), and its slayer slots started the state before.
        const BEFORE_SPAWN: [u16; 2] = [41, 40];
        const NEXT: u16 = 42;
        /// The ALC children of the number, the sequence time and the slayer start.
        const ID_REL: usize = 0;
        const SEQUENCE_TIME_REL: usize = 2;
        const STARTED_IN: usize = 14;
        let mut world = world();
        join(&mut world, 1, 0.0);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let records: Vec<InputRecord> = BEFORE_SPAWN
            .iter()
            .map(|counter| camera_record(*counter, at, view, [0.0; 2], STANDING_SLOTS))
            .collect();
        let _ = world.move_from_input(&a, &records, NOW);
        let spawned = NOW + OWN_CARD_DELAY_MS;
        let card = tick(&mut world, spawned);
        let first = alc_children(&states_of(&world, &card.messages, &a, 1));
        let [_, newest] = own_state_counter(BEFORE_SPAWN[0]).to_be_bytes();
        assert!(first.contains(&(ID_REL, vec![newest])), "{first:?}");
        assert!(first.contains(&(
            STARTED_IN,
            own_state_counter(BEFORE_SPAWN[1]).to_be_bytes().to_vec()
        )));
        let next = camera_record(NEXT, at, view, [0.0; 2], STANDING_SLOTS);
        let _ = world.move_from_input(&a, &[next], spawned + 33);
        let later = tick(&mut world, spawned + 33);
        let own = alc_children(&states_of(&world, &later.messages, &a, 1));
        let [_, next_id] = own_state_counter(NEXT).to_be_bytes();
        assert!(own.contains(&(ID_REL, vec![next_id])), "{own:?}");
        assert!(
            own.contains(&(SEQUENCE_TIME_REL, vec![0x83])),
            "the first state's two steps and one record more: {own:?}"
        );
    }

    #[test]
    fn the_own_state_and_another_player_get_the_action_then_its_follow_up() {
        /// The slayer sequence child (slayer note).
        const SEQUENCE: usize = 15;
        /// Retail newchar capture: record 5568 started 5055, and the server followed with 4603.
        const STARTED: u64 = 5055;
        const FOLLOW_UP: u64 = 4603;
        const RECORD: u16 = 5568;
        /// The slayer start child (slayer note).
        const STARTED_IN: usize = 14;
        let mut world = two_players();
        let sequences = crate::combat::test_support::test_player_sequences();
        let data = std::sync::Arc::clone(&world.combat.data);
        world.combat.data =
            std::sync::Arc::new(data.as_ref().clone().with_player_sequences(sequences));
        let (a, b) = (connection(1), connection(2));
        let entity = world.by_connection[&a];
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        /// The attack-key release (value 2, bit 31). This follow-up starts at that release.
        const RELEASE_SLOT: usize = 2;
        const RELEASE_BIT: u32 = 31;
        let mut attack = InputRecord {
            row_1: Some([STARTED, 0x002c_000a, 0]),
            ..camera_record(RECORD, at, view, [0.0; 2], STANDING_SLOTS)
        };
        attack.slots.values[RELEASE_SLOT] |= 1 << RELEASE_BIT;
        let _ = world.move_from_input(&a, &[attack], NOW + 33);
        let sequence_bytes = |sequence: u64| {
            nw_messages::wire::Writer::new()
                .prefixed(sequence)
                .expect("prefix")
                .finish()
        };
        let sequences = |world: &SimWorld, outgoing: &[Outgoing], who: &ConnectionRef| {
            alc_children(&states_of(world, outgoing, who, 1))
                .into_iter()
                .filter(|(child, _)| *child == SEQUENCE)
                .map(|(_, bytes)| bytes)
                .collect::<Vec<_>>()
        };
        let first = tick(&mut world, NOW + 33);
        assert!(
            sequences(&world, &first.messages, &a).contains(&sequence_bytes(STARTED)),
            "the own state echoes the action"
        );
        let own = alc_children(&states_of(&world, &first.messages, &a, 1));
        assert!(
            own.contains(&(STARTED_IN, own_state_counter(RECORD).to_be_bytes().to_vec())),
            "started in the state of its record: {own:?}"
        );
        assert!(
            sequences(&world, &first.messages, &b).contains(&sequence_bytes(STARTED)),
            "the other player sees it in the same tick"
        );
        /// The slayer state child, and the state the client named in row 1 (`0x002c_000a`).
        const STATE: usize = 13;
        const ATTACK_STATE: u8 = 0x0a;
        let state_of = |world: &SimWorld, outgoing: &[Outgoing], who: &ConnectionRef| {
            alc_children(&states_of(world, outgoing, who, 1))
                .into_iter()
                .filter(|(child, _)| *child == STATE)
                .map(|(_, bytes)| bytes)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            state_of(&world, &first.messages, &b),
            [vec![ATTACK_STATE]],
            "the other player's copy leaves its standing state for the attack's"
        );
        assert!(
            state_of(&world, &first.messages, &a).is_empty(),
            "the own client named it and gets no state"
        );
        let next = tick(&mut world, NOW + 66);
        let followed = sequences(&world, &next.messages, &a);
        assert!(
            followed.contains(&sequence_bytes(FOLLOW_UP)),
            "the server's follow-up: {followed:?}"
        );
        assert!(sequences(&world, &next.messages, &b).contains(&sequence_bytes(FOLLOW_UP)));
    }

    /// A tap of the attack key with the weapon sheathed: the press opens the stance's chain and
    /// the release starts the light that follows the press start (attack sequence study
    /// 2026-11-11; the sequences of the test stance are made up).
    #[test]
    fn a_sheathed_tap_starts_the_light_attack_and_keeps_it() {
        use nw_content::player_sequences::{AttackSlot, PlayerSequences};
        /// The slayer sequence child (slayer note).
        const SEQUENCE: usize = 15;
        /// The press start of the test sword stance: state 10 and the chain marker 1 (the
        /// first-slot press form).
        const SWORD_PRESS: u64 = 7_001;
        const PRESS_STATE: u64 = 10;
        const PRESS_MARKER: u64 = 1;
        /// The light that follows the press start at the release.
        const SWORD_LIGHT: u64 = 7_002;
        const PRESS_COUNTER: u16 = 0x6ba;
        const RELEASE_COUNTER: u16 = 0x6bd;
        const NEXT_COUNTER: u16 = 0x6be;
        const ATTACK_SLOT: usize = 2;
        const ATTACK_PRESS_BIT: u32 = 40;
        const ATTACK_RELEASE_BIT: u32 = 31;
        let mut source = crate::combat::test_support::test_source();
        source.item_stats.push((
            gear::tests::SWORD.to_owned(),
            nw_content::combat::DEFAULT_WEAPON_ID.to_owned(),
        ));
        let data = nw_content::combat::CombatData::build(
            source,
            &nw_content::combat::CombatRows::default(),
        )
        .expect("combat")
        .with_player_attacks(crate::combat::test_support::test_player_attacks())
        .with_player_sequences(PlayerSequences::of_parts(
            vec![slayer::tests::attacks(
                crate::combat::test_support::TEST_SWORD_STANCE,
                (AttackSlot::First, SWORD_PRESS, PRESS_STATE, PRESS_MARKER),
                SWORD_LIGHT,
                None,
            )],
            Vec::new(),
        ));
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        combat.data = Arc::new(data);
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let a = connection(1);
        let entity = world.by_connection[&a];
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .spawned = true;
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let view = LookDir {
            yaw: 0.0,
            pitch: 0.3,
        };
        let attack_record = |counter, bit| {
            let mut slots = STANDING_SLOTS;
            slots[ATTACK_SLOT] |= 1_u64 << bit;
            camera_record(counter, at, view, [0.0; 2], slots)
        };
        let records = [
            attack_record(RELEASE_COUNTER, ATTACK_RELEASE_BIT),
            attack_record(PRESS_COUNTER, ATTACK_PRESS_BIT),
        ];
        let _ = world.move_from_input(&a, &records, NOW + OWN_CARD_DELAY_MS + 33);
        world.attack_input(&a, &records, NOW + OWN_CARD_DELAY_MS + 33);
        let sequence_bytes = |sequence: u64| {
            nw_messages::wire::Writer::new()
                .prefixed(sequence)
                .expect("prefix")
                .finish()
        };
        let sequences = |world: &SimWorld, outgoing: &[Outgoing], who: &ConnectionRef| {
            alc_children(&states_of(world, outgoing, who, 1))
                .into_iter()
                .filter(|(child, _)| *child == SEQUENCE)
                .map(|(_, bytes)| bytes)
                .collect::<Vec<_>>()
        };
        let first = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 33);
        assert!(
            sequences(&world, &first.messages, &a).contains(&sequence_bytes(SWORD_LIGHT)),
            "the tap starts the light attack: {:?}",
            sequences(&world, &first.messages, &a)
        );
        let _ = world.move_from_input(
            &a,
            &[camera_record(
                NEXT_COUNTER,
                at,
                view,
                [0.0; 2],
                STANDING_SLOTS,
            )],
            NOW + OWN_CARD_DELAY_MS + 66,
        );
        let later = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 66);
        assert!(
            sequences(&world, &later.messages, &a).contains(&sequence_bytes(SWORD_LIGHT)),
            "the next own state keeps the light: {:?}",
            sequences(&world, &later.messages, &a)
        );
    }

    #[test]
    fn another_player_sees_the_hit_and_the_death_in_the_same_tick() {
        const HIT: u32 = 100;
        const LETHAL: u32 = 100_000;
        let mut world = two_players();
        let b = connection(2);
        let entity = world.player_by_number(1).expect("player");
        let max = world
            .world
            .get::<Vitals>(entity)
            .expect("vitals")
            .health
            .max();
        world.apply_hit(1, crate::mobs::mob_entity(0), HIT, 0, NOW + 1);
        let hit = tick(&mut world, NOW + 33);
        let health = |states: &[MemberState]| {
            states.iter().find_map(|state| match state {
                MemberState::Vitals(vitals) => Some(vitals.slot_0?),
                _ => None,
            })
        };
        let after = health(&states_of(&world, &hit.messages, &b, 1)).expect("the hit");
        assert_eq!(after.health_amount, Some(attack::amount_of(max - HIT)));
        world.apply_hit(1, crate::mobs::mob_entity(0), LETHAL, 0, NOW + 34);
        let death = tick(&mut world, NOW + 66);
        let dead = health(&states_of(&world, &death.messages, &b, 1)).expect("the death");
        assert_eq!(dead.health_amount, Some(0.0));
        assert!(dead.vitals_data.is_some_and(|data| data.is_dead()));
    }

    #[test]
    fn another_player_sees_a_weapon_drawn() {
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        for (number, x) in [(1, CELL_M / 2.0), (2, CELL_M / 2.0 + 5.0)] {
            let mut admit = admit_at(number, x, true);
            admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
            let entity = world.player_by_number(number).expect("player");
            world
                .world
                .get_mut::<Vitals>(entity)
                .expect("vitals")
                .spawned = true;
        }
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .and_then(|mut player| Some(player.gear.as_mut()?.draw(0, NOW, 0)))
            .expect("drawn");
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS + 33);
        let seen = states_of(&world, &outgoing.messages, &connection(2), 1);
        assert!(
            seen.iter()
                .any(|state| matches!(state, MemberState::Paperdoll(_))),
            "the paperdoll with the drawn weapon: {seen:?}"
        );
    }

    #[test]
    fn a_player_of_the_sim_next_door_is_seen_whole() {
        const GHOST: u64 = 9;
        let mut world = world_of("sim-a", settings(MANY, MAX_PLAYERS));
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 2.0);
        let ghost = Ghost {
            entity: GHOST,
            position: Point {
                x: BORDER_X + 1.0,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: Some(PlayerGhost {
                look: Some(SAVED_LOOK),
                action: Some(nw_bus::GhostSlayer {
                    state: Some(0x1a),
                    started: Some(0x28c5),
                    sequence: 2794,
                    second_started: None,
                    second_playing: None,
                    second_stopped: false,
                }),
                ..replica::tests::source().ghost()
            }),
        };
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW);
        let card = tick(&mut world, NOW);
        let carded = states_of(&world, &card.messages, &connection(1), GHOST);
        assert!(
            carded.iter().any(|state| matches!(
                state,
                MemberState::Appearance(look) if look.look() == Some(PlayerLook::of_choices(SAVED_LOOK))
            )),
            "its look: {carded:?}"
        );
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW + 33);
        let next = tick(&mut world, NOW + 33);
        let alc = alc_children(&states_of(&world, &next.messages, &connection(1), GHOST));
        assert!(
            alc.iter().any(|(child, _)| *child == 13),
            "its stance: {alc:?}"
        );
    }

    #[test]
    fn a_crowd_goes_out_by_priority_within_the_budget() {
        const CROWD: u64 = 80;
        let mut world = world_of("sim-a", settings(MANY, CROWD as u32));
        for number in 1..=CROWD {
            #[allow(clippy::cast_precision_loss, reason = "a small crowd")]
            join(&mut world, number, number as f32 * 0.2);
        }
        tick(&mut world, NOW);
        // Past the cards: the viewer gets at most the budget of others in one tick, the ones it
        // waited longest for next.
        let viewer = connection(1);
        let others_in = |world: &SimWorld, outgoing: &[Outgoing]| -> HashSet<u64> {
            outgoing
                .iter()
                .filter(|out| out.connection == viewer && out.channel == REPLICATION_CHANNEL)
                .flat_map(|out| &out.envelopes)
                .flat_map(|bytes| groups_in(world, &viewer, &bundle_in(bytes)))
                .map(|(number, _)| number)
                .filter(|number| *number != 1)
                .collect()
        };
        let mut seen = HashSet::new();
        for step in 1..=4_u64 {
            let outgoing = tick(&mut world, NOW + 33 * step).messages;
            let others = others_in(&world, &outgoing);
            assert!(
                others.len() <= replica::REMOTE_GROUPS_PER_TICK,
                "{} others in one tick",
                others.len()
            );
            seen.extend(others);
        }
        assert!(
            seen.len() > replica::REMOTE_GROUPS_PER_TICK,
            "everyone in turn"
        );
    }

    #[test]
    fn the_own_card_wears_the_starter_kit_and_a_handoff_keeps_it() {
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find(SlotUpdate::is_local_player)
            .expect("own group");
        let expected = Gear::starter(
            &gear::tests::kits(),
            admit.character,
            Some(gear::tests::BACKSTORY),
        )
        .expect("gear")
        .states();
        let paperdoll = own
            .members
            .iter()
            .find(|member| member.state.type_index() == PAPERDOLL_TYPE_INDEX)
            .map(|member| member.state.clone());
        assert_eq!(
            paperdoll,
            Some(MemberState::Paperdoll(Box::new(expected.paperdoll)))
        );
        let player = world
            .world
            .query::<&Player>()
            .iter(&world.world)
            .next()
            .expect("player");
        assert_eq!(
            player.backstory.as_deref(),
            Some(gear::tests::BACKSTORY),
            "a handoff offer carries it on"
        );
    }

    /// A world of `level` with the test kits and one player wearing its starter kit.
    fn world_with_kit_player(level: LevelSpec, x: f32) -> SimWorld {
        kit_world_with(level, admit_at(1, x, true))
    }

    /// A world of `level` with the test kits and the player of `admit`, of [`gear::tests::BACKSTORY`].
    fn kit_world_with(level: LevelSpec, mut admit: Admit) -> SimWorld {
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut level_settings = settings(MANY, MAX_PLAYERS);
        level_settings.level = level;
        let mut world = SimWorld::new(
            level_settings,
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        world
    }

    #[test]
    fn a_player_leaves_the_tutorial_without_the_sword_and_with_its_class_bag() {
        let mut at_exit = admit_at(1, TUTORIAL_EXIT.x, true);
        at_exit.position = Point::from(TUTORIAL_EXIT);
        let mut world = kit_world_with(TUTORIAL_LEVEL, at_exit);
        let carries = |world: &mut SimWorld, item_id: &str| {
            world
                .world
                .query::<&Player>()
                .iter(&world.world)
                .next()
                .and_then(|player| player.gear.as_ref())
                .expect("gear")
                .carried()
                .iter()
                .filter(|item| item.item_id == item_id)
                .count()
        };
        assert_eq!(
            carries(&mut world, gear::tests::SWORD),
            1,
            "the login kit's sword"
        );
        assert_eq!(carries(&mut world, gear::tests::STAFF), 0);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&connection(1));
        assert_eq!(
            tick(&mut world, card_at + 33).handoffs.len(),
            1,
            "a player at the exit without the tutorial quest (a skip) leaves"
        );
        assert_eq!(
            carries(&mut world, gear::tests::SWORD),
            0,
            "the sword stays behind"
        );
        assert_eq!(
            carries(&mut world, gear::tests::STAFF),
            1,
            "the beach bag it never opened gives the class weapon"
        );
    }

    fn give_flint(world: &mut SimWorld) {
        let flint = gear::tests::kits()
            .item(gear::tests::FLINT)
            .expect("flint")
            .clone();
        let mut query = world.world.query::<&mut Player>();
        let mut player = query.iter_mut(&mut world.world).next().expect("player");
        assert!(
            player
                .gear
                .as_mut()
                .expect("gear")
                .add(&flint, 1, ItemReason::GmGive)
        );
    }

    #[test]
    fn items_are_saved_when_they_change_and_at_a_leave() {
        let mut world = world_with_kit_player(settings(MANY, MAX_PLAYERS).level, CELL_M / 2.0);
        assert_eq!(world.positions()[0].items, None, "nothing changed yet");
        give_flint(&mut world);
        let saved = world.positions()[0].items.clone().expect("changed items");
        assert!(saved.iter().any(|item| item.item_id == gear::tests::FLINT));
        assert_eq!(world.positions()[0].items, None, "taken once");
        let departure = world.leave(&connection(1)).expect("left");
        assert_eq!(departure.items, Some(saved), "a leave saves every item");
    }

    #[test]
    fn the_tutorial_saves_no_items() {
        let mut world = world_with_kit_player(TUTORIAL_LEVEL, nw_sim_core::TUTORIAL_START.x);
        give_flint(&mut world);
        assert_eq!(world.positions()[0].items, None);
        assert_eq!(world.leave(&connection(1)).expect("left").items, None);
    }

    /// A loot table `id` whose entries `cells` (item, threshold of 100,000) drop alone.
    fn loot_rows(id: &str, cells: &[(&str, &str)]) -> Vec<LootRow> {
        const MAX_ROLL: i64 = 100_000;
        let row = |id: String, cells: Vec<(u32, String)>, and_or: Option<&str>, max_roll| LootRow {
            id,
            and_or: and_or.map(str::to_owned),
            conditions: None,
            max_roll,
            trigger_limit_on_visit: false,
            cells: cells.into_iter().collect(),
            ..LootRow::default()
        };
        let column = |value: &dyn Fn(&(&str, &str)) -> String| -> Vec<(u32, String)> {
            (1..).zip(cells.iter().map(value)).collect()
        };
        vec![
            row(
                id.to_owned(),
                column(&|(item, _)| (*item).to_owned()),
                Some("AND"),
                None,
            ),
            row(format!("{id}_Qty"), column(&|_| "1".to_owned()), None, None),
            row(
                format!("{id}_Probs"),
                column(&|(_, threshold)| (*threshold).to_owned()),
                None,
                Some(MAX_ROLL),
            ),
        ]
    }

    /// A world whose test mob type drops loot table `loot_table` of `tables`, with player 1 (the
    /// test kits) at the mob.
    fn loot_world(loot_table: &str, tables: LootTables) -> SimWorld {
        loot_world_at(loot_table, tables, None)
    }

    /// [`loot_world`] with the test mob type's `LootDropChance` `chance`.
    fn loot_world_at(loot_table: &str, tables: LootTables, chance: Option<f64>) -> SimWorld {
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(CELL_M / 2.0)].into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                loot: tables,
                mob_loot: MobLoot::build([MobLootRow {
                    vitals_id: TEST_MOB.to_owned(),
                    table: Some(loot_table.to_owned()),
                    tags: None,
                    chance,
                }]),
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        world
    }

    /// The loot table of [`limited_flint_world`].
    const FLINT_TABLE: &str = "BoarLoot";
    /// A weekly reset, `LimitExpireSeconds` and `MaxLimitMult` of the flint's limit.
    const WEEKLY_EXPIRE_S: i64 = 604_800;

    /// A [`loot_world`] whose table always drops the flint, which a weekly loot limit of 1
    /// holds (retail clock: Tuesday 09:00 UTC).
    fn limited_flint_world() -> SimWorld {
        use nw_content::loot_limits::{LimitRow, LootLimitRules, LootLimits};
        use nw_content::resets::{ResetClock, ServerRegion};
        let tables = LootTables::build(LootSource {
            rows: loot_rows(FLINT_TABLE, &[(gear::tests::FLINT, "0")]),
            bucket_items: Vec::new(),
        });
        let mut world = loot_world(FLINT_TABLE, tables);
        Arc::make_mut(&mut world.content).loot_limits = Some(LootLimitRules {
            limits: LootLimits::build([LimitRow {
                id: gear::tests::FLINT,
                count_limit: 1,
                expire_seconds: WEEKLY_EXPIRE_S,
                max_limit_mult: WEEKLY_EXPIRE_S,
                replicated: true,
            }]),
            clock: ResetClock {
                region: ServerRegion::UsEast,
            },
        });
        world
    }

    /// The loot limit counts of the loot tracker members waiting for player `number`.
    fn limit_members(
        world: &mut SimWorld,
        number: u64,
    ) -> Vec<Vec<nw_messages::loot::LootLimitEntry>> {
        let entity = world.player_by_number(number).expect("player");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .extra_members
            .iter()
            .filter_map(|member| match &member.state {
                MemberState::LootTracker(state) => {
                    state.limits.as_ref().map(|limits| limits.elements.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The quest of [`dust_world`].
    const DUST_QUEST: &str = "02A_Side02_01_Secrets";
    /// The item a kill of the test mob drops for [`DUST_QUEST`].
    const DUST: &str = "02A_Side02_BoneDust";

    /// A [`loot_world`] whose test mob, a Lost with no loot table, drops [`DUST`] for each
    /// player on [`DUST_QUEST`].
    fn dust_world() -> SimWorld {
        use crate::objectives::{KillTypes, TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        const QUEST: &str = DUST_QUEST;
        let mut world = loot_world(FLINT_TABLE, LootTables::default());
        let mut content = (*world.content).clone();
        content.mob_loot = MobLoot::default();
        content.kill_types = KillTypes::build([(TEST_MOB.to_owned(), format!("{TEST_MOB},Lost"))]);
        content.kits = gear::tests::kits_with(&[(DUST, "Resource+Quest")]);
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: QUEST.to_owned(),
                root: "Dust".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![TaskRow {
                task_id: "Dust".to_owned(),
                kind: "TaskHaveAndReturnItems".to_owned(),
                item_name: Some(DUST.to_owned()),
                item_drop_vc: Some("Lost".to_owned()),
                item_drop_probability: Some(100),
                target_qty: Some(5),
                ..TaskRow::default()
            }]),
        );
        world.content = Arc::new(content);
        world
    }

    #[test]
    fn a_kill_drops_the_quest_item_of_a_have_and_return_task_into_its_loot_bag() {
        // Retail Secrets of the Earth (2026-10-02): each `02A_Side02_BoneDust` came with a loot
        // bag use (kind 28) of a killed Lost, 30 to 50 ms before its task counted.
        let mut world = dust_world();
        let mob = crate::mobs::mob_entity(0);
        world.drop_loot(mob, 1, NOW);
        assert_eq!(
            world.bags.counts(),
            (0, 0),
            "a mob type without a table and no quest drops nothing"
        );
        world.start_quest(1, DUST_QUEST, NOW).expect("quest");
        world.drop_loot(mob, 1, NOW);
        assert_eq!(world.bags.items_for(1), [vec![(DUST.to_owned(), 1)]]);
    }

    /// Undying (T354): a kill credit from the sim next door drops this sim's player its own bag
    /// at the corpse, with its quest item, which its loot tracker lists and it may take.
    #[test]
    fn a_kill_credit_from_the_other_sim_drops_its_players_bag_here() {
        let mut world = dust_world();
        world.start_quest(1, DUST_QUEST, NOW).expect("quest");
        let mob = crate::mobs::mob_entity(0);
        let place = Point {
            x: CELL_M / 2.0,
            y: 10.0,
            z: 50.0,
        };
        let kill = nw_bus::KillCredit {
            from: slot("sim-b").id,
            // A mob of the other sim: no mob of this sim has its number.
            mob: crate::mobs::mob_entity(4_000),
            vitals_id: world.mobs.vitals_of(mob).expect("vitals"),
            category_id: None,
            level: world.mobs.level(mob).expect("level"),
            corpse: place,
            spawn: place,
            credited: 1,
            players: vec![1],
            killer: Some(1),
        };
        world.kill_credit_in(&kill, NOW);
        assert_eq!(world.bags.items_for(1), [vec![(DUST.to_owned(), 1)]]);
        let entity = world.player_by_number(1).expect("player");
        assert!(
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .extra_members
                .iter()
                .any(|member| matches!(member.state, MemberState::LootTracker(_))),
            "the loot tracker lists the bag"
        );
    }

    /// Retail `EXP-The-Dynasty-Shipyard`: a group member that hit the summoner without the
    /// killing hit got its own bag with its quest item. A kill drops a bag for the killer and
    /// each hitting player, none for a player with no hits.
    #[test]
    fn a_kill_drops_a_quest_bag_for_each_hitting_player() {
        const HELPER: u64 = 2;
        const IDLE: u64 = 3;
        let mut world = dust_world();
        for number in [HELPER, IDLE] {
            world
                .admit(&admit_at(number, CELL_M / 2.0, true), NOW, SERVER_TIME)
                .expect("admit");
        }
        for number in [1, HELPER, IDLE] {
            world.start_quest(number, DUST_QUEST, NOW).expect("quest");
        }
        let mob = crate::mobs::mob_entity(0);
        let credit = world.mobs.get(mob).expect("mob").health.max().div_ceil(100);
        for number in [1, HELPER] {
            world.note_mob_damage(mob, number, credit);
        }
        let dust = [vec![(DUST.to_owned(), 1)]];
        world.drop_loot(mob, 1, NOW);
        assert_eq!(world.bags.items_for(1), dust, "the killer's bag");
        assert_eq!(
            world.bags.items_for(HELPER),
            dust,
            "the hitting player's own bag"
        );
        assert!(
            world.bags.items_for(IDLE).is_empty(),
            "no bag for a player with no hits"
        );
    }

    #[test]
    fn a_loot_limit_holds_back_an_item_after_its_count() {
        let mut world = limited_flint_world();
        let mob = crate::mobs::mob_entity(0);
        world.drop_loot(mob, 1, NOW);
        assert_eq!(
            world.bags.counts(),
            (1, 1),
            "the first kill drops the flint"
        );
        let shown = limit_members(&mut world, 1);
        assert_eq!(shown.len(), 1, "the bag and the count go in one member");
        assert_eq!(
            (shown[0][0].key, shown[0][0].count),
            (
                nw_formats::objectstream::lowercase_crc32(gear::tests::FLINT),
                1
            )
        );
        assert_eq!(
            shown[0][0].first_ns, shown[0][0].ends_ns,
            "at its limit the count shows its end (retail newchar entry)"
        );
        world.drop_loot(mob, 1, NOW);
        assert_eq!(
            world.bags.counts(),
            (2, 1),
            "the limit of 1 is reached: the second roll gives nothing to loot"
        );
        assert_eq!(
            limit_members(&mut world, 1).len(),
            1,
            "a roll that counted nothing sends no new count"
        );
    }

    /// The progression of a character that saved one: experience, coins, an achievement bit
    /// and the flint's count, which ends a week after the test's server time.
    fn saved_progression() -> PlayerProgression {
        const ACHIEVEMENT_BIT: u32 = 15_317;
        let counted_ns = gear::unix_ns(SERVER_TIME);
        let week_ns = u64::try_from(WEEKLY_EXPIRE_S).expect("week") * NS_PER_SECOND;
        // Still ahead of this server time, so arrival keeps the saved refresh.
        let refresh_ns = counted_ns + week_ns;
        PlayerProgression {
            experience: 1_250,
            coins: 375,
            achievements: vec![ACHIEVEMENT_BIT],
            loot_limits: vec![nw_bus::LootLimitCount {
                limit_id: gear::tests::FLINT.to_lowercase(),
                count: 1,
                counted_ns,
                ends_ns: refresh_ns,
            }],
            arena: nw_bus::PlayerArena {
                next_base_refresh_ns: refresh_ns,
                next_mutated_refresh_ns: refresh_ns,
                next_group_trial_refresh_ns: refresh_ns,
                ..nw_bus::PlayerArena::default()
            },
            masteries: BTreeMap::new(),
            attributes: Vec::new(),
            weapon_points: Vec::new(),
            travel: nw_bus::PlayerTravel::default(),
            ..PlayerProgression::default()
        }
    }

    /// Nanoseconds in one second.
    const NS_PER_SECOND: u64 = 1_000_000_000;

    #[test]
    fn a_login_keeps_the_saved_progression_and_a_save_round_takes_its_changes() {
        const JOINER: u64 = 2;
        const MORE_COINS: u64 = 25;
        let mut world = limited_flint_world();
        world.server_ms = SERVER_TIME;
        let mut admit = admit_at(JOINER, CELL_M / 2.0, true);
        admit.progression = saved_progression();
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let entity = world.player_by_number(JOINER).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!((player.experience, player.coins), (1_250, 375));
        assert_eq!(player.progression(), saved_progression());
        assert_eq!(
            limit_members(&mut world, JOINER).len(),
            1,
            "the login state lists the counts"
        );
        let unsaved = |world: &mut SimWorld| {
            world
                .positions()
                .into_iter()
                .find(|departure| departure.character == admit.character)
                .expect("departure")
                .progression
        };
        assert_eq!(unsaved(&mut world), None, "the database has it");
        world.drop_loot(crate::mobs::mob_entity(0), JOINER, NOW);
        assert_eq!(
            world.bags.counts(),
            (1, 0),
            "the saved count holds the flint back after the login"
        );
        world.world.get_mut::<Player>(entity).expect("player").coins += MORE_COINS;
        let changed = unsaved(&mut world).expect("a change");
        assert_eq!(changed.coins, 375 + MORE_COINS);
        assert_eq!(unsaved(&mut world), None, "taken once");
        let departure = world.leave(&admit.connection).expect("left");
        assert_eq!(
            departure.progression,
            Some(changed),
            "a logout saves the whole progression"
        );
    }

    #[test]
    fn a_login_comes_back_with_its_saved_vitals_cooldowns_pvp_wish_turns_and_bait() {
        const JOINER: u64 = 2;
        const MANA_MILLI: u32 = 42_500;
        const STAMINA_MILLI: u32 = 30_000;
        const ABILITY: u32 = 0x5e1c_77a0;
        const ENDED_ABILITY: u32 = 0x0bad_f00d;
        const KEY: u8 = 1;
        const LEFT_MS: u64 = 12_000;
        const STONE: &str = "puzzlestone_a";
        const BAIT: &str = "FishingBaitT2";
        // A server clock some days after 2000-01-01, so the saved times before it are valid.
        const SERVER_MS: u64 = 846_118_000_000;
        let server_us = SERVER_MS * 1_000;
        let mut world = limited_flint_world();
        world.server_ms = SERVER_MS;
        world.last_now_ms = NOW;
        let mut admit = admit_at(JOINER, CELL_M / 2.0, true);
        admit.progression = PlayerProgression {
            vitals: Some(nw_bus::VitalsAtSave {
                health: 0,
                mana_milli: MANA_MILLI,
                stamina_milli: STAMINA_MILLI,
            }),
            ability_cooldowns: vec![
                nw_bus::PlayerAbilityCooldown {
                    ability: ABILITY,
                    key: KEY,
                    start_us: server_us - 3_000_000,
                    end_us: server_us + LEFT_MS * 1_000,
                },
                nw_bus::PlayerAbilityCooldown {
                    ability: ENDED_ABILITY,
                    key: 0,
                    start_us: server_us - 9_000_000,
                    end_us: server_us - 1_000_000,
                },
            ],
            pvp_wanted: true,
            cyclic_turns: BTreeMap::from([(STONE.to_owned(), 3)]),
            fishing_bait: Some(BAIT.to_owned()),
            ..saved_progression()
        };
        world.admit(&admit, NOW, SERVER_MS).expect("admit");
        let entity = world.player_by_number(JOINER).expect("player");
        let vitals = world.world.get::<Vitals>(entity).expect("vitals");
        assert_eq!(
            vitals.health.current(),
            0,
            "a player saved dead comes back dead"
        );
        assert!(vitals.fallen(), "and may respawn");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        assert_eq!(to_milli(player.abilities.mana.current), MANA_MILLI);
        assert_eq!(to_milli(player.stamina.current()), STAMINA_MILLI);
        assert!(player.pvp_wait.is_pending() && !player.pvp_flagged);
        assert_eq!(player.cyclic_turns.get(STONE), Some(&3));
        assert_eq!(player.fishing.bait(), Some(BAIT));
        let changes = player.abilities.take_cooldown_changes();
        assert_eq!(
            changes.len(),
            1,
            "only the running cooldown comes back: {changes:?}"
        );
        assert_eq!(changes[0].0, usize::from(KEY));
        assert_eq!(changes[0].1.end_us, server_us + LEFT_MS * 1_000);
        // Once the client has the health, the save holds the same state again.
        player.health_sent = Some(0);
        let carried = player.progression();
        assert_eq!(
            carried.vitals,
            Some(nw_bus::VitalsAtSave {
                health: 0,
                mana_milli: MANA_MILLI,
                stamina_milli: STAMINA_MILLI,
            })
        );
        assert_eq!(
            carried.ability_cooldowns,
            admit.progression.ability_cooldowns[..1]
        );
        assert!(carried.pvp_wanted);
        assert_eq!(carried.cyclic_turns, admit.progression.cyclic_turns);
        assert_eq!(carried.fishing_bait.as_deref(), Some(BAIT));
    }

    #[test]
    fn a_handoff_carries_the_progression_and_the_taker_saves_it() {
        let mut old = world();
        old.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut admit = admit_at(1, BORDER_X + 50.0, true);
        admit.progression = saved_progression();
        old.admit(&admit, NOW, SERVER_TIME).expect("admit");
        tick(&mut old, NOW);
        let offer = tick_offer(&mut old);
        assert_eq!(
            offer.progression,
            saved_progression(),
            "the offer carries it"
        );
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let taken = new.player_by_number(1).expect("player");
        assert_eq!(
            new.world
                .get::<Player>(taken)
                .expect("player")
                .progression(),
            saved_progression(),
            "without a level change the taker keeps the carried achievements"
        );
        assert_eq!(
            new.positions()[0].progression,
            Some(saved_progression()),
            "the sender may not have saved it: the taker's first round does"
        );
        assert_eq!(new.positions()[0].progression, None);
    }

    #[test]
    fn a_handoff_s_items_and_quests_are_saved_by_the_taker_and_its_flags_stay() {
        // The sender saves nothing at a handoff: a change of the last seconds before it (the
        // tutorial's whole kit, which the tutorial never saves) is in the database only when the
        // taker's first round saves it. The client sends its PvP toggle and auto-pin setting
        // once; the taker keeps them.
        let mut old = world();
        old.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        old.admit(&admit_at(1, BORDER_X + 50.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = old.player_by_number(1).expect("player");
        {
            let mut player = old.world.get_mut::<Player>(entity).expect("player");
            player.pvp_flagged = true;
            player.auto_pin = false;
        }
        tick(&mut old, NOW);
        let offer = tick_offer(&mut old);
        assert!(
            offer.pvp_flagged && !offer.auto_pin,
            "the offer carries both"
        );
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let taken = new.player_by_number(1).expect("player");
        let player = new.world.get::<Player>(taken).expect("player");
        assert!(player.pvp_flagged, "still flagged");
        assert!(!player.auto_pin, "still no auto-pin");
        let first = new.positions().remove(0);
        assert_eq!(
            first.items, offer.items,
            "the taker's first round saves the items"
        );
        assert_eq!(first.quests, Some(offer.quests.clone()), "and the quests");
        let second = new.positions().remove(0);
        assert_eq!(
            (second.items, second.quests),
            (None, None),
            "once, until they change"
        );
    }

    #[test]
    fn the_remote_config_multiplies_experience_and_caps_the_wallet() {
        use super::encounter::Order;
        use nw_content::gameplay_config::{GameplayConfig, XpMultipliers};
        use nw_content::rewards::KillExperience;
        /// `RewardData` level 1 `KillExperience` (content bundle 25810808).
        const LEVEL_ONE_KILL: u32 = 10;
        /// Retail: 20 per tutorial kill (tutorial note, section 8).
        const RETAIL_KILL: u32 = 20;
        /// Below two quest rewards of 225 coins.
        const CAP: u64 = 300;
        let mut world = beach_world();
        let content = Arc::make_mut(&mut world.content);
        content.gameplay = GameplayConfig {
            xp: XpMultipliers {
                character: 2.0,
                progression: HashMap::new(),
            },
            wallet_cap: Some(CAP),
            ..GameplayConfig::default()
        };
        content.kill_experience = KillExperience::build([(1, i64::from(LEVEL_ONE_KILL))]);
        let wallet = |world: &SimWorld| {
            let entity = world.by_connection[&connection(1)];
            let player = world.world.get::<Player>(entity).expect("player");
            (player.coins, player.experience)
        };
        let (coins, experience) = wallet(&world);
        world.carry_out(1, vec![Order::KillExperience(1)], NOW);
        assert_eq!(wallet(&world), (coins, experience + RETAIL_KILL));
        world.fire_game_event(1, "01_skinningknife_success", NOW);
        assert_eq!(
            wallet(&world),
            ((coins + 225).min(CAP), experience + RETAIL_KILL + 2 * 275),
            "a quest reward's experience is doubled too"
        );
        world.fire_game_event(1, "01_skinningknife_success", NOW);
        assert_eq!(wallet(&world).0, CAP, "the wallet stops at its cap");
    }

    #[test]
    fn ten_thousand_kills_drop_a_bag_each_with_the_simulated_loot() {
        const KILLS: u32 = 10_000;
        const TABLE: &str = "WolfLoot";
        /// An AND entry drops when the roll reaches it: 30 % of the rolls.
        const POTION_CHANCE: f64 = 0.3;
        /// One percentage point.
        const MAX_GAP: f64 = 0.01;
        let tables = LootTables::build(LootSource {
            rows: loot_rows(TABLE, &[(gear::tests::POTION, "70000")]),
            bucket_items: Vec::new(),
        });
        let mut world = loot_world(TABLE, tables.clone());
        let entity = world.by_connection[&connection(1)];
        for _ in 0..KILLS {
            world.drop_loot(crate::mobs::mob_entity(0), 1, NOW);
            if let Some(mut player) = world.world.get_mut::<Player>(entity) {
                player.extra_members.clear();
            }
        }
        let (bags, owned) = world.bags.counts();
        assert_eq!(bags, KILLS as usize, "every kill drops a bag");
        let kill_rate = owned as f64 / f64::from(KILLS);
        // The simulator with the sim's own dice: the kills roll the same numbers.
        let mut dice = Dice::new(test_combat().seed);
        let levels = LootContext {
            enemy: Some(nw_content::loot::loot_level(TEST_LEVEL)),
            content: Some(nw_content::loot::loot_level(TEST_LEVEL)),
            player: None,
            poi: None,
            tags: &[],
            reached_limits: &[],
        };
        let simulated = (0..KILLS)
            .filter(|_| {
                !tables
                    .roll(TABLE, levels, &mut |below| dice.below(below))
                    .items
                    .is_empty()
            })
            .count();
        assert_eq!(owned, simulated, "the kills roll as the simulator does");
        assert!((kill_rate - POTION_CHANCE).abs() <= MAX_GAP, "{kill_rate}");
    }

    #[test]
    fn a_kill_rolls_its_table_at_its_types_loot_drop_chance() {
        const KILLS: u32 = 10_000;
        const TABLE: &str = "SailorLoot";
        /// The corrupted sailors' `LootDropChance` (retail: 11.1 % of 3,020 kills rolled loot).
        const DROP_CHANCE: f64 = 0.1;
        const MAX_GAP: f64 = 0.01;
        let tables = LootTables::build(LootSource {
            rows: loot_rows(TABLE, &[(gear::tests::POTION, "0")]),
            bucket_items: Vec::new(),
        });
        // The config's loot drop multiplier: 1.0 keeps the data's chance, 2.0 doubles it.
        for multiplier in [1.0, 2.0] {
            let mut world = loot_world_at(TABLE, tables.clone(), Some(DROP_CHANCE));
            world.combat.loot_drop_multiplier = multiplier;
            let entity = world.by_connection[&connection(1)];
            for _ in 0..KILLS {
                world.drop_loot(crate::mobs::mob_entity(0), 1, NOW);
                if let Some(mut player) = world.world.get_mut::<Player>(entity) {
                    player.extra_members.clear();
                }
            }
            let (bags, owned) = world.bags.counts();
            assert_eq!(bags, KILLS as usize, "every kill still drops a bag");
            let rate = owned as f64 / f64::from(KILLS);
            assert!(
                (rate - DROP_CHANCE * multiplier).abs() <= MAX_GAP,
                "multiplier {multiplier}: {rate}"
            );
        }
    }

    #[test]
    fn a_killed_mobs_bag_lists_shows_and_gives_its_items() {
        const TABLE: &str = "BoarLoot";
        const INTERACTION: u64 = 9;
        const ACCEPTED: u8 = 1;
        const REFUSED: u8 = 2;
        const TICK_MS: u64 = 33;
        let tables = LootTables::build(LootSource {
            rows: loot_rows(TABLE, &[(gear::tests::FLINT, "0")]),
            bucket_items: Vec::new(),
        });
        let mut world = loot_world(TABLE, tables);
        let who = connection(1);
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let own_states = |world: &SimWorld, messages: &[Outgoing]| -> Vec<MemberState> {
            bundle_of(messages, &who)
                .map(|bundle| groups_in(world, &who, &bundle))
                .unwrap_or_default()
                .into_iter()
                .filter(|(number, _)| *number == 1)
                .flat_map(|(_, update)| update.members)
                .map(|member| member.state)
                .collect()
        };
        let tracked = |states: &[MemberState]| -> Vec<nw_messages::TrackedLoot> {
            states
                .iter()
                .filter_map(|state| match state {
                    MemberState::LootTracker(tracker) => tracker.loot.clone(),
                    _ => None,
                })
                .flat_map(|list| list.elements)
                .collect()
        };
        let flint_in_bag = |world: &SimWorld| -> u32 {
            world
                .world
                .get::<Player>(world.by_connection[&who])
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|item| item.item_id == gear::tests::FLINT)
                .map(|item| item.quantity)
                .sum()
        };

        let killed_at = spawn_at + TICK_MS;
        world.drop_loot(crate::mobs::mob_entity(0), 1, killed_at);
        let dropped = tick(&mut world, killed_at).messages;
        let entries = tracked(&own_states(&world, &dropped));
        assert_eq!(entries.len(), 1, "the tracker lists the bag");
        assert_eq!(entries[0].state, nw_messages::LOOT_ROLLED);
        let bag = entries[0].bag;
        let cards: Vec<nw_messages::GdeMetadataReplicatedState> = bundle_of(&dropped, &who)
            .map(|bundle| groups_in(&world, &who, &bundle))
            .unwrap_or_default()
            .into_iter()
            .flat_map(|(_, update)| update.members)
            .filter_map(|member| match member.state {
                MemberState::GdeMetadata(card) => Some(card),
                _ => None,
            })
            .filter(|card| card.gde_ref == Some(bag))
            .collect();
        assert_eq!(cards.len(), 1, "the bag's card goes with the kill");

        world
            .facet_message(
                &who,
                ClientFacetMsg::SetReplicateStorage {
                    header: nw_messages::FacetHeader::of(0, 1),
                    storage: bag,
                },
                killed_at + TICK_MS,
            )
            .expect("storage");
        let shown = tick(&mut world, killed_at + TICK_MS).messages;
        let storages: Vec<nw_messages::StoredItems> = own_states(&world, &shown)
            .into_iter()
            .filter_map(|state| match state {
                MemberState::GlobalStorage(storage) => storage.storages,
                _ => None,
            })
            .flat_map(|list| list.elements)
            .collect();
        assert_eq!(storages.len(), 1);
        assert_eq!(storages[0].storage, bag);
        let flint_index = gear::tests::kits()
            .item(gear::tests::FLINT)
            .expect("flint")
            .item_index;
        assert_eq!(
            storages[0]
                .items
                .iter()
                .map(|item| (item.item_index, item.quantity))
                .collect::<Vec<_>>(),
            [(flint_index, 1)]
        );

        let request = InteractionRequest {
            target: bag,
            target_entity: statics::facet_of(&bag[..8].try_into().expect("prefix")),
            interaction: INTERACTION,
            kind: LOOT_KIND,
            gatherable: None,
        };
        let opened_at = killed_at + 2 * TICK_MS;
        world.interact(&who, request, b"@ui_loot", opened_at);
        let taken = tick(&mut world, opened_at).messages;
        let answers: Vec<(u8, Vec<u8>)> = messages_to(&taken, 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::InteractionValidated(answer) => Some((answer.status, answer.name)),
                _ => None,
            })
            .collect();
        assert_eq!(answers, [(ACCEPTED, b"@inv_DroppedItems".to_vec())]);
        assert_eq!(flint_in_bag(&world), 1, "the item went into the bag");
        let states = own_states(&world, &taken);
        assert_eq!(
            tracked(&states)
                .iter()
                .map(|loot| loot.state)
                .collect::<Vec<_>>(),
            [nw_messages::LOOT_TAKEN]
        );
        assert!(states.iter().any(|state| matches!(
            state,
            MemberState::GlobalStorage(storage)
                if storage.storages.as_ref().is_some_and(|list| list.elements.is_empty())
        )));

        world.interact(
            &who,
            InteractionRequest {
                interaction: INTERACTION + 1,
                ..request
            },
            &[],
            opened_at + TICK_MS,
        );
        let again = tick(&mut world, opened_at + TICK_MS).messages;
        assert!(
            messages_to(&again, 1).iter().any(|message| matches!(
                message,
                ServerMessage::InteractionValidated(answer) if answer.status == REFUSED
            )),
            "a taken bag is refused"
        );
        assert_eq!(flint_in_bag(&world), 1, "taken once");
    }

    const QUEST: &str = "Q_FetchFlint";
    const REPEATABLE_QUEST: &str = "Q_Daily";
    /// The timer of the test quests' one task, in seconds.
    const QUEST_SECONDS: f64 = 1.0;
    const QUEST_TIMER_MS: u64 = 1_000;
    /// Side quests (`Type` `Journey`).
    const SIDE_QUEST: &str = "Q_Truffles";
    const OTHER_SIDE_QUEST: &str = "Q_Honey";
    const JOURNEY: &str = "Journey";
    /// A quest whose only task is a storage interact (the vault step of `12A_MSQ_03`).
    const VAULT_QUEST: &str = "Q_Vault";
    /// A quest whose one step tracks [`QUEST`] (`TaskObjective`, as the weapon quest chains).
    const TRACKER_QUEST: &str = "Q_Tracker";
    const STORAGE_TAG: &str = "SettlementStorage";
    /// The retail Monarch's Bluffs settlement capital and the facet entity its storage
    /// interaction names (vault capture 2026-09-27).
    const SETTLEMENT_GUID: &str = "f7763200-249e-87c4-1784-526151dd3c56";
    const SETTLEMENT_FACET: u64 = 0xE0F2_6061_7543_BB93;
    const STORAGE_INTERACTION: u64 = 0x4007_a812_6cc6_f492;
    /// A town board mission (retail 3819 of `CookingProjectId_1_FishingSalmonLargeT1_1`) on the
    /// template `CM_procurer_acquire_X_items`, here with flint.
    const MISSION: &str = "CookingProjectId_1_FishingSalmonLargeT1_1";
    const MISSION_CRC: u32 = 0x469e_c58c;
    const MISSION_TEMPLATE: &str = "CM_procurer_acquire_X_items";
    const MISSION_TERRITORY: u16 = 16;
    const MISSION_FLINT: u32 = 3;
    /// The retail town board's raw id (board capture 2026-06-13).
    const BOARD: [u8; nw_messages::wire::RAW_ID_LEN] =
        [75, 101, 126, 26, 104, 224, 108, 159, 0, 0, 0, 0, 0, 0, 0, 0];

    /// A world with the test kits, two one-timer quests (one repeatable, both giving flint) and
    /// one player wearing its kit.
    fn quest_world() -> SimWorld {
        quest_world_with(nw_content::gameplay_config::GameplayConfig::default())
    }

    /// The quest world with the remote config keys `gameplay`.
    fn quest_world_with(gameplay: nw_content::gameplay_config::GameplayConfig) -> SimWorld {
        quest_world_of(gameplay, nw_content::interact_tags::InteractTags::default())
    }

    /// The quest world with the remote config keys `gameplay` and the level objects' interact
    /// tags `interact_tags`.
    fn quest_world_of(
        gameplay: nw_content::gameplay_config::GameplayConfig,
        interact_tags: nw_content::interact_tags::InteractTags,
    ) -> SimWorld {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            duration: (kind == "TaskTimer").then_some(QUEST_SECONDS),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let objective = |id: &str, root: &str, repeatable: bool| ObjectiveRow {
            id: id.to_owned(),
            root: root.to_owned(),
            reward_item: Some(gear::tests::FLINT.to_owned()),
            reward_quantity: Some(2),
            repeatable,
            ..ObjectiveRow::default()
        };
        let side = |id: &str| ObjectiveRow {
            kind: JOURNEY.to_owned(),
            ..objective(id, "q_root", false)
        };
        let quests = QuestBook::build(
            [
                objective(QUEST, "q_root", false),
                objective(REPEATABLE_QUEST, "q_root", true),
                side(SIDE_QUEST),
                side(OTHER_SIDE_QUEST),
                objective(VAULT_QUEST, "q_vault_root", false),
                objective(TRACKER_QUEST, "q_track_root", false),
                ObjectiveRow {
                    id: MISSION_TEMPLATE.to_owned(),
                    root: "m_root".to_owned(),
                    kind: "Mission".to_owned(),
                    ..ObjectiveRow::default()
                },
            ],
            TaskBook::new(vec![
                task("q_root", "ConsecutiveTaskContainer", &["q_wait"]),
                task("q_wait", "TaskTimer", &[]),
                task("q_vault_root", "ConsecutiveTaskContainer", &["q_vault"]),
                task("q_track_root", "ConsecutiveTaskContainer", &["q_track"]),
                TaskRow {
                    item_name: Some(QUEST.to_owned()),
                    ..task("q_track", "TaskObjective", &[])
                },
                TaskRow {
                    interact_tag: Some(STORAGE_TAG.to_owned()),
                    ..task("q_vault", "TaskInteract", &[])
                },
                task(
                    "m_root",
                    "ConsecutiveTaskContainer",
                    &["m_have", "m_return"],
                ),
                TaskRow {
                    target_qty: Some(1),
                    ..task("m_have", "TaskHaveAndReturnItems", &[])
                },
                TaskRow {
                    interact_tag: Some("ReturnToGiver".to_owned()),
                    ..task("m_return", "TaskInteract", &[])
                },
            ]),
        )
        .with_missions([crate::player_content::MissionRow {
            id: MISSION.to_owned(),
            objective: MISSION_TEMPLATE.to_owned(),
            territory: MISSION_TERRITORY,
            items: Some(gear::tests::FLINT.to_owned()),
            items_count: Some(i64::from(MISSION_FLINT)),
            ..crate::player_content::MissionRow::default()
        }]);
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                gameplay,
                interact_tags,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        tick(&mut world, NOW);
        world
    }

    /// Retail `Hivefactionquests` at 40.974 s: a faction board offers missions of the player's
    /// faction and of the board's territory, keeps them until they expire, and a take sends the
    /// element taken and starts the mission.
    #[test]
    fn a_faction_board_offers_its_missions_and_a_take_starts_one() {
        use crate::player_content::MissionRow;
        use nw_content::mission_weights::{FACTION_PVE_BUCKET, MissionWeights};
        use nw_messages::list_delta::ReplicatedList;
        const COVENANT: u8 = 3;
        const TERRITORY: u16 = 6;
        const HUNT: &str = "FM_C_Hunt_0607";
        const PROVIDER: [u8; nw_bus::MISSION_BOARD_ID_LEN] = [7; nw_bus::MISSION_BOARD_ID_LEN];
        const EXPIRATION_MS: u64 = 300_000;
        let mut world = quest_world();
        let hunt = |id: &str, faction: &str| MissionRow {
            id: id.to_owned(),
            objective: MISSION_TEMPLATE.to_owned(),
            required_faction: Some(faction.to_owned()),
            items: Some(gear::tests::FLINT.to_owned()),
            items_count: Some(1),
            goal_type: "hunt".to_owned(),
            ..MissionRow::default()
        };
        {
            let content = Arc::make_mut(&mut world.content);
            content.quests = std::mem::take(&mut content.quests).with_missions([
                hunt(HUNT, "Covenant"),
                hunt("FM_C_Hunt_0801", "Covenant"),
                hunt("FM_M_Hunt_0607", "Marauder"),
                MissionRow {
                    levels: (Some(60), None),
                    ..hunt("FM_C_Hunt_0660", "Covenant")
                },
            ]);
            content.mission_weights = MissionWeights::new([(FACTION_PVE_BUCKET, 1, "Hunt", 1)]);
        }
        let entity = world.player_by_number(1).expect("player");
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.faction.faction = COVENANT;
            player.territories = vec![TERRITORY];
        }
        let (expiration_ns, offers) = world.faction_offers(entity, PROVIDER, NOW);
        assert_eq!(offers.len(), 1, "its faction, its territory, its level");
        assert_eq!(
            offers[0].mission,
            nw_formats::objectstream::lowercase_crc32(HUNT)
        );
        assert!(offers[0].available);
        assert_eq!(
            world.faction_offers(entity, PROVIDER, NOW + EXPIRATION_MS - 1),
            (expiration_ns, offers.clone()),
            "the same offers until they expire"
        );
        world.take_faction_mission(1, faction_board::Taken::Index(0), NOW + 1);
        assert!(
            world
                .quests_of_player(1)
                .iter()
                .any(|quest| quest.def.id == HUNT),
            "the mission runs"
        );
        let player = world.world.get::<Player>(entity).expect("player");
        let change = player
            .extra_members
            .iter()
            .rev()
            .find_map(|member| match &member.state {
                MemberState::ObjectiveInteractor(state) => state.missions.clone(),
                _ => None,
            })
            .expect("the board's change");
        let ReplicatedList::Changes(changes) = change else {
            panic!("the taken element alone: {change:?}");
        };
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].index, 0);
        assert!(!changes[0].value.available && changes[0].value.taken_at_ns > 0);
        assert_eq!(changes[0].value.instance, offers[0].instance);
        let (_, later) = world.faction_offers(entity, PROVIDER, NOW + EXPIRATION_MS);
        assert_ne!(
            later.first().map(|offer| offer.instance),
            Some(offers[0].instance),
            "new offers after the expiration"
        );
    }

    fn flint_of(world: &mut SimWorld) -> u32 {
        world
            .departures()
            .pop()
            .and_then(|departure| departure.items)
            .unwrap_or_default()
            .iter()
            .filter(|stack| stack.item_id == gear::tests::FLINT)
            .map(|stack| stack.quantity)
            .sum()
    }

    #[test]
    fn a_quest_object_s_detection_sphere_sets_off_its_event_for_a_player_on_the_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook, QuestObjects};
        use nw_content::gathering::DetectionSpheres;
        use nw_formats::objectstream::lowercase_crc32;
        use nw_world::records::GatherablePoint;
        /// Retail `9401_befriendhorse`: the torch, its game event and its sphere (build 25810808).
        const TORCH: &str = "94_BeastTorch";
        const TORCH_EVENT: &str = "94_BeastTorch_interact";
        const TORCH_RADIUS_M: f32 = 9.0;
        const TORCH_QUEST: &str = "q_torch";
        /// The torch stands 20 m east of the player's admit place.
        const TORCH_X: f32 = CELL_M / 2.0 + 20.0;
        /// 8.9 m from the torch, as the retail player at 133.69 s.
        const INSIDE_X: f32 = TORCH_X - 8.9;
        const TICK_MS: u64 = 33;
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [ObjectiveRow {
                id: TORCH_QUEST.to_owned(),
                root: "t_root".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                task("t_root", "ConsecutiveTaskContainer", &["t_torch"]),
                TaskRow {
                    kill_enemy_type: Some("94_BeastTorch_Interact".to_owned()),
                    target_qty: Some(1),
                    ..task("t_torch", "TaskGameEvent", &[])
                },
            ]),
        );
        let gatherables = Gatherables::build([Gatherable {
            id: TORCH.to_owned(),
            gather_ms: 4_000,
            respawn_ms: (10_000, 15_000),
            loot_table: None,
            loot_container: true,
            tradeskill: None,
            tool_required: false,
            by_hand: true,
            game_event: Some(TORCH_EVENT.to_owned()),
            animation: None,
        }]);
        let quest_objects = QuestObjects::build(
            &[GatherablePoint {
                gatherable_id: lowercase_crc32(TORCH),
                position: [TORCH_X, 10.0, 50.0],
                ..GatherablePoint::default()
            }],
            &gatherables,
            &DetectionSpheres::build([(TORCH.to_owned(), TORCH_RADIUS_M)]),
            &HashSet::from([TORCH_EVENT.to_lowercase()]),
            &[],
        );
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                gatherables,
                quest_objects,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        world.start_quest(1, TORCH_QUEST, NOW).expect("start");
        tick(&mut world, NOW + TICK_MS);
        let torch_done = |world: &SimWorld| world.quests_of_player(1)[0].run.is_done("t_torch");
        assert!(!torch_done(&world), "20 m away: outside the sphere");
        let entity = world.by_connection[&connection(1)];
        let inside = Position {
            x: INSIDE_X,
            y: 10.0,
            z: 50.0,
        };
        world.place_player(entity, inside, None, Placement::Stand, NOW + TICK_MS);
        tick(&mut world, NOW + 2 * TICK_MS);
        assert!(
            torch_done(&world),
            "the way into the sphere set off the torch's event"
        );
    }

    #[test]
    fn a_quest_s_success_event_counts_for_another_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        /// Retail `09A_S5_SavePrivateer` waits for the success event of the quest before it.
        const SUCCESS: &str = "09A_S5_Success";
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [
                ObjectiveRow {
                    id: "q_first".to_owned(),
                    root: "t_first".to_owned(),
                    success_event: Some(SUCCESS.to_owned()),
                    ..ObjectiveRow::default()
                },
                ObjectiveRow {
                    id: "q_after".to_owned(),
                    root: "t_after".to_owned(),
                    ..ObjectiveRow::default()
                },
            ],
            TaskBook::new(vec![
                task("t_first", "ConsecutiveTaskContainer", &[]),
                task("t_after", "ConsecutiveTaskContainer", &["t_wait"]),
                TaskRow {
                    kill_enemy_type: Some(SUCCESS.to_owned()),
                    target_qty: Some(1),
                    ..task("t_wait", "TaskGameEvent", &[])
                },
            ]),
        );
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        world.start_quest(1, "q_after", NOW).expect("start");
        world.start_quest(1, "q_first", NOW).expect("start");
        world.complete_quest(1, "q_first");
        let after = world
            .quests_of_player(1)
            .iter()
            .find(|quest| quest.def.id == "q_after")
            .expect("the quest after");
        assert!(after.run.is_done("t_wait"), "the success event counted");
    }

    #[test]
    fn a_food_s_status_effect_fires_its_game_event_for_the_quest() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::item_rules::Consumable;
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        use nw_formats::objectstream::lowercase_crc32;
        /// Retail mount food (build 25810808): `MountConsum_GruelT0` adds this effect, whose
        /// `GameEventID` the step `9401_TutorialFood` counts.
        const FOOD_EFFECT: &str = "Status_Mount_GrantRidingXP_Small";
        const FOOD_EVENT: &str = "Mount_GrantRidingXP_Small";
        const FOOD_QUEST: &str = "q_feed";
        let task = |id: &str, kind: &str, children: &[&str]| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            sub_tasks: children.iter().map(|child| (*child).to_owned()).collect(),
            ..TaskRow::default()
        };
        let quests = QuestBook::build(
            [ObjectiveRow {
                id: FOOD_QUEST.to_owned(),
                root: "t_root".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                task("t_root", "ConsecutiveTaskContainer", &["t_feed"]),
                TaskRow {
                    kill_enemy_type: Some(FOOD_EVENT.to_owned()),
                    target_qty: Some(1),
                    ..task("t_feed", "TaskGameEvent", &[])
                },
            ]),
        );
        let status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: vec![EffectSourceRow {
                status_id: FOOD_EFFECT.to_owned(),
                game_event: Some(FOOD_EVENT.to_owned()),
                ..EffectSourceRow::default()
            }],
            ..StatusEffectSource::default()
        });
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            test_combat(),
            Arc::new(PlayerContent {
                kits: gear::tests::kits(),
                quests,
                status_effects,
                ..PlayerContent::default()
            }),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        tick(&mut world, NOW);
        world.start_quest(1, FOOD_QUEST, NOW).expect("start");
        let entity = world.by_connection[&connection(1)];
        let food = Consumable {
            id: "MountConsum_GruelT0".to_owned(),
            cooldown: None,
            effects: Vec::new(),
            disabled_in_combat: false,
            status_effects: vec![lowercase_crc32(FOOD_EFFECT)],
            potency: 1.0,
            duration_override_ms: None,
            use_tag: None,
            mount_only: false,
            required_inactive_limit: None,
            remove_categories: Vec::new(),
        };
        world.add_consumable_effects(entity, &food, NOW);
        assert!(
            world.quests_of_player(1)[0].run.is_done("t_feed"),
            "the food's effect fired its game event"
        );
    }

    #[test]
    fn a_quest_starts_runs_out_gives_its_reward_and_is_done() {
        let mut world = quest_world();
        assert_eq!(
            world.start_quest(1, "NoSuchQuest", NOW),
            Err(QuestRefusal::NoQuest)
        );
        assert_eq!(world.start_quest(1, "q_fetchflint", NOW), Ok(()));
        assert_eq!(
            world.start_quest(1, QUEST, NOW),
            Err(QuestRefusal::Active),
            "not twice at once"
        );
        let saved = world.positions()[0]
            .quests
            .clone()
            .expect("a start is saved");
        assert_eq!(saved.active.first().map(|(id, _)| id.as_str()), Some(QUEST));
        assert_eq!(world.positions()[0].quests, None, "taken once");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        assert_eq!(flint_of(&mut world), 2, "the reward is in the bag");
        let done = world.positions()[0]
            .quests
            .clone()
            .expect("the end is saved");
        assert!(done.active.is_empty());
        assert_eq!(done.done, [QUEST]);
        assert_eq!(world.start_quest(1, QUEST, NOW), Err(QuestRefusal::Done));
        assert_eq!(world.start_quest(1, REPEATABLE_QUEST, NOW), Ok(()));
    }

    /// A GM reset (`!questreset`) takes a done quest off the done list and clears the
    /// achievements of the quest and of its unlock step, so the quest starts again from its
    /// first step; a running quest leaves the running quests; a quest never taken is refused.
    #[test]
    fn a_reset_quest_starts_again_without_its_achievements() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        const RESET_QUEST: &str = "Q_Reset";
        const DONE_MARK: &str = "Q_Reset_Done";
        const STEP_MARK: &str = "Q_Reset_Step";
        const FIRST_BIT: u32 = 100;
        let mut world = quest_world();
        let content = Arc::make_mut(&mut world.content);
        content.achievements = AchievementIndexes::build(
            (FIRST_BIT..)
                .zip([DONE_MARK, STEP_MARK])
                .map(|(bit, id)| (id.to_owned(), bit)),
        );
        let task = |id: &str, kind: &str| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            ..TaskRow::default()
        };
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: RESET_QUEST.to_owned(),
                root: "r_root".to_owned(),
                achievement: Some(DONE_MARK.to_owned()),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                TaskRow {
                    sub_tasks: vec!["r_unlock".to_owned(), "r_wait".to_owned()],
                    ..task("r_root", "ConsecutiveTaskContainer")
                },
                TaskRow {
                    item_name: Some(STEP_MARK.to_owned()),
                    ..task("r_unlock", "TaskUnlockAchievement")
                },
                TaskRow {
                    duration: Some(QUEST_SECONDS),
                    ..task("r_wait", "TaskTimer")
                },
            ]),
        );
        world.achievement_rules = AchievementRules::of(
            &world.content.achievements,
            &world.content.archetype_unlocks,
        );
        let entity = world.player_by_number(1).expect("player");
        let has = |world: &SimWorld, achievement: &str| {
            world.world.get::<Player>(entity).is_some_and(|player| {
                player
                    .flow
                    .has_achievement(&world.achievement_rules, achievement)
            })
        };
        let done = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .map(|player| player.done_quests.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            world.reset_quest(1, RESET_QUEST),
            Err(QuestRefusal::NotTaken)
        );
        assert_eq!(
            world.reset_quest(1, "NoSuchQuest"),
            Err(QuestRefusal::NoQuest)
        );
        world.start_quest(1, RESET_QUEST, NOW).expect("start");
        assert!(has(&world, STEP_MARK), "the unlock step ran");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        assert!(has(&world, DONE_MARK));
        assert_eq!(done(&world), [RESET_QUEST]);
        assert_eq!(
            world.start_quest(1, RESET_QUEST, NOW + QUEST_TIMER_MS),
            Err(QuestRefusal::Done)
        );
        assert_eq!(world.reset_quest(1, RESET_QUEST), Ok(()));
        assert!(done(&world).is_empty());
        assert!(!has(&world, DONE_MARK) && !has(&world, STEP_MARK));
        let saved = world.positions()[0]
            .quests
            .clone()
            .expect("the reset is saved");
        assert!(saved.done.is_empty() && saved.active.is_empty());
        world
            .start_quest(1, RESET_QUEST, NOW + QUEST_TIMER_MS)
            .expect("taken again");
        assert_eq!(world.reset_quest(1, RESET_QUEST), Ok(()), "a running one");
        assert!(world.quests_of_player(1).is_empty());
        assert!(!has(&world, STEP_MARK));
        assert_eq!(
            world.start_quest(1, RESET_QUEST, NOW + QUEST_TIMER_MS),
            Ok(())
        );
    }

    /// Undying: a GM finish (`!questdone`) ends a quest at once, running or not taken yet: the
    /// unlock step that waits behind a timer sets its achievement, and the quest joins the done
    /// list with its own achievement and its reward; a done quest and an unknown one are refused.
    #[test]
    fn a_finished_quest_is_done_with_its_unlocks_and_reward() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        use nw_content::achievements::AchievementIndexes;
        const FINISH_QUEST: &str = "Q_Finish";
        const DONE_MARK: &str = "Q_Finish_Done";
        const STEP_MARK: &str = "Q_Finish_Step";
        const FIRST_BIT: u32 = 100;
        let mut world = quest_world();
        let content = Arc::make_mut(&mut world.content);
        content.achievements = AchievementIndexes::build(
            (FIRST_BIT..)
                .zip([DONE_MARK, STEP_MARK])
                .map(|(bit, id)| (id.to_owned(), bit)),
        );
        let task = |id: &str, kind: &str| TaskRow {
            task_id: id.to_owned(),
            kind: kind.to_owned(),
            ..TaskRow::default()
        };
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: FINISH_QUEST.to_owned(),
                root: "f_root".to_owned(),
                achievement: Some(DONE_MARK.to_owned()),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                TaskRow {
                    sub_tasks: vec!["f_wait".to_owned(), "f_unlock".to_owned()],
                    ..task("f_root", "ConsecutiveTaskContainer")
                },
                TaskRow {
                    duration: Some(QUEST_SECONDS),
                    ..task("f_wait", "TaskTimer")
                },
                TaskRow {
                    item_name: Some(STEP_MARK.to_owned()),
                    ..task("f_unlock", "TaskUnlockAchievement")
                },
            ]),
        );
        world.achievement_rules = AchievementRules::of(
            &world.content.achievements,
            &world.content.archetype_unlocks,
        );
        let entity = world.player_by_number(1).expect("player");
        let has = |world: &SimWorld, achievement: &str| {
            world.world.get::<Player>(entity).is_some_and(|player| {
                player
                    .flow
                    .has_achievement(&world.achievement_rules, achievement)
            })
        };
        let done = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .map(|player| player.done_quests.clone())
                .unwrap_or_default()
        };
        assert_eq!(
            world.finish_quest(1, "NoSuchQuest", NOW),
            Err(QuestRefusal::NoQuest)
        );
        world.start_quest(1, FINISH_QUEST, NOW).expect("start");
        assert!(!has(&world, STEP_MARK), "the unlock waits behind the timer");
        assert_eq!(world.finish_quest(1, FINISH_QUEST, NOW), Ok(()));
        assert!(has(&world, STEP_MARK) && has(&world, DONE_MARK));
        assert_eq!(done(&world), [FINISH_QUEST]);
        assert!(world.quests_of_player(1).is_empty());
        let saved = world.positions()[0]
            .quests
            .clone()
            .expect("the finish is saved");
        assert_eq!(saved.done, [FINISH_QUEST]);
        assert_eq!(
            world.finish_quest(1, FINISH_QUEST, NOW),
            Err(QuestRefusal::Done)
        );
        assert_eq!(world.reset_quest(1, FINISH_QUEST), Ok(()));
        assert_eq!(
            world.finish_quest(1, FINISH_QUEST, NOW),
            Ok(()),
            "one not taken starts and ends"
        );
        assert_eq!(done(&world), [FINISH_QUEST]);
        assert!(has(&world, STEP_MARK) && has(&world, DONE_MARK));
    }

    #[test]
    fn an_objective_task_starts_its_quest_and_ends_with_it() {
        let mut world = quest_world();
        world.start_quest(1, TRACKER_QUEST, NOW).expect("tracker");
        let saved = world.positions()[0].quests.clone().expect("saved");
        let running: Vec<&str> = saved.active.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            running,
            [TRACKER_QUEST, QUEST],
            "the step started its quest"
        );
        world.tick_quests(NOW + QUEST_TIMER_MS);
        world.tick_quests(NOW + QUEST_TIMER_MS + 1);
        let done = world.positions()[0].quests.clone().expect("the ends");
        assert!(done.active.is_empty(), "both ended: {:?}", done.active);
        assert_eq!(done.done, [QUEST, TRACKER_QUEST]);
    }

    #[test]
    fn an_objective_task_of_a_quest_done_before_is_done_at_once() {
        let mut world = quest_world();
        world.start_quest(1, QUEST, NOW).expect("main");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        world
            .start_quest(1, TRACKER_QUEST, NOW + QUEST_TIMER_MS)
            .expect("tracker");
        world.tick_quests(NOW + QUEST_TIMER_MS + 1);
        let done = world.positions()[0].quests.clone().expect("the ends");
        assert!(done.active.is_empty(), "{:?}", done.active);
        assert_eq!(done.done, [QUEST, TRACKER_QUEST]);
    }

    #[test]
    fn a_player_runs_many_quests_and_each_ends_on_its_own() {
        let mut world = quest_world();
        world.start_quest(1, QUEST, NOW).expect("main");
        world.accept_quest(1, SIDE_QUEST, None, NOW).expect("side");
        world
            .accept_quest(1, OTHER_SIDE_QUEST, None, NOW)
            .expect("other side");
        let saved = world.positions()[0].quests.clone().expect("saved");
        let running: Vec<&str> = saved.active.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(running, [QUEST, SIDE_QUEST, OTHER_SIDE_QUEST]);
        world.tick_quests(NOW + QUEST_TIMER_MS);
        assert_eq!(flint_of(&mut world), 6, "three rewards");
        let done = world.positions()[0].quests.clone().expect("the ends");
        assert!(done.active.is_empty());
        assert_eq!(done.done.len(), 3);
    }

    #[test]
    fn a_full_journal_refuses_an_accept_but_never_a_chain_start() {
        let layer = serde_json::json!({"javelin": {"objectives-max-journey": 1}});
        let stack =
            nw_content::gameplay_config::KeyStack::merge([layer.as_object().expect("object")]);
        let mut world = quest_world_with(
            nw_content::gameplay_config::GameplayConfig::from_stack(&stack).expect("keys"),
        );
        world
            .accept_quest(1, SIDE_QUEST, None, NOW)
            .expect("the first side quest");
        assert_eq!(
            world.accept_quest(1, OTHER_SIDE_QUEST, None, NOW),
            Err(QuestRefusal::Full),
            "a second Journey is over the limit of 1"
        );
        assert_eq!(
            world.accept_quest(1, QUEST, None, NOW),
            Ok(()),
            "a quest of another kind has its own limit"
        );
        assert_eq!(
            world.start_quest(1, OTHER_SIDE_QUEST, NOW),
            Ok(()),
            "the next step of a chain starts even with a full journal"
        );
    }

    #[test]
    fn an_inn_check_in_on_the_open_s_interaction_id_is_answered_once() {
        use travel::kind::{OPEN_INN, SET_SPAWN_POINT};
        /// Retail `12a_msq_02_inntutorial`: the inn's open and its check in carry one id.
        const INN_INTERACTION: u64 = 16_624_921_653_968_059_714;
        const INN: [u8; nw_messages::wire::RAW_ID_LEN] = [0x23; nw_messages::wire::RAW_ID_LEN];
        let mut world = world();
        let who = connection(1);
        world
            .admit(&admit_at(1, CELL_M / 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let spawn_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, spawn_at);
        world.heard_from(&who);
        let request = |kind| InteractionRequest {
            target: INN,
            target_entity: nw_messages::facet_of_raw_id(&INN),
            interaction: INN_INTERACTION,
            kind,
            gatherable: None,
        };
        for kind in [OPEN_INN, OPEN_INN, SET_SPAWN_POINT, SET_SPAWN_POINT] {
            world.interact(&who, request(kind), b"@inn", spawn_at);
        }
        let answered: Vec<u8> = messages_to(&tick(&mut world, spawn_at + 1).messages, 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::InteractionValidated(answer) => Some(answer.kind),
                _ => None,
            })
            .collect();
        assert_eq!(answered, [OPEN_INN, SET_SPAWN_POINT]);
    }

    #[test]
    fn a_storage_interact_ends_the_vault_step_when_the_interaction_ends() {
        let storage = [STORAGE_TAG.to_owned()];
        let tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::new(),
            [(SETTLEMENT_GUID, None, storage.as_slice())],
            [],
        );
        let mut world =
            quest_world_of(nw_content::gameplay_config::GameplayConfig::default(), tags);
        world.start_quest(1, VAULT_QUEST, NOW).expect("start");
        let who = connection(1);
        let request = InteractionRequest {
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: SETTLEMENT_FACET,
            interaction: STORAGE_INTERACTION,
            kind: item_calls::OPEN_STORAGE_KIND,
            gatherable: None,
        };
        world.interact(&who, request, b"@ui_global_storage", NOW);
        assert_eq!(
            world.quests_of_player(1).len(),
            1,
            "the step waits for the interaction's end"
        );
        let cancel = ClientFacetMsg::CancelInteraction {
            header: nw_messages::FacetHeader::of(0, 1),
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: SETTLEMENT_FACET,
            interaction: STORAGE_INTERACTION,
        };
        world.facet_message(&who, cancel, NOW).expect("cancel");
        assert!(
            world.quests_of_player(1).is_empty(),
            "the vault step ended the quest"
        );
        assert_eq!(flint_of(&mut world), 2, "its reward");
    }

    #[test]
    fn a_video_interact_is_taken_and_its_tag_counts_when_the_video_ends() {
        /// A spawned object with the tag (retail: the Galahad journal of `99B_MSQ_02`).
        const JOURNAL: u64 = 0x64bb_0ef5_075c_f8fb;
        let journal = [STORAGE_TAG.to_owned()];
        let tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::new(),
            [],
            [(JOURNAL, "", journal.as_slice())],
        );
        let mut world =
            quest_world_of(nw_content::gameplay_config::GameplayConfig::default(), tags);
        world.start_quest(1, VAULT_QUEST, NOW).expect("start");
        let who = connection(1);
        tick(&mut world, NOW + OWN_CARD_DELAY_MS);
        let request = InteractionRequest {
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: JOURNAL,
            interaction: STORAGE_INTERACTION,
            kind: PLAY_CINEMATIC_VIDEO_KIND,
            gatherable: None,
        };
        world.interact(&who, request, b"", NOW + OWN_CARD_DELAY_MS);
        let answered: Vec<(u8, u8)> =
            messages_to(&tick(&mut world, NOW + OWN_CARD_DELAY_MS + 1).messages, 1)
                .into_iter()
                .filter_map(|message| match message {
                    ServerMessage::InteractionValidated(answer) => {
                        Some((answer.kind, answer.status))
                    }
                    _ => None,
                })
                .collect();
        assert_eq!(
            answered,
            [(PLAY_CINEMATIC_VIDEO_KIND, INTERACTION_ACCEPTED)],
            "retail takes the video interaction at once"
        );
        assert_eq!(world.quests_of_player(1).len(), 1, "the video plays");
        let cancel = ClientFacetMsg::CancelInteraction {
            header: nw_messages::FacetHeader::of(0, 1),
            target: [0; nw_messages::wire::RAW_ID_LEN],
            target_entity: JOURNAL,
            interaction: STORAGE_INTERACTION,
        };
        world
            .facet_message(&who, cancel, NOW + OWN_CARD_DELAY_MS + 2)
            .expect("cancel");
        assert!(
            world.quests_of_player(1).is_empty(),
            "the step ends at the video's end"
        );
    }

    #[test]
    fn the_plan_of_a_storage_step_names_the_storage_and_its_place() {
        use nw_content::gathering::FACET_FREE_BITS;
        let storage = [STORAGE_TAG.to_owned()];
        let tags = nw_content::interact_tags::InteractTags::build(
            &HashMap::new(),
            [(SETTLEMENT_GUID, None, storage.as_slice())],
            [],
        )
        .with_places([(SETTLEMENT_GUID, [9024.0, 4102.0, 101.0])], []);
        let mut world =
            quest_world_of(nw_content::gameplay_config::GameplayConfig::default(), tags);
        world.start_quest(1, VAULT_QUEST, NOW).expect("start");
        assert_eq!(
            world.quest_plan_lines(1, VAULT_QUEST),
            [format!(
                "plan q_vault use {STORAGE_TAG} {:016x} 1 at 9024.0 4102.0 101.0",
                SETTLEMENT_FACET & !FACET_FREE_BITS
            )],
            "a player opens the nearest storage and closes it"
        );
    }

    #[test]
    fn a_town_board_mission_runs_its_template_and_ends_at_its_turn_in() {
        use nw_messages::{FacetHeader, ObjectiveInteractorClientMsg};
        let mut world = quest_world();
        let who = connection(1);
        let board = InteractionRequest {
            target: BOARD,
            target_entity: nw_messages::facet_of_raw_id(&BOARD),
            interaction: STORAGE_INTERACTION,
            kind: nw_messages::client_input::TOWN_BOARD_KIND,
            gatherable: None,
        };
        world.interact(&who, board, nw_messages::client_input::TOWN_BOARD_NAME, NOW);
        let take = ObjectiveInteractorClientMsg::SelectCommunityGoal {
            header: FacetHeader::of(0, 1),
            mission: MISSION_CRC,
            project: 0,
        };
        world.board_call(&who, take, NOW);
        let running: Vec<&str> = world
            .quests_of_player(1)
            .iter()
            .map(|quest| quest.def.id.as_str())
            .collect();
        assert_eq!(running, [MISSION], "the mission runs under its own id");
        let entity = world.player_by_number(1).expect("player");
        let record = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.quest.as_ref().map(QuestTracker::first_state))
            .and_then(|state| state.active)
            .and_then(|active| active.elements.first().cloned())
            .expect("the record");
        assert_eq!(
            record.objective,
            nw_formats::objectstream::lowercase_crc32(MISSION_TEMPLATE)
        );
        assert_eq!(record.mission, MISSION_CRC);
        assert_eq!(record.destination, BOARD);
        assert_eq!(record.origin_territory, MISSION_TERRITORY);
        assert!(record.accept_time > 0);
        world.give_loot(
            1,
            vec![(gear::tests::FLINT.to_owned(), MISSION_FLINT)],
            ItemReason::GmGive,
            NOW,
        );
        world.tick_quests(NOW);
        let instance = world
            .world
            .get::<Player>(entity)
            .and_then(|player| {
                player
                    .quest
                    .as_ref()
                    .map(|journal| journal.instance(MISSION))
            })
            .expect("instance");
        let turn_in = ObjectiveInteractorClientMsg::CompleteObjective {
            header: FacetHeader::of(0, 1),
            instance,
        };
        world.board_call(&who, turn_in, NOW);
        assert!(world.quests_of_player(1).is_empty(), "the turn-in ends it");
        assert_eq!(flint_of(&mut world), 0, "its items go back");
    }

    #[test]
    fn a_repeated_quest_is_not_active_and_done_at_once() {
        let mut world = quest_world();
        world.start_quest(1, REPEATABLE_QUEST, NOW).expect("start");
        world.tick_quests(NOW + QUEST_TIMER_MS);
        world.start_quest(1, REPEATABLE_QUEST, NOW).expect("again");
        let saved = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests)
            .expect("quests");
        assert_eq!(
            saved.active.first().map(|(id, _)| id.as_str()),
            Some(REPEATABLE_QUEST)
        );
        assert!(
            !saved.done.iter().any(|id| id == REPEATABLE_QUEST),
            "the database keeps one row per objective"
        );
    }

    #[test]
    fn a_saved_quest_resumes_at_login_and_a_changed_tree_drops_it() {
        let mut world = quest_world();
        world.start_quest(1, QUEST, NOW).expect("start");
        let saved = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests);
        let saved = saved.expect("quests");
        world.leave(&connection(1)).expect("left");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        admit.quests = saved.clone();
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let resumed = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests)
            .and_then(|quests| quests.active.into_iter().next())
            .expect("the run goes on");
        let (id, run) = saved.active.first().cloned().expect("active");
        assert_eq!((resumed.0, resumed.1.tasks), (id, run.tasks));
        world.leave(&connection(1)).expect("left");
        let (_, run) = saved.active.first().cloned().expect("active");
        admit.quests = PlayerQuests {
            active: vec![(
                QUEST.to_owned(),
                QuestRun {
                    tasks: Vec::new(),
                    ..run
                },
            )],
            ..PlayerQuests::default()
        };
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let dropped = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests);
        assert!(dropped.is_none_or(|quests| quests.active.is_empty()));
    }

    #[test]
    fn a_new_quest_lists_above_the_tracker_versions_of_the_sim_before() {
        /// The tracker version the tutorial sim left (live run 10: 0x2c).
        const TUTORIAL_TRACKER_VERSION: u64 = 0x2c;
        let mut world = quest_world();
        world.leave(&connection(1)).expect("left");
        let mut admit = admit_at(1, CELL_M / 2.0, true);
        admit.backstory = Some(gear::tests::BACKSTORY.to_owned());
        admit.quests = PlayerQuests {
            tracker_version: TUTORIAL_TRACKER_VERSION,
            ..PlayerQuests::default()
        };
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        let handed = world
            .departures()
            .pop()
            .and_then(|departure| departure.quests)
            .expect("quests");
        assert_eq!(
            handed.tracker_version, TUTORIAL_TRACKER_VERSION,
            "a handoff with no quest keeps the version"
        );
        world.start_quest(1, QUEST, NOW).expect("start");
        let shown: Vec<u64> = world
            .world
            .query::<&Player>()
            .iter(&world.world)
            .filter_map(|player| player.quest.as_ref().map(QuestTracker::version))
            .collect();
        assert!(
            shown
                .iter()
                .all(|version| *version > TUTORIAL_TRACKER_VERSION)
                && !shown.is_empty(),
            "the client drops lists below the ones it has: {shown:?}"
        );
    }

    #[test]
    fn a_taken_player_keeps_its_look() {
        let (mut old, _, _) = border_world();
        tick(&mut old, NOW);
        let mut offer = tick_offer(&mut old);
        offer.look = Some(SAVED_LOOK);
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let looks: Vec<Option<PlayerLook>> = new
            .world
            .query::<&Player>()
            .iter(&new.world)
            .map(|player| player.look)
            .collect();
        assert_eq!(looks, vec![Some(PlayerLook::of_choices(SAVED_LOOK))]);
    }

    #[test]
    fn a_login_gets_no_bundle_before_its_own_card_and_then_the_card() {
        let mut world = world_of("sim-a", settings(MANY, MAX_PLAYERS));
        world
            .admit(&admit_at(1, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let early = tick(&mut world, NOW).messages;
        assert!(
            bundle_of(&early, &connection(1)).is_none(),
            "a bundle before LevelInfoChanged is dropped as one of a previous ClientContext"
        );
        let messages = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        let bundle = bundle_of(&messages, &connection(1)).expect("bundle");
        let own_cards = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .filter(SlotUpdate::is_local_player)
            .filter(|update| update.card.is_some())
            .count();
        assert_eq!(
            own_cards, 1,
            "without the own card the client waits at WaitingForPlayerSpawn"
        );
    }

    #[test]
    fn a_lost_card_comes_again_within_a_second() {
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        let mob = crate::mobs::mob_entity(0);
        tick(&mut world, NOW);
        let cards = (1..=CARD_REFRESH_BUNDLES)
            .filter(|step| {
                next_classes_of(&mut world, NOW + 33 * step, &connection(1), mob)
                    .contains(&GDE_METADATA_TYPE_INDEX)
            })
            .count();
        assert_eq!(cards, 1, "once more in the next second of bundles");
    }

    #[test]
    fn a_dead_mob_leaves_the_bundles_and_returns_with_a_new_card() {
        const LETHAL: u32 = 100_000;
        const MOB_RESPAWN_MS: u64 = crate::config::DEFAULT_MOB_RESPAWN_MS;
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 50.0);
        let mob = crate::mobs::mob_entity(0);
        tick(&mut world, NOW);
        world.apply_hit(mob, 1, LETHAL, 0, NOW);
        assert!(next_classes_of(&mut world, NOW + 33, &connection(1), mob).is_empty());
        let back = tick(&mut world, NOW + MOB_RESPAWN_MS).messages;
        assert_eq!(classes_of(&world, &back, &connection(1), mob), CARD_CLASSES);
    }

    #[test]
    fn a_mob_that_returns_to_view_gets_a_new_spawn_card() {
        let x = CELL_M / 2.0;
        let mut combat = test_combat();
        combat.spawns = vec![test_spawn(x)].into();
        let mut world = SimWorld::new(
            settings(1, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(NoGround),
            slot("sim-a"),
            combat,
            Arc::default(),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x + 5.0);
        join(&mut world, 2, x + 4.0);
        let mob = crate::mobs::mob_entity(0);
        assert!(
            next_classes_of(&mut world, NOW, &connection(1), mob).is_empty(),
            "the nearer player takes the one place"
        );
        world.leave(&connection(2));
        assert_eq!(
            next_classes_of(&mut world, NOW + 33, &connection(1), mob),
            CARD_CLASSES
        );
        join(&mut world, 2, x + 4.0);
        assert!(next_classes_of(&mut world, NOW + 66, &connection(1), mob).is_empty());
        world.leave(&connection(2));
        assert_eq!(
            next_classes_of(&mut world, NOW + 99, &connection(1), mob),
            CARD_CLASSES,
            "a new card after it was out of view"
        );
    }

    #[test]
    fn a_ghost_mob_is_in_the_bundles() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 5.0);
        let mob = crate::mobs::mob_entity(3);
        let ghost = Ghost {
            entity: mob,
            position: Point {
                x: BORDER_X + 5.0,
                y: 10.0,
                z: 50.0,
            },
            mob: Some(MobGhost {
                health: 900,
                max_health: 1000,
                returning: false,
                vitals_id: 1,
                category_id: 2,
                level: 3,
            }),
            player: None,
        };
        world.set_ghosts(&slot("sim-b").id, vec![ghost], NOW);
        assert_eq!(
            next_classes_of(&mut world, NOW, &connection(1), mob),
            CARD_CLASSES
        );
    }

    #[test]
    fn a_player_wakes_the_mobs_near_it() {
        let x = CELL_M / 2.0;
        let mut world = world_with_spawns(vec![test_spawn(x)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world.tick(NOW, SERVER_TIME).expect("tick");
        assert_eq!(world.mob_counts()[0], (MobState::Asleep, 1));
        join(&mut world, 1, x + 5.0);
        world.tick(NOW + 33, SERVER_TIME).expect("tick");
        assert_eq!(world.mob_counts()[0], (MobState::Asleep, 0));
    }

    /// The slot values of a retail record that holds no key, and of one that holds forward
    /// (clean running capture).
    const STANDING_SLOTS: [u64; 10] = [
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0x0402_0000_0800_0000,
        0x0200_0000_0000_0000,
        0,
    ];
    const FORWARD_SLOTS: [u64; 10] = [
        0x0800_0000_4000,
        0,
        0,
        0,
        0,
        0,
        0x1_0000_0000,
        0x0402_0000_0800_0000,
        0x0200_0000_4000_0000,
        0,
    ];
    /// The boom of the test clients' camera.
    const TEST_BOOM_M: f32 = 4.0;

    /// Input record `counter` holding `slots`, of a client whose camera looks along `view` from
    /// [`TEST_BOOM_M`] behind its body at `body`, which moves at `velocity`.
    fn camera_record(
        counter: u16,
        body: Position,
        view: LookDir,
        velocity: [f32; 2],
        slots: [u64; 10],
    ) -> InputRecord {
        use nw_sim_core::camera_check::{CAMERA_LAG_S, CAMERA_RISE_M, SHOULDER_RIGHT_M};
        let (sin, cos) = view.yaw.sin_cos();
        let level = TEST_BOOM_M * view.pitch.cos();
        let camera = InputPosition::from_metres(
            body.x + level * sin + SHOULDER_RIGHT_M * cos - CAMERA_LAG_S * velocity[0],
            body.y - level * cos + SHOULDER_RIGHT_M * sin - CAMERA_LAG_S * velocity[1],
            body.z + CAMERA_RISE_M + TEST_BOOM_M * view.pitch.sin(),
        )
        .expect("finite");
        InputRecord {
            u16_after_mask: counter,
            bit_5: Some(f32::from(attack::INPUT_RECORD_MS) / 1_000.0),
            bit_6: Some([view.yaw, view.pitch]),
            bit_7: Some(camera),
            slots: nw_messages::client_input::InputSlots {
                count: 19,
                values: slots.to_vec(),
                bytes: [128; 4],
            },
            ..InputRecord::default()
        }
    }

    #[test]
    fn the_input_clock_steps_by_the_client_frame_times() {
        // Retail: 33.3 or 50.0 ms per state number. Live 2026-11-18: records in bursts left
        // stamps up to 1,132 ms old.
        const FRAME_S: f32 = 1.0 / 30.0;
        const FRAME_MS: u64 = 33;
        const ARRIVED_MS: u64 = 10_000;
        const BURST_MS: u64 = 1_200;
        let first = input_clock_after(None, FRAME_S, ARRIVED_MS);
        assert_eq!(first, ARRIVED_MS);
        // Three records arrive together: they keep most of the client's spacing, not the
        // arrival time.
        let second = input_clock_after(Some(first - 3 * FRAME_MS), FRAME_S, ARRIVED_MS);
        assert_eq!(
            second,
            ARRIVED_MS - 2 * FRAME_MS + 2 * FRAME_MS / INPUT_CLOCK_CATCH_UP_RECORDS
        );
        // The clock never runs ahead of the sim's.
        assert_eq!(
            input_clock_after(Some(first), FRAME_S, ARRIVED_MS),
            ARRIVED_MS
        );
        // After a long gap it catches up to within the lag.
        assert_eq!(
            input_clock_after(Some(first), FRAME_S, ARRIVED_MS + BURST_MS),
            ARRIVED_MS + BURST_MS - MAX_INPUT_CLOCK_LAG_MS
        );
    }

    #[test]
    fn an_input_clock_behind_the_records_catches_up() {
        // Live 2026-11-19c, player 184 after 17:36:26 UTC: records every 33 ms, stamps 65 to
        // 115 ms before their states went out for the rest of the session; retail's stamp age
        // at the viewer was -23 ms at the median.
        const FRAME_S: f32 = 1.0 / 30.0;
        const ARRIVAL_MS: [u64; 3] = [33, 33, 34];
        const SECOND_RECORDS: usize = 30;
        const MINUTE_RECORDS: usize = 1_800;
        const CAUGHT_UP_MS: u64 = 10;
        let run = |mut clock: u64, mut now_ms: u64, records: usize| {
            for record in 0..records {
                now_ms += ARRIVAL_MS[record % ARRIVAL_MS.len()];
                clock = input_clock_after(Some(clock), FRAME_S, now_ms);
            }
            now_ms - clock
        };
        let start_ms = 10_000;
        let behind = run(start_ms - MAX_INPUT_CLOCK_LAG_MS, start_ms, SECOND_RECORDS);
        assert!(behind < CAUGHT_UP_MS, "{behind} ms behind after 1 s");
        // 1/30 s frames in whole ms count 33 ms for 33.3: the clock no longer drifts to the floor.
        let behind = run(start_ms, start_ms, MINUTE_RECORDS);
        assert!(behind < CAUGHT_UP_MS, "{behind} ms behind after a minute");
    }

    #[test]
    fn the_main_hand_weapons_weigh_nothing_in_the_equip_load() {
        use nw_messages::paperdoll::slot::{
            MAIN_HAND_OPTION_1, MAIN_HAND_OPTION_2, MAIN_HAND_OPTION_3,
        };
        for slot in [MAIN_HAND_OPTION_1, MAIN_HAND_OPTION_2, MAIN_HAND_OPTION_3] {
            assert!(!EQUIP_LOAD_SLOTS.contains(&slot), "slot {slot}");
        }
        for slot in [HEAD, CHEST, HANDS, LEGS, FEET] {
            assert!(EQUIP_LOAD_SLOTS.contains(&slot), "armor slot {slot}");
        }
    }

    #[test]
    fn records_that_arrive_together_each_move_the_body_by_their_keys() {
        // A client runs east (yaw -90°), two records per input, newest first, as live: the
        // server's body follows the client's own run record by record.
        const EAST: LookDir = LookDir {
            yaw: -std::f32::consts::FRAC_PI_2,
            pitch: 0.2,
        };
        const RECORDS: u16 = 16;
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, CELL_M / 2.0);
        let entity = world.by_connection[&a];
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut client = nw_sim_core::Character::new(start);
        let mut sent = Vec::new();
        let mut last = start;
        for counter in 1..=RECORDS {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: EAST.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            sent.insert(
                0,
                camera_record(
                    counter,
                    client.position(),
                    EAST,
                    client.velocity(),
                    FORWARD_SLOTS,
                ),
            );
            if counter % 2 == 1 {
                continue;
            }
            let arrived =
                NOW + ONE_SECOND_MS + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let (result, body) = world
                .move_from_input(&a, &sent[..2], arrived)
                .expect("new records");
            assert!(result.is_ok(), "record {counter}: {result:?}");
            assert!(
                body.horizontal_distance(client.position()) < 0.05,
                "record {counter}: {body:?} vs {:?}",
                client.position()
            );
            last = body;
        }
        assert!(last.x > start.x + 1.0, "it ran east: {last:?}");
        // An old copy moves nothing.
        assert_eq!(
            world.move_from_input(&a, &sent[2..4], NOW + 2 * ONE_SECOND_MS),
            None
        );
    }

    #[test]
    fn a_player_running_into_a_mob_stops_at_its_capsule() {
        // Live 2026-11-12 16:52:28: the server's body ran through a standing pistoleer to
        // 0.14 m of its centre and stayed beyond it. Retail (443 melee hits of four ledgers,
        // `swingaim`): the own place stood 0.88 m or more from the mob in 95% of them.
        const MOB_X: f32 = CELL_M / 2.0;
        const WEST: LookDir = LookDir {
            yaw: std::f32::consts::FRAC_PI_2,
            pitch: 0.2,
        };
        /// Records of a run of 3.5 m and more: through the mob and past it.
        const RECORDS: u16 = 40;
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 3.0);
        tick(&mut world, NOW);
        let a = connection(1);
        let entity = world.by_connection[&a];
        let mob = crate::mobs::mob_entity(0);
        let mob_at = world.mobs.get(mob).expect("the mob").position;
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        // The client runs west as if nothing stood there; its camera follows its own run.
        let mut client = nw_sim_core::Character::new(start);
        let mut closest = f32::INFINITY;
        for counter in 1..=RECORDS {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: WEST.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            let record = camera_record(
                counter,
                client.position(),
                WEST,
                client.velocity(),
                FORWARD_SLOTS,
            );
            let arrived =
                NOW + ONE_SECOND_MS + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let _ = world.move_from_input(&a, &[record], arrived);
            let body = world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position();
            closest = closest.min(body.horizontal_distance(mob_at));
        }
        assert!(
            client.position().x < mob_at.x,
            "the client ran past the mob"
        );
        let touching = world.mobs.capsule(mob).radius_m + nw_sim_core::character::PLAYER_RADIUS_M;
        assert!(
            closest > touching - nw_sim_core::tracking::FOLLOW_STEP_M,
            "the body stops at the capsules' touch ({touching} m), closest {closest} m"
        );
    }

    #[test]
    fn a_running_player_gets_its_place_in_every_own_state_and_a_still_one_none() {
        // Live 2026-09-18: with no own place while running, Thorpe's intro never started (no
        // 6703); retail sends the place in every state of a run (clean running capture).
        const NORTH: LookDir = LookDir {
            yaw: 0.0,
            pitch: 0.2,
        };
        const RUN_STATES: u16 = 20;
        const STILL_STATES: u16 = 30;
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, CELL_M / 2.0);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&a);
        let entity = world.by_connection[&a];
        let start = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let mut client = nw_sim_core::Character::new(start);
        let has_place = |states: &[MemberState]| {
            alc_children(states)
                .iter()
                .any(|(child, _)| *child == POS_REL_CHILD)
        };
        let mut placed = Vec::new();
        for counter in 1..=RUN_STATES + STILL_STATES {
            let run = counter <= RUN_STATES;
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(run, false, false, false),
                    yaw: NORTH.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &NoGround,
                OCEAN_LEVEL_M,
            );
            let slots = if run { FORWARD_SLOTS } else { STANDING_SLOTS };
            let now = card_at + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
            let record = camera_record(counter, client.position(), NORTH, client.velocity(), slots);
            let _ = world.move_from_input(&a, &[record], now);
            let outgoing = tick(&mut world, now);
            placed.push(has_place(&states_of(&world, &outgoing.messages, &a, 1)));
        }
        assert!(
            placed[..usize::from(RUN_STATES)]
                .iter()
                .all(|placed| *placed),
            "every state of the run: {placed:?}"
        );
        assert!(
            placed[placed.len() - 10..].iter().all(|placed| !placed),
            "none once it stands: {placed:?}"
        );
    }

    /// The `ftue_v2` terrain under the tutorial ship (the deck is in no height map), m.
    const SHIP_TERRAIN_M: f32 = 50.0;
    /// The tutorial start standing on the test deck.
    const TUTORIAL_START_ON_SHIP: Position = nw_sim_core::TUTORIAL_START_FLOOR;
    /// Half the side of the test deck, m.
    const DECK_HALF_M: f32 = 20.0;
    /// Half the thickness of the test deck, m.
    const DECK_HALF_THICKNESS_M: f32 = 0.2;
    /// The `ftue_v2` terrain under the tutorial's move into the water, m.
    const WATER_SEABED_M: f32 = 10.82;
    /// The view of the tutorial tests' client.
    const TUTORIAL_VIEW: LookDir = LookDir {
        yaw: 0.0,
        pitch: 0.2,
    };
    /// Records that the tutorial tests' client shows the server's own place late.
    const CLIENT_LAG_RECORDS: usize = 3;
    /// Input records of the tutorial tests: the start video, a run, a rest.
    const VIDEO_RECORDS: u16 = 30;
    const RUN_RECORDS: u16 = 40;
    const REST_RECORDS: u16 = 60;

    /// The tutorial ship as the level collision gives it: a deck around the tutorial start with
    /// its top at the retail start floor, over the `ftue_v2` terrain.
    fn ship_ground() -> Arc<dyn Ground + Send + Sync> {
        use nw_world::collision::{Body, Geometry, IDENTITY_AFFINE, LevelCollision};
        use nw_world::collision_index::CollisionIndex;
        let mut place = IDENTITY_AFFINE;
        place[0][3] = TUTORIAL_START.x;
        place[1][3] = TUTORIAL_START.y;
        place[2][3] = nw_sim_core::TUTORIAL_START_FLOOR.z - DECK_HALF_THICKNESS_M;
        let collision = CollisionIndex::new(LevelCollision {
            level: TUTORIAL_LEVEL.folder.to_owned(),
            geometries: vec![Geometry::Box {
                half_extents: [DECK_HALF_M, DECK_HALF_M, DECK_HALF_THICKNESS_M],
            }],
            bodies: vec![Body { geometry: 0, place }],
            ..LevelCollision::default()
        });
        Arc::new(nw_sim_core::LevelGround::new(
            FlatGround(SHIP_TERRAIN_M),
            Arc::new(collision),
        ))
    }

    /// A tutorial world on `ground` with player 1 at the tutorial start.
    fn tutorial_world_on(ground: Arc<dyn Ground + Send + Sync>) -> SimWorld {
        tutorial_world_with(ground, Arc::default())
    }

    /// A tutorial world on `ground` with `content` and player 1 at the tutorial start.
    fn tutorial_world_with(
        ground: Arc<dyn Ground + Send + Sync>,
        content: Arc<PlayerContent>,
    ) -> SimWorld {
        let mut tutorial_settings = settings(MANY, MAX_PLAYERS);
        tutorial_settings.level = TUTORIAL_LEVEL;
        let mut combat = test_combat();
        combat.spawns = Vec::new().into();
        let mut world = SimWorld::new(
            tutorial_settings,
            WorldIds::random(0).expect("ids"),
            ground,
            slot("tut-1"),
            combat,
            content,
        );
        world.set_table(&table(&["tut-1"])).expect("table");
        let mut admit = admit_at(1, TUTORIAL_START.x, true);
        admit.position = Point::from(TUTORIAL_START);
        world.admit(&admit, NOW, SERVER_TIME).expect("admit");
        world
    }

    /// The body of player 1.
    fn body_of_first(world: &SimWorld) -> Position {
        world
            .world
            .get::<Body>(world.by_connection[&connection(1)])
            .expect("body")
            .motion
            .position()
    }

    /// The server's body of player 1 after `record` of `counter`, received at its own time.
    fn after_record(world: &mut SimWorld, counter: u16, record: InputRecord) -> Position {
        let now = NOW + u64::from(counter) * u64::from(attack::INPUT_RECORD_MS);
        let (result, body) = world
            .move_from_input(&connection(1), &[record], now)
            .expect("a new record");
        assert!(result.is_ok(), "record {counter}: {result:?}");
        body
    }

    #[test]
    fn a_new_player_stands_on_the_ship_s_deck_not_above_it() {
        // Run 13: the start 1.67 m above the deck (the client's camera point) held the player in
        // the air over the deck for the whole ship fight.
        let mut world = tutorial_world_on(ship_ground());
        let deck = nw_sim_core::TUTORIAL_START_FLOOR.z;
        // The start video: no camera follows the body.
        for counter in 1..=VIDEO_RECORDS {
            let record = InputRecord {
                bit_7: None,
                ..camera_record(
                    counter,
                    TUTORIAL_START,
                    TUTORIAL_VIEW,
                    [0.0; 2],
                    STANDING_SLOTS,
                )
            };
            let body = after_record(&mut world, counter, record);
            assert!(
                (body.z - deck).abs() < CLOSE_M,
                "record {counter}: {body:?}"
            );
        }
        // A run over the deck of the level collision: the client's own body runs on the deck,
        // its camera trailing it.
        let mut body = body_of_first(&world);
        let ground = ship_ground();
        let mut client = nw_sim_core::Character::new(body);
        for counter in VIDEO_RECORDS + 1..=VIDEO_RECORDS + RUN_RECORDS {
            client.step(
                nw_sim_core::CharacterInput {
                    intent: nw_sim_core::Intent::of_keys(true, false, false, false),
                    yaw: TUTORIAL_VIEW.yaw,
                    dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
                },
                &*ground,
                OCEAN_LEVEL_M,
            );
            let record = camera_record(
                counter,
                client.position(),
                TUTORIAL_VIEW,
                client.velocity(),
                FORWARD_SLOTS,
            );
            body = after_record(&mut world, counter, record);
            assert!(
                (body.z - deck).abs() < CLOSE_M,
                "record {counter}: {body:?}"
            );
        }
        assert!(body.y > TUTORIAL_START.y + 1.0, "it ran: {body:?}");
    }

    #[test]
    fn a_shown_fog_wall_stops_a_push_and_a_hidden_one_does_not() {
        use nw_content::ftue_entities::AssetEntity;
        use nw_world::collision::{Body, DeferredSlice, Geometry, IDENTITY_AFFINE, LevelCollision};
        /// The fog wall 3 m east of the start, 0.5 m thick and 10 m long, 4 m high.
        const WALL_EAST_M: f32 = 3.0;
        let start = TUTORIAL_START_ON_SHIP;
        let wall = [start.x + WALL_EAST_M, start.y, start.z];
        let mut place = IDENTITY_AFFINE;
        place[0][3] = wall[0];
        place[1][3] = wall[1];
        place[2][3] = wall[2] + 2.0;
        let collision = LevelCollision {
            level: TUTORIAL_LEVEL.folder.to_owned(),
            geometries: vec![Geometry::Box {
                half_extents: [0.25, 5.0, 2.0],
            }],
            bodies: Vec::new(),
            deferred: vec![DeferredSlice {
                slice: [7; 16],
                sub_id: 2,
                origin: wall,
                bodies: vec![Body { geometry: 0, place }],
                healthy: Vec::new(),
                depleted: Vec::new(),
            }],
            volumes: Vec::new(),
            ..LevelCollision::default()
        };
        let mut content = PlayerContent::default();
        content.tutorial_level.assets = vec![AssetEntity {
            asset: [7; 16],
            asset_sub_id: 2,
            retail_gde_ref: [0; 16],
            position: Some(wall),
            spawns: Vec::new(),
            changes: Vec::new(),
            despawns: Vec::new(),
        }];
        content.asset_solids = crate::asset_solids::AssetSolids::of(
            &collision,
            &Arc::new(CollisionIndex::new(collision.clone())),
            &content.tutorial_level.assets,
        );
        let mut world = tutorial_world_with(ship_ground(), Arc::new(content));
        let entity = world.player_by_number(1).expect("player");
        let mut metres = 0.0;
        while metres <= 2.0 * WALL_EAST_M {
            world.walked_floor.walked(Position {
                x: start.x + metres,
                ..start
            });
            metres += 0.25;
        }
        let to = Position {
            x: start.x + 2.0 * WALL_EAST_M,
            ..start
        };
        world.carry_out(1, vec![Order::Asset(0, Step::Show)], NOW);
        let stopped = world.push_reach(entity, start, to);
        assert!(stopped.x < wall[0], "the wall stops it: {stopped:?}");
        world.carry_out(1, vec![Order::Asset(0, Step::Hide)], NOW);
        assert!(
            (world.push_reach(entity, start, to).x - to.x).abs() < 1e-3,
            "no wall once hidden"
        );
    }

    #[test]
    fn the_move_into_the_water_drops_the_player_into_the_sea() {
        // Run 13: after the move the server's body stayed at the place 7.6 m above the sea, the
        // client hung there with it, and the walked floor kept it there.
        let mut world = tutorial_world_on(Arc::new(FlatGround(WATER_SEABED_M)));
        let water = encounter::WATER_AT;
        world.carry_out(1, vec![Order::MoveTo(water, encounter::WATER_FACING)], NOW);
        assert_eq!(body_of_first(&world), water);
        let swim = nw_sim_core::character::swim_floor(OCEAN_LEVEL_M);
        let mut shown: std::collections::VecDeque<Position> =
            std::iter::repeat_n(water, CLIENT_LAG_RECORDS).collect();
        let mut body = water;
        let mut landed = None;
        for counter in 1..=REST_RECORDS {
            shown.push_back(body);
            let client = shown.pop_front().expect("lagged places");
            let record = camera_record(counter, client, TUTORIAL_VIEW, [0.0; 2], STANDING_SLOTS);
            let next = after_record(&mut world, counter, record);
            assert!(next.z <= body.z, "record {counter}: it rose to {next:?}");
            body = next;
            if landed.is_none() && (body.z - swim).abs() < CLOSE_M {
                landed = Some(counter);
            }
        }
        assert!(landed.is_some(), "never in the water: {body:?}");
        assert!((body.z - swim).abs() < CLOSE_M, "it swims: {body:?}");
        assert_eq!(
            world.walked_floor.floor_at(water),
            None,
            "the place in the air is no floor"
        );
        // Run 15: the client stood at the swim height until its own state said deep water.
        let entity = world.player_by_number(1).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(
            player.footing.water,
            nw_sim_core::WaterDepth::Shallow,
            "the next own state tells its client to swim"
        );
        assert_ne!(player.footing, player.footing_sent, "a change to send");
    }

    #[test]
    fn a_move_inside_the_limits_is_seen_and_a_fast_one_is_refused() {
        let mut world = world();
        let (a, b) = (connection(1), connection(2));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 10.0);
        assert_eq!(
            world.move_to(&a, at(SPEED_MPS), NOW + ONE_SECOND_MS),
            Ok(GroundCheck::NoGround)
        );
        let outgoing = tick(&mut world, NOW + ONE_SECOND_MS).messages;
        let (_, seen_x) = positions_seen_by(&world, &outgoing, &b)[1];
        assert!((seen_x - SPEED_MPS).abs() < CLOSE_M);
        let far = at(SPEED_MPS * 10.0);
        let later = NOW + ONE_SECOND_MS + A_BIT_LATER_MS;
        assert_eq!(
            world.move_to(&a, far, later),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        let outgoing = tick(&mut world, later).messages;
        assert!(
            positions_seen_by(&world, &outgoing, &a)
                .iter()
                .all(|(entity, _)| *entity != 1),
            "no own position while its moves are refused"
        );
        let seen_by_b: Vec<_> = outgoing
            .iter()
            .filter(|out| out.connection == b && out.channel == REPLICATION_CHANNEL)
            .flat_map(|out| &out.envelopes)
            .flat_map(|bytes| groups_in(&world, &b, &bundle_in(bytes)))
            .filter(|(entity, _)| *entity == 1)
            .collect();
        assert!(!seen_by_b.is_empty(), "b sees a");
        // An unmoved player is an offset from the anchor b has (the last good move), with no new
        // pos10; a new one would be that move.
        assert!(
            seen_by_b
                .iter()
                .filter_map(|(_, update)| update.position)
                .all(|position| (position.x - SPEED_MPS).abs() < CLOSE_M),
            "others see the last good move"
        );
        assert_eq!(
            world.move_to(&connection(9), at(1.0), later),
            Err(MoveError::NotInWorld)
        );
        let departure = world.leave(&a).expect("left");
        assert!((departure.position.x - SPEED_MPS).abs() < CLOSE_M);
    }

    #[test]
    fn a_departure_carries_the_time_of_the_last_good_move() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        assert_eq!(world.positions()[0].moved_at_ms, NOW);
        world
            .move_to(&a, at(SPEED_MPS), NOW + ONE_SECOND_MS)
            .expect("move");
        let refused = world.move_to(&a, at(SPEED_MPS * 10.0), NOW + ONE_SECOND_MS + 1);
        assert!(refused.is_err());
        let departure = world.leave(&a).expect("left");
        assert_eq!(departure.moved_at_ms, NOW + ONE_SECOND_MS);
    }

    #[test]
    fn a_server_move_goes_out_in_three_states_in_a_row() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let card_at = NOW + OWN_CARD_DELAY_MS;
        tick(&mut world, card_at);
        world.heard_from(&a);
        let entity = world.player_by_number(1).expect("player");
        let step = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .teleport_step
        };
        world.world.get_mut::<Player>(entity).expect("player").moved = true;
        let mut steps = Vec::new();
        for n in 1..=4 {
            tick(&mut world, card_at + 33 * n);
            steps.push(step(&world));
        }
        assert_eq!(
            steps,
            [
                Some(TeleportStep::Confirm),
                Some(TeleportStep::Hold),
                None,
                None
            ],
            "Place, then Confirm, then Hold, one per bundle"
        );
    }

    #[test]
    fn a_client_without_view_angles_moves_to_each_of_its_points() {
        // The test client and the load-test bots send one point per input and number no
        // records (counter 0 in each).
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        for (step, x) in [1.0, 2.0, 3.0_f32].into_iter().enumerate() {
            let target = at(x);
            let input = nw_messages::ClientInputMsg::position(
                InputPosition::from_metres(target.x, target.y, target.z).expect("finite"),
            );
            let arrived = NOW + ONE_SECOND_MS * (1 + u64::try_from(step).expect("small"));
            let (result, body) = world
                .move_from_input(&a, &input.records, arrived)
                .expect("a point");
            assert!(result.is_ok(), "{result:?}");
            assert!(body.horizontal_distance(target) < CLOSE_M, "{body:?}");
        }
    }

    #[test]
    fn the_inventory_open_and_close_go_back_to_the_client_as_looking_through_loadout() {
        const TICK_MS: u64 = 33;
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        tick(&mut world, NOW);
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        let looking_of = |states: Vec<MemberState>| -> Vec<bool> {
            states
                .into_iter()
                .filter_map(|state| match state {
                    MemberState::PlayerComponent(state) => state.looking_through_loadout,
                    _ => None,
                })
                .collect()
        };
        // Retail newchar 2026-09-18: `04 10 01` 37 ms after the open, `04 10 00` 36 ms after
        // the close; the client closed an inventory the server never answered (live run 15).
        let mut at = NOW;
        for (looking, sent) in [(true, vec![true]), (false, vec![false]), (false, vec![])] {
            at += TICK_MS;
            world
                .facet_message(&a, loadout(looking), at)
                .expect("loadout");
            let out = tick(&mut world, at);
            assert_eq!(
                looking_of(states_of(&world, &out.messages, &a, 1)),
                sent,
                "after {looking}"
            );
        }
        let out = tick(&mut world, at + TICK_MS);
        assert!(
            looking_of(states_of(&world, &out.messages, &a, 1)).is_empty(),
            "once per change"
        );
    }

    #[test]
    fn the_inventory_camera_moves_no_body_until_it_glided_back() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let loadout = |looking| ClientFacetMsg::LookingThroughLoadout {
            header: nw_messages::FacetHeader::of(nw_messages::facet::component::PLAYER, 1),
            looking,
        };
        // The camera alone, one record per input: the body is the camera point.
        let sample = |record: u16, x: f32| {
            let camera = at(x);
            [InputRecord {
                u16_after_mask: record,
                bit_7: InputPosition::from_metres(camera.x, camera.y, camera.z),
                ..InputRecord::default()
            }]
        };
        let opened = NOW + ONE_SECOND_MS;
        world
            .facet_message(&a, loadout(true), opened)
            .expect("opened");
        // Live 2026-09-18: the inventory camera glided 3.6 m down toward the body.
        let (result, body) = world
            .move_from_input(&a, &sample(1, 1.0), opened + 1)
            .expect("a new record");
        assert_eq!(result, Ok(GroundCheck::Checked));
        assert_eq!(body, at(0.0), "the body stays while the inventory is open");
        assert_eq!(world.positions()[0].position, at(0.0));
        let closed = opened + ONE_SECOND_MS;
        world
            .facet_message(&a, loadout(false), closed)
            .expect("closed");
        let gliding = closed + LOADOUT_CAMERA_SETTLE_MS - 1;
        let _ = world.move_from_input(&a, &sample(2, 1.0), gliding);
        assert_eq!(
            world.positions()[0].position,
            at(0.0),
            "the camera still glides back"
        );
        let settled = closed + LOADOUT_CAMERA_SETTLE_MS;
        let (result, _) = world
            .move_from_input(&a, &sample(3, 1.0), settled)
            .expect("a new record");
        assert!(result.is_ok(), "{result:?}");
        let moved = world.positions()[0].position;
        assert!(
            moved.horizontal_distance(at(1.0)) < CLOSE_M && (moved.z - at(1.0).z).abs() < CLOSE_M,
            "moves count again: {moved:?}"
        );
    }

    #[test]
    fn a_move_back_never_goes_under_the_terrain() {
        /// The terrain height: the test players stand on it.
        const TERRAIN_M: f32 = 50.0;
        /// Live 2026-09-18: an estimate 1.8 m under the beach was accepted (tolerance 2 m).
        const UNDER_M: f32 = 1.8;
        /// Then the client stood 3 m under it, refused.
        const DEEP_M: f32 = 3.0;
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(FlatGround(TERRAIN_M)),
            slot("sim-a"),
            test_combat(),
            Arc::default(),
        );
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let entity = world.player_by_number(1).expect("player");
        let under = Position {
            z: TERRAIN_M - UNDER_M,
            ..at(1.0)
        };
        let first = NOW + ONE_SECOND_MS;
        assert!(
            world.move_to(&a, under, first).is_ok(),
            "within the tolerance"
        );
        let deep = Position {
            z: TERRAIN_M - DEEP_M,
            ..at(1.0)
        };
        let refused = first + 1;
        assert_eq!(
            world.move_to(&a, deep, refused),
            Err(MoveError::Refused(MoveRefusal::OffGround))
        );
        assert_eq!(
            world.move_to(&a, deep, refused + REFUSED_RESYNC_MS),
            Err(MoveError::Refused(MoveRefusal::OffGround))
        );
        assert!(world.world.get::<Player>(entity).expect("player").moved);
        assert_eq!(
            world.positions()[0].position,
            at(0.0),
            "back to the last spot on the terrain, not to the one under it"
        );
    }

    #[test]
    fn refused_moves_for_a_while_move_the_player_back() {
        let mut world = world();
        let a = connection(1);
        join(&mut world, 1, 0.0);
        let entity = world.player_by_number(1).expect("player");
        let refused_since_ms = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .refused_since_ms
        };
        let moved = |world: &SimWorld| world.world.get::<Player>(entity).expect("player").moved;
        let far = at(SPEED_MPS * 10.0);
        let first = NOW + 1;
        assert_eq!(
            world.move_to(&a, far, first),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert_eq!(refused_since_ms(&world), Some(first));
        assert!(
            !moved(&world),
            "one refused move only keeps the last good position"
        );
        let before = first + REFUSED_RESYNC_MS - 1;
        assert_eq!(
            world.move_to(&a, far, before),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert!(
            !moved(&world),
            "a short row of refused moves does not move the player"
        );
        let over = first + REFUSED_RESYNC_MS;
        assert_eq!(
            world.move_to(&a, far, over),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert!(
            moved(&world),
            "then the next own state moves the player back"
        );
        assert_eq!(refused_since_ms(&world), None, "the move-back ends the row");
        assert_eq!(
            world.move_to(&a, far, over + 1),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert_eq!(refused_since_ms(&world), Some(over + 1), "a new row starts");
        assert_eq!(
            world.move_to(&a, at(SPEED_MPS), over + REFUSED_RESYNC_MS),
            Ok(GroundCheck::NoGround)
        );
        assert_eq!(refused_since_ms(&world), None, "a good move ends the row");
    }

    #[test]
    fn an_admit_uses_the_given_entity_number() {
        let mut world = world();
        let login = world
            .admit(&admit_at(77, 0.0, true), NOW, SERVER_TIME)
            .expect("admit")
            .expect("login messages");
        assert_eq!(login.channel, MESSAGE_CHANNEL);
        assert!(login.reliable);
        /// 4970 follows the seven login messages.
        const LEFT_QUEUE_MESSAGE: usize = 1;
        assert_eq!(
            login.envelopes.len(),
            LOGIN_MESSAGE_TYPES.len() + LEFT_QUEUE_MESSAGE
        );
        let outgoing = tick(&mut world, NOW + OWN_CARD_DELAY_MS).messages;
        assert_eq!(seen_by(&world, &outgoing, &connection(77)), vec![77]);
    }

    #[test]
    fn a_spawn_tells_the_client_whether_its_account_is_in_probation() {
        for in_probation in [false, true] {
            let mut world = world_with_spawns(Vec::new());
            world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
            let admit = Admit {
                account_in_probation: in_probation,
                ..admit_at(1, CELL_M / 2.0, true)
            };
            world.admit(&admit, NOW, SERVER_TIME).expect("admit");
            tick(&mut world, NOW + OWN_CARD_DELAY_MS);
            world.heard_from(&connection(1));
            let entity = world.player_by_number(1).expect("player");
            let player = world.world.get::<Player>(entity).expect("player");
            assert!(
                player.extra_members.iter().any(|member| matches!(
                    &member.state,
                    MemberState::PlayerComponent(state)
                        if state.account_in_probation == Some(in_probation)
                )),
                "{in_probation}"
            );
        }
    }

    #[test]
    fn a_login_saved_in_the_air_arrives_on_the_ground() {
        const GROUND_M: f32 = 20.0;
        let mut world = SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(FlatGround(GROUND_M)),
            slot("sim-a"),
            test_combat(),
            Arc::default(),
        );
        let mut in_the_air = admit_at(1, 0.0, true);
        in_the_air.position.z = GROUND_M + MAX_ABOVE_GROUND_M + 1.0;
        world.admit(&in_the_air, NOW, SERVER_TIME).expect("admit");
        let departure = world.leave(&connection(1)).expect("left");
        assert_eq!(departure.position.z, GROUND_M);
    }

    #[test]
    fn a_resume_sends_no_login_messages() {
        let mut world = world();
        let login = world
            .admit(&admit_at(5, 0.0, false), NOW, SERVER_TIME)
            .expect("admit");
        assert_eq!(login, None);
        assert_eq!(world.players(), 1);
    }

    #[test]
    fn a_resume_of_a_player_that_is_here_keeps_it() {
        let mut world = world();
        let first = admit_at(1, 0.0, true);
        world.admit(&first, NOW, SERVER_TIME).expect("admit");
        world
            .move_to(&connection(1), at(SPEED_MPS), NOW + ONE_SECOND_MS)
            .expect("move");
        let resume = Admit {
            login: false,
            position: Point {
                x: 100.0,
                y: 10.0,
                z: 50.0,
            },
            ..first.clone()
        };
        assert_eq!(
            world.admit(&resume, NOW, SERVER_TIME).expect("resume"),
            None
        );
        assert_eq!(world.players(), 1);
        assert_eq!(world.positions()[0].position, at(SPEED_MPS));
        let other_entity = Admit {
            entity: 2,
            ..resume
        };
        assert!(world.admit(&other_entity, NOW, SERVER_TIME).is_err());
    }

    #[test]
    fn a_resumed_player_counts_its_handoffs_from_the_given_base() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let resumed = Admit {
            handoffs: RESUME_BASE,
            ..admit_at(1, BORDER_X + 50.0, false)
        };
        world.admit(&resumed, NOW, SERVER_TIME).expect("admit");
        let output = tick(&mut world, NOW);
        assert_eq!(output.handoffs[0].offer.handoffs, RESUME_BASE + 1);
    }

    #[test]
    fn a_resumed_player_goes_on_with_the_bundle_sequence() {
        let mut world = world();
        let resumed = Admit {
            bundles_sent: BUNDLES_BEFORE,
            ..admit_at(1, 0.0, false)
        };
        world.admit(&resumed, NOW, SERVER_TIME).expect("admit");
        let output = tick(&mut world, NOW);
        let bundle = bundle_of(&output.messages, &connection(1)).expect("bundle");
        assert_eq!(bundle.leading, Some(BUNDLES_BEFORE));
    }

    #[test]
    fn a_full_sim_refuses() {
        let mut world = world();
        for number in 1..=u64::from(MAX_PLAYERS) {
            join(&mut world, number, 0.0);
        }
        assert!(matches!(
            world.admit(&admit_at(9, 0.0, true), NOW, SERVER_TIME),
            Err(WorldError::Full)
        ));
    }

    #[test]
    fn players_see_themselves_first_and_others_inside_the_radius() {
        let mut world = world();
        let (a, b, c) = (connection(1), connection(2), connection(3));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 50.0);
        join(&mut world, 3, 500.0);
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(seen_by(&world, &outgoing, &a), vec![1, 2]);
        assert_eq!(seen_by(&world, &outgoing, &b), vec![2, 1]);
        assert_eq!(seen_by(&world, &outgoing, &c), vec![3]);
        assert!(
            outgoing
                .iter()
                .all(|out| out.channel != REPLICATION_CHANNEL || !out.reliable)
        );
    }

    /// What every connection saw in one tick: its bundle members by entity number and x.
    fn seen_by_all(world: &SimWorld, outgoing: &[Outgoing]) -> BTreeMap<u64, Vec<(u64, f32)>> {
        outgoing
            .iter()
            .filter(|out| out.channel == REPLICATION_CHANNEL)
            .map(|out| {
                (
                    out.connection.connection,
                    positions_seen_by(world, outgoing, &out.connection),
                )
            })
            .collect()
    }

    #[test]
    fn the_bundle_step_on_many_threads_gives_the_same_bundles() {
        const PLAYERS: u64 = 300;
        /// Each player sees its neighbours within the radius on both sides (four or five), so
        /// every bundle differs; a closer spacing only makes the cards of a debug build slow.
        const SPACING_M: f32 = 40.0;
        let crowd = |threads, min_players, players: u64| {
            let mut world = world_of(
                "sim-a",
                WorldSettings {
                    tick_threads: threads,
                    bundle_min_players: min_players,
                    ..settings(MANY, PLAYERS as u32)
                },
            );
            for number in 1..=players {
                join(&mut world, number, number as f32 * SPACING_M);
            }
            let messages = tick(&mut world, NOW).messages;
            seen_by_all(&world, &messages)
        };
        let one = crowd(1, MIN_PLAYERS_PER_THREAD, PLAYERS);
        assert_eq!(one.len(), PLAYERS as usize);
        assert_eq!(crowd(4, MIN_PLAYERS_PER_THREAD, PLAYERS), one);
        // Undying (T389): a low threshold, uneven chunks: 50 players on 3 threads (17, 17, 16),
        // the tick thread building the first.
        let few = crowd(1, 16, 50);
        assert_eq!(few.len(), 50);
        assert_eq!(crowd(3, 16, 50), few);
        assert_eq!(crowd(4, 16, 50), few, "3 threads: 50 / 16");
    }

    /// Undying (T389): the bytes of every message of a pile over several ticks, from worlds
    /// made alike (the same ids, dice and arrivals), on one thread and on several: the same.
    #[test]
    fn the_bundle_bytes_of_a_pile_are_the_same_on_one_and_many_threads() {
        const PLAYERS: u64 = 40;
        const TICKS: u64 = 6;
        let ids = WorldIds::random(0).expect("ids");
        let combat = test_combat();
        let admits: Vec<Admit> = (1..=PLAYERS)
            .map(|number| admit_at(number, 100.0 + number as f32 * 0.5, true))
            .collect();
        let run = |threads: usize, min_players: usize, share: bool| {
            let mut world = SimWorld::new(
                WorldSettings {
                    tick_threads: threads,
                    bundle_min_players: min_players,
                    ..settings(MANY, PLAYERS as u32)
                },
                ids.clone(),
                Arc::new(NoGround),
                slot("sim-a"),
                combat.clone(),
                Arc::default(),
            );
            world.share_remote_steps = share;
            for admit in &admits {
                world.admit(admit, NOW, SERVER_TIME).expect("admit");
                let entity = world.player_by_number(admit.entity).expect("player");
                world
                    .world
                    .get_mut::<Vitals>(entity)
                    .expect("vitals")
                    .spawned = true;
            }
            (0..TICKS)
                .map(|step| tick(&mut world, NOW + step * 33).messages)
                .collect::<Vec<_>>()
        };
        let one = run(1, MIN_PLAYERS_PER_THREAD, false);
        assert!(
            one.iter()
                .flatten()
                .filter(|out| out.channel == REPLICATION_CHANNEL)
                .count()
                >= PLAYERS as usize * 2,
            "bundles go out"
        );
        assert_eq!(run(1, MIN_PLAYERS_PER_THREAD, true), one, "shared state groups");
        assert_eq!(run(4, 8, true), one, "4 threads");
        assert_eq!(run(3, 16, true), one, "3 threads, uneven chunks");
        // Undying (t-04): the shared pieces and the old fixed chunks.
        assert_eq!(crate::tick_pool::with_pool(true, || run(4, 8, true)), one, "shared pieces");
        assert_eq!(crate::tick_pool::with_pool(false, || run(3, 16, true)), one, "fixed chunks");
    }

    /// Undying (loop3): the borrowed awake mobs give the states and the places of the full list.
    #[test]
    fn the_lean_mob_lists_are_the_mob_states() {
        let start = CELL_M / 4.0;
        let mut world = world_with_spawns(
            (0..40_u16)
                .map(|index| test_spawn(start + f32::from(index) * 2.0))
                .collect(),
        );
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, start + 10.0);
        for step in 0..20 {
            tick(&mut world, NOW + step * 33);
        }
        let full: Vec<(u64, Position, MobGhost)> = world.mobs.awake_states().collect();
        assert!(full.len() > 10, "awake mobs: {}", full.len());
        let ai = world.mobs.ai();
        let lean: Vec<(u64, Position, MobGhost)> = world
            .mobs
            .awake_with_spawns()
            .map(|(entity, mob, spawn)| (entity, mob.position, ghost_state(ai, mob, spawn)))
            .collect();
        assert_eq!(lean, full);
        let places: Vec<(u64, Position, u32)> = world
            .mob_states()
            .map(|(entity, at, state)| (entity, at, state.health))
            .collect();
        assert_eq!(world.mob_places().collect::<Vec<_>>(), places);
    }

    /// Undying (loop3): the cards of many shown mobs, their read part in chunks on the tick
    /// threads, give the bytes of the loop thread alone, tick by tick, as the mobs wake and fight.
    #[test]
    fn the_mob_cards_on_many_threads_give_the_same_bytes() {
        const MOBS: u16 = 120;
        const TICKS: u64 = 12;
        let prefab = format!(
            r#"[{{"vitals_id":{},"vitals_name":null,"asset":"{SAILOR_ASSET_HEX}","sub_id":2,
                "alc_component":5,"vitals_component":9,"first_members":[],"death_members":[],
                "seen":1}}]"#,
            nw_formats::objectstream::lowercase_crc32(TEST_MOB)
        );
        let prefabs = nw_content::mob_prefabs::MobPrefabs::parse(&prefab).expect("table");
        let (mob_looks, _) = crate::player_content::MobLooks::of(&prefabs);
        let content = Arc::new(PlayerContent {
            mob_looks,
            ..PlayerContent::default()
        });
        let ids = WorldIds::random(0).expect("ids");
        // One holder of the raw ids and one set of arrivals (their ids) for every run: the same
        // bytes in each.
        let holder = IdHolder::new();
        let start = CELL_M / 4.0;
        let admits: Vec<Admit> = (1..=4_u16)
            .map(|number| admit_at(u64::from(number), start + f32::from(number) * 80.0, true))
            .collect();
        let run = |threads: usize, chunk_min: usize| {
            let mut combat = test_combat();
            combat.spawns = (0..MOBS)
                .map(|index| test_spawn(start + f32::from(index) * 3.0))
                .collect::<Vec<_>>()
                .into();
            let mut world = SimWorld::new(
                WorldSettings {
                    tick_threads: threads,
                    ..settings(MANY, 8)
                },
                ids.clone(),
                Arc::new(NoGround),
                slot("sim-a"),
                combat,
                Arc::clone(&content),
            );
            world.card_chunk_min = chunk_min;
            world.raw_ids = holder;
            world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
            for admit in &admits {
                world.admit(admit, NOW, SERVER_TIME).expect("admit");
                let entity = world.player_by_number(admit.entity).expect("player");
                world.world.get_mut::<Vitals>(entity).expect("vitals").spawned = true;
            }
            let messages: Vec<Vec<Outgoing>> = (0..TICKS)
                .map(|step| tick(&mut world, NOW + step * 33).messages)
                .collect();
            (messages, world.mob_health_shown.len())
        };
        let one = run(1, CARD_CHUNK_MIN);
        assert!(one.1 >= usize::from(MOBS) / 2, "mobs shown: {}", one.1);
        assert_eq!(run(4, 8), one, "4 threads");
        assert_eq!(run(3, 16), one, "3 threads, uneven chunks");
        // Undying (t-04): the shared pieces and the old fixed chunks.
        assert_eq!(crate::tick_pool::with_pool(true, || run(4, 8)), one, "shared pieces");
        assert_eq!(crate::tick_pool::with_pool(false, || run(3, 16)), one, "fixed chunks");
    }

    /// Undying (t-04): the bytes of the half tick's states of a pile with inputs, from worlds
    /// made alike, on one thread, on shared pieces and on the old fixed chunks: the same.
    #[test]
    fn the_half_tick_states_are_the_same_on_one_and_many_threads() {
        const PLAYERS: u64 = 48;
        const TICKS: u64 = 5;
        const ROW: u64 = 12;
        const VIEW: LookDir = LookDir {
            yaw: 0.5,
            pitch: 0.2,
        };
        let ids = WorldIds::random(0).expect("ids");
        let combat = test_combat();
        let admits: Vec<Admit> = (1..=PLAYERS)
            .map(|number| admit_at(number, 100.0 + (number % ROW) as f32 * 2.0, true))
            .collect();
        let run = |threads: usize| {
            let mut world = SimWorld::new(
                WorldSettings {
                    tick_threads: threads,
                    bundle_min_players: 4,
                    ..settings(MANY, PLAYERS as u32)
                },
                ids.clone(),
                Arc::new(NoGround),
                slot("sim-a"),
                combat.clone(),
                Arc::default(),
            );
            for admit in &admits {
                world.admit(admit, NOW, SERVER_TIME).expect("admit");
                let entity = world.player_by_number(admit.entity).expect("player");
                world.world.get_mut::<Vitals>(entity).expect("vitals").spawned = true;
            }
            let mut halves = Vec::new();
            for step in 0..TICKS {
                let now = NOW + step * 33;
                world.tick(now, SERVER_TIME + step * 33).expect("tick");
                for number in 1..=PLAYERS {
                    let who = connection(number);
                    let entity = world.by_connection[&who];
                    let at = world.world.get::<Body>(entity).expect("body").motion.position();
                    let counter = u16::try_from(step + 1).expect("counter");
                    let record = camera_record(counter, at, VIEW, [0.0; 2], STANDING_SLOTS);
                    let _ = world.move_from_input(&who, &[record], now + 8);
                }
                halves.push(
                    world
                        .states_now(now + 16, SERVER_TIME + step * 33 + 16)
                        .expect("half"),
                );
            }
            halves
        };
        let one = run(1);
        assert!(
            one.iter().map(Vec::len).sum::<usize>() >= PLAYERS as usize,
            "half-tick states go: {}",
            one.iter().map(Vec::len).sum::<usize>()
        );
        let runs = crate::tick_pool::runs();
        assert_eq!(crate::tick_pool::with_pool(true, || run(4)), one, "shared pieces");
        assert!(crate::tick_pool::runs() > runs, "the shared pieces ran");
        let scoped = crate::tick_pool::with_mode(crate::tick_pool::Mode::Scoped, || run(4));
        assert_eq!(scoped, one, "scoped threads");
        assert_eq!(crate::tick_pool::with_pool(false, || run(3)), one, "fixed chunks");
    }

    /// Undying (loop1): the loop thread's world parts for a pile on 4 tick threads, as the loop
    /// runs them each tick: one input record of every player, the tick, and the half tick 16 ms
    /// later. Prints the mean and the worst milliseconds of each part a tick and their share of
    /// one core at 30 Hz. The test level has no ground, so an input here is cheaper than on the
    /// real level (`input_records_cost_on_the_real_open_world`). Every other half tick runs on
    /// one thread, so both kinds share the same machine load. Run with `cargo test -p sim
    /// --release --lib loop_thread_parts -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measure: prints the loop thread's world parts for piles"]
    #[allow(clippy::print_stdout, reason = "a measure")]
    #[allow(clippy::cast_precision_loss, reason = "a measure")]
    fn loop_thread_parts_of_a_pile() {
        const TICKS: u64 = 300;
        const WARM_TICKS: u64 = 30;
        const VISIBLE: usize = 200;
        const ROW: u64 = 15;
        const SPACING_M: f32 = 2.0;
        const VIEW: LookDir = LookDir {
            yaw: 0.5,
            pitch: 0.2,
        };
        let threads: usize = std::env::var("LOOP_MEASURE_THREADS")
            .ok()
            .and_then(|threads| threads.parse().ok())
            .unwrap_or(4);
        for players in [60_u64, 100, 150, 200] {
            let mut world = world_of(
                "sim-a",
                WorldSettings {
                    tick_threads: threads,
                    ..settings(VISIBLE, u32::try_from(players + 1).expect("players"))
                },
            );
            for number in 1..=players {
                join(&mut world, number, 100.0 + (number % ROW) as f32 * SPACING_M);
            }
            // Inputs, tick, half on the tick threads, half on one thread.
            let mut parts = [[0.0_f64; 4]; 2];
            let mut sent = 0_usize;
            for step in 0..TICKS + WARM_TICKS {
                let now = NOW + step * 33;
                let started = Instant::now();
                world.tick(now, SERVER_TIME + step * 33).expect("tick");
                let ticked = started.elapsed().as_secs_f64();
                // The records come between the tick and the half tick, as the clients' do.
                let started = Instant::now();
                for number in 1..=players {
                    let who = connection(number);
                    let entity = world.by_connection[&who];
                    let at = world
                        .world
                        .get::<Body>(entity)
                        .expect("body")
                        .motion
                        .position();
                    let counter = u16::try_from(step % 60_000 + 1).expect("counter");
                    let record = camera_record(counter, at, VIEW, [0.0; 2], STANDING_SLOTS);
                    let _ = world.move_from_input(&who, &[record], now + 8);
                }
                let inputs = started.elapsed().as_secs_f64();
                let serial = step % 2 == 1;
                world.settings.tick_threads = if serial { 1 } else { threads };
                let started = Instant::now();
                let half = world
                    .states_now(now + 16, SERVER_TIME + step * 33 + 16)
                    .expect("half");
                let halved = started.elapsed().as_secs_f64();
                world.settings.tick_threads = threads;
                if step < WARM_TICKS {
                    continue;
                }
                sent += half.len();
                let half_part = if serial { 3 } else { 2 };
                for (part, seconds) in [(0, inputs), (1, ticked), (half_part, halved)] {
                    parts[0][part] += seconds;
                    parts[1][part] = parts[1][part].max(seconds);
                }
            }
            let mean_ms = |part: usize| {
                let count = if part < 2 { TICKS } else { TICKS / 2 };
                parts[0][part] * 1000.0 / count as f64
            };
            let total_ms = mean_ms(0) + mean_ms(1) + mean_ms(2);
            println!(
                "{players} players, {threads} threads: inputs {:.2} (worst {:.2}) ms, tick {:.2} (worst {:.2}) ms, half {:.2} (worst {:.2}) ms, half on one thread {:.2} (worst {:.2}) ms a tick; {:.1} % of one core at 30 Hz; {sent} half-tick bundles",
                mean_ms(0),
                parts[1][0] * 1000.0,
                mean_ms(1),
                parts[1][1] * 1000.0,
                mean_ms(2),
                parts[1][2] * 1000.0,
                mean_ms(3),
                parts[1][3] * 1000.0,
                total_ms * 30.0 / 10.0,
            );
        }
    }

    #[test]
    fn only_the_nearest_are_in_the_bundle() {
        let mut world = world_of("sim-a", settings(TWO, MAX_PLAYERS + 1));
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 30.0);
        join(&mut world, 3, 10.0);
        join(&mut world, 4, 20.0);
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(seen_by(&world, &outgoing, &connection(1)), vec![1, 3, 4]);
    }

    #[test]
    fn a_player_who_leaves_is_gone_from_the_next_bundles() {
        let mut world = world();
        let (a, b) = (connection(1), connection(2));
        let admit = admit_at(2, 10.0, true);
        join(&mut world, 1, 0.0);
        world.admit(&admit, NOW, SERVER_TIME).expect("b");
        let departure = world.leave(&b).expect("left");
        assert_eq!(departure.connection, b);
        assert_eq!(departure.character, admit.character);
        assert_eq!(departure.position, at(10.0));
        assert_eq!(departure.moved_at_ms, NOW);
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(seen_by(&world, &outgoing, &a), vec![1]);
        assert_eq!(world.leave(&b), None);
    }

    #[test]
    fn a_connection_or_character_joins_once() {
        let mut world = world();
        let first = admit_at(1, 0.0, true);
        world.admit(&first, NOW, SERVER_TIME).expect("first");
        assert!(matches!(
            world.admit(&admit_at(1, 0.0, true), NOW, SERVER_TIME),
            Err(WorldError::AlreadyJoined(_))
        ));
        let same_character = Admit {
            connection: connection(2),
            entity: 2,
            ..first
        };
        assert!(matches!(
            world.admit(&same_character, NOW, SERVER_TIME),
            Err(WorldError::CharacterInWorld(_))
        ));
    }

    #[test]
    fn a_time_synch_goes_out_every_three_seconds() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        let synchs = |output: TickOutput| {
            output
                .messages
                .iter()
                .filter(|out| out.channel == MESSAGE_CHANNEL)
                .flat_map(|out| &out.envelopes)
                .filter(|bytes| {
                    matches!(
                        ServerMessage::from_envelope(&Envelope::decode(bytes).expect("envelope")),
                        Some(Ok(ServerMessage::TimeSynch(_)))
                    )
                })
                .count()
        };
        assert_eq!(synchs(tick(&mut world, NOW + 1)), 0);
        assert_eq!(synchs(tick(&mut world, NOW + TIME_SYNCH_INTERVAL_MS)), 1);
        assert_eq!(
            synchs(tick(&mut world, NOW + TIME_SYNCH_INTERVAL_MS + 1)),
            0
        );
    }

    #[test]
    fn each_lookup_call_is_answered_at_once() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        let contracts =
            nw_messages::FacetHeader::of(nw_messages::contracts::CONTRACTS_COMPONENT, 1);
        let lobbies = nw_messages::FacetHeader::of(0xe6db_502a_b7ab_2bb2, 1);
        let lookup = [7; nw_messages::wire::RAW_ID_LEN];
        world.lookup(
            &connection(1),
            &LookupRequest::Contracts {
                header: contracts,
                query: nw_messages::contracts::ParticipantQuery {
                    participant: nw_messages::contracts::Participant::NONE,
                    open_filter: nw_messages::contracts::open_filter::OPEN,
                    role_filter: nw_messages::contracts::role_filter::CREATOR,
                    page: 0,
                    page_size: 10,
                    kinds: vec![1],
                    tail: Vec::new(),
                },
                lookup,
            },
        );
        world.lookup(
            &connection(1),
            &LookupRequest::LobbyCounts {
                header: lobbies,
                activity: 1,
            },
        );
        world.lookup(
            &connection(2),
            &LookupRequest::SubArmies { header: lobbies },
        );
        let sent = world.take_messages();
        let answers = messages_to(&sent, 1);
        assert!(matches!(
            &answers[..],
            [ServerMessage::LobbyCounts(counts)] if counts.header == lobbies
                && counts.counts == vec![0; nw_messages::lookups::LOBBY_COUNT_SLOTS]
        ));
        assert!(
            messages_to(&sent, 2).is_empty(),
            "no answer for a connection without a player"
        );
        let jobs = world.take_economy_jobs();
        assert!(
            matches!(
                &jobs[..],
                [economy::EconomyJob::CharacterLookup { caller, wanted }]
                    if caller.header == contracts && caller.request == lookup && wanted.open
            ),
            "the trading post answers the contracts lookup from the world database"
        );
    }

    #[test]
    fn a_position_that_is_not_finite_cannot_join() {
        let mut world = world();
        assert!(matches!(
            world.admit(&admit_at(1, f32::NAN, true), NOW, SERVER_TIME),
            Err(WorldError::NotFinite)
        ));
        assert_eq!(world.players(), 0);
    }

    #[test]
    fn a_gateway_that_stops_takes_its_players_out() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 0.0);
        let gateway = BusId::try_from("gw-1".to_owned()).expect("id");
        let mut gone: Vec<u64> = world
            .leave_gateway(&gateway)
            .into_iter()
            .map(|departure| departure.connection.connection)
            .collect();
        gone.sort_unstable();
        assert_eq!(gone, vec![1, 2]);
        assert_eq!(world.players(), 0);
        assert_eq!(world.positions(), Vec::new());
    }

    #[test]
    fn many_visible_players_go_out_in_bundles_that_fit_one_datagram() {
        const PLAYERS: u64 = 100;
        let mut world = world_of("sim-a", settings(MANY, PLAYERS as u32));
        let viewer = connection(1);
        for number in 1..=PLAYERS {
            join(&mut world, number, 1.0);
        }
        let outgoing = tick(&mut world, NOW).messages;
        let bundles = outgoing
            .iter()
            .filter(|out| out.connection == viewer && out.channel == REPLICATION_CHANNEL)
            .count();
        assert!(bundles > 1);
        // Every bundle but the territory claims' (slot 2), which retail also sends over several
        // chunks.
        let carries_claims = |out: &&Outgoing| {
            SlotRead::of(&bundle_in(&out.envelopes[0]))
                .expect("read")
                .updates
                .iter()
                .any(|update| {
                    u64::from(update.interest) == nw_messages::LAND_CLAIM_MANAGER_INTEREST
                })
        };
        for out in outgoing
            .iter()
            .filter(|out| out.channel == REPLICATION_CHANNEL)
            .filter(|out| !carries_claims(out))
        {
            let payload = encode_server_messages(&[&out.envelopes[0]]).expect("payload");
            assert!(payload.len() <= MAX_CHUNK_PAYLOAD, "{}", payload.len());
        }
        // The largest bundle: the largest sequence, entity numbers and slots, every group with
        // its card, and as many stops as one bundle takes.
        let largest_number = u64::MAX >> LARGEST_NUMBER_SHIFT;
        let mut slots = Slots::restored(
            (0..MAX_BUNDLE_MEMBERS as u64)
                .map(|offset| (offset, u16::MAX - MAX_BUNDLE_MEMBERS as u16 + offset as u16))
                .collect(),
            Vec::new(),
        );
        slots.keep_only(&[]);
        let full: Vec<BundleGroup> = (0..MAX_BUNDLE_MEMBERS as u64)
            .filter_map(|offset| {
                remote_group(
                    u16::MAX - offset as u16,
                    largest_number - offset,
                    EntityKind::REMOTE_PLAYER,
                    at(0.0),
                    true,
                )
                .expect("encode")
            })
            .collect();
        // The largest sequence that leaves room for the next bundles of this tick.
        let sequence = largest_number - MAX_BUNDLE_MEMBERS as u64;
        let envelopes =
            members::bundles(sequence, LOGIN_CLIENT_CONTEXT, &mut slots, full).expect("bundles");
        for envelope in &envelopes {
            let payload = encode_server_messages(&[envelope]).expect("payload");
            assert!(payload.len() <= MAX_CHUNK_PAYLOAD, "{}", payload.len());
        }
    }

    /// A world of the first of two sims, with a player 50 m inside the second sim's cells and
    /// a viewer near it on this side.
    fn border_world() -> (SimWorld, ConnectionRef, ConnectionRef) {
        let mut world = world();
        assert!(
            world
                .set_table(&table(&["sim-a", "sim-b"]))
                .expect("table")
                .is_empty()
        );
        join(&mut world, 1, BORDER_X + 50.0);
        join(&mut world, 2, BORDER_X - 20.0);
        (world, connection(1), connection(2))
    }

    #[test]
    fn a_player_past_the_margin_is_handed_off_and_frozen() {
        let (mut world, mover, viewer) = border_world();
        let first = tick(&mut world, NOW);
        assert_eq!(first.handoffs.len(), 1);
        let start = &first.handoffs[0];
        assert_eq!(start.target, slot("sim-b"));
        assert_eq!(start.offer.connection, mover);
        assert_eq!(start.offer.entity, 1);
        assert_eq!(start.offer.handoffs, 1);
        assert_eq!(start.offer.position.x, BORDER_X + 50.0);
        assert!(bundle_of(&first.messages, &mover).is_none(), "frozen");
        assert_eq!(seen_by(&world, &first.messages, &viewer), vec![2, 1]);
        assert_eq!(
            world.move_to(&mover, at(BORDER_X + 51.0), NOW + ONE_SECOND_MS),
            Err(MoveError::Frozen)
        );
        assert!(tick(&mut world, NOW + 1).handoffs.is_empty());
        let near = world_with_one_near_the_border();
        assert!(near.is_empty());
    }

    /// Undying (T355): a GM teleport into the other sim's cells hands the player over, as a
    /// walk across the border does.
    #[test]
    fn a_teleport_into_the_other_sims_cells_hands_the_player_over() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 100.0);
        assert!(tick(&mut world, NOW).handoffs.is_empty());
        let to = Point {
            x: BORDER_X + 500.0,
            y: 10.0,
            z: 50.0,
        };
        assert_eq!(world.teleport_player(1, to, NOW), nw_bus::AdminReply::Done);
        let handoffs: Vec<HandoffStart> = (1..=10)
            .flat_map(|step| tick(&mut world, NOW + step * A_BIT_LATER_MS).handoffs)
            .collect();
        assert_eq!(handoffs.len(), 1, "one handoff after the teleport");
        assert_eq!(handoffs[0].target, slot("sim-b"));
        assert_eq!(handoffs[0].offer.position.x, to.x);
    }

    /// Undying (T355): the same with the client's late moves from the old place and its moves
    /// at the new place, between ticks and half ticks, as a live client sends them.
    #[test]
    fn a_teleport_with_live_moves_hands_the_player_over() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 100.0);
        let mover = connection(1);
        assert!(tick(&mut world, NOW).handoffs.is_empty());
        let to = Point {
            x: BORDER_X + 2000.0,
            y: 10.0,
            z: 50.0,
        };
        assert_eq!(world.teleport_player(1, to, NOW), nw_bus::AdminReply::Done);
        let mut handoffs = Vec::new();
        for step in 1..=60_u64 {
            let now = NOW + step * 33;
            let place = if step < 10 {
                at(BORDER_X - 100.0)
            } else {
                at(to.x)
            };
            let _ = world.move_to(&mover, place, now);
            let _ = world.states_now(now + 16, SERVER_TIME);
            handoffs.extend(tick(&mut world, now).handoffs);
        }
        assert_eq!(handoffs.len(), 1, "one handoff after the teleport");
        assert_eq!(handoffs[0].target, slot("sim-b"));
    }

    /// A player 3 m past the border (inside the margin) is not handed off.
    fn world_with_one_near_the_border() -> Vec<HandoffStart> {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + MARGIN_M - 2.0);
        tick(&mut world, NOW).handoffs
    }

    #[test]
    fn an_answered_handoff_moves_or_keeps_the_player() {
        let (mut world, mover, _) = border_world();
        tick(&mut world, NOW);
        assert_eq!(world.handoff_done(&mover, false, NOW), HandoffEnd::Kept);
        assert_eq!(
            world.move_to(&mover, at(BORDER_X + 51.0), NOW + A_BIT_LATER_MS),
            Ok(GroundCheck::NoGround)
        );
        assert!(tick(&mut world, NOW + A_BIT_LATER_MS).handoffs.is_empty());
        let again = tick(&mut world, NOW + RETRY_MS);
        assert_eq!(again.handoffs.len(), 1);
        assert_eq!(
            world.handoff_done(&mover, true, NOW + RETRY_MS),
            HandoffEnd::Moved
        );
        assert_eq!(world.players(), 1);
        assert_eq!(world.handoff_done(&mover, true, NOW), HandoffEnd::Gone);
    }

    /// Undying: a player that holds block keeps it up on the taker.
    #[test]
    fn a_handed_off_block_stays_up() {
        let (mut old, _, _) = border_world();
        let entity = old.player_by_number(1).expect("player");
        old.world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .hold_block(true, false);
        let offer = tick(&mut old, NOW).handoffs[0].offer.clone();
        assert!(offer.block_key && !offer.guard_broken, "the offer carries the block");
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let taken = new.player_by_number(1).expect("taken");
        assert!(
            new.world.get::<Vitals>(taken).expect("vitals").blocking(),
            "the block stays up"
        );
        let mut broken = offer;
        broken.guard_broken = true;
        let mut other = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        other.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        other.take(&broken, NOW, SERVER_TIME).expect("take");
        let taken = other.player_by_number(1).expect("taken");
        assert!(
            !other.world.get::<Vitals>(taken).expect("vitals").blocking(),
            "a broken guard stays broken"
        );
    }

    /// Undying: player 1 of `old` handed over to a new sim-b at `now`, and its offer.
    fn crossed(old: &mut SimWorld, now: u64) -> (SimWorld, HandoffOffer) {
        let offer = tick(old, now).handoffs[0].offer.clone();
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, now, SERVER_TIME).expect("take");
        (new, offer)
    }

    /// Undying: player 1 of `world` as its viewers have it (its ghost), and what a crossing
    /// would carry of it at `now`.
    fn shown_and_carried(world: &mut SimWorld, now: u64) -> (PlayerGhost, nw_bus::CrossingState) {
        let entity = world.player_by_number(1).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        let vitals = world.world.get::<Vitals>(entity).expect("vitals");
        let ghost = SimWorld::replica_source(
            player,
            vitals,
            world.server_ms,
            &world.content.progression,
            &world.content.status_effects,
        )
        .ghost();
        (ghost, crossing_state(player, vitals, ghost, now))
    }

    /// Undying: the taker goes on with all a walk over the border carries: what it carries of
    /// the player on the taker is what the giver carried, and its viewers have it as the
    /// giver's had it, also after a tick with no new record.
    #[test]
    fn a_crossing_goes_on_with_every_carried_state() {
        let (mut old, _, _) = border_world();
        let entity = old.player_by_number(1).expect("player");
        {
            let mut player = old.world.get_mut::<Player>(entity).expect("player");
            player.status_effects =
                status_effects::StatusEffects::continued(&nw_bus::CarriedEffects {
                    held: vec![nw_bus::CarriedEffect {
                        crc: 0x1234,
                        key: 4,
                        source: 2,
                        consumable: false,
                        added_ms: SERVER_TIME,
                        ends_ms: Some(SERVER_TIME + 9_000),
                        potency: 1.0,
                        stacks: 2,
                        applications: 2,
                        next_tick_ms: Some(SERVER_TIME + 1_000),
                        hit_amount: 0.0,
                        hits_taken: 0,
                        kept: None,
                    }],
                    ..nw_bus::CarriedEffects::default()
                });
            player.list_version = 90;
            player.passives = passives::PassiveReady::continued(&[(
                "x".to_owned(),
                SERVER_TIME + 5_000,
            )]);
        }
        old.world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .hold_block(true, false);
        let (mut new, offer) = crossed(&mut old, NOW);
        let carried = offer.crossing.clone().expect("a walk over the border carries its state");
        assert!(!carried.effects.held.is_empty() && offer.block_key);
        let (ghost, now_carried) = shown_and_carried(&mut new, NOW);
        // The taker sends its lists above the giver's version.
        assert!(now_carried.list_version > carried.list_version);
        assert_eq!(
            nw_bus::CrossingState {
                list_version: carried.list_version,
                ..now_carried
            },
            carried,
            "the taker goes on with all of it"
        );
        let seen = carried.remote.expect("the viewers' player").ghost;
        assert_eq!(ghost, seen, "the viewers have the same player");
        tick(&mut new, NOW + 33);
        let (after, _) = shown_and_carried(&mut new, NOW + 33);
        assert_eq!(after, seen, "and after the first own state with no new record");
    }

    /// Undying: an action that runs holds the handoff until its end, for a while at most; the
    /// player stays on the giver and shows on the taker as a ghost meanwhile.
    #[test]
    fn an_action_holds_the_handoff_for_a_while() {
        let (mut old, _, _) = border_world();
        let entity = old.player_by_number(1).expect("player");
        old.world.get_mut::<Player>(entity).expect("player").station = Some("forge".to_owned());
        assert!(tick(&mut old, NOW).handoffs.is_empty(), "the craft ends here first");
        assert!(tick(&mut old, NOW + 1_000).handoffs.is_empty());
        assert_eq!(
            tick(&mut old, NOW + CROSSING_HOLD_MAX_MS).handoffs.len(),
            1,
            "not for good"
        );
        let (mut done, _, _) = border_world();
        let entity = done.player_by_number(1).expect("player");
        done.world.get_mut::<Player>(entity).expect("player").station = Some("forge".to_owned());
        assert!(tick(&mut done, NOW).handoffs.is_empty());
        done.world.get_mut::<Player>(entity).expect("player").station = None;
        assert_eq!(tick(&mut done, NOW + 33).handoffs.len(), 1, "at its end");
    }

    #[test]
    fn a_taken_player_keeps_its_number_sequence_and_budget() {
        let (mut old, mover, _) = border_world();
        tick(&mut old, NOW);
        let mut offer = tick_offer(&mut old);
        assert_eq!(offer.name, player_name(1), "the name crosses");
        // The client tied a slot to the viewer before the handoff.
        offer.slots = vec![(2, slots::FIRST_REMOTE_INTEREST)];
        offer.bundles_sent = BUNDLES_BEFORE;
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        assert_eq!(
            new.positions()[0].moved_at_ms,
            NOW - offer.move_age_ms,
            "the move time crosses as an age"
        );
        assert_eq!(new.snapshot().0[0].name, offer.name);
        let output = tick(&mut new, NOW);
        let bundle = bundle_of(&output.messages, &mover).expect("bundle");
        assert_eq!(bundle.leading, Some(BUNDLES_BEFORE));
        assert_eq!(
            bundle.index_block.map(|block| block.indexes),
            Some(vec![slots::FIRST_REMOTE_INTEREST]),
            "the taker does not see the viewer, so it stops the viewer's slot"
        );
        assert_eq!(seen_by(&new, &output.messages, &mover), vec![1]);
        let reach = BORDER_X + 50.0 + offer.budget_m;
        assert_eq!(
            new.move_to(&mover, at(reach + 1.0), NOW),
            Err(MoveError::Refused(MoveRefusal::TooFast))
        );
        assert_eq!(
            new.move_to(&mover, at(reach - 0.5), NOW),
            Ok(GroundCheck::NoGround)
        );
        assert!(matches!(
            new.take(&offer, NOW, SERVER_TIME),
            Err(WorldError::AlreadyJoined(_))
        ));
        assert!(
            !new.cancel(&mover, offer.handoffs + 1),
            "a cancel of another attempt"
        );
        assert!(new.cancel(&mover, offer.handoffs));
        assert_eq!(new.players(), 0);
        assert!(!new.cancel(&mover, offer.handoffs));
    }

    #[test]
    fn a_taken_player_keeps_its_raw_id() {
        /// A number no other test of this process gives a raw id: the taker stands for another
        /// process, where the player has no id yet.
        const TAKEN: u64 = 0x3d00_0000_0001;
        let (mut old, mover, _) = border_world();
        tick(&mut old, NOW);
        let mut offer = tick_offer(&mut old);
        assert_eq!(
            offer.gde_ref,
            raw_id_of_entity(offer.entity),
            "the giver's id crosses"
        );
        // An id the taker's process never made, of the dynamic form.
        let mut carried = offer.gde_ref;
        carried[0] ^= 0x02;
        carried[nw_messages::RAW_ID_LEN - 1] ^= 0xff;
        offer.entity = TAKEN;
        offer.gde_ref = carried;
        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        assert_eq!(raw_id_of_entity(TAKEN), carried);
        let output = tick(&mut new, NOW);
        let bundle = bundle_of(&output.messages, &mover).expect("bundle");
        let own_card = SlotRead::of(&bundle)
            .expect("read")
            .updates
            .into_iter()
            .find_map(|update| update.card.filter(|_| update.is_local_player()))
            .expect("the own card");
        assert_eq!(
            own_card.gde_ref,
            Some(carried),
            "the client keeps knowing it by that id"
        );
    }

    /// Undying: the taker tells the social service at once, and the map points lists go on above
    /// the version the giver's lists gave the client; the next offer carries the sum.
    #[test]
    fn a_handoff_tells_the_social_service_and_keeps_the_map_version_rising() {
        use nw_messages::global_map_data::GlobalMapData;
        const HAD: u64 = 40;
        let mut old = world();
        old.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        old.admit(&admit_at(1, BORDER_X + 50.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = old.player_by_number(1).expect("player");
        {
            let mut player = old.world.get_mut::<Player>(entity).expect("player");
            player.map_floor = 30;
            player.map_sent = Some(10);
            player.territories = vec![6, 4_011];
            player.last_zone = Some(12);
        }
        tick(&mut old, NOW);
        let offer = tick_offer(&mut old);
        assert_eq!(offer.map_version, HAD, "what it came with and this sim's own");
        assert_eq!((offer.areas.as_slice(), offer.zone), (&[6, 4_011][..], Some(12)));
        assert!(old.take_social_inputs().is_empty(), "the giver says nothing");

        let mut new = world_of("sim-b", settings(MANY, MAX_PLAYERS));
        new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        new.take(&offer, NOW, SERVER_TIME).expect("take");
        let inputs = new.take_social_inputs();
        assert!(
            matches!(
                inputs.as_slice(),
                [nw_bus::SocialInput::Joined(player)]
                    if player.sim == slot("sim-b").id
                        && player.character == offer.character
                        && player.territories == [6, 4_011]
            ),
            "the taker's Joined: {inputs:?}"
        );
        let mut versions = Vec::new();
        let mut now = NOW;
        for _ in 0..3 {
            now += OWN_CARD_DELAY_MS;
            let who = connection(1);
            versions.extend(
                tick(&mut new, now)
                    .messages
                    .iter()
                    .filter(|out| out.connection == who && out.channel == REPLICATION_CHANNEL)
                    .flat_map(|out| {
                        SlotRead::of(&bundle_in(&out.envelopes[0]))
                            .expect("read")
                            .updates
                    })
                    .flat_map(|update| update.members)
                    .filter_map(|member| match member.state {
                        MemberState::Recorded { class: 3780, body } => {
                            Some(GlobalMapData::decode(&body).expect("decode").version)
                        }
                        _ => None,
                    }),
            );
        }
        assert_eq!(
            versions,
            vec![HAD + new.territories.map_version()],
            "once, above the version the client has"
        );
        let taken = new.player_by_number(1).expect("player");
        let player = new.world.get::<Player>(taken).expect("player");
        assert_eq!(
            player.map_floor + player.map_sent.unwrap_or_default(),
            versions[0],
            "the next offer carries it"
        );
        assert_eq!(
            (player.territories.as_slice(), player.last_zone),
            (&[6, 4_011][..], Some(12)),
            "it is where it was: its areas stay"
        );
    }

    /// The offer of the frozen player of a border world.
    fn tick_offer(world: &mut SimWorld) -> HandoffOffer {
        let mover = connection(1);
        world.handoff_done(&mover, false, NOW);
        tick(world, NOW + RETRY_MS).handoffs[0].offer.clone()
    }

    #[test]
    fn ghosts_are_seen_and_expire() {
        let mut world = world();
        join(&mut world, 1, 0.0);
        let ghost = |entity, x| Ghost {
            entity,
            position: Point {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: None,
        };
        world.set_ghosts(
            &slot("sim-b").id,
            vec![
                ghost(GHOST_NUMBER, 10.0),
                ghost(1, 20.0),
                ghost(7, f32::NAN),
            ],
            NOW,
        );
        let outgoing = tick(&mut world, NOW).messages;
        assert_eq!(
            positions_seen_by(&world, &outgoing, &connection(1)),
            vec![(1, 0.0), (GHOST_NUMBER, 10.0)]
        );
        let later = tick(&mut world, NOW + GHOST_TTL_MS + 1).messages;
        assert_eq!(seen_by(&world, &later, &connection(1)), vec![1]);
    }

    #[test]
    fn players_near_a_border_become_ghosts_of_the_neighbour() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 50.0);
        join(&mut world, 2, 100.0);
        let ghosts = tick(&mut world, NOW).ghosts;
        assert_eq!(ghosts.len(), 1);
        let (target, entities) = &ghosts[0];
        assert_eq!(target, &slot("sim-b").id);
        let numbers: Vec<u64> = entities.iter().map(|ghost| ghost.entity).collect();
        assert_eq!(numbers, vec![1]);
    }

    #[test]
    fn an_empty_ghost_list_follows_a_full_one() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 50.0);
        assert_eq!(tick(&mut world, NOW).ghosts.len(), 1);
        world.leave(&connection(1));
        let cleared = tick(&mut world, NOW + 1).ghosts;
        assert_eq!(cleared, vec![(slot("sim-b").id, Vec::new())]);
        assert!(tick(&mut world, NOW + 2).ghosts.is_empty());
    }

    #[test]
    fn a_sim_missing_from_the_table_drops_its_players() {
        let mut world = world();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, 0.0);
        join(&mut world, 2, 0.0);
        let mut restarted = table(&["sim-a", "sim-b"]);
        restarted.sims[0].generation = GENERATION + 1;
        assert_eq!(world.set_table(&restarted).expect("table").len(), 2);
        assert_eq!(world.players(), 0);
        join(&mut world, 3, BORDER_X + 50.0);
        assert!(
            tick(&mut world, NOW).handoffs.is_empty(),
            "no table, no handoff"
        );
    }

    #[test]
    fn the_same_table_again_is_not_applied_again() {
        // Run 13: the director sends its table every second; applying it walked every spawn and
        // made a wake scan of every player again.
        let mut world = world_with_spawns(vec![test_spawn(CELL_M / 2.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CELL_M / 2.0);
        tick(&mut world, NOW);
        let (_, scans) = world.mob_work();
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        tick(&mut world, NOW + 33);
        assert_eq!(world.mob_work().1, scans, "no new wake scan");
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        let changes = world.take_mob_changes();
        assert_eq!(changes.removed, 1, "a changed table still applies");
    }

    #[test]
    fn a_table_of_another_size_is_ignored() {
        let mut world = world();
        let mut wrong = table(&["sim-a", "sim-b"]);
        wrong.owners.pop();
        assert_eq!(world.set_table(&wrong), Err(TableError::WrongSize));
        join(&mut world, 1, BORDER_X + 50.0);
        assert!(tick(&mut world, NOW).handoffs.is_empty());
    }
}
