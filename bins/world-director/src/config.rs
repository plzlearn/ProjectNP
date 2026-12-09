// SPDX-License-Identifier: AGPL-3.0-or-later
//! `config/world-director.toml` with `NW_DIRECTOR_` overrides (M5 spec section 6).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use nw_common::config::{ConfigError, SECRET_ENV_PREFIX, load_config};
use nw_db::{DatabaseConfig, GlobalDatabase};
use nw_sim_core::{Ground, Position};
use serde::Deserialize;
use uuid::Uuid;

use crate::sims::AreaMap;

/// Environment prefix of `world-director` overrides.
pub const DIRECTOR_ENV_PREFIX: &str = "NW_DIRECTOR_";

/// The whole `world-director` configuration.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectorConfig {
    /// The world, the same `[[world]] id` as in `config/edge.toml`.
    pub world_id: Uuid,
    /// NATS, internal only.
    pub nats_url: String,
    /// Valkey of `edge-http`, for the free player slots.
    pub valkey_url: String,
    /// The world database.
    pub world_database: DatabaseConfig,
    /// The environment variable with the world database password; it starts with `NW_SECRET_`.
    pub world_database_password_env: String,
    /// The global database, for the admin ranks and the account ages: an account with the game
    /// master rank gets the client GM flag, and a young account without a rank is in probation.
    /// Without it no account gets GM rights and none is in probation.
    #[serde(default)]
    pub global_database: Option<GlobalDatabase>,
    /// The pinned client build file.
    pub client_build_config: PathBuf,
    /// The open map level.
    pub level: String,
    /// Where characters that were never in the world appear, in turn.
    pub start_positions: Vec<StartPosition>,
    /// Edge length of a cell, in metres.
    pub cell_size_m: f32,
    /// Undying: where the stripes of the open-map sims end, in metres from the west edge: one
    /// list per count of sims (a list of N - 1 rising x values is for N sims). Each border
    /// moves to the nearest cell edge. A count of sims with no list gets even stripes, as
    /// without this key.
    #[serde(default)]
    pub stripe_borders_m: Vec<Vec<f32>>,
    /// Undying: area maps, one per count of open-map sims in a layer; for that count a map wins
    /// over `stripe_borders_m`. Read at start only.
    #[serde(default)]
    pub area_maps: Vec<AreaMap>,
    /// Longest wait for a sim to take a player.
    pub admit_timeout_ms: u64,
    /// Time between table publications and free-slot reports; sims beat at the same interval.
    pub heartbeat_interval_ms: u64,
    /// Missed sim heartbeats before its cells go to the other sims.
    pub heartbeat_misses: u32,
    /// Internal Prometheus listener.
    pub metrics_listen: SocketAddr,
    /// `tracing` filter, for example `info`.
    pub log_filter: String,
    /// The instances (expeditions, raids, trials); without this section the world opens none.
    #[serde(default)]
    pub instances: Option<InstancesConfig>,
    /// Undying (T334): `[tutorial_skip]`, the test characters that go straight to the open
    /// world while the tutorial is on; without it every new character takes the tutorial.
    #[serde(default)]
    pub tutorial_skip: crate::join::TutorialSkip,
    /// Undying (T060): `[layers]`, the placement of joins on the layers of the open world;
    /// without it the defaults (no soft cap). One layer needs none of it.
    #[serde(default)]
    pub layers: LayersConfig,
    /// Undying: `[market]`, the house market maker of the trading post ([`crate::market`]);
    /// without it the trading post holds only the players' orders.
    #[serde(default)]
    pub market: Option<crate::market::MarketConfig>,
}

/// Undying (T060): the `[layers]` section.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayersConfig {
    /// Players of one area sim above which a new player goes to another layer (a group or a
    /// last layer may pass it, never the sim's own `max_players`); none: only `max_players`.
    #[serde(default)]
    pub soft_cap: Option<u32>,
    /// How long a character's last layer is kept: a relog within it returns there.
    #[serde(default = "default_last_layer_ttl_ms")]
    pub last_layer_ttl_ms: u64,
    /// Longest wait for the social service's answer about a joining character's group.
    #[serde(default = "default_group_timeout_ms")]
    pub group_timeout_ms: u64,
    /// The shortest time between two layer switches of a player; game masters have none.
    #[serde(default = "default_switch_cooldown_ms")]
    pub switch_cooldown_ms: u64,
    /// Undying (layer pick): the shortest time between two layers a player picks by hand
    /// (`!layer N`); game masters have none.
    #[serde(default = "default_pick_cooldown_ms")]
    pub pick_cooldown_ms: u64,
    /// Undying (T060, slice 6): how long a layer a game master drains takes no new players
    /// before its sims move the rest to the other layers.
    #[serde(default = "default_drain_grace_ms")]
    pub drain_grace_ms: u64,
}

impl Default for LayersConfig {
    fn default() -> Self {
        Self {
            soft_cap: None,
            last_layer_ttl_ms: default_last_layer_ttl_ms(),
            group_timeout_ms: default_group_timeout_ms(),
            switch_cooldown_ms: default_switch_cooldown_ms(),
            pick_cooldown_ms: default_pick_cooldown_ms(),
            drain_grace_ms: default_drain_grace_ms(),
        }
    }
}

impl LayersConfig {
    /// The settings of the director loop.
    pub fn settings(&self) -> crate::layers::LayerSettings {
        crate::layers::LayerSettings {
            soft_cap: self.soft_cap,
            last_layer_ttl: std::time::Duration::from_millis(self.last_layer_ttl_ms),
            group_timeout: std::time::Duration::from_millis(self.group_timeout_ms),
            switch_cooldown: std::time::Duration::from_millis(self.switch_cooldown_ms),
            pick_cooldown: std::time::Duration::from_millis(self.pick_cooldown_ms),
            drain_grace: std::time::Duration::from_millis(self.drain_grace_ms),
            draining: std::collections::BTreeSet::new(),
        }
    }
}

const fn default_last_layer_ttl_ms() -> u64 {
    crate::layers::DEFAULT_LAST_LAYER_TTL_MS
}

const fn default_group_timeout_ms() -> u64 {
    crate::layers::DEFAULT_GROUP_TIMEOUT_MS
}

const fn default_switch_cooldown_ms() -> u64 {
    crate::layers::DEFAULT_SWITCH_COOLDOWN_MS
}

const fn default_pick_cooldown_ms() -> u64 {
    crate::layers::DEFAULT_PICK_COOLDOWN_MS
}

const fn default_drain_grace_ms() -> u64 {
    crate::layers::DEFAULT_DRAIN_GRACE_MS
}

/// The `[instances]` section: how the director runs the instance sims. These are operator
/// settings (resource use), not game values.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstancesConfig {
    /// An instance with no player for this long ends and its sim is free again.
    pub empty_timeout_ms: u64,
    /// Longest wait for an instance sim to open an instance.
    pub open_timeout_ms: u64,
    /// Longest wait for the social service's answer about a group.
    pub group_timeout_ms: u64,
    /// How the director starts instance sims itself; without it the operator starts them
    /// (each with `role = "instance"` and the level of its expeditions).
    #[serde(default)]
    pub launch: Option<LaunchConfig>,
    /// The matchmaking queue of the arena.
    #[serde(default = "MatchConfig::arena")]
    pub arena: MatchConfig,
    /// The matchmaking queue of Outpost Rush.
    #[serde(default = "MatchConfig::outpost_rush")]
    pub outpost_rush: MatchConfig,
    /// The matchmaking queue of capture the flag.
    #[serde(default = "MatchConfig::capture_the_flag")]
    pub capture_the_flag: MatchConfig,
    /// The matchmaking queue of the catacombs.
    #[serde(default)]
    pub catacombs: CatacombsQueueConfig,
    /// The matchmaking queue of random regular expeditions (`6322`).
    #[serde(default = "MatchConfig::random_dungeon")]
    pub random_dungeon: MatchConfig,
    /// Undying: an expedition queue (random or chosen) forms with the players it found after
    /// `small_group_wait_ms`, not only with a full party of 5. Must match the sims' and
    /// edge-http's `small_group_entry`.
    #[serde(default = "default_small_group_entry")]
    pub small_group_entry: bool,
    /// How long a lone player or short group waits for others in an expedition queue.
    #[serde(default)]
    pub small_group_wait_ms: u64,
}

const fn default_small_group_entry() -> bool {
    true
}

/// How long the players have to accept a catacombs run by default (Inferred: the `Catacombs`
/// row's `RaidInviteDurationSec` 90, as the arena's window is its row's 45).
pub const DEFAULT_CATACOMBS_ACCEPT_TIMEOUT_MS: u64 = 90_000;
/// How long a catacombs join with the fill byte waits for other players by default (Inferred
/// from the retail pops of a short team 62.2, 63.3 and 65.6 s after the queue entry; no row
/// value holds it).
pub const DEFAULT_CATACOMBS_FILL_WAIT_MS: u64 = 60_000;

/// The `[instances.catacombs]` section: the accept window and the fill wait of a catacombs run
/// (one team of the row's `TeamCapacity` 3).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatacombsQueueConfig {
    /// How long the players have to accept a found run.
    pub accept_timeout_ms: u64,
    /// How long a join with the fill byte waits for other players before its team forms.
    pub fill_wait_ms: u64,
}

impl Default for CatacombsQueueConfig {
    fn default() -> Self {
        Self {
            accept_timeout_ms: DEFAULT_CATACOMBS_ACCEPT_TIMEOUT_MS,
            fill_wait_ms: DEFAULT_CATACOMBS_FILL_WAIT_MS,
        }
    }
}

/// The players of an arena match by default: a full 3v3.
pub const DEFAULT_MATCH_SIZE: u32 = nw_content::instances::ARENA_MATCH_PLAYERS;
/// How long the players have to accept a found match by default (Observed: the solo pop of
/// retail `3v3` ended 46.7 s after it, the arena row's `RaidInviteDurationSec` is 45).
pub const DEFAULT_ACCEPT_TIMEOUT_MS: u64 = 45_000;
/// The players of an Outpost Rush match by default: two teams of the row's `TeamCapacity` 20.
pub const DEFAULT_OUTPOST_RUSH_MATCH_SIZE: u32 = nw_content::instances::OUTPOST_RUSH_MATCH_PLAYERS;
/// How long the players have to accept an Outpost Rush match by default (Inferred: the
/// `OutpostRush` row's `RaidInviteDurationSec` 90, as the arena's window is its row's 45).
pub const DEFAULT_OUTPOST_RUSH_ACCEPT_TIMEOUT_MS: u64 = 90_000;
/// The players of a capture the flag match by default: two teams of the row's `TeamCapacity` 10.
pub const DEFAULT_CAPTURE_THE_FLAG_MATCH_SIZE: u32 =
    nw_content::instances::CAPTURE_THE_FLAG_MATCH_PLAYERS;
/// How long the players have to accept a capture the flag match by default (Inferred: the
/// `CaptureTheFlag` row's `RaidInviteDurationSec` 90, as the arena's window is its row's 45).
pub const DEFAULT_CAPTURE_THE_FLAG_ACCEPT_TIMEOUT_MS: u64 = 90_000;
/// The teams of a match: the match size is a multiple of it.
const MATCH_TEAMS: u32 = 2;
/// Undying: the match size of a solo test match (Outpost Rush and capture the flag only).
const SOLO_MATCH_SIZE: u32 = 1;

/// The `[instances.arena]`, `[instances.outpost_rush]` and `[instances.capture_the_flag]`
/// sections: the size of a match (6 for a 3v3 arena, 2 makes the 1v1 matches retail made when
/// few players queued; 40 for Outpost Rush and 20 for capture the flag, a small even size for
/// tests) and the accept window.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchConfig {
    /// Players of a match: two teams of half of it.
    pub match_size: u32,
    /// How long the players have to accept a found match.
    pub accept_timeout_ms: u64,
}

impl MatchConfig {
    /// The arena's retail values.
    pub const fn arena() -> Self {
        Self {
            match_size: DEFAULT_MATCH_SIZE,
            accept_timeout_ms: DEFAULT_ACCEPT_TIMEOUT_MS,
        }
    }

    /// Outpost Rush's retail values.
    pub const fn outpost_rush() -> Self {
        Self {
            match_size: DEFAULT_OUTPOST_RUSH_MATCH_SIZE,
            accept_timeout_ms: DEFAULT_OUTPOST_RUSH_ACCEPT_TIMEOUT_MS,
        }
    }

    /// Capture the flag's retail values.
    pub const fn capture_the_flag() -> Self {
        Self {
            match_size: DEFAULT_CAPTURE_THE_FLAG_MATCH_SIZE,
            accept_timeout_ms: DEFAULT_CAPTURE_THE_FLAG_ACCEPT_TIMEOUT_MS,
        }
    }

    /// Random regular expedition's retail values (5-player party, 45 s accept window).
    pub const fn random_dungeon() -> Self {
        Self {
            match_size: crate::matchmaking::RANDOM_DUNGEON_PLAYERS,
            accept_timeout_ms: DEFAULT_ACCEPT_TIMEOUT_MS,
        }
    }

    /// Whether the match is two teams of the same size with an accept window.
    const fn is_valid(&self) -> bool {
        self.match_size != 0
            && self.match_size.is_multiple_of(MATCH_TEAMS)
            && self.accept_timeout_ms != 0
    }

    /// As [`Self::is_valid`], or a match of one player (Undying: a solo test of Outpost Rush or
    /// capture the flag, one team of one and an empty team).
    const fn is_valid_or_solo(&self) -> bool {
        self.is_valid() || (self.match_size == SOLO_MATCH_SIZE && self.accept_timeout_ms != 0)
    }
}

/// The `[instances.launch]` section: the command that starts one instance sim. The director
/// adds the sim's id, level and role as `NW_SIM_SIM_ID`, `NW_SIM_LEVEL` and `NW_SIM_ROLE`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchConfig {
    /// The `sim` program.
    pub program: String,
    /// Its arguments.
    #[serde(default)]
    pub args: Vec<String>,
    /// Free instance sims each level keeps ready while players ask for it.
    pub spare_per_level: u32,
    /// Most instance sims the director runs at once.
    pub max_sims: u32,
    /// Prefix of the ids of the sims it starts.
    pub id_prefix: String,
    /// A level nobody asked for in this long keeps no spare sim.
    pub forget_after_ms: u64,
    /// Longest wait of a request that found no free instance sim for a sim the director starts
    /// for it; below the sims' `instance_request_timeout_ms`.
    #[serde(default = "default_start_wait_ms")]
    pub start_wait_ms: u64,
}

/// The start wait when the file names none. Inferred: a cold instance sim of the open world
/// level took 29 s from its start to its first instance on the PC stack (2026-11-17), and the
/// expedition levels are smaller.
const DEFAULT_START_WAIT_MS: u64 = 60_000;

const fn default_start_wait_ms() -> u64 {
    DEFAULT_START_WAIT_MS
}

/// A start position, in metres. The height comes from the ground of the level.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartPosition {
    /// East.
    pub x: f32,
    /// North.
    pub y: f32,
}

/// A value of the configuration that is not allowed.
#[derive(Debug, thiserror::Error)]
pub enum DirectorConfigError {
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
    /// Undying: an area map is refused.
    #[error("config value `area_maps` entry {entry} (sims = {sims}) is not valid: {reason}")]
    AreaMap {
        /// Its place in the list, 1 for the first.
        entry: usize,
        /// Its count of sims.
        sims: usize,
        /// Why it is refused.
        reason: String,
    },
}

/// Reads and checks the configuration.
///
/// # Errors
///
/// Returns [`DirectorConfigError`] when the file is missing, has a wrong key, or a value is not
/// allowed.
pub fn load_director_config(path: &Path) -> Result<DirectorConfig, DirectorConfigError> {
    let config: DirectorConfig = load_config(path, DIRECTOR_ENV_PREFIX)?;
    config.validate()?;
    Ok(config)
}

impl DirectorConfig {
    fn validate(&self) -> Result<(), DirectorConfigError> {
        let invalid = |key, reason| Err(DirectorConfigError::Invalid { key, reason });
        if !self
            .world_database_password_env
            .starts_with(SECRET_ENV_PREFIX)
        {
            return invalid("world_database_password_env", "must start with NW_SECRET_");
        }
        if self
            .global_database
            .as_ref()
            .is_some_and(|global| !global.password_env.starts_with(SECRET_ENV_PREFIX))
        {
            return invalid("global_database.password_env", "must start with NW_SECRET_");
        }
        if self.level.is_empty() {
            return invalid("level", "must not be empty");
        }
        let finite = |start: &StartPosition| start.x.is_finite() && start.y.is_finite();
        if self.start_positions.is_empty() || !self.start_positions.iter().all(finite) {
            return invalid("start_positions", "must hold at least one finite position");
        }
        if !(self.cell_size_m.is_finite() && self.cell_size_m > 0.0) {
            return invalid("cell_size_m", "must be a finite number above 0");
        }
        // Undying: each list rises, and its borders keep a cell between them.
        for borders in &self.stripe_borders_m {
            let rising = borders
                .windows(2)
                .all(|pair| pair[1] - pair[0] >= self.cell_size_m);
            let inside = borders
                .iter()
                .all(|border| border.is_finite() && *border >= self.cell_size_m / 2.0);
            if borders.is_empty() || !rising || !inside {
                return invalid(
                    "stripe_borders_m",
                    "each list must hold rising x values at least one cell apart",
                );
            }
        }
        let mut counts: Vec<usize> = self.stripe_borders_m.iter().map(Vec::len).collect();
        counts.sort_unstable();
        if counts.windows(2).any(|pair| pair[0] == pair[1]) {
            return invalid("stripe_borders_m", "only one list per count of sims");
        }
        for (index, map) in self.area_maps.iter().enumerate() {
            if let Some(reason) = map.problem(self.cell_size_m) {
                return Err(DirectorConfigError::AreaMap {
                    entry: index + 1,
                    sims: map.sims,
                    reason,
                });
            }
        }
        let mut counts: Vec<usize> = self.area_maps.iter().map(|map| map.sims).collect();
        counts.sort_unstable();
        if counts.windows(2).any(|pair| pair[0] == pair[1]) {
            return invalid("area_maps", "only one map per count of sims");
        }
        if self.admit_timeout_ms == 0 || self.heartbeat_interval_ms == 0 {
            return invalid("timeouts", "must be above 0");
        }
        if self.heartbeat_misses == 0 {
            return invalid("heartbeat_misses", "must be above 0");
        }
        if let Some(instances) = &self.instances {
            if instances.empty_timeout_ms == 0
                || instances.open_timeout_ms == 0
                || instances.group_timeout_ms == 0
            {
                return invalid("instances", "timeouts must be above 0");
            }
            if instances.open_timeout_ms >= self.admit_timeout_ms {
                return invalid(
                    "instances.open_timeout_ms",
                    "must be below admit_timeout_ms",
                );
            }
            if !instances.arena.is_valid() {
                return invalid(
                    "instances.arena",
                    "match_size must be an even number above 0 and accept_timeout_ms above 0",
                );
            }
            for (section, queue) in [
                ("instances.outpost_rush", &instances.outpost_rush),
                ("instances.capture_the_flag", &instances.capture_the_flag),
            ] {
                if !queue.is_valid_or_solo() {
                    return invalid(
                        section,
                        "match_size must be 1 or an even number above 0 and accept_timeout_ms above 0",
                    );
                }
            }
            if instances.catacombs.accept_timeout_ms == 0 || instances.catacombs.fill_wait_ms == 0 {
                return invalid(
                    "instances.catacombs",
                    "accept_timeout_ms and fill_wait_ms must be above 0",
                );
            }
            if let Some(launch) = &instances.launch
                && (launch.program.is_empty()
                    || launch.id_prefix.is_empty()
                    || launch.max_sims == 0
                    || launch.forget_after_ms == 0
                    || launch.start_wait_ms == 0)
            {
                return invalid(
                    "instances.launch",
                    "needs a program, an id prefix, max_sims, forget_after_ms and start_wait_ms above 0",
                );
            }
        }
        if let Some(reason) = self.market.as_ref().and_then(|market| market.problem()) {
            return invalid("market", reason);
        }
        Ok(())
    }

    /// The start positions on the ground of `ground`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectorConfigError::Invalid`] when the level has no height at one of them.
    pub fn starts(&self, ground: &impl Ground) -> Result<Vec<Position>, DirectorConfigError> {
        self.start_positions
            .iter()
            .map(|&StartPosition { x, y }| {
                let z = ground.height_at(x, y).ok_or(DirectorConfigError::Invalid {
                    key: "start_positions",
                    reason: "the level has no ground height at one of them",
                })?;
                Ok(Position { x, y, z })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use nw_sim_core::Ground;

    use super::*;

    const COMMITTED_CONFIG: &str = "../../config/world-director.toml";
    const GROUND_HEIGHT: f32 = 168.0;

    struct Flat;

    impl Ground for Flat {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(GROUND_HEIGHT)
        }
    }

    struct Nothing;

    impl Ground for Nothing {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            None
        }
    }

    fn committed() -> DirectorConfig {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        load_director_config(&path).expect("committed config")
    }

    #[test]
    fn the_committed_config_is_valid_and_starts_on_the_ground() {
        let config = committed();
        assert_eq!(config.level, "newworld_vitaeeterna");
        let starts = config.starts(&Flat).expect("starts");
        assert_eq!(starts[0].z, GROUND_HEIGHT);
        assert_eq!(starts[0].x, config.start_positions[0].x);
        assert!(config.starts(&Nothing).is_err());
        assert!(config.admit_timeout_ms > 0);
    }

    /// Undying (T060): a config without `[layers]` has no soft cap and the default times.
    #[test]
    fn the_layers_section_is_optional() {
        let config = committed();
        assert_eq!(config.layers, LayersConfig::default());
        assert_eq!(
            config.layers.settings(),
            crate::layers::LayerSettings::default()
        );
        let set = LayersConfig {
            soft_cap: Some(50),
            last_layer_ttl_ms: 1000,
            group_timeout_ms: 200,
            switch_cooldown_ms: 2000,
            pick_cooldown_ms: 500,
            drain_grace_ms: 3000,
        }
        .settings();
        assert_eq!(set.soft_cap, Some(50));
        assert_eq!(set.last_layer_ttl, std::time::Duration::from_secs(1));
        assert_eq!(set.group_timeout, std::time::Duration::from_millis(200));
        assert_eq!(set.switch_cooldown, std::time::Duration::from_secs(2));
        assert_eq!(set.pick_cooldown, std::time::Duration::from_millis(500));
        assert_eq!(set.drain_grace, std::time::Duration::from_secs(3));
    }

    #[test]
    fn bad_values_are_refused() {
        let mut config = committed();
        config.world_database_password_env = "PASSWORD".to_owned();
        assert!(config.validate().is_err());
        let mut config = committed();
        config.start_positions[0].y = f32::NAN;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.start_positions.clear();
        assert!(config.validate().is_err());
        let mut config = committed();
        config.cell_size_m = 0.0;
        assert!(config.validate().is_err());
        // Undying: the stripe borders (left out: `the_cut_keys_are_optional`).
        for (borders, good) in [
            (vec![vec![8192.0]], true),
            (vec![vec![8192.0], vec![4096.0, 8192.0, 10_240.0]], true),
            (vec![vec![]], false),
            (vec![vec![8192.0, 8192.0]], false),
            (vec![vec![8192.0, 4096.0]], false),
            (vec![vec![f32::NAN]], false),
            (vec![vec![0.0]], false),
            (vec![vec![8192.0], vec![6144.0]], false),
        ] {
            let mut config = committed();
            config.stripe_borders_m = borders.clone();
            assert_eq!(config.validate().is_ok(), good, "{borders:?}");
        }
        let mut config = committed();
        config.heartbeat_misses = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.admit_timeout_ms = 0;
        assert!(config.validate().is_err());
        let mut config = committed();
        config.level = String::new();
        assert!(config.validate().is_err());
        let mut config = committed();
        let global = config.global_database.as_mut().expect("global database");
        global.password_env = "PASSWORD".to_owned();
        assert!(config.validate().is_err());
        let mut config = committed();
        config.global_database = None;
        assert!(config.validate().is_ok(), "the ranks are optional");
        // Undying (intro1): the committed config skips the tutorial for every new character.
        assert_eq!(
            committed().tutorial_skip,
            crate::join::TutorialSkip {
                everyone: true,
                ..crate::join::TutorialSkip::default()
            }
        );
    }

    /// Undying: the cut keys are optional. The committed file holds a bot-test border, so this
    /// reads it with that line left out.
    #[test]
    fn the_cut_keys_are_optional() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let text = std::fs::read_to_string(&path).expect("committed config");
        let without: String = text
            .lines()
            .filter(|line| !line.starts_with("stripe_borders_m") && !line.starts_with("area_maps"))
            .map(|line| format!("{line}\n"))
            .collect();
        let temp = std::env::temp_dir().join(format!(
            "world-director-no-cut-{}.toml",
            std::process::id()
        ));
        std::fs::write(&temp, without).expect("temp config");
        let loaded = load_director_config(&temp);
        let _ = std::fs::remove_file(&temp);
        let config = loaded.expect("config without the cut keys");
        assert!(config.stripe_borders_m.is_empty(), "left out: even stripes");
        assert!(config.area_maps.is_empty(), "left out: no area map");
    }

    /// Undying: the example `[market]` section loads after the committed file, and a bad value
    /// in it is refused.
    #[test]
    fn the_example_market_section_loads() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let example =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/market.example.toml");
        let mut text = std::fs::read_to_string(&path).expect("committed config");
        text.push('\n');
        text.push_str(&std::fs::read_to_string(&example).expect("market example"));
        let load = |text: &str, name: &str| {
            let temp = std::env::temp_dir().join(format!(
                "world-director-market-{name}-{}.toml",
                std::process::id()
            ));
            std::fs::write(&temp, text).expect("temp config");
            let loaded = load_director_config(&temp);
            let _ = std::fs::remove_file(&temp);
            loaded
        };
        let config = load(&text, "good").expect("config with the example market");
        let market = config.market.expect("market");
        assert_eq!(market.character_name, "Market");
        assert!(market.items.len() > 40);
        assert_eq!(market.items[0].item, "OreT1");
        assert_eq!(market.items[0].price, Some(0.10));
        assert_eq!((market.items[0].stock, market.items[0].buy), (500, 200));
        let bad = text.replace("price_jitter = 0.1", "price_jitter = 2.0");
        assert!(matches!(
            load(&bad, "bad"),
            Err(DirectorConfigError::Invalid { key: "market", .. })
        ));
        assert!(committed().market.is_none(), "the committed file has no market");
    }

    /// Undying: an area map as written in the file, a `[[area_maps]]` table after the
    /// top-level keys.
    #[test]
    fn an_area_map_loads_from_the_file() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(COMMITTED_CONFIG);
        let mut text = std::fs::read_to_string(&path).expect("committed config");
        text.push_str("\n[[area_maps]]\nsims = 2\ncell_m = 1024.0\nrows = [\"12\", \"21\"]\n");
        let temp = std::env::temp_dir().join(format!(
            "world-director-area-map-{}.toml",
            std::process::id()
        ));
        std::fs::write(&temp, text).expect("temp config");
        let loaded = load_director_config(&temp);
        let _ = std::fs::remove_file(&temp);
        let config = loaded.expect("config with an area map");
        assert_eq!(
            config.area_maps,
            vec![AreaMap {
                sims: 2,
                cell_m: 1024.0,
                rows: vec!["12".to_owned(), "21".to_owned()],
            }]
        );
    }

    /// Undying: area maps are checked at load: shape, digits, every sim, one per count.
    #[test]
    fn area_maps_are_refused_when_wrong() {
        let map = |sims: usize, cell_m: f32, rows: &[&str]| AreaMap {
            sims,
            cell_m,
            rows: rows.iter().map(|row| (*row).to_owned()).collect(),
        };
        let mut config = committed();
        config.cell_size_m = 512.0;
        let check = |maps: Vec<AreaMap>| {
            let mut config = config.clone();
            config.area_maps = maps;
            config.validate()
        };
        assert!(check(vec![map(2, 1024.0, &["12", "21"])]).is_ok());
        assert!(check(vec![map(2, 512.0, &["12"]), map(3, 512.0, &["123"])]).is_ok());
        for (maps, says) in [
            (vec![map(2, 512.0, &["12", "1"])], "has 1 cells"),
            (vec![map(2, 512.0, &["13"])], "'3' is not a sim of 1 to 2"),
            (vec![map(3, 512.0, &["12"])], "sim 3 has no cell"),
            (vec![map(2, 700.0, &["12"])], "whole multiple"),
            (vec![map(2, 512.0, &["12"]), map(2, 512.0, &["21"])], "one map per count"),
        ] {
            let error = check(maps).expect_err(says).to_string();
            assert!(error.contains(says), "{error}");
        }
    }

    #[test]
    fn the_instance_section_is_checked() {
        let config = committed();
        let instances = config.instances.clone().expect("instances");
        assert!(instances.open_timeout_ms < config.admit_timeout_ms);
        let mut bad = config.clone();
        if let Some(instances) = bad.instances.as_mut() {
            instances.empty_timeout_ms = 0;
        }
        assert!(bad.validate().is_err());
        let mut bad = config.clone();
        if let Some(instances) = bad.instances.as_mut() {
            instances.open_timeout_ms = config.admit_timeout_ms;
        }
        assert!(bad.validate().is_err());
        let mut bad = config.clone();
        if let Some(instances) = bad.instances.as_mut() {
            instances.launch = Some(LaunchConfig {
                program: String::new(),
                args: Vec::new(),
                spare_per_level: 1,
                max_sims: 1,
                id_prefix: "inst".to_owned(),
                forget_after_ms: 1,
                start_wait_ms: 1,
            });
        }
        assert!(bad.validate().is_err());
        let mut bad = config.clone();
        if let Some(instances) = bad.instances.as_mut() {
            instances.arena.match_size = 3;
        }
        assert!(bad.validate().is_err(), "two teams of the same size");
        let mut one_vs_one = config.clone();
        if let Some(instances) = one_vs_one.instances.as_mut() {
            instances.arena.match_size = 2;
        }
        assert!(one_vs_one.validate().is_ok(), "a 1v1 as retail made");
        assert_eq!(MatchConfig::arena().match_size, 6);
        assert_eq!(MatchConfig::outpost_rush().match_size, 40);
        assert_eq!(MatchConfig::capture_the_flag().match_size, 20);
        assert_eq!(
            CatacombsQueueConfig::default(),
            CatacombsQueueConfig {
                accept_timeout_ms: DEFAULT_CATACOMBS_ACCEPT_TIMEOUT_MS,
                fill_wait_ms: DEFAULT_CATACOMBS_FILL_WAIT_MS,
            }
        );
        let mut no_fill_wait = one_vs_one.clone();
        if let Some(instances) = no_fill_wait.instances.as_mut() {
            instances.catacombs.fill_wait_ms = 0;
        }
        assert!(no_fill_wait.validate().is_err(), "a catacombs fill wait");
        let mut odd_flag = one_vs_one.clone();
        if let Some(instances) = odd_flag.instances.as_mut() {
            instances.capture_the_flag.match_size = 7;
        }
        assert!(
            odd_flag.validate().is_err(),
            "two capture the flag teams of the same size"
        );
        let mut odd_rush = one_vs_one.clone();
        if let Some(instances) = odd_rush.instances.as_mut() {
            instances.outpost_rush.match_size = 5;
        }
        assert!(
            odd_rush.validate().is_err(),
            "two Outpost Rush teams of the same size"
        );
        let mut solo = one_vs_one.clone();
        if let Some(instances) = solo.instances.as_mut() {
            instances.outpost_rush.match_size = 1;
            instances.capture_the_flag.match_size = 1;
        }
        assert!(solo.validate().is_ok(), "a solo test match");
        let mut solo_arena = one_vs_one.clone();
        if let Some(instances) = solo_arena.instances.as_mut() {
            instances.arena.match_size = 1;
        }
        assert!(solo_arena.validate().is_err(), "no solo arena");
        let mut none = config;
        none.instances = None;
        assert!(none.validate().is_ok(), "a world without instances");
    }
}
