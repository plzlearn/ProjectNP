// SPDX-License-Identifier: AGPL-3.0-or-later
//! `config/sim.toml` with `NW_SIM_` overrides (M4 spec sections 6.3 and 7, M5 spec section 7.1,
//! M6-A spec section 9).

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use nw_bus::BusId;
use nw_common::config::{ConfigError, SECRET_ENV_PREFIX, load_config};
use nw_db::DatabaseConfig;
use std::sync::Arc;

use nw_content::combat::{CombatData, CombatRows};
use nw_content::instances::{InstanceCatalog, InstanceKind, InstanceMode};
use nw_content::leaderboards::{RotationCalendar, RotationSettings};
use nw_content::resets::ResetClock;
use nw_messages::LevelSpec;
use nw_sim_core::{CellBounds, MoveLimits, MoveLimitsError, StartBeach, TICKS_PER_SECOND};
use serde::Deserialize;
use uuid::Uuid;

use crate::combat::CombatSettings;
use crate::mob_ai::{AiRates, MobAi};
use crate::mobs::VitalsSpawn;
use crate::trading_post::TradingPostConfig;
use crate::world::WorldSettings;

/// Most players and ghosts one player may see (our choice). Retail's 45-vs-45 war showed one
/// client 180 other players (replication note); the per-tick budget (24 remote groups, about
/// 1 KB) keeps the bytes of any number bounded, and each seen player costs a slot and a card
/// refresh every 30 bundles: at 500, about 17 cards per tick.
pub const MAX_VISIBLE_PLAYERS: usize = 500;

/// Environment prefix of `sim` overrides.
pub const SIM_ENV_PREFIX: &str = "NW_SIM_";
/// `tick_threads` value for every core of the PC.
pub const ALL_CORES: usize = 0;
/// One tick, rounded up to whole milliseconds: the shortest ghost lifetime.
pub const TICK_MS: u64 = 1000_u64.div_ceil(TICKS_PER_SECOND);

/// Default share of a player's damage that mob armor takes off (nwdb, M6-A spec F7).
pub const DEFAULT_ARMOR_SHARE: f64 = 0.35;
/// Default quiet time before an awake mob without a target sleeps (our engineering choice: a
/// sleeping mob costs nothing).
pub const DEFAULT_SLEEP_AFTER_MS: u64 = 30_000;
/// Default melee reach of a player's attack request without a swing.
pub const DEFAULT_ATTACK_REACH_M: f32 = 3.0;
/// Default reach margin for the lag between client and server.
pub const DEFAULT_REACH_MARGIN_M: f32 = 1.0;
/// Default shortest time between two attacks of a player: the retail sword's hit spacing, the
/// fastest of the tutorial weapons (swing note: sword 400, axe 700, hammer 830 ms).
pub const DEFAULT_MIN_ATTACK_INTERVAL_MS: u64 = 400;
/// Undying (skillb): the attack interval of the weapons whose retail swings come faster than
/// [`DEFAULT_MIN_ATTACK_INTERVAL_MS`], by `MannequinTag`: about 0.9 of the fastest retail gap
/// between the first hits of two attack-key swings on one target, so that with the tick of slack
/// the floor sits some 20 % below it (Observed, `wpn-mine/all2.pickle` of 1,217 ledgers, ability
/// starts left out: sword 271 ms in 2,596 gaps, hatchet 276 in 6,865, rapier 257 in 356, great
/// axe 388 in 826, void gauntlet 199 in 335; every other weapon 442 ms or more).
pub const DEFAULT_ATTACK_INTERVALS: [(&str, u64); 5] = [
    ("1H_Melee,Sword", 250),
    ("1H_Melee,Axe,Throwable", 250),
    ("1H_Melee,Rapier", 240),
    ("2H_Melee,GreatAxe", 350),
    ("MagicGauntlet,VoidGauntlet", 190),
];
/// Default mob respawn: the retail time (Inferred from the one clean retail respawn, mobs note
/// 2026-10-31: `corrupted_sailor_starterbeach_named_00` came back 62.0 s after its death with the
/// player within 30 m all the time; its spawner slice says 360 s, and the rule that shortens it
/// is Unknown).
pub const DEFAULT_MOB_RESPAWN_MS: u64 = 62_000;
/// Undying (T479): default respawn of a named mob or boss ([`nw_content::combat::MobType::named`]):
/// retail traces of 1,217 ledgers, open-world named rows, 53 death-to-spawn gaps of 90 s (39
/// named mobs, e.g. `Undead_Berserker_Named_12MB10`, `Desert_Scorpion_Named_00`), the most
/// common gap; other named gaps spread from 60 s to 600 s.
pub const DEFAULT_NAMED_RESPAWN_MS: u64 = 90_000;
/// Default shortest time from a death to a respawn request: below the lowest captured gap
/// (M6-B spec F7).
pub const DEFAULT_MIN_RESPAWN_MS: u64 = 2_000;
/// Default `u32` of a spawn card's `AssetId` (always 2 per the packet catalog field note).
pub const DEFAULT_ASSET_SUB_ID: u32 = 2;
/// Default loot drop multiplier: the game data's drop chance, as retail.
pub const DEFAULT_LOOT_DROP_MULTIPLIER: f64 = 1.0;
/// Undying (T174): the default player armor factor: the game data's rating.
pub const DEFAULT_PLAYER_ARMOR_FACTOR: f64 = 1.0;

/// Section `[combat]` (M6-A spec section 9).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CombatConfig {
    /// The player row of `VitalsBaseData`.
    pub player_vitals_id: String,
    /// The player weapon row of `WeaponItemDefinitions`.
    pub weapon_id: String,
    /// The unique id of the player's damage table, where its attack rows are.
    pub damage_table: String,
    /// Share of a player's damage that mob armor takes off, 0 to below 1.
    pub armor_share: f64,
    /// A player this near wakes a mob; absent means `interest_radius_m`.
    pub wake_radius_m: Option<f32>,
    /// Quiet time before an awake mob without a target sleeps.
    pub sleep_after_ms: u64,
    /// Melee reach of a player's attack request without a swing.
    pub attack_reach_m: f32,
    /// Extra reach allowed for lag.
    pub reach_margin_m: f32,
    /// Shortest time between two attacks of a player.
    pub min_attack_interval_ms: u64,
    /// Undying (skillb): the shortest time between two attacks of a player whose drawn weapon
    /// has the `MannequinTag` key, in place of `min_attack_interval_ms`
    /// ([`DEFAULT_ATTACK_INTERVALS`]).
    pub min_attack_interval_by_weapon: std::collections::BTreeMap<String, u64>,
    /// Time from a mob's death to its respawn.
    pub mob_respawn_ms: u64,
    /// Undying (T479): time from a named mob's or boss's death to its respawn.
    pub named_respawn_ms: u64,
    /// Shortest time from a player's death to a respawn on its request.
    pub min_respawn_ms: u64,
    /// A fixed seed of the dice (crits, loot, crafting, salvage, fishing, gathering): a replay
    /// or a test. `None`: each start rolls a new seed, so no two starts and no two sims roll
    /// the same sequence.
    pub seed: Option<u64>,
    /// The `u32` of a mob's spawn card `AssetId`.
    pub asset_sub_id: u32,
    /// Times a mob type's `LootDropChance` (at most a sure drop): 1.0 is the game data's chance,
    /// 2.0 twice as many kills roll loot, 0.5 half as many.
    pub loot_drop_multiplier: f64,
    /// Undying (T174): times a player's worn armor rating (every hit on it). 1.0 (the default)
    /// keeps the game data's rating. The retail tutorial hits fit 1.0359 (owner decision: the
    /// cause is not in the game data, `SimWorld::player_armor`).
    pub player_armor_factor: f64,
}

impl Default for CombatConfig {
    fn default() -> Self {
        let rows = CombatRows::default();
        Self {
            player_vitals_id: rows.player_vitals_id,
            weapon_id: rows.weapon_id,
            damage_table: rows.damage_table,
            armor_share: DEFAULT_ARMOR_SHARE,
            wake_radius_m: None,
            sleep_after_ms: DEFAULT_SLEEP_AFTER_MS,
            attack_reach_m: DEFAULT_ATTACK_REACH_M,
            reach_margin_m: DEFAULT_REACH_MARGIN_M,
            min_attack_interval_ms: DEFAULT_MIN_ATTACK_INTERVAL_MS,
            min_attack_interval_by_weapon: DEFAULT_ATTACK_INTERVALS
                .iter()
                .map(|(tag, ms)| ((*tag).to_owned(), *ms))
                .collect(),
            mob_respawn_ms: DEFAULT_MOB_RESPAWN_MS,
            named_respawn_ms: DEFAULT_NAMED_RESPAWN_MS,
            min_respawn_ms: DEFAULT_MIN_RESPAWN_MS,
            seed: None,
            asset_sub_id: DEFAULT_ASSET_SUB_ID,
            loot_drop_multiplier: DEFAULT_LOOT_DROP_MULTIPLIER,
            player_armor_factor: DEFAULT_PLAYER_ARMOR_FACTOR,
        }
    }
}

impl CombatConfig {
    /// The datasheet rows of this config.
    pub fn rows(&self) -> CombatRows {
        CombatRows {
            player_vitals_id: self.player_vitals_id.clone(),
            weapon_id: self.weapon_id.clone(),
            damage_table: self.damage_table.clone(),
        }
    }

    fn validate(&self, interest_radius_m: f32) -> Result<(), SimConfigError> {
        let invalid = |key, reason| Err(SimConfigError::Invalid { key, reason });
        let positive = |value: f32| value.is_finite() && value > 0.0;
        if !positive(self.attack_reach_m) {
            return invalid("combat.attack_reach_m", "must be a finite number above 0");
        }
        if !(self.reach_margin_m.is_finite() && self.reach_margin_m >= 0.0) {
            return invalid(
                "combat.reach_margin_m",
                "must be a finite number of at least 0",
            );
        }
        let times = [
            self.sleep_after_ms,
            self.min_attack_interval_ms,
            self.mob_respawn_ms,
            self.named_respawn_ms,
            self.min_respawn_ms,
        ];
        if times.contains(&0) {
            return invalid("combat.times", "must be above 0");
        }
        if self.min_attack_interval_by_weapon.values().any(|ms| *ms == 0) {
            return invalid("combat.min_attack_interval_by_weapon", "must be above 0");
        }
        let share = |value: f64| (0.0..1.0).contains(&value);
        if !share(self.armor_share) {
            return invalid("combat.armor_share", "must be at least 0 and below 1");
        }
        if !(self.player_armor_factor.is_finite() && self.player_armor_factor > 0.0) {
            return invalid(
                "combat.player_armor_factor",
                "must be a finite number above 0",
            );
        }
        if !positive(self.wake_radius_m.unwrap_or(interest_radius_m)) {
            return invalid("combat.wake_radius_m", "must be a finite number above 0");
        }
        Ok(())
    }
}

/// Undying (T079): section `[rates]`, the server's rate multipliers; 1.0 keeps the game data.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rates {
    /// Times the items of a gather of a gathering trade skill (mining, logging, harvesting,
    /// skinning, fishing).
    pub gather_yield: f64,
    /// Times the coins and repair parts of a repair; 0.0 makes a repair free.
    pub repair_cost: f64,
}

impl Default for Rates {
    fn default() -> Self {
        Self {
            gather_yield: 1.0,
            repair_cost: 1.0,
        }
    }
}

impl Rates {
    fn validate(&self) -> Result<(), SimConfigError> {
        let rate = |value: f64| value.is_finite() && value >= 0.0;
        if !(rate(self.gather_yield) && rate(self.repair_cost)) {
            return Err(SimConfigError::Invalid {
                key: "rates",
                reason: "every rate must be a finite number of at least 0",
            });
        }
        Ok(())
    }
}

/// Undying (T249): section `[duel]`: the duel area. Left out: no area, as before.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DuelConfig {
    /// The radius of the duel area around the middle of the two players at the duel's start,
    /// in metres. A player that stays outside it for `leave_grace_ms` in the fight loses (a
    /// forfeit). `None`: no area. Retail's radius is Unknown (no game data names it).
    pub area_radius_m: Option<f32>,
    /// How long a player may stay outside the duel area before it forfeits, in milliseconds.
    pub leave_grace_ms: u64,
}

/// Undying (T249): the default wait outside the duel area (Inferred, not retail data).
pub const DEFAULT_DUEL_LEAVE_GRACE_MS: u64 = 10_000;

impl Default for DuelConfig {
    fn default() -> Self {
        Self {
            area_radius_m: None,
            leave_grace_ms: DEFAULT_DUEL_LEAVE_GRACE_MS,
        }
    }
}

impl DuelConfig {
    fn validate(&self) -> Result<(), SimConfigError> {
        if self
            .area_radius_m
            .is_some_and(|radius| !(radius.is_finite() && radius > 0.0))
        {
            return Err(SimConfigError::Invalid {
                key: "duel.area_radius_m",
                reason: "must be a finite number above 0",
            });
        }
        if self.leave_grace_ms == 0 {
            return Err(SimConfigError::Invalid {
                key: "duel.leave_grace_ms",
                reason: "must be above 0",
            });
        }
        Ok(())
    }
}

/// The whole `sim` configuration.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimConfig {
    /// This sim's id in bus subjects; unique in the world.
    pub sim_id: BusId,
    /// The world, the same `[[world]] id` as in `config/edge.toml`.
    pub world_id: Uuid,
    /// NATS, internal only.
    pub nats_url: String,
    /// The world database.
    pub world_database: DatabaseConfig,
    /// The environment variable with the world database password; it starts with `NW_SECRET_`.
    pub world_database_password_env: String,
    /// The global database: the sim adds the leaderboard stats there.
    pub global_database: DatabaseConfig,
    /// The environment variable with the global database password; it starts with `NW_SECRET_`.
    pub global_database_password_env: String,
    /// The leaderboard rotations.
    pub leaderboards: RotationSettings,
    /// The pinned client build file.
    pub client_build_config: PathBuf,
    /// The `edge-http` config whose `[remote_config]` sets the sim reads its gameplay values
    /// from: the same layers the client gets (`crate::gameplay`).
    pub edge_config: PathBuf,
    /// The server's daily and weekly resets (loot limits, recipe cooldowns, instance refreshes,
    /// gather locks).
    pub resets: ResetClock,
    /// The open map level; the same as the director's.
    pub level: String,
    /// Most players in this sim.
    pub max_players: u32,
    /// Players see each other inside this radius, in metres.
    pub interest_radius_m: f32,
    /// Most other players and ghosts a player sees: those fighting it, then the nearest. Not a
    /// bundle limit: bundles split by bytes, and the per-tick budget picks who goes in each tick.
    pub max_visible_players: usize,
    /// How far a position may be below the ground, in metres.
    pub ground_tolerance_m: f32,
    /// How far a position may be above the ground, in metres.
    pub max_height_above_ground_m: f32,
    /// The run speed of the datasheets (`ServerValidatedCanRun`), in metres per second.
    pub run_speed_mps: f32,
    /// How much faster than `run_speed_mps` a move may be, as a share (1.2 is 120 % more).
    pub speed_margin: f32,
    /// Longest burst of movement that the distance budget holds, in seconds.
    pub burst_seconds: f32,
    /// How far into another sim's cells a player goes before its handoff starts, in metres.
    pub handoff_margin_m: f32,
    /// Longest wait for the answer to a handoff.
    pub handoff_timeout_ms: u64,
    /// Wait after a refused or late handoff, and after a take, before the next handoff.
    pub handoff_retry_ms: u64,
    /// How long inputs of a handed-off connection go on to the new sim.
    pub forward_ttl_ms: u64,
    /// Ghosts of another sim not renewed for this long are dropped.
    pub ghost_ttl_ms: u64,
    /// Threads of the bundle step; 0 means every core of the PC.
    pub tick_threads: usize,
    /// Undying (T389): fewest players for each thread of the bundle step; left out:
    /// [`crate::world::MIN_PLAYERS_PER_THREAD`].
    #[serde(default = "default_bundle_min_players")]
    pub bundle_min_players: usize,
    /// Time between position saves.
    pub save_interval_ms: u64,
    /// Time between heartbeats.
    pub heartbeat_interval_ms: u64,
    /// Missed gateway heartbeats before its players leave.
    pub heartbeat_misses: u32,
    /// Internal Prometheus listener.
    pub metrics_listen: SocketAddr,
    /// `tracing` filter, for example `info`.
    pub log_filter: String,
    /// Mobs and combat.
    #[serde(default)]
    pub combat: CombatConfig,
    /// How often the mobs' trees run.
    #[serde(default)]
    pub mob_ai: AiRates,
    /// The admin tool.
    #[serde(default)]
    pub admin: AdminSection,
    /// The trading post's durations, limits, fees and taxes.
    #[serde(default)]
    pub trading_post: TradingPostConfig,
    /// What this sim runs: cells of the open map, or one instance at a time.
    #[serde(default)]
    pub role: SimRole,
    /// Undying (T060): the layer (copy of the open world) whose cells this sim shares; 1 with
    /// one layer. Tutorial and instance sims keep 1.
    #[serde(default = "nw_bus::layer::first_layer")]
    pub layer: u16,
    /// Undying (t-09): a player whose border handoff a full sim refuses asks the director for
    /// another layer at its spot; on by default, `false` (`NW_SIM_LAYER_OVERFLOW=false`) keeps
    /// it here retrying the handoff.
    #[serde(default = "default_layer_overflow")]
    pub layer_overflow: bool,
    /// Esc menu layers (2026-12-06): how often, in milliseconds, the sim reads the new
    /// "Submit Feedback" forms of the global database and answers each of its senders with the
    /// layer list ([`crate::feedback_layers`]); 0 turns it off.
    #[serde(default = "default_feedback_layer_list_ms")]
    pub feedback_layer_list_ms: u64,
    /// Undying (T071): every settlement's storage shed opens the character's one shared
    /// storage (all its chests' stacks as one list, no weight limit shown); each stack stays
    /// saved under the chest it went into, so `false` gives every town its own back. Off by
    /// default.
    #[serde(default)]
    pub shared_storage: bool,
    /// Longest wait for the director's answer to an expedition request (it asks the social
    /// service and opens the instance first).
    #[serde(default = "default_instance_request_timeout_ms")]
    pub instance_request_timeout_ms: u64,
    /// Test worlds only: the tools a new character wears at its first spawn (retail gives a new
    /// character no tool). Empty in every world players use.
    #[serde(default)]
    pub start_tools: Vec<StartTool>,
    /// Undying: the game modes this sim keeps closed (`closed_modes`; the older key
    /// `closed_queues` still reads). A queue join gets 1234 and a failed 4970, an entry a 6776
    /// `ScheduledNotAvailable`; both get [`Self::closed_mode_message`] as a system chat line.
    /// Left out: all eight closed (the owner's order of 2026-12-06).
    #[serde(default = "default_closed_modes", alias = "closed_queues")]
    pub closed_modes: Vec<ClosedMode>,
    /// Undying: the system chat line a player gets on a closed mode; empty sends none.
    #[serde(default = "default_closed_mode_message")]
    pub closed_mode_message: String,
    /// Undying (T259): section `[marks]`: where `!mark` writes. Left out: `!mark` is off.
    #[serde(default)]
    pub marks: MarksConfig,
    /// Whether the mobs walk on the walk map (`nw_sim_core::walk_map`): a mob then takes no step
    /// onto a place where its body does not stand. On by default since 2026-11-27 (the project
    /// owner's order after two days of live play with it on: off by default, no operator
    /// tests it); `false` turns it off.
    #[serde(default = "default_mob_walk_map")]
    pub mob_walk_map: bool,
    /// Undying (walk map file): whether the walk map reads the level's walk map built ahead of
    /// time (`levels/<level>/walk-map.bin`) when the content has one; on by default. The answers
    /// are the same; `false` judges every cell live.
    #[serde(default = "default_mob_walk_map")]
    pub mob_walk_map_file: bool,
    /// The beach a new character goes to after the tutorial (a tutorial sim reads it). Left
    /// out, each character gets a random one.
    #[serde(default)]
    pub start_beach: StartBeachChoice,
    /// Undying (intro1): a new character that skipped the tutorial gets the tutorial's kit,
    /// potions, lore and beach quest at its first open-world login. On by default.
    #[serde(default = "default_skip_kit")]
    pub skip_kit: bool,
    /// Undying: minutes without real input before a player is removed (the AFK kick); 0 is
    /// off. Where the game mode's own AFK rule is shorter (expeditions, arenas), that rule
    /// holds.
    #[serde(default = "default_afk_kick_minutes")]
    pub afk_kick_minutes: u64,
    /// Undying: minutes before the AFK kick that the client shows its AFK warning; 0 is none.
    #[serde(default = "default_afk_warn_minutes")]
    pub afk_warn_minutes: u64,
    /// Undying: game masters are never AFK kicked.
    #[serde(default = "default_true")]
    pub afk_exempt_game_masters: bool,
    /// Undying (T405): an instance with no player for this many milliseconds sleeps: its mobs
    /// and scripts stop until a player is back. 0 is never. The director's
    /// `[instances] empty_timeout_ms` still ends it.
    #[serde(default = "default_instance_sleep_after_ms")]
    pub instance_sleep_after_ms: u64,
    /// Undying: any player may open an expedition alone or with a group under its
    /// `MinGroupSize` (edge-http `[expeditions] small_group_entry` tells the client). On when
    /// left out.
    #[serde(default = "default_true")]
    pub small_group_entry: bool,
    /// Undying (T079): the server's rate multipliers.
    #[serde(default)]
    pub rates: Rates,
    /// Undying (T083): the folder of the coin and item reason log
    /// (`ledger-<sim>-<YYYY-MM-DD>.jsonl`); left out, no log is written.
    #[serde(default)]
    pub ledger_dir: Option<PathBuf>,
    /// Undying (T249): the duel area.
    #[serde(default)]
    pub duel: DuelConfig,
    /// Undying: how the mutation weeks that no retail capture holds are picked: `seeded` (the
    /// default) or `retail_cycle`.
    #[serde(default)]
    pub mutation_rotation: nw_content::mutations::MutationRotation,
    /// Undying (T190): attribute points of item perks the datasheets leave at 0
    /// (`[[gear_attribute_perks]]`, [`nw_content::gear_attributes`]). Empty by default: the
    /// normal attribute perks give none, as before.
    #[serde(default)]
    pub gear_attribute_perks: Vec<GearAttributePerk>,
}

/// Undying (T190): one `[[gear_attribute_perks]]` entry: the points an item perk gives at gear
/// score 100, grown with its `ScalingPerGearScore`. The retail values are not in the game data
/// (owner decision).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GearAttributePerk {
    /// The `PerkID` (`PerkID_Stat_ArmorSentry`).
    pub perk: String,
    /// The points: Constitution, Focus, Strength, Dexterity, Intelligence.
    pub points: [i64; 5],
}

/// Undying (intro1): `skip_kit` left out is on.
const fn default_skip_kit() -> bool {
    true
}

/// The beach a new character goes to after the tutorial (`start_beach`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartBeachChoice {
    /// One of the beaches, each with the same chance.
    #[default]
    Random,
    /// The beach south of Monarch's Bluffs.
    MonarchsBluffs,
    /// The beach south of Windsward.
    Windsward,
}

impl StartBeachChoice {
    /// The one beach of the choice; `None`: a random one.
    pub const fn beach(self) -> Option<StartBeach> {
        match self {
            Self::Random => None,
            Self::MonarchsBluffs => Some(StartBeach::MonarchsBluffs),
            Self::Windsward => Some(StartBeach::Windsward),
        }
    }
}

/// The owner's line for a closed mode (2026-12-06).
pub const CLOSED_MODE_MESSAGE: &str =
    "Sorry, this does not work at this minute please check back later";

fn default_closed_mode_message() -> String {
    CLOSED_MODE_MESSAGE.to_owned()
}

fn default_closed_modes() -> Vec<ClosedMode> {
    ClosedMode::ALL.to_vec()
}

/// A group of game modes an operator can close (`closed_modes`). Expeditions are never closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosedMode {
    /// The 3v3 arena (queue).
    Arena,
    /// Outpost Rush (queue).
    OutpostRush,
    /// Capture the flag (queue).
    CaptureTheFlag,
    /// The catacombs (queue).
    Catacombs,
    /// Raids: `IsPUGRaidTrial` (Hive of Gorgons, Monarch's Bluffs).
    Raids,
    /// Soul trials: `IsSoloTrial` (story and season soul trials).
    SoulTrials,
    /// Season trials: `IsSeasonTrial`.
    SeasonTrials,
    /// Elite trials: the other `IsRaidTrial` modes (the Sandworm).
    EliteTrials,
}

impl ClosedMode {
    /// Every group.
    pub const ALL: [Self; 8] = [
        Self::Arena,
        Self::OutpostRush,
        Self::CaptureTheFlag,
        Self::Catacombs,
        Self::Raids,
        Self::SoulTrials,
        Self::SeasonTrials,
        Self::EliteTrials,
    ];

    /// Its bit in [`ClosedModes`].
    const fn bit(self) -> u8 {
        1 << self as u8
    }

    /// The group of `mode`; `None` for an expedition.
    pub fn of(mode: &InstanceMode, catalog: &InstanceCatalog) -> Option<Self> {
        match mode.kind {
            InstanceKind::Arena => Some(Self::Arena),
            InstanceKind::OutpostRush => Some(Self::OutpostRush),
            InstanceKind::CaptureTheFlag => Some(Self::CaptureTheFlag),
            InstanceKind::Catacombs => Some(Self::Catacombs),
            InstanceKind::SoloTrial => Some(Self::SoulTrials),
            InstanceKind::RaidTrial if catalog.is_season_trial(mode.crc) => {
                Some(Self::SeasonTrials)
            }
            InstanceKind::RaidTrial if catalog.is_raid(mode.crc) => Some(Self::Raids),
            InstanceKind::RaidTrial => Some(Self::EliteTrials),
            InstanceKind::Expedition => None,
        }
    }
}

/// The set of closed groups ([`SimConfig::closed_modes`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClosedModes(u8);

impl ClosedModes {
    /// The set of `modes`.
    pub fn of(modes: &[ClosedMode]) -> Self {
        Self(modes.iter().fold(0, |bits, mode| bits | mode.bit()))
    }

    /// Whether group `group` is closed.
    pub const fn closes(self, group: ClosedMode) -> bool {
        self.0 & group.bit() != 0
    }

    /// Whether game mode `mode` of `catalog` is closed.
    pub fn holds(self, mode: &InstanceMode, catalog: &InstanceCatalog) -> bool {
        self.0 != 0 && ClosedMode::of(mode, catalog).is_some_and(|group| self.closes(group))
    }
}

/// A tool a new character of a test world wears ([`SimConfig::start_tools`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartTool {
    /// The item id (`MasterItemDefinitions` `ItemID`): `LoggingAxeT1`.
    pub item: String,
    /// Its paperdoll tool slot: 33 logging, 34 harvesting, 35 skinning, 36 mining, 37 fishing.
    pub slot: u32,
}

/// The paperdoll tool slots (`CHOPPING_SLOT` 33 to `FISHING_SLOT` 37).
const TOOL_SLOTS: std::ops::RangeInclusive<u32> = 33..=37;

/// The role of a sim (architecture spec section 4.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SimRole {
    /// Cells of the open map, or the tutorial.
    #[default]
    OpenMap,
    /// One expedition, raid or trial at a time, on the level of its game mode (its `level` is
    /// the lower-case map name, `nw_dungeon_windsward_00`).
    Instance,
}

/// The wait for an instance answer when the file names none: above the director's group and
/// opening waits and its start wait for an instance sim it starts (`start_wait_ms`, 60 s).
const DEFAULT_INSTANCE_REQUEST_TIMEOUT_MS: u64 = 65_000;

const fn default_instance_request_timeout_ms() -> u64 {
    DEFAULT_INSTANCE_REQUEST_TIMEOUT_MS
}

/// Undying (T389): the bundle step's fewest players per thread when the file does not say.
const fn default_bundle_min_players() -> usize {
    crate::world::MIN_PLAYERS_PER_THREAD
}

/// Whether the mobs walk on the walk map when the file does not say.
const DEFAULT_MOB_WALK_MAP: bool = true;

const fn default_mob_walk_map() -> bool {
    DEFAULT_MOB_WALK_MAP
}

/// Undying (t-09): overflow layer moves are on unless the file says not.
const fn default_layer_overflow() -> bool {
    true
}

/// Esc menu layers: the default time between two reads of new feedback forms.
pub const DEFAULT_FEEDBACK_LAYER_LIST_MS: u64 = 2_000;

const fn default_feedback_layer_list_ms() -> u64 {
    DEFAULT_FEEDBACK_LAYER_LIST_MS
}

/// Undying: the default AFK kick: 30 minutes without real input (owner request).
pub const DEFAULT_AFK_KICK_MINUTES: u64 = 30;
/// Undying: the default warning before the AFK kick: 2 minutes, the time left that retail's
/// expedition warning (2139) carried (`Expedition` row, 300 - 180 s).
pub const DEFAULT_AFK_WARN_MINUTES: u64 = 2;
const MS_PER_MINUTE: u64 = 60_000;

const fn default_afk_kick_minutes() -> u64 {
    DEFAULT_AFK_KICK_MINUTES
}

const fn default_afk_warn_minutes() -> u64 {
    DEFAULT_AFK_WARN_MINUTES
}

const fn default_true() -> bool {
    true
}

/// Undying (T405): the default time an instance stays empty before it sleeps: the mobs'
/// own quiet time before they sleep ([`DEFAULT_SLEEP_AFTER_MS`]), so a mob that lost its
/// target is home first.
pub const DEFAULT_INSTANCE_SLEEP_AFTER_MS: u64 = DEFAULT_SLEEP_AFTER_MS;

const fn default_instance_sleep_after_ms() -> u64 {
    DEFAULT_INSTANCE_SLEEP_AFTER_MS
}

/// Undying: the AFK kick: a player with no real input for `kick_ms` is removed, with the AFK
/// warning `kick_ms - warn_ms` before ([`crate::world`] AFK module).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AfkKick {
    /// Idle time to the removal.
    pub kick_ms: u64,
    /// Idle time to the warning; `kick_ms` for none.
    pub warn_ms: u64,
    /// Game masters are never kicked.
    pub exempt_game_masters: bool,
}

/// Undying (T259): section `[marks]`: the folder of the GM `!mark` files, one JSON-lines file
/// per table (`<folder>/<table>.jsonl`). Left out: `!mark` answers that marks are off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MarksConfig {
    /// The folder; made at the first mark. Relative to the sim's working folder.
    pub folder: Option<PathBuf>,
}

/// `[admin]` (admin tools spec section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminSection {
    /// Time between two admin snapshots on the bus; 0 is off, and then the sim does no snapshot
    /// work.
    pub snapshot_interval_ms: u64,
    /// Most GM mobs one command (GM tool, script or event) spawns, at least 1. Our own limit, not
    /// a retail one: each GM mob runs its tree on every tick, so a mistyped count must not fill
    /// a cell.
    #[serde(default = "default_max_gm_spawn")]
    pub max_gm_spawn: u32,
    /// Undying: every player may use `!stats`; off, only staff may.
    #[serde(default)]
    pub stats_for_everyone: bool,
}

impl Default for AdminSection {
    fn default() -> Self {
        Self {
            snapshot_interval_ms: 0,
            max_gm_spawn: DEFAULT_MAX_GM_SPAWN,
            stats_for_everyone: false,
        }
    }
}

/// [`AdminSection::max_gm_spawn`] of a file that names none: a ring of 50 mobs, 2 m apart
/// (`SPAWN_SPACING_M`), is about 32 m across, one fight's worth.
const DEFAULT_MAX_GM_SPAWN: u32 = 50;

const fn default_max_gm_spawn() -> u32 {
    DEFAULT_MAX_GM_SPAWN
}

/// Shortest snapshot interval that is not off.
pub const MIN_SNAPSHOT_INTERVAL_MS: u64 = 100;

/// A value of the configuration that is not allowed.
#[derive(Debug, thiserror::Error)]
pub enum SimConfigError {
    /// The file cannot be read or has a wrong key or type.
    #[error(transparent)]
    Load(#[from] ConfigError),
    /// A value is not allowed.
    #[error("config value `{key}` is not valid: {reason}")]
    Invalid {
        /// Key path.
        key: &'static str,
        /// Why the value is refused.
        reason: &'static str,
    },
}

/// Reads and checks the configuration.
///
/// # Errors
///
/// Returns [`SimConfigError`] when the file is missing, has a wrong key, or a value is not
/// allowed.
pub fn load_sim_config(path: &Path) -> Result<SimConfig, SimConfigError> {
    let config: SimConfig = load_config(path, SIM_ENV_PREFIX)?;
    config.validate()?;
    Ok(config)
}

impl SimConfig {
    fn validate(&self) -> Result<(), SimConfigError> {
        let invalid = |key, reason| Err(SimConfigError::Invalid { key, reason });
        if !self
            .world_database_password_env
            .starts_with(SECRET_ENV_PREFIX)
        {
            return invalid("world_database_password_env", "must start with NW_SECRET_");
        }
        if !self
            .global_database_password_env
            .starts_with(SECRET_ENV_PREFIX)
        {
            return invalid("global_database_password_env", "must start with NW_SECRET_");
        }
        self.leaderboard_calendar()?;
        if self.level.is_empty() {
            return invalid("level", "must not be empty");
        }
        // Ghosts go in as many bus messages as they need (`nw_bus::ghost_parts`).
        if self.max_players == 0 {
            return invalid("max_players", "must be above 0");
        }
        if self.layer == 0 {
            return invalid("layer", "must be 1 or more");
        }
        if self.afk_kick_minutes > 0 && self.afk_warn_minutes >= self.afk_kick_minutes {
            return invalid("afk_warn_minutes", "must be below afk_kick_minutes");
        }
        if !(self.handoff_margin_m.is_finite() && self.handoff_margin_m >= 0.0) {
            return invalid("handoff_margin_m", "must be a finite number of at least 0");
        }
        let times = [
            self.handoff_timeout_ms,
            self.handoff_retry_ms,
            self.forward_ttl_ms,
            self.ghost_ttl_ms,
        ];
        if times.contains(&0) {
            return invalid("handoff", "times must be above 0");
        }
        if !(1..=MAX_VISIBLE_PLAYERS).contains(&self.max_visible_players) {
            return invalid(
                "max_visible_players",
                "must be at least 1 and at most 500 (the slot and card-refresh budget)",
            );
        }
        if self.admin.max_gm_spawn == 0 {
            return invalid("admin.max_gm_spawn", "must be at least 1");
        }
        let snapshot = self.admin.snapshot_interval_ms;
        if snapshot != 0 && snapshot < MIN_SNAPSHOT_INTERVAL_MS {
            return invalid(
                "admin.snapshot_interval_ms",
                "must be 0 (off) or at least 100",
            );
        }
        if self.ghost_ttl_ms < TICK_MS {
            return invalid("ghost_ttl_ms", "must be at least one tick (34 ms)");
        }
        if self.forward_ttl_ms <= self.handoff_timeout_ms {
            return invalid("forward_ttl_ms", "must be longer than handoff_timeout_ms");
        }
        self.combat.validate(self.interest_radius_m)?;
        self.rates.validate()?;
        self.duel.validate()?;
        self.trading_post.validate()?;
        if !self.mob_ai.is_valid() {
            return Err(SimConfigError::Invalid {
                key: "mob_ai",
                reason: "intervals must be above 0 and the bands must rise",
            });
        }
        if !(self.interest_radius_m.is_finite() && self.interest_radius_m > 0.0) {
            return invalid("interest_radius_m", "must be a finite number above 0");
        }
        let band = [self.ground_tolerance_m, self.max_height_above_ground_m];
        if band
            .iter()
            .any(|value| !(value.is_finite() && *value >= 0.0))
        {
            return invalid("ground", "tolerances must be finite numbers of at least 0");
        }
        if self.save_interval_ms == 0 || self.heartbeat_interval_ms == 0 {
            return invalid("intervals", "must be above 0");
        }
        if self.heartbeat_misses == 0 {
            return invalid("heartbeat_misses", "must be above 0");
        }
        self.move_limits()
            .map_err(|error| SimConfigError::Invalid {
                key: error.name,
                reason: error.rule,
            })?;
        Ok(())
    }

    /// The leaderboard rotation calendar of `[leaderboards]`: the rotation keys the config
    /// layers give the client, so the sim names the same boards (study note
    /// `docs/re/2026-09-18-leaderboards-and-analytics.md`).
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a start date the calendar does not have or a
    /// reset hour past the day.
    pub fn leaderboard_calendar(&self) -> Result<RotationCalendar, SimConfigError> {
        self.leaderboards
            .calendar()
            .map_err(|error| SimConfigError::Invalid {
                key: error.key,
                reason: error.reason,
            })
    }

    /// The settings of the world state on a level with the edges `bounds` and its sea at
    /// `ocean_level_m`.
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a movement limit that is not usable.
    pub fn world_settings(
        &self,
        bounds: CellBounds,
        ocean_level_m: f32,
        instances: &InstanceCatalog,
    ) -> Result<WorldSettings, SimConfigError> {
        let limits = self
            .move_limits()
            .map_err(|error| SimConfigError::Invalid {
                key: error.name,
                reason: error.rule,
            })?;
        Ok(WorldSettings {
            interest_radius_m: self.interest_radius_m,
            // Undying (T259): one small leak per sim start keeps the settings `Copy`.
            mark_folder: self
                .marks
                .folder
                .clone()
                .map(|folder| &*Box::leak(folder.into_boxed_path())),
            max_visible_players: self.max_visible_players,
            max_players: self.max_players,
            limits,
            bounds,
            handoff_margin_m: self.handoff_margin_m,
            handoff_retry_ms: self.handoff_retry_ms,
            ghost_ttl_ms: self.ghost_ttl_ms,
            tick_threads: self.tick_threads(),
            bundle_min_players: self.bundle_min_players,
            level: self.level_spec(instances)?,
            ocean_level_m,
            instance_role: self.role == SimRole::Instance,
            world_events: self.role == SimRole::OpenMap
                && self.level == nw_world::dungeon_scripts::OPEN_WORLD_LEVEL,
            instance_request_timeout_ms: self.instance_request_timeout_ms,
            max_gm_spawn: self.admin.max_gm_spawn,
            closed_modes: ClosedModes::of(&self.closed_modes),
            // Read once per sim start; the line lives as long as the sim.
            closed_mode_message: Box::leak(self.closed_mode_message.clone().into_boxed_str()),
            start_beach: self.start_beach.beach(),
            skip_kit: self.skip_kit,
            world_id: self.world_id,
            duel: self.duel,
            layer: self.layer,
            layer_overflow: self.layer_overflow,
            stats_for_everyone: self.admin.stats_for_everyone,
            shared_storage: self.shared_storage,
            afk_kick: self.afk_kick(),
            instance_sleep_after_ms: self.instance_sleep_after_ms,
            small_group_entry: self.small_group_entry,
        })
    }

    /// Undying: the AFK kick; `None` when `afk_kick_minutes` is 0.
    pub fn afk_kick(&self) -> Option<AfkKick> {
        (self.afk_kick_minutes > 0).then(|| {
            let kick_ms = self.afk_kick_minutes.saturating_mul(MS_PER_MINUTE);
            AfkKick {
                kick_ms,
                warn_ms: kick_ms
                    .saturating_sub(self.afk_warn_minutes.saturating_mul(MS_PER_MINUTE)),
                exempt_game_masters: self.afk_exempt_game_masters,
            }
        })
    }

    /// The start tools, each in a tool slot.
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a tool in a slot that is no tool slot.
    pub fn start_tools(&self) -> Result<Vec<StartTool>, SimConfigError> {
        match self
            .start_tools
            .iter()
            .find(|tool| !TOOL_SLOTS.contains(&tool.slot))
        {
            Some(_) => Err(SimConfigError::Invalid {
                key: "start_tools",
                reason: "every slot must be a tool slot, 33 to 37",
            }),
            None => Ok(self.start_tools.clone()),
        }
    }

    /// The level this sim names to the client: the open map or the tutorial, or for an instance
    /// sim the level of a game mode of `instances` (each instance names its own frame).
    ///
    /// # Errors
    ///
    /// Returns [`SimConfigError::Invalid`] for a level this server cannot name.
    pub fn level_spec(&self, instances: &InstanceCatalog) -> Result<LevelSpec, SimConfigError> {
        match self.role {
            SimRole::OpenMap => LevelSpec::of_folder(&self.level).ok_or(SimConfigError::Invalid {
                key: "level",
                reason: "not a level this server can name to the client",
            }),
            SimRole::Instance => instances
                .of_level(&self.level)
                .find_map(|mode| mode.map_of(&self.level))
                .map(|map| {
                    LevelSpec::instance(&map.folder, &map.map_name, &map.coatlicue_path, map.frame)
                })
                .ok_or(SimConfigError::Invalid {
                    key: "level",
                    reason: "no expedition, raid or trial has this level",
                }),
        }
    }

    /// The combat settings on the rows of `data` with the vitals `spawns` of the level and the
    /// mob AI `ai`.
    pub fn combat_settings(
        &self,
        data: Arc<CombatData>,
        spawns: Arc<[VitalsSpawn]>,
        ai: Arc<MobAi>,
    ) -> CombatSettings {
        let combat = &self.combat;
        CombatSettings {
            data,
            spawns,
            ai,
            wake_radius_m: combat.wake_radius_m.unwrap_or(self.interest_radius_m),
            sleep_after_ms: combat.sleep_after_ms,
            attack_reach_m: combat.attack_reach_m,
            mob_respawn_ms: combat.mob_respawn_ms,
            named_respawn_ms: combat.named_respawn_ms,
            armor_share: combat.armor_share,
            reach_margin_m: combat.reach_margin_m,
            min_attack_interval_ms: combat.min_attack_interval_ms,
            attack_intervals: combat
                .min_attack_interval_by_weapon
                .iter()
                .map(|(tag, ms)| (nw_content::player_attacks::stance_key(tag), *ms))
                .collect(),
            min_respawn_ms: combat.min_respawn_ms,
            seed: combat.seed.unwrap_or_else(random_seed),
            asset_sub_id: combat.asset_sub_id,
            loot_drop_multiplier: combat.loot_drop_multiplier,
            player_armor_factor: combat.player_armor_factor,
            rates: self.rates,
        }
    }

    /// Threads of the bundle step: `tick_threads`, or every core when it is 0.
    pub fn tick_threads(&self) -> usize {
        if self.tick_threads == ALL_CORES {
            std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
        } else {
            self.tick_threads
        }
    }

    /// The movement limits (M4 spec section 7.2 with sections 15 and 16).
    ///
    /// # Errors
    ///
    /// Returns [`MoveLimitsError`] for a value that is not usable.
    pub fn move_limits(&self) -> Result<MoveLimits, MoveLimitsError> {
        MoveLimits::new(
            self.run_speed_mps,
            self.speed_margin,
            self.burst_seconds,
            self.ground_tolerance_m,
            self.max_height_above_ground_m,
        )
    }
}

/// A new dice seed from the system's random bytes; the time of day when it has none.
fn random_seed() -> u64 {
    getrandom::u64().unwrap_or_else(|error| {
        tracing::warn!(%error, "no random bytes: the dice seed is the time");
        nw_common::time::unix_ms()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use nw_common::time::CivilDate;

    use super::*;

    const COMMITTED_CONFIG: &str = "../../config/sim.toml";
    /// Sprint (5.5 m/s) with the 15 % road boost (movement numbers note, Check section).
    const BOOSTED_SPRINT_MPS: f32 = 6.325;
    /// The longest gap between two captured movement messages (movement numbers note, section 3).
    const LONGEST_HONEST_GAP_S: f32 = 2.5;
    /// The largest captured fall (movement numbers note, Check section).
    const LARGEST_CAPTURED_FALL_M: f32 = 128.6;
    /// The committed view: more players than retail's 45-vs-45 war showed one client (180).
    const COMMITTED_VISIBLE_PLAYERS: usize = 200;

    /// The committed example configuration.
    /// The committed config, with the tests' fixed dice seed: the same rolls on every run.
    pub(crate) fn committed() -> SimConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let mut config = load_sim_config(&path).expect("committed config");
        config.combat.seed = Some(TEST_SEED);
        config
    }

    /// The fixed dice seed of the tests.
    const TEST_SEED: u64 = 1;

    /// Undying (T259): no mark folder unless the file names one; `[marks] folder` reads.
    #[test]
    fn the_committed_config_has_marks_off_and_a_folder_reads() {
        assert_eq!(committed().marks, MarksConfig::default());
        let marks: MarksConfig = serde_json::from_str(r#"{"folder": "local-data/marks"}"#).expect("marks");
        assert_eq!(marks.folder, Some(PathBuf::from("local-data/marks")));
        assert!(serde_json::from_str::<MarksConfig>(r#"{"dir": "x"}"#).is_err(), "unknown key");
    }

    /// The content folder comes from `NW_CONTENT_DIR` now; the old key is refused.
    #[test]
    fn an_old_content_dir_key_is_refused() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let committed = std::fs::read_to_string(path).expect("committed config");
        let dir = std::env::temp_dir().join(format!("sim-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let old = dir.join("sim.toml");
        std::fs::write(
            &old,
            format!("content_dir = \"local-data/content\"\n{committed}"),
        )
        .expect("write");
        let loaded = load_sim_config(&old);
        let same = dir.join("same.toml");
        std::fs::write(&same, &committed).expect("write");
        let same_loaded = load_sim_config(&same);
        std::fs::remove_dir_all(&dir).expect("clean");
        assert!(loaded.is_err());
        assert!(same_loaded.is_ok(), "the copy without the key loads");
    }

    /// The committed config names no start beach (a random one), and an operator can name one.
    #[test]
    fn the_start_beach_is_random_unless_the_config_names_one() {
        assert_eq!(committed().start_beach.beach(), None);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(path).expect("committed config");
        let dir = std::env::temp_dir().join(format!("sim-config-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        let named = dir.join("sim.toml");
        std::fs::write(&named, format!("start_beach = \"windsward\"\n{text}")).expect("write");
        let loaded = load_sim_config(&named);
        std::fs::remove_dir_all(&dir).expect("clean");
        assert_eq!(
            loaded
                .expect("config with a start beach")
                .start_beach
                .beach(),
            Some(StartBeach::Windsward)
        );
    }

    /// Undying (T079): the committed rates keep the game data, and a negative rate is refused.
    #[test]
    fn the_committed_rates_are_normal_and_a_negative_rate_is_refused() {
        let mut config = committed();
        assert_eq!(config.rates, Rates::default());
        assert_eq!((config.rates.gather_yield, config.rates.repair_cost), (1.0, 1.0));
        config.rates.repair_cost = 0.0;
        assert!(config.validate().is_ok(), "free repairs");
        config.rates.gather_yield = -1.0;
        assert!(config.validate().is_err());
    }

    /// Undying (T249): no duel area unless the file names one; a bad area is refused.
    #[test]
    fn the_committed_config_has_no_duel_area_and_a_bad_one_is_refused() {
        let mut config = committed();
        assert_eq!(config.duel, DuelConfig::default());
        assert_eq!(config.duel.area_radius_m, None);
        config.duel.area_radius_m = Some(30.0);
        assert!(config.validate().is_ok());
        config.duel.area_radius_m = Some(0.0);
        assert!(config.validate().is_err());
        config.duel.area_radius_m = Some(30.0);
        config.duel.leave_grace_ms = 0;
        assert!(config.validate().is_err());
    }

    /// Undying: the AFK kick is on at 30 minutes with a 2 minute warning; 0 turns it off, and a
    /// warning as long as the kick is refused.
    #[test]
    fn the_afk_kick_is_thirty_minutes_and_zero_turns_it_off() {
        let mut config = committed();
        assert_eq!(
            config.afk_kick(),
            Some(AfkKick {
                kick_ms: 1_800_000,
                warn_ms: 1_680_000,
                exempt_game_masters: true,
            })
        );
        config.afk_warn_minutes = 30;
        assert!(config.validate().is_err());
        config.afk_kick_minutes = 0;
        assert!(config.validate().is_ok());
        assert_eq!(config.afk_kick(), None);
    }

    /// Undying (T405): an empty instance sleeps after 30 s unless the file says otherwise.
    #[test]
    fn an_empty_instance_sleeps_after_thirty_seconds() {
        let config = committed();
        assert_eq!(config.instance_sleep_after_ms, 30_000);
        assert_eq!(config.instance_sleep_after_ms, DEFAULT_SLEEP_AFTER_MS);
    }

    /// Undying (T190): the committed config gives no perk attribute points, and an operator's
    /// `[[gear_attribute_perks]]` entry loads.
    #[test]
    fn gear_attribute_perks_are_empty_by_default_and_load() {
        assert!(committed().gear_attribute_perks.is_empty());
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(&path).expect("committed config");
        let with_path =
            std::env::temp_dir().join(format!("sim-gear-perks-{}.toml", std::process::id()));
        std::fs::write(
            &with_path,
            format!(
                "{text}
[[gear_attribute_perks]]
perk = \"PerkID_Stat_ArmorSentry\"
                 points = [2, 0, 0, 0, 0]
"
            ),
        )
        .expect("write the config with a perk");
        let loaded = load_sim_config(&with_path);
        std::fs::remove_file(&with_path).expect("remove the config with a perk");
        assert_eq!(
            loaded.expect("config with a perk").gear_attribute_perks,
            [GearAttributePerk {
                perk: "PerkID_Stat_ArmorSentry".to_owned(),
                points: [2, 0, 0, 0, 0],
            }]
        );
    }

    /// The committed config leaves the walk map on, and an operator can turn it off.
    #[test]
    fn the_committed_config_has_the_mob_walk_map_on() {
        assert!(committed().mob_walk_map);
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(&path).expect("committed config");
        let off_path =
            std::env::temp_dir().join(format!("sim-walk-map-off-{}.toml", std::process::id()));
        std::fs::write(&off_path, format!("mob_walk_map = false\n{text}"))
            .expect("write the config with the map off");
        let loaded = load_sim_config(&off_path);
        std::fs::remove_file(&off_path).expect("remove the config with the map off");
        assert!(!loaded.expect("config with the map off").mob_walk_map);
    }

    /// The committed config with its `closed_modes` line swapped for `line` (empty: left out).
    fn committed_with_closed(line: &str, name: &str) -> Result<SimConfig, SimConfigError> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(&path).expect("committed config");
        let kept: String = text
            .lines()
            .filter(|row| !row.starts_with("closed_modes"))
            .map(|row| format!("{row}\n"))
            .collect();
        let closed_path =
            std::env::temp_dir().join(format!("sim-closed-{name}-{}.toml", std::process::id()));
        std::fs::write(&closed_path, format!("{line}\n{kept}")).expect("write the config");
        let loaded = load_sim_config(&closed_path);
        std::fs::remove_file(&closed_path).expect("remove the config");
        loaded
    }

    /// Undying: the committed config, and a config that leaves the key out, close all eight
    /// groups; the owner's line is the default message.
    #[test]
    fn the_committed_config_closes_the_eight_modes() {
        let committed = committed();
        for config in [
            committed.clone(),
            committed_with_closed("", "absent").expect("absent"),
        ] {
            assert_eq!(config.closed_modes, ClosedMode::ALL);
            assert_eq!(config.closed_mode_message, CLOSED_MODE_MESSAGE);
            let closed = ClosedModes::of(&config.closed_modes);
            assert!(ClosedMode::ALL.iter().all(|group| closed.closes(*group)));
        }
    }

    /// Undying: each group opens on its own; the older key `closed_queues` still reads; an
    /// empty list opens all; an unknown name is refused.
    #[test]
    fn each_mode_is_switched_on_its_own() {
        const NAMES: [&str; 8] = [
            "arena",
            "outpost_rush",
            "capture_the_flag",
            "catacombs",
            "raids",
            "soul_trials",
            "season_trials",
            "elite_trials",
        ];
        for (index, group) in ClosedMode::ALL.iter().enumerate() {
            let rest: Vec<String> = NAMES
                .iter()
                .enumerate()
                .filter(|(at, _)| *at != index)
                .map(|(_, name)| format!("\"{name}\""))
                .collect();
            let line = format!("closed_modes = [{}]", rest.join(", "));
            let config = committed_with_closed(&line, &format!("one{index}")).expect("one open");
            let closed = ClosedModes::of(&config.closed_modes);
            for other in ClosedMode::ALL {
                assert_eq!(
                    closed.closes(other),
                    other != *group,
                    "{other:?} open {group:?}"
                );
            }
        }
        let old = committed_with_closed("closed_queues = [\"catacombs\"]", "old").expect("old");
        assert_eq!(old.closed_modes, [ClosedMode::Catacombs]);
        let open = committed_with_closed("closed_modes = []", "open").expect("open");
        assert_eq!(ClosedModes::of(&open.closed_modes), ClosedModes::default());
        assert!(committed_with_closed("closed_modes = [\"dungeons\"]", "bad").is_err());
    }

    #[test]
    fn start_tools_are_off_and_only_go_in_tool_slots() {
        let mut config = committed();
        assert!(
            config.start_tools().expect("tools").is_empty(),
            "no tools in a players' world"
        );
        config.start_tools = vec![StartTool {
            item: "LoggingAxeT1".to_owned(),
            slot: 33,
        }];
        assert_eq!(config.start_tools().expect("tools").len(), 1);
        config.start_tools[0].slot = 24;
        assert!(
            config.start_tools().is_err(),
            "a main-hand slot is no tool slot"
        );
    }

    #[test]
    fn the_committed_config_is_valid() {
        let config = committed();
        assert_eq!(config.level, "newworld_vitaeeterna");
        assert_eq!(config.max_visible_players, COMMITTED_VISIBLE_PLAYERS);
        assert!(config.max_height_above_ground_m > LARGEST_CAPTURED_FALL_M);
    }

    /// Undying (skillb): the committed per-weapon attack intervals are the code's, each under
    /// the 400 ms default, and a zero is refused.
    #[test]
    fn the_committed_weapon_intervals_are_the_defaults_and_a_zero_is_refused() {
        let config = committed();
        assert_eq!(
            config.combat.min_attack_interval_by_weapon,
            CombatConfig::default().min_attack_interval_by_weapon
        );
        assert!(
            DEFAULT_ATTACK_INTERVALS
                .iter()
                .all(|(_, ms)| *ms < DEFAULT_MIN_ATTACK_INTERVAL_MS)
        );
        let mut zero = config.combat;
        zero.min_attack_interval_by_weapon
            .insert("1H_Melee,Sword".to_owned(), 0);
        assert!(zero.validate(config.interest_radius_m).is_err());
    }

    #[test]
    fn the_committed_resets_are_the_us_east_servers() {
        use nw_content::resets::ServerRegion;

        assert_eq!(
            committed().resets,
            ResetClock {
                region: ServerRegion::UsEast,
            },
            "the region of the committed edge world (`us-east`)"
        );
    }

    #[test]
    fn the_committed_sim_runs_the_open_map_and_waits_for_instance_answers() {
        let config = committed();
        assert_eq!(config.role, SimRole::OpenMap);
        assert!(config.instance_request_timeout_ms > 0);
        let level = config
            .level_spec(&InstanceCatalog::default())
            .expect("open map");
        assert!(!level.private);
        let instance = SimConfig {
            role: SimRole::Instance,
            level: "nw_dungeon_windsward_00".to_owned(),
            ..config
        };
        assert!(
            instance.level_spec(&InstanceCatalog::default()).is_err(),
            "an instance level needs its game mode"
        );
    }

    #[test]
    fn the_committed_config_has_no_snapshot() {
        assert_eq!(committed().admin.snapshot_interval_ms, 0);
        // Undying (T083): no reason log unless an operator sets its folder.
        assert_eq!(committed().ledger_dir, None);
    }

    #[test]
    fn a_gm_spawn_limit_of_0_is_refused() {
        let mut config = committed();
        assert_eq!(config.admin.max_gm_spawn, DEFAULT_MAX_GM_SPAWN);
        config.admin.max_gm_spawn = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn a_snapshot_interval_below_100_ms_is_refused() {
        for (interval, ok) in [(0, true), (1, false), (99, false), (100, true)] {
            let mut config = committed();
            config.admin.snapshot_interval_ms = interval;
            assert_eq!(config.validate().is_ok(), ok, "{interval} ms");
        }
    }

    #[test]
    fn bad_values_are_refused() {
        let mut config = committed();
        config.world_database_password_env = "WORLD_PASSWORD".to_owned();
        assert!(config.validate().is_err());
        let mut config = committed();
        config.interest_radius_m = f32::NAN;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.heartbeat_misses = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.speed_margin = -1.0;
        assert!(matches!(
            config.validate(),
            Err(SimConfigError::Invalid {
                key: "speed_margin",
                ..
            })
        ));
        let mut config = committed();
        config.max_players = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.max_players = u32::MAX;
        assert!(config.validate().is_ok(), "ghosts of any count go in parts");
        // Undying (T060): layers count from 1; the committed config is on the first.
        assert_eq!(committed().layer, nw_bus::FIRST_LAYER);
        let mut config = committed();
        config.layer = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.handoff_margin_m = -1.0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.handoff_timeout_ms = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.max_visible_players = MAX_VISIBLE_PLAYERS + 1;
        assert!(config.validate().is_err(), "past the slot budget");
        let mut config = committed();
        config.max_visible_players = 0;
        assert!(config.validate().is_err(), "a player sees someone");
        let mut config = committed();
        config.ghost_ttl_ms = 1;
        assert!(config.validate().is_err(), "ghosts live at least one tick");
        let mut config = committed();
        config.forward_ttl_ms = config.handoff_timeout_ms;
        assert!(config.validate().is_err(), "forwards outlive a handoff");
        let mut config = committed();
        config.global_database_password_env = "GLOBAL_PASSWORD".to_owned();
        assert!(config.validate().is_err());
        let mut config = committed();
        config.leaderboards.rotation_start_date = "2023-02-30".to_owned();
        assert!(config.validate().is_err(), "no such day");
        let mut config = committed();
        config.leaderboards.weekly_reset_hour = 24;
        assert!(config.validate().is_err(), "past the day");
    }

    #[test]
    fn the_committed_rotations_are_the_retail_keys() {
        assert_eq!(
            committed().leaderboard_calendar().ok(),
            Some(RotationCalendar {
                start: CivilDate {
                    year: 2023,
                    month: 2,
                    day: 7
                },
                reset_hour: 2,
                season: 11
            })
        );
    }

    #[test]
    fn the_combat_section_has_its_defaults() {
        let config = committed();
        assert_eq!(
            config.combat,
            CombatConfig {
                seed: Some(TEST_SEED),
                ..CombatConfig::default()
            },
            "the committed file sets no seed: each start rolls one"
        );
        assert_eq!(
            config.combat.rows(),
            nw_content::combat::CombatRows::default()
        );
        let ai = || Arc::new(MobAi::empty());
        let data = || Arc::new(crate::combat::test_support::test_data());
        let combat = config.combat_settings(data(), Arc::from([]), ai());
        assert_eq!(
            combat.wake_radius_m, config.interest_radius_m,
            "wake defaults to interest"
        );
        let mut set = committed();
        set.combat.wake_radius_m = Some(config.interest_radius_m * 2.0);
        assert_eq!(
            set.combat_settings(data(), Arc::from([]), ai())
                .wake_radius_m,
            config.interest_radius_m * 2.0
        );
        assert_eq!(
            config.mob_ai,
            crate::mob_ai::RETAIL_AI_RATES,
            "the retail rates"
        );
    }

    /// A config key and the fault that must make the check refuse it.
    type CombatFault = (&'static str, fn(&mut CombatConfig));

    #[test]
    fn bad_combat_values_are_refused() {
        let cases: [CombatFault; 5] = [
            ("combat.attack_reach_m", |c| c.attack_reach_m = 0.0),
            ("combat.times", |c| c.mob_respawn_ms = 0),
            ("combat.armor_share", |c| c.armor_share = 1.5),
            ("combat.player_armor_factor", |c| c.player_armor_factor = 0.0),
            ("combat.wake_radius_m", |c| c.wake_radius_m = Some(f32::NAN)),
        ];
        for (key, fault) in cases {
            let mut config = committed();
            fault(&mut config.combat);
            assert!(
                matches!(config.validate(), Err(SimConfigError::Invalid { key: found, .. }) if found == key),
                "{key}: {:?}",
                config.validate()
            );
        }
    }

    #[test]
    fn zero_tick_threads_means_every_core() {
        let mut config = committed();
        config.tick_threads = ALL_CORES;
        assert!(config.tick_threads() >= 1);
        config.tick_threads = 3;
        assert_eq!(config.tick_threads(), 3);
    }

    #[test]
    fn the_speed_limit_is_above_boosted_sprint() {
        let limits = committed().move_limits().expect("limits");
        assert!(limits.max_speed_mps > BOOSTED_SPRINT_MPS);
        assert!(committed().burst_seconds > LONGEST_HONEST_GAP_S);
    }
}
