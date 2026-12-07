// SPDX-License-Identifier: AGPL-3.0-or-later
//! Expeditions, raids and soul trials in the sim (run 15 instances study, REPORT sections 2 and
//! 4): the arena calls of the client (5039, 5037, 946, 926), the dungeon interactions (71
//! `OpenDungeonMenu`, 72 `EnterDungeon`, 74 `ExitDungeon`), the player's arena state (type 2406),
//! and the instance an instance-role sim runs.
//!
//! Retail order (17 soul trials, 12 expedition and raid ledgers):
//!
//! 1. 5039 (or interaction 71 at an entrance) → 5038 with the game mode's CRC and 1.
//! 2. 5037 (or interaction 72) → the director gives the group an instance sim → 6776
//!    `Success` and the arena state `isQueuedForDungeon` (a soul trial also `m_singlePlayerInstance
//!    State` 3, its time and `m_gameModeIdx`).
//! 3. 946 → the arena state `isInArena`, the cooldown and the counters → 3951 loading
//!    screen → the empty phasing → the handoff to the instance sim, which sends the instance
//!    level (1635 with the instance phase) and the whole arena state.
//! 4. 926 or interaction 74 → 3951 → the empty phasing → the handoff back to the open-world
//!    sim of the spot the player entered from, which sends the open world's 1635 with the grid
//!    cell of that spot.

use bevy_ecs::entity::Entity;
use std::collections::HashMap;

use nw_bus::{
    ArenaSeat, ConnectionRef, GroupFinderStart, HandoffOffer, InstanceBeat, InstanceOpened,
    InstanceRefusal, InstanceReply, InstanceRequest, InstanceStay, PlayerArena, Point,
    RunningInstance, SimSlot, StoredPoint, WAR_GAME_MODE, WarInstance,
};
use nw_content::instances::{
    EntryCounter, InstanceCatalog, InstanceKind, InstanceMode, NO_INDEX, frame_holds,
};
use nw_content::resets::ResetCycle;
use nw_messages::{
    ActivateResponse, ArenaClientMsg, ArenaServerMsg, FacetHeader, FullList, InteractionRequest,
    LevelInfoChangedMsg, LevelSpec, PLAYER_ARENA_FACET, PlayerArenaState, ServerMessage,
    items::FIRST_VERSION,
};
use nw_sim_core::Position;
use uuid::Uuid;

use super::catacombs::{CatacombRun, open_run};
use super::expedition_mode::ExpeditionMode;
use super::gear::ItemReason;
use super::mutations::{FIRST_RANK, InstanceMutation, difficulty_of_request};
use super::war_fight::WarFight;
use super::{
    Body, HandoffStart, PHASING_BEFORE_HANDOFF_MS, Player, SimWorld, Vitals, gather_answer,
    handoff_offer, owner_in, quests_of, send_now, unix_ns,
};
use crate::login::phase_id;

/// Interaction kinds of the client's `InteractionUIActions` (`sheathe/interact_enum.tsv`).
pub mod kind {
    /// `EnterDungeon`: activate the entrance's expedition.
    pub use nw_messages::client_input::ENTER_DUNGEON_KIND as ENTER_DUNGEON;
    /// `ExitDungeon`: leave the instance at its exit.
    pub use nw_messages::client_input::EXIT_DUNGEON_KIND as EXIT_DUNGEON;
    /// `OpenDungeonMenu`: the menu of an expedition entrance.
    pub use nw_messages::client_input::OPEN_DUNGEON_MENU_KIND as OPEN_DUNGEON_MENU;
}

/// The 3743 status of an accepted dungeon interaction (as for the travel interactions).
const ACCEPTED: u8 = 1;
/// The shown character level less the zero-based level of the experience table.
const SHOWN_LEVEL_OFFSET: u32 = 1;
/// Nanoseconds in a millisecond.
const NS_PER_MS: u64 = 1_000_000;
/// Nanoseconds in a second.
const NS_PER_SECOND: u64 = 1_000_000_000;
/// `m_singlePlayerInstanceState` after a trial ended (retail: 0 in the state after every exit).
const SINGLE_PLAYER_ENDED: u8 = 0;

/// An instance the director gave the player: it enters it at its 946.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Reservation {
    instance: Uuid,
    sim: SimSlot,
    phase: u64,
    crc: u32,
    /// Unix nanoseconds of the activation (`m_singlePlayerDungeonTime`).
    activated_ns: u64,
    /// The mutation difficulty asked for; `None` for a normal run.
    mutation_difficulty: Option<u8>,
    /// An arena match's seat of the player and the spot it appears at; `None` for the other
    /// instances (the game mode's first teleport spot).
    arena: Option<(ArenaSeat, Position)>,
}

/// A move of the player into or out of an instance.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Transfer {
    /// The sim that takes the player; `None` when no sim owns the return spot yet.
    target: Option<SimSlot>,
    /// Where the player appears.
    position: Position,
    /// When the empty phasing went out; the handoff waits [`PHASING_BEFORE_HANDOFF_MS`].
    phasing_left_ms: Option<u64>,
    /// Undying (T060): a move to another layer at the same spot.
    layer_move: bool,
    /// Undying (T060): the layer whose table names the taker when `target` is `None`.
    layer: u16,
}

/// A player's expedition, raid and trial state.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct ArenaPlayer {
    /// What a save, a join and a handoff keep.
    record: PlayerArena,
    /// What its client has; `None` before the first state.
    shown: Option<PlayerArenaState>,
    /// The game mode its last 5039 or menu named (CRC).
    selected: Option<u32>,
    /// The mutation difficulty its last activation asked for; `None` for a normal run.
    difficulty: Option<u8>,
    /// A request waits for the director.
    waiting: bool,
    /// The instance it may enter.
    reservation: Option<Reservation>,
    /// The move into or out of an instance that waits for its handoff.
    transfer: Option<Transfer>,
    /// `isInArena` and `isQueuedForDungeon` were set in this session: the whole states send them.
    touched: bool,
    /// The player leaves its instance (926 or interaction 74): it is no longer in the arena.
    exiting: bool,
    /// The entrance capital whose menu it opened or that it entered at last
    /// ([`super::dungeon_entrances`]).
    entrance: Option<u64>,
    /// Undying (T042): the activation came from a Group Finder start; its `Success` gets no 6776.
    group_finder_start: bool,
    /// Undying: the activation came from a GM's `!expedition`: the grant moves it (and the
    /// group members on this sim) in at once, and the answer also goes to its chat.
    gm_expedition: bool,
}

/// Undying: a game master's `!expedition`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ExpeditionCommand {
    /// The names it takes.
    List,
    /// Out of its instance (as a 926), or out of the queue.
    Leave,
    /// Into the expedition named `name` (a short name or a `GameModeID`), at mutation
    /// difficulty `mutation`.
    Enter { name: String, mutation: Option<u8> },
}

/// The prefix of an expedition's `GameModeID` that its short name drops.
const EXPEDITION_PREFIX: &str = "dungeon";
/// Names per `!expedition` list line.
const NAMES_PER_LINE: usize = 8;

/// The players' names of the expeditions whose `GameModeID` names another place (the level
/// of each, `dungeon-scripts.json`).
const EXPEDITION_NAMES: [(&str, &str); 11] = [
    ("DungeonShatteredObelisk", "starstone"),
    ("DungeonRestlessShores01", "depths"),
    ("DungeonEbonscale00", "dynasty"),
    ("DungeonEdengrove00", "genesis"),
    ("DungeonReekwater00", "lazarus"),
    ("DungeonCutlassKeys00", "barnacles"),
    ("DungeonShatterMtn00", "tempest"),
    ("DungeonBrimstoneSands00", "ennead"),
    ("DungeonGreatCleave01", "empyrean"),
    ("DungeonFirstLight01", "savage"),
    ("DungeonGreatCleave00", "glacial"),
];

/// The short name of expedition `id` for `!expedition`: its players' name, else lower case
/// without `Dungeon`.
fn short_name(id: &str) -> String {
    if let Some((_, name)) = EXPEDITION_NAMES
        .iter()
        .find(|(mode, _)| mode.eq_ignore_ascii_case(id))
    {
        return (*name).to_owned();
    }
    let lower = id.to_ascii_lowercase();
    match lower.strip_prefix(EXPEDITION_PREFIX) {
        Some(rest) if !rest.is_empty() => rest.to_owned(),
        _ => lower,
    }
}

impl ArenaPlayer {
    /// Each game mode's CRC and the Unix ns from which the player may queue for it again
    /// (`queueEligibleTimesForGameModes`).
    pub(super) fn queue_eligible(&self) -> &[(u32, u64)] {
        &self.record.queue_eligible
    }

    /// The player may queue for game mode `crc` again from Unix ns `from_ns` on (a leaver's
    /// penalty, [`super::arena_match`]).
    pub(super) fn bar_queue(&mut self, crc: u32, from_ns: u64) {
        self.record.queue_eligible.retain(|(mode, _)| *mode != crc);
        self.record.queue_eligible.push((crc, from_ns));
    }

    /// t-09: whether it is in a move to another layer or instance.
    pub(super) const fn in_transfer(&self) -> bool {
        self.transfer.is_some()
    }

    /// The CRC of the expedition it waits for or may enter; `None` in no expedition queue.
    pub(super) fn queued_game_mode(&self) -> Option<u32> {
        match &self.reservation {
            Some(reservation) => Some(reservation.crc),
            None if self.waiting => self.selected,
            None => None,
        }
    }

    /// Its rank (the highest mutation difficulty open to it) of slot `slot` of the week's
    /// mutated expeditions (`dungeonRanks`); `None` when it has none.
    pub(super) fn rank(&self, slot: usize) -> Option<u8> {
        self.record.ranks.get(slot).copied()
    }

    /// Raises its rank of slot `slot` to `rank` (a smaller rank stays); the slots before it get
    /// rank [`FIRST_RANK`].
    pub(super) fn raise_rank(&mut self, slot: usize, rank: u8) {
        let ranks = &mut self.record.ranks;
        if ranks.len() <= slot {
            ranks.resize(slot + 1, FIRST_RANK);
        }
        if let Some(current) = ranks.get_mut(slot) {
            *current = (*current).max(rank);
        }
        self.touched = true;
    }

    /// The state of a player who arrived with `record`.
    pub(super) fn of(record: PlayerArena) -> Self {
        Self {
            record,
            ..Self::default()
        }
    }

    /// What a save, a join and a handoff keep.
    pub(super) fn carried(&self) -> PlayerArena {
        self.record.clone()
    }

    /// The state its client should have; `mode` is the game mode of its reservation or stay.
    fn state(&self, mode: Option<&InstanceMode>) -> PlayerArenaState {
        let record = &self.record;
        let non_zero = |value: u64| (value != 0).then_some(value);
        let counter = |value: u32| (value != 0).then_some(value);
        let solo = mode.is_some_and(|mode| mode.kind == InstanceKind::SoloTrial);
        // Retail: `isInArena` from the 946 on, cleared at the 926 before the level change.
        let in_arena = record.stay.is_some() && !self.exiting;
        let queued = self.reservation.is_some() && record.stay.is_none();
        let trial_time = self
            .reservation
            .as_ref()
            .map(|reservation| reservation.activated_ns);
        let single_player_state = if !solo {
            None
        } else if record.stay.is_some() {
            Some(nw_messages::arena::SINGLE_PLAYER_ENTERED)
        } else if queued {
            Some(nw_messages::arena::SINGLE_PLAYER_ACTIVATED)
        } else {
            None
        };
        PlayerArenaState {
            in_arena: (self.touched || in_arena).then_some(in_arena),
            queued: (self.touched || queued).then_some(queued),
            dungeon_cooldown_since_2000_ns: non_zero(record.dungeon_cooldown_since_2000_ns),
            solo_trial_cooldown_since_2000_ns: non_zero(record.solo_trial_cooldown_since_2000_ns),
            dungeon_ranks: (!record.ranks.is_empty()).then(|| FullList {
                version: Some(FIRST_VERSION),
                elements: record.ranks.clone(),
            }),
            last_dungeon: record.last_dungeon,
            last_mutated_dungeon: record.last_mutated_dungeon,
            base_entered: counter(record.base_entered),
            mutated_entered: counter(record.mutated_entered),
            group_trials_entered: counter(record.group_trials_entered),
            next_base_refresh_ns: non_zero(record.next_base_refresh_ns),
            next_mutated_refresh_ns: non_zero(record.next_mutated_refresh_ns),
            next_group_trial_refresh_ns: non_zero(record.next_group_trial_refresh_ns),
            mutation_award: record.mutation_award.then_some(true),
            single_player_state,
            single_player_time_ns: single_player_state
                .and(trial_time.or(record.stay.as_ref().map(|stay| stay.activated_ns))),
            game_mode_index: single_player_state.and(mode.map(|mode| mode.game_mode_index)),
        }
    }

    /// The change its client should get now: the children that moved since the last state, or
    /// the whole state the first time (the children with a value, as in retail's first states);
    /// `None` when nothing moved.
    fn change(&mut self, mode: Option<&InstanceMode>) -> Option<PlayerArenaState> {
        let now = self.state(mode);
        let change = match &self.shown {
            // A child that went from set to unset (the trial ended) goes with its end value.
            Some(shown) => cleared_children(shown, &now, now.changes_from(shown)),
            None => now.clone(),
        };
        let first = self.shown.is_none();
        self.shown = Some(now);
        (first || !change.is_empty()).then_some(change)
    }
}

/// Undying (T405): whether `run` with `players` in it sleeps at sim ms `now_ms` after
/// `after_ms` empty (0: never).
fn sleeps(run: &InstanceRun, players: usize, after_ms: u64, now_ms: u64) -> bool {
    after_ms > 0
        && players == 0
        && run.visited
        && run
            .empty_since_ms
            .is_some_and(|since| now_ms.saturating_sub(since) >= after_ms)
}

/// `change` with the children that `shown` had and `now` has not, as their end values: the
/// trial state 0, no game mode index and no cooldown (retail's state after a trial's exit).
fn cleared_children(
    shown: &PlayerArenaState,
    now: &PlayerArenaState,
    mut change: PlayerArenaState,
) -> PlayerArenaState {
    if shown.single_player_state.is_some() && now.single_player_state.is_none() {
        change.single_player_state = Some(SINGLE_PLAYER_ENDED);
        change.game_mode_index = Some(NO_INDEX);
    }
    if shown.dungeon_cooldown_since_2000_ns.is_some()
        && now.dungeon_cooldown_since_2000_ns.is_none()
    {
        change.dungeon_cooldown_since_2000_ns = Some(0);
    }
    change
}

/// The instance an instance-role sim runs.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct InstanceRun {
    instance: Uuid,
    game_mode: String,
    phase: u64,
    pub(super) members: Vec<Uuid>,
    /// Unix milliseconds when it ends, when its game mode limits it.
    ends_at_ms: Option<u64>,
    /// Sim milliseconds when it opened.
    opened_ms: u64,
    /// Sim milliseconds since its last player left; `None` while one is in it or none came.
    empty_since_ms: Option<u64>,
    /// Whether a player came.
    visited: bool,
    /// The director ended it: its players go back, and the sim is free once they left.
    closing: bool,
    /// Undying (T405): it sleeps: empty, its mobs and scripts do not run.
    asleep: bool,
    /// Its mutation, from the first player that arrived with one.
    mutation: Option<InstanceMutation>,
    /// The fight of the territory war it runs ([`super::war_fight`]); `None` for every other
    /// instance.
    war: Option<WarFight>,
    /// The catacombs run it runs ([`super::catacombs`]); `None` for every other instance.
    catacomb: Option<CatacombRun>,
    /// The game mode entity of the expedition it runs ([`super::expedition_mode`]); `None` for
    /// every other instance.
    expedition: Option<ExpeditionMode>,
}

impl InstanceRun {
    /// Its mutation.
    pub(super) const fn mutation(&self) -> Option<&InstanceMutation> {
        self.mutation.as_ref()
    }

    /// Its mutation, to change.
    pub(super) const fn mutation_mut(&mut self) -> Option<&mut InstanceMutation> {
        self.mutation.as_mut()
    }

    /// Sets its mutation.
    pub(super) fn set_mutation(&mut self, mutation: InstanceMutation) {
        self.mutation = Some(mutation);
    }

    /// The fight of the war it runs.
    pub(super) const fn war_fight(&self) -> Option<&WarFight> {
        self.war.as_ref()
    }

    /// The catacombs run it runs.
    pub(super) const fn catacomb(&self) -> Option<&CatacombRun> {
        self.catacomb.as_ref()
    }

    /// The catacombs run it runs, to change.
    pub(super) const fn catacomb_mut(&mut self) -> Option<&mut CatacombRun> {
        self.catacomb.as_mut()
    }

    /// The game mode entity of the expedition it runs.
    pub(super) const fn expedition(&self) -> Option<&ExpeditionMode> {
        self.expedition.as_ref()
    }

    /// The game mode entity of the expedition it runs, to change.
    pub(super) const fn expedition_mut(&mut self) -> Option<&mut ExpeditionMode> {
        self.expedition.as_mut()
    }

    /// Sets the game mode entity of the expedition it runs.
    pub(super) fn set_expedition(&mut self, expedition: ExpeditionMode) {
        self.expedition = Some(expedition);
    }

    /// Takes the fight of its war out, to run it ([`Self::put_war_fight`] puts it back).
    pub(super) fn take_war_fight(&mut self) -> Option<WarFight> {
        self.war.take()
    }

    /// Puts the fight of its war back.
    pub(super) fn put_war_fight(&mut self, fight: WarFight) {
        self.war = Some(fight);
    }

    /// It ends at Unix ms `ends_at_ms` at the latest.
    pub(super) fn end_at(&mut self, ends_at_ms: u64) {
        self.ends_at_ms = Some(
            self.ends_at_ms
                .map_or(ends_at_ms, |end| end.min(ends_at_ms)),
        );
    }
}

impl InstanceRun {
    /// The instance.
    pub(super) const fn id(&self) -> Uuid {
        self.instance
    }

    /// Its game mode id.
    pub(super) fn game_mode(&self) -> &str {
        &self.game_mode
    }

    /// The instance's id.
    pub(super) const fn instance(&self) -> Uuid {
        self.instance
    }

    /// Its phase id.
    pub(super) const fn phase(&self) -> u64 {
        self.phase
    }

    /// Unix ms when it ends, when its game mode limits it.
    pub(super) const fn ends_at_ms(&self) -> Option<u64> {
        self.ends_at_ms
    }
}

/// The level of each map of each game mode of `catalog`, by the mode's CRC and the map's
/// folder (each is built once: its strings live for the rest of the process).
pub(crate) fn instance_levels(catalog: &InstanceCatalog) -> HashMap<(u32, String), LevelSpec> {
    catalog
        .modes()
        .flat_map(|mode| {
            mode.maps().map(|map| {
                (
                    (mode.crc, map.folder.clone()),
                    LevelSpec::instance(&map.folder, &map.map_name, &map.coatlicue_path, map.frame),
                )
            })
        })
        .collect()
}

/// Undying: `!expedition` answers.
const GM_EXPEDITION_UNKNOWN: &str = "Unknown expedition. Type !expedition for the names.";
const GM_EXPEDITION_NONE: &str = "No expedition in this server's content.";
const GM_EXPEDITION_INSIDE: &str = "Leave the instance first: !expedition leave.";
const GM_EXPEDITION_QUEUED: &str = "You are queued or inside already: !expedition leave.";
const GM_EXPEDITION_ENTERING: &str = "Entering.";
const GM_EXPEDITION_NO_SIM: &str = "No instance sim is free; try again in a minute.";
const GM_EXPEDITION_NO_ANSWER: &str = "The director did not answer.";
const GM_EXPEDITION_NOT_IN: &str = "You are in no instance and no queue.";
const GM_EXPEDITION_LEAVING: &str = "Leaving the instance.";
const GM_EXPEDITION_DEQUEUED: &str = "Left the queue.";

/// The 6776 response of a refusal of the director (Inferred: the closest
/// `eDungeonActivateResponse`).
const fn response_of(refusal: InstanceRefusal) -> ActivateResponse {
    match refusal {
        InstanceRefusal::NotEnoughMembers => ActivateResponse::NotEnoughMembers,
        InstanceRefusal::TooManyMembers => ActivateResponse::TooManyMembers,
        InstanceRefusal::GroupInOtherInstance => ActivateResponse::GroupAlreadyInDungeon,
        InstanceRefusal::NoInstanceSim => ActivateResponse::EntranceBusy,
        InstanceRefusal::GroupTimeout => ActivateResponse::GroupTimeout,
        InstanceRefusal::OpenFailed => ActivateResponse::EntranceActivationFailure,
    }
}

impl SimWorld {
    /// The header of a call to `number`'s `PlayerArenaComponent`.
    fn arena_header(number: u64) -> FacetHeader {
        FacetHeader::of(PLAYER_ARENA_FACET, number)
    }

    /// The kind of the game mode this instance sim runs; `None` for an open world sim or a mode
    /// the catalog does not hold.
    pub(super) fn instance_kind(&self) -> Option<InstanceKind> {
        self.instance_run
            .as_ref()
            .and_then(|run| self.content.instances.by_id(run.game_mode()))
            .map(|mode| mode.kind)
    }

    /// The level a player arrives in: the framed level of the running war, or the level of the
    /// running instance's game mode on this sim's map (its own frame) on an instance sim, else
    /// the sim's level.
    pub(super) fn arrival_level(&self) -> LevelSpec {
        if let Some(fight) = self.war_fight() {
            return fight.level();
        }
        if let Some(run) = self.catacomb_run() {
            return run.level();
        }
        self.instance_run
            .as_ref()
            .and_then(|run| self.content.instances.by_id(&run.game_mode))
            .and_then(|mode| {
                self.instance_levels
                    .get(&(mode.crc, self.settings.level.folder.to_owned()))
            })
            .copied()
            .unwrap_or(self.settings.level)
    }

    /// The level change of the player of `offer`, which enters this sim's level with the
    /// client-context id `client_context` at `server_time`: into the running instance (its phase),
    /// back to the open world from an instance (the grid cell of the return spot, as retail), or
    /// from the tutorial.
    pub(super) fn entry_level_info(
        &self,
        offer: &HandoffOffer,
        client_context: u8,
        server_time: u64,
    ) -> Result<LevelInfoChangedMsg, getrandom::Error> {
        let level = self.arrival_level();
        // Undying (T060): a layer move arrives at its spot of the open world, as a return does.
        if !level.private && (offer.progression.arena.stay.is_some() || offer.layer_move) {
            let point = offer.position;
            return Ok(LevelInfoChangedMsg::open_world_at(
                client_context,
                server_time,
                phase_id(level)?,
                [point.x, point.y],
            ));
        }
        Ok(LevelInfoChangedMsg::of_level(
            level,
            client_context,
            server_time,
            self.entry_phase(level)?,
        ))
    }

    /// The phase of a player entering this sim's level: the instance's on an instance sim, else
    /// [`phase_id`].
    pub(super) fn entry_phase(&self, level: LevelSpec) -> Result<u64, getrandom::Error> {
        match &self.instance_run {
            Some(run) => Ok(run.phase),
            None => phase_id(level),
        }
    }

    /// Undying: whether this sim's instance was opened for fewer players than one per team (the
    /// director's solo test match, `match_size = 1`).
    pub(super) fn solo_test_match(&self) -> bool {
        self.instance_run
            .as_ref()
            .is_some_and(|run| run.members.len() < super::outpost_rush::TEAMS)
    }

    /// Whether `character` may be in this sim: every character outside an instance sim, and the
    /// members of the instance an instance sim runs.
    pub(super) fn may_enter(&self, character: Uuid) -> bool {
        if !self.instance_sim {
            return true;
        }
        self.instance_run
            .as_ref()
            .is_some_and(|run| run.members.contains(&character))
    }

    /// An arena call of the client of `connection` at `now_ms`.
    pub fn arena_call(&mut self, connection: &ConnectionRef, call: ArenaClientMsg, now_ms: u64) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        match call {
            ArenaClientMsg::RequestRemoteInteract { game_mode, .. } => {
                self.offer_game_mode(entity, game_mode, true);
            }
            ArenaClientMsg::RequestRemoteEnterDungeon { flag, .. } => {
                if let Some(mut player) = self.world.get_mut::<Player>(entity)
                    && !player.arena.waiting
                    && player.arena.reservation.is_none()
                {
                    player.arena.difficulty = difficulty_of_request(flag);
                }
                self.activate(entity, true);
            }
            ArenaClientMsg::TeleportIntoDungeon { .. } => self.teleport_in(entity, now_ms),
            ArenaClientMsg::ForfeitArena { .. } => self.exit_instance(entity),
        }
    }

    /// The dungeon interactions; `false` for another kind.
    pub(super) fn instance_interaction(
        &mut self,
        entity: Entity,
        number: u64,
        request: InteractionRequest,
        name: &[u8],
    ) -> bool {
        match request.kind {
            // Retail: the 5038 first, the 3743 in the same millisecond.
            kind::OPEN_DUNGEON_MENU => {
                if let Some(crc) = self.entrance_at(request.target_entity) {
                    self.offer_game_mode(entity, crc, false);
                    if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                        player.arena.entrance = Some(request.target_entity);
                    }
                }
                let accepted = gather_answer(number, request, ACCEPTED, name);
                self.send_to(entity, &[accepted]);
            }
            kind::ENTER_DUNGEON => {
                let accepted = gather_answer(number, request, ACCEPTED, name);
                self.send_to(entity, &[accepted]);
                if let Some(crc) = self.entrance_at(request.target_entity) {
                    if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                        player.arena.selected = Some(crc);
                        player.arena.difficulty = None;
                        player.arena.entrance = Some(request.target_entity);
                    }
                    self.activate(entity, false);
                }
            }
            // Retail: the loading screen (3951), then the 3743.
            kind::EXIT_DUNGEON => {
                self.exit_instance(entity);
                let accepted = gather_answer(number, request, ACCEPTED, name);
                self.send_to(entity, &[accepted]);
            }
            _ => return false,
        }
        true
    }

    /// The game mode of the expedition entrance whose capital is the facet entity `entity`.
    fn entrance_at(&self, entity: u64) -> Option<u32> {
        let door = self.content.entrances.get(&entity)?;
        door.mode(self.content.instances.modes())
            .map(|mode| mode.crc)
    }

    /// Whether player `entity` may enter `mode` (from afar when `remote`): the game mode allows
    /// it, the player has the level and the achievement it needs and an item of a class it
    /// needs.
    fn may_activate(&self, entity: Entity, mode: &InstanceMode, remote: bool) -> bool {
        let Some(player) = self.world.get::<Player>(entity) else {
            return false;
        };
        // An arena or an Outpost Rush match is entered by the matchmaking queue only
        // ([`super::queue`]).
        if (remote && !mode.remote_entry) || mode.kind.is_matched() {
            return false;
        }
        // `RequiredLevel` is the character level the client shows: one above the zero-based
        // level of the experience table.
        let level = self
            .content
            .progression
            .level_of(player.experience)
            .saturating_add(SHOWN_LEVEL_OFFSET);
        if mode.required_level.is_some_and(|required| level < required) {
            return false;
        }
        if let Some(achievement) = &mode.entry_achievement
            && !player
                .flow
                .has_achievement(&self.achievement_rules, achievement)
        {
            return false;
        }
        mode.required_item_classes.is_empty()
            || player.gear.as_ref().is_some_and(|gear| {
                gear.carried().iter().any(|item| {
                    self.content
                        .instances
                        .item_has_class(&item.item_id, &mode.required_item_classes)
                })
            })
    }

    /// Answers a 5039 or a dungeon menu: may the player use `crc`'s game mode.
    fn offer_game_mode(&mut self, entity: Entity, crc: u32, remote: bool) {
        // Undying: a closed soul trial gets no daily entry flag.
        if !self.mode_crc_closed(crc) {
            self.open_soul_trial(entity, crc);
        }
        let content = std::sync::Arc::clone(&self.content);
        let allowed = content
            .instances
            .by_crc(crc)
            .is_some_and(|mode| self.may_activate(entity, mode, remote));
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if allowed {
            player.arena.selected = Some(crc);
        }
        let answer = ServerMessage::Arena(ArenaServerMsg::RemoteInteractResult {
            header: Self::arena_header(player.number),
            game_mode: crc,
            allowed,
        });
        let connection = player.connection.clone();
        send_now(&mut self.combat_messages, &connection, &[answer]);
    }

    /// Undying (T042): a member's Group Finder lobby became a group. Retail (6 of 6 ledgers of
    /// post 1566049684898713680, the member's last 4739 at 1.659 to 10.213 s): 1234 and 4970 of
    /// no game mode, then the arena state queued 0.17 to 0.42 s after the 4739, no 6776 and no
    /// call of the member; its client sent 946 (Ennead) or 5037 with 946 4.7 to 5.4 s later.
    pub(super) fn group_finder_started(&mut self, starts: &[GroupFinderStart]) {
        for start in starts {
            let Some(entity) = self.player_of_character(start.character) else {
                continue;
            };
            let Some(mut player) = self.world.get_mut::<Player>(entity) else {
                continue;
            };
            let number = player.number;
            // The lobby's second number is its `gameModeDifficulty` (client
            // `creategrouppopup.luac`: the popup's `difficulty`, 0 for a normal run, else the
            // mutation difficulty it reads `GetMutationDifficultyStaticData` of), the byte of a
            // 5037. Unproven on the wire: no retail capture of a mutated lobby.
            let Ok(difficulty) = u8::try_from(start.mutator_crc) else {
                tracing::info!(
                    player = number,
                    value = start.mutator_crc,
                    "group finder start with no difficulty: skipped"
                );
                continue;
            };
            let held = player.arena.reservation.as_ref().map(|given| given.instance);
            player.arena.selected = Some(start.game_mode_crc);
            player.arena.difficulty = difficulty_of_request(difficulty);
            player.arena.group_finder_start = true;
            let header = super::queue::participant_header(number);
            let messages = [
                ServerMessage::GameMode(nw_messages::GameModeServerMsg::QueueGroupRemoved {
                    header,
                }),
                ServerMessage::LeftGameModeQueue(nw_messages::LeftGameModeQueueMsg::of(
                    header,
                    nw_messages::facet::NO_GAME_MODE,
                )),
            ];
            self.send_to(entity, &messages);
            tracing::info!(
                player = number,
                game_mode = start.game_mode_crc,
                "group finder start"
            );
            // Undying: a player whose instance was granted before (its own Enter) goes in.
            if let Some(instance) = held
                && self.enters_at_once(entity)
            {
                if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                    player.arena.group_finder_start = false;
                }
                tracing::info!(player = number, %instance, "group finder start: entering at once");
                self.move_group_in(entity, instance, &[]);
                continue;
            }
            self.activate(entity, false);
            if let Some(mut player) = self.world.get_mut::<Player>(entity)
                && !player.arena.waiting
            {
                player.arena.group_finder_start = false;
            }
        }
    }

    /// Undying: the other members of the group whose instance `requester` opened are queued
    /// for it with no call of their own and no 6776 (retail, the queued arena state with no
    /// 5037, 5039 or interaction 72 of the player before it: `HiveNormaleExpedition`
    /// 372.991 s, `HiveNormaleStarstone` 267.994 s, `the_depths_group_run_tank_pov` 67.431 s,
    /// `dungeon_dynasty_tank_` 256.723 s, `dungeon_great_cleave-springs` 55.338 s,
    /// `genesis_and_lazarus` 52.214 s, post 1565843079360020562 `Barnacles` 6.080 s and 7 more).
    /// Members on another sim are not queued here (not built).
    fn queue_group_members(&mut self, requester: Uuid, members: &[Uuid], given: &Reservation) {
        if self.instance_sim {
            return;
        }
        for &member in members.iter().filter(|&&member| member != requester) {
            let Some(entity) = self.player_of_character(member) else {
                continue;
            };
            let Some(mut player) = self.world.get_mut::<Player>(entity) else {
                continue;
            };
            let arena = &mut player.arena;
            if arena.reservation.is_some()
                || arena.transfer.is_some()
                || arena.record.stay.is_some()
            {
                continue;
            }
            arena.reservation = Some(given.clone());
            arena.selected = Some(given.crc);
            arena.touched = true;
            tracing::info!(player = player.number, instance = %given.instance, "group member queued");
            self.push_arena_change(entity);
        }
    }

    /// Undying: game master `entity`'s `!expedition`. `Enter` asks the director for the mode as
    /// a 5037 does, with no minimum group (the GM rule of T012) and no lobby or queue; the grant
    /// moves the GM and the group members on this sim in at once, as a match does
    /// ([`Self::enter_match`]: the 3951 with no 946). Level, item, achievement and mutation
    /// checks stay. `Leave` is a 926, or drops a waiting reservation.
    pub(super) fn gm_expedition(
        &mut self,
        entity: Entity,
        command: ExpeditionCommand,
    ) -> Vec<String> {
        let content = std::sync::Arc::clone(&self.content);
        let expeditions = || {
            content
                .instances
                .modes()
                .filter(|mode| mode.kind == InstanceKind::Expedition)
        };
        let (name, mutation) = match command {
            ExpeditionCommand::List => {
                let mut names: Vec<String> = expeditions()
                    .map(|mode| format!("{} ({})", short_name(&mode.id), mode.id))
                    .collect();
                names.sort();
                if names.is_empty() {
                    return vec![GM_EXPEDITION_NONE.to_owned()];
                }
                return names
                    .chunks(NAMES_PER_LINE)
                    .map(|chunk| chunk.join(", "))
                    .collect();
            }
            ExpeditionCommand::Leave => return vec![self.gm_expedition_leave(entity).to_owned()],
            ExpeditionCommand::Enter { name, mutation } => (name, mutation),
        };
        let wanted = name.to_ascii_lowercase();
        let exact = expeditions().find(|mode| {
            mode.id.eq_ignore_ascii_case(&wanted) || short_name(&mode.id) == wanted
        });
        let found = match exact {
            Some(mode) => mode,
            None => {
                let matching: Vec<&InstanceMode> = expeditions()
                    .filter(|mode| mode.id.to_ascii_lowercase().contains(&wanted))
                    .collect();
                match matching.as_slice() {
                    [mode] => *mode,
                    [] => return vec![GM_EXPEDITION_UNKNOWN.to_owned()],
                    several => {
                        let mut names: Vec<String> =
                            several.iter().map(|mode| short_name(&mode.id)).collect();
                        names.sort();
                        return vec![format!("Which one: {}", names.join(", "))];
                    }
                }
            }
        };
        if self.instance_sim {
            return vec![GM_EXPEDITION_INSIDE.to_owned()];
        }
        let Some(player) = self.world.get::<Player>(entity) else {
            return Vec::new();
        };
        let arena = &player.arena;
        if arena.waiting || arena.reservation.is_some() || arena.record.stay.is_some() {
            return vec![GM_EXPEDITION_QUEUED.to_owned()];
        }
        let id = found.id.clone();
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.arena.selected = Some(found.crc);
            player.arena.difficulty = mutation;
            player.arena.gm_expedition = true;
        }
        self.activate(entity, false);
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && !player.arena.waiting
        {
            player.arena.gm_expedition = false;
            return vec![format!(
                "{id}: refused (level, required item, mutation or game mode)."
            )];
        }
        tracing::info!(game_mode = %id, ?mutation, "GM expedition entry");
        vec![format!("{id}: opening the instance...")]
    }

    /// `!expedition leave`: the answer line.
    fn gm_expedition_leave(&mut self, entity: Entity) -> &'static str {
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return GM_EXPEDITION_NOT_IN;
        };
        if self.instance_sim {
            if player.arena.record.stay.is_none() {
                return GM_EXPEDITION_NOT_IN;
            }
            drop(player);
            self.exit_instance(entity);
            return GM_EXPEDITION_LEAVING;
        }
        if player.arena.transfer.is_some() || player.arena.reservation.is_none() {
            return GM_EXPEDITION_NOT_IN;
        }
        player.arena.reservation = None;
        player.arena.touched = true;
        drop(player);
        self.push_arena_change(entity);
        GM_EXPEDITION_DEQUEUED
    }

    /// Undying: the director's answer to a GM's `!expedition`: the GM and the members of the
    /// instance on this sim go in now, and the answer goes to the GM's chat.
    fn gm_expedition_reply(
        &mut self,
        entity: Entity,
        connection: &ConnectionRef,
        granted: Option<(Uuid, Vec<Uuid>)>,
        refusal: Option<InstanceRefusal>,
    ) {
        let line = match (granted, refusal) {
            (Some((instance, members)), _) => {
                self.move_group_in(entity, instance, &members);
                GM_EXPEDITION_ENTERING.to_owned()
            }
            (None, Some(InstanceRefusal::NoInstanceSim)) => GM_EXPEDITION_NO_SIM.to_owned(),
            (None, Some(reason)) => format!("Refused: {reason:?}."),
            (None, None) => GM_EXPEDITION_NO_ANSWER.to_owned(),
        };
        self.answer_gm_chat(connection, vec![line]);
    }

    /// Player `entity` and the members of `instance` on this sim with its reservation go in
    /// now, with no 946 (as a match: the 3951 alone).
    fn move_group_in(&mut self, entity: Entity, instance: Uuid, members: &[Uuid]) {
        let now_ms = self.server_ms;
        self.teleport_in(entity, now_ms);
        for &member in members {
            let Some(other) = self.player_of_character(member) else {
                continue;
            };
            let ready = other != entity
                && self.world.get::<Player>(other).is_some_and(|player| {
                    player.arena.transfer.is_none()
                        && player.arena.record.stay.is_none()
                        && player
                            .arena
                            .reservation
                            .as_ref()
                            .is_some_and(|given| given.instance == instance)
                });
            if ready {
                self.teleport_in(other, now_ms);
            }
        }
    }

    /// Undying (`small_group_entry`): whether player `entity`'s granted expedition takes it in
    /// at once. The client shows "enter" only from its group's dungeon state, which no
    /// Undying service sends, so a lone player (and the members) never sent the 946 (live
    /// 2026-12-07, player 12904).
    fn enters_at_once(&self, entity: Entity) -> bool {
        self.settings.small_group_entry
            && self
                .world
                .get::<Player>(entity)
                .and_then(|player| player.arena.reservation.as_ref())
                .and_then(|given| self.content.instances.by_crc(given.crc))
                .is_some_and(|mode| mode.kind == InstanceKind::Expedition)
    }

    /// Asks the director for the instance of the selected game mode (5037 or interaction 72).
    fn activate(&mut self, entity: Entity, remote: bool) {
        let content = std::sync::Arc::clone(&self.content);
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        // The 5037 that comes with the 946 finds the instance given.
        if player.arena.waiting || player.arena.reservation.is_some() {
            return;
        }
        // Undying: inside an instance the entry is refused, not left unanswered (T329; Inferred:
        // the closest `eDungeonActivateResponse`).
        if self.instance_sim {
            let number = player.number;
            tracing::info!(player = number, "dungeon entry refused: already in an instance");
            self.answer_activation(entity, number, ActivateResponse::GroupAlreadyInDungeon);
            return;
        }
        let Some(mode) = player
            .arena
            .selected
            .and_then(|crc| content.instances.by_crc(crc))
        else {
            return;
        };
        let (number, character, connection, game_master) = (
            player.number,
            player.character,
            player.connection.clone(),
            player.game_master,
        );
        // Undying: a closed mode (`closed_modes`) is not asked of the director.
        if self.mode_closed(mode) {
            tracing::info!(player = number, game_mode = %mode.id, "dungeon entry refused: closed");
            self.answer_activation(entity, number, ActivateResponse::ScheduledNotAvailable);
            self.tell_mode_closed(entity);
            return;
        }
        // The catacombs answer a 5039 (retail: 5038 allowed) but are entered by the queue only.
        if mode.kind.is_queued() || !self.may_activate(entity, mode, remote) {
            self.answer_activation(entity, number, ActivateResponse::EntranceActivationFailure);
            return;
        }
        let shown_level = content
            .progression
            .level_of(player.experience)
            .saturating_add(SHOWN_LEVEL_OFFSET);
        if let Some(refusal) = player
            .arena
            .difficulty
            .and_then(|difficulty| self.mutation_refusal(player, mode, difficulty, shown_level))
        {
            self.answer_activation(entity, number, refusal);
            return;
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.arena.waiting = true;
        }
        self.instance_requests.push((
            connection,
            InstanceRequest {
                game_mode: mode.id.clone(),
                level: mode.map.folder.clone(),
                requester: character,
                capacity: mode.capacity,
                // Undying: a game master may enter alone (T012), anyone with
                // `small_group_entry`.
                min_group: if game_master || self.settings.small_group_entry {
                    0
                } else {
                    mode.min_group
                },
                timeout_seconds: mode.timeout_seconds,
            },
        ));
    }

    fn answer_activation(&mut self, entity: Entity, number: u64, response: ActivateResponse) {
        let answer = ServerMessage::Arena(ArenaServerMsg::ActivateResult {
            header: Self::arena_header(number),
            response,
        });
        self.send_to(entity, &[answer]);
    }

    /// The requests for the director since the last call.
    pub fn take_instance_requests(&mut self) -> Vec<(ConnectionRef, InstanceRequest)> {
        std::mem::take(&mut self.instance_requests)
    }

    /// The director's answer to the request of `connection`'s player; `Err` when it did not
    /// answer.
    pub fn instance_reply(
        &mut self,
        connection: &ConnectionRef,
        reply: Result<InstanceReply, String>,
    ) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let activated_ns = unix_ns(self.server_ms);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        player.arena.waiting = false;
        let quiet = std::mem::take(&mut player.arena.group_finder_start);
        let gm_expedition = std::mem::take(&mut player.arena.gm_expedition);
        let number = player.number;
        let mut granted = None;
        let mut refusal = None;
        let response = match reply {
            Ok(InstanceReply::Granted {
                instance,
                sim,
                phase,
                members,
                opened,
            }) => {
                let Some(crc) = player.arena.selected else {
                    return;
                };
                let mutation_difficulty = player.arena.difficulty;
                let reservation = Reservation {
                    instance,
                    sim,
                    phase,
                    crc,
                    activated_ns,
                    mutation_difficulty,
                    arena: None,
                };
                player.arena.reservation = Some(reservation.clone());
                player.arena.touched = true;
                let entrance = player.arena.entrance;
                let character = player.character;
                if opened {
                    self.entrance_run_started(entity, crc, entrance, instance);
                    self.queue_group_members(character, &members, &reservation);
                }
                granted = Some((instance, members));
                ActivateResponse::Success
            }
            Ok(InstanceReply::Refused { reason }) => {
                refusal = Some(reason);
                response_of(reason)
            }
            Err(error) => {
                tracing::warn!(player = number, %error, "no instance answer");
                ActivateResponse::EntranceActivationFailure
            }
        };
        // Retail sent a Group Finder member no 6776 (module doc of `group_finder_started`).
        if !(quiet && response == ActivateResponse::Success) {
            self.answer_activation(entity, number, response);
        }
        self.push_arena_change(entity);
        if gm_expedition {
            self.gm_expedition_reply(entity, connection, granted, refusal);
        } else if let Some((instance, members)) = granted
            && self.enters_at_once(entity)
        {
            // Retail after the 6776: 1234 and 4970 of no game mode (Observed:
            // `amrine_group_run_truegrave_hiveshadow_graphx` 244.522 s).
            self.leave_queue(entity);
            let header = super::queue::participant_header(number);
            self.send_to(
                entity,
                &[
                    ServerMessage::GameMode(nw_messages::GameModeServerMsg::QueueGroupRemoved {
                        header,
                    }),
                    ServerMessage::LeftGameModeQueue(nw_messages::LeftGameModeQueueMsg::of(
                        header,
                        nw_messages::facet::NO_GAME_MODE,
                    )),
                ],
            );
            tracing::info!(player = number, %instance, "expedition granted: entering at once");
            self.move_group_in(entity, instance, &members);
        }
    }

    /// The match the director opened for player `entity`: it goes there at once (its client
    /// confirmed the matchmaking login, 5450) at the spot of its seat, both in `arena` (arena
    /// flow study: retail moved the player right after the 5450, with no 946 between). A match
    /// without an arena seat (a random expedition) takes the player to the game mode's own spot.
    ///
    /// Bug, game VM 2026-11-28 and PC: a random expedition match gave every player an arena
    /// seat. In the expedition's instance each player joined an arena match that does not
    /// exist, not the expedition: its participant state named no expedition and the run could
    /// not be played.
    pub(super) fn enter_match(
        &mut self,
        entity: Entity,
        (instance, sim, phase): (Uuid, SimSlot, u64),
        crc: u32,
        arena: Option<(ArenaSeat, Position)>,
        now_ms: u64,
    ) {
        let activated_ns = unix_ns(self.server_ms);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        player.arena.reservation = Some(Reservation {
            instance,
            sim,
            phase,
            crc,
            activated_ns,
            mutation_difficulty: None,
            arena,
        });
        self.teleport_in(entity, now_ms);
    }

    /// 946: the player goes into its reserved instance.
    fn teleport_in(&mut self, entity: Entity, now_ms: u64) {
        let content = std::sync::Arc::clone(&self.content);
        let since_2000_ns = self.server_ms.saturating_mul(NS_PER_MS);
        let now_ns = unix_ns(self.server_ms);
        let clock = content.loot_limits.as_ref().map(|rules| rules.clock);
        let level = self.settings.level.folder.to_owned();
        let Some(position) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return;
        };
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let Some(reservation) = player.arena.reservation.clone() else {
            return;
        };
        if player.arena.transfer.is_some() {
            return;
        }
        let Some(mode) = content.instances.by_crc(reservation.crc) else {
            return;
        };
        let record = &mut player.arena.record;
        if let Some(clock) = clock {
            refresh(record, clock, now_ns);
        }
        let mutated = reservation.mutation_difficulty.is_some();
        record.last_dungeon_mutated = mutated;
        if mutated {
            record.mutated_entered = record.mutated_entered.saturating_add(1);
            record.last_mutated_dungeon = Some(*reservation.instance.as_bytes());
        }
        match mode.counter {
            _ if mutated => {}
            EntryCounter::BaseDungeon => {
                record.base_entered = record.base_entered.saturating_add(1);
            }
            EntryCounter::GroupTrial => {
                record.group_trials_entered = record.group_trials_entered.saturating_add(1);
            }
            EntryCounter::Uncounted => {}
        }
        let cooldown_ns = mode.cooldown_seconds().saturating_mul(NS_PER_SECOND);
        record.dungeon_cooldown_since_2000_ns = since_2000_ns.saturating_add(cooldown_ns);
        if mode.kind == InstanceKind::SoloTrial {
            record.solo_trial_cooldown_since_2000_ns = since_2000_ns;
        }
        // A mutated entry sets `m_lastMutatedDungeonEntered` alone (Observed: retail
        // `arvaysa_empyrean_m1_first_time` 15.192 s, the change after the 3951).
        if !mutated {
            record.last_dungeon = Some(*reservation.instance.as_bytes());
        }
        let stay = InstanceStay {
            instance: reservation.instance,
            game_mode: mode.id.clone(),
            phase: reservation.phase,
            return_level: level,
            return_layer: self.settings.layer,
            return_position: StoredPoint::of(Point::from(position)),
            activated_ns: reservation.activated_ns,
            mutation_difficulty: reservation.mutation_difficulty,
            seat: reservation.arena.map(|(seat, _)| seat),
        };
        let position = reservation.arena.map_or_else(
            || {
                let [x, y, z] = mode
                    .map
                    .teleports
                    .first()
                    .map(|teleport| teleport.position)
                    .unwrap_or_default();
                Position { x, y, z }
            },
            |(_, spot)| spot,
        );
        tracing::info!(
            player = player.number,
            instance = %reservation.instance,
            game_mode = %mode.id,
            now_ms,
            "player enters an instance"
        );
        self.move_into_instance(entity, stay, reservation.sim, position);
    }

    /// Player `entity` goes to the instance of its `stay` on sim `target`, where it appears at
    /// `position`: the loading screen now, the handoff after its empty phasing
    /// ([`Self::instance_transfers`]).
    fn move_into_instance(
        &mut self,
        entity: Entity,
        stay: InstanceStay,
        target: SimSlot,
        position: Position,
    ) {
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        player.arena.record.stay = Some(stay);
        player.arena.transfer = Some(Transfer {
            target: Some(target),
            position,
            phasing_left_ms: None,
            layer_move: false,
            layer: self.settings.layer,
        });
        player.arena.touched = true;
        let loading = player.flow.leave();
        let connection = player.connection.clone();
        send_now(&mut self.combat_messages, &connection, &loading);
        self.push_arena_change(entity);
    }

    /// Undying (T060): whether player `entity` is in a move or has an instance stay.
    pub(super) fn in_transfer_or_stay(&self, entity: Entity) -> bool {
        self.world.get::<Player>(entity).is_none_or(|player| {
            player.arena.transfer.is_some() || player.arena.record.stay.is_some()
        })
    }

    /// Undying (T060): player `entity` goes to the area sim `target` of another layer and
    /// appears at `at`: the loading screen now, the handoff after its empty phasing, as an
    /// instance entry ([`Self::instance_transfers`]). `false` when it is in a move already.
    pub(super) fn move_to_layer(&mut self, entity: Entity, target: SimSlot, at: Point) -> bool {
        let position = Position::from(at);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return false;
        };
        if player.arena.transfer.is_some() {
            return false;
        }
        player.arena.transfer = Some(Transfer {
            target: Some(target),
            position,
            phasing_left_ms: None,
            layer_move: true,
            layer: self.settings.layer,
        });
        let loading = player.flow.leave();
        let connection = player.connection.clone();
        send_now(&mut self.combat_messages, &connection, &loading);
        true
    }

    /// Player `entity` of a war's roster goes to the war's instance `(instance, sim, phase)` and
    /// appears at `arrival` ([`super::war_fight`]); a player in a move or an instance stays.
    pub(super) fn enter_war_instance(
        &mut self,
        entity: Entity,
        (instance, sim, phase): (Uuid, SimSlot, u64),
        arrival: Position,
    ) {
        let level = self.settings.level.folder.to_owned();
        let activated_ns = unix_ns(self.server_ms);
        let Some(position) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return;
        };
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        if player.arena.transfer.is_some() || player.arena.record.stay.is_some() {
            return;
        }
        tracing::info!(player = player.number, %instance, "player enters its war instance");
        let stay = InstanceStay {
            instance,
            game_mode: WAR_GAME_MODE.to_owned(),
            phase,
            return_level: level,
            return_layer: self.settings.layer,
            return_position: StoredPoint::of(Point::from(position)),
            activated_ns,
            mutation_difficulty: None,
            seat: None,
        };
        self.move_into_instance(entity, stay, sim, arrival);
        self.join_war_raid(entity);
    }

    /// 926, 3309 or interaction 74: a player in this instance sim goes back to where it entered
    /// from.
    pub(super) fn exit_instance(&mut self, entity: Entity) {
        if !self.instance_sim {
            return;
        }
        let Some(player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if player.arena.transfer.is_some() {
            return;
        }
        let Some(stay) = player.arena.record.stay.clone() else {
            return;
        };
        // The game mode takes back its items (`ItemClassesToRemoveOnExit`).
        self.remove_instance_items(entity);
        self.leave_expedition_mode(entity);
        self.war_exit(entity);
        self.leave_raid(entity);
        // Undying (T060): back to the layer it came from, while that layer is live.
        let position = Position::from(stay.return_position.point());
        let target = self
            .table_of_layer(stay.return_layer)
            .and_then(|table| owner_in(table, position));
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        player.arena.transfer = Some(Transfer {
            target,
            position,
            phasing_left_ms: None,
            layer_move: false,
            layer: stay.return_layer,
        });
        player.arena.exiting = true;
        let loading = player.flow.leave();
        let connection = player.connection.clone();
        send_now(&mut self.combat_messages, &connection, &loading);
        self.push_arena_change(entity);
    }

    /// The handoffs of the players whose transfer waited long enough after its empty phasing
    /// (as the tutorial exit: retail sends the empty phasing first, the level change after it).
    pub(super) fn instance_transfers(&mut self, now_ms: u64) -> Vec<HandoffStart> {
        let own = self.settings.layer;
        let (applied, others) = (&self.applied_table, &self.other_tables);
        let quests = &self.quests;
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        let mut starts = Vec::new();
        for (mut player, body, vitals) in query.iter_mut(&mut self.world) {
            if player.frozen || now_ms < player.no_handoff_before_ms || vitals.health.is_dead() {
                continue;
            }
            let Some(transfer) = player.arena.transfer.clone() else {
                continue;
            };
            let left_ms = match transfer.phasing_left_ms {
                None => {
                    let left = player.flow.left();
                    let connection = player.connection.clone();
                    send_now(&mut self.combat_messages, &connection, &[left]);
                    if let Some(transfer) = player.arena.transfer.as_mut() {
                        transfer.phasing_left_ms = Some(now_ms);
                    }
                    continue;
                }
                Some(left_ms) => left_ms,
            };
            if now_ms < left_ms.saturating_add(PHASING_BEFORE_HANDOFF_MS) {
                continue;
            }
            // The open-world sim of the return spot, once a table of its layer names one.
            let target = transfer.target.clone().or_else(|| {
                super::layers::table_in(applied, others, own, transfer.layer)
                    .and_then(|table| owner_in(table, transfer.position))
            });
            let Some(target) = target else {
                continue;
            };
            player.frozen = true;
            let carried = quests_of(quests, now_ms, &player);
            let mut offer = handoff_offer(
                &player,
                body,
                vitals,
                now_ms,
                Some(transfer.position),
                carried,
            );
            offer.layer_move = transfer.layer_move;
            starts.push(HandoffStart { target, offer });
        }
        starts
    }

    /// Sets the arena state of player `number` that just arrived (a join or a handoff) at
    /// `now_ms`: a new character's refresh times, the end of a stay in an instance that is not
    /// here, the instance it is in; then its whole state goes out.
    pub(super) fn arena_arrived(&mut self, number: u64) {
        let content = std::sync::Arc::clone(&self.content);
        let now_ns = unix_ns(self.server_ms);
        let clock = content.loot_limits.as_ref().map(|rules| rules.clock);
        let here = self.instance_run.as_ref().map(|run| run.instance);
        let instance_sim = self.instance_sim;
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let arena = &mut player.arena;
        if let Some(clock) = clock {
            refresh(&mut arena.record, clock, now_ns);
        }
        let stayed = arena.record.stay.as_ref().map(|stay| stay.instance);
        let from_match = !instance_sim
            && arena
                .record
                .stay
                .as_ref()
                .is_some_and(|stay| stay.seat.is_some());
        match (instance_sim, stayed) {
            // Back from an instance (or it ended): no stay, and a trial's state and cooldown end
            // (retail: both cleared in the first state after every soul trial's exit).
            (false, Some(_)) => {
                let solo = arena.record.stay.as_ref().is_some_and(|stay| {
                    content
                        .instances
                        .by_id(&stay.game_mode)
                        .is_some_and(|mode| mode.kind == InstanceKind::SoloTrial)
                });
                if solo {
                    arena.record.dungeon_cooldown_since_2000_ns = 0;
                }
                arena.record.stay = None;
                arena.reservation = None;
                arena.touched = true;
            }
            (true, Some(stayed)) if Some(stayed) == here => arena.touched = true,
            _ => {}
        }
        arena.transfer = None;
        arena.exiting = false;
        let stay = arena
            .record
            .stay
            .clone()
            .filter(|stay| instance_sim && Some(stay.instance) == here);
        if let Some(run) = self.instance_run.as_mut() {
            run.visited = true;
            run.empty_since_ms = None;
        }
        if let Some(stay) = stay {
            self.adopt_mutation(&stay, number);
            if let Some(seat) = stay.seat {
                self.join_arena_match(entity, seat);
                self.join_match_raid(entity);
            } else if self.rejoin_arena_match(entity) {
                self.join_match_raid(entity);
            } else {
                self.join_run_raid(entity);
                self.join_expedition_mode(entity);
            }
            self.war_arrived(entity);
        }
        if !instance_sim {
            self.queue_arrived(entity, number, from_match);
        }
        self.push_arena_change(entity);
    }

    /// Puts the change of `entity`'s arena state in its next bundle.
    pub(super) fn push_arena_change(&mut self, entity: Entity) {
        let content = std::sync::Arc::clone(&self.content);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let mode = match (&player.arena.reservation, &player.arena.record.stay) {
            (_, Some(stay)) => content.instances.by_id(&stay.game_mode),
            (Some(reservation), None) => content.instances.by_crc(reservation.crc),
            (None, None) => None,
        };
        let Some(change) = player.arena.change(mode) else {
            return;
        };
        match change.member() {
            Ok(member) => player.extra_members.push(member),
            Err(error) => tracing::warn!(player = player.number, %error, "arena state not sent"),
        }
    }

    /// Runs the instance `instance` of `game_mode` (the director's opening).
    pub fn open_instance(
        &mut self,
        instance: Uuid,
        game_mode: &str,
        phase: u64,
        members: Vec<Uuid>,
        ends_at_ms: Option<u64>,
        now_ms: u64,
    ) -> InstanceOpened {
        if !self.instance_sim {
            return InstanceOpened::Refused {
                reason: "this sim has no instance role".to_owned(),
            };
        }
        if let Some(run) = &self.instance_run
            && run.instance != instance
        {
            return InstanceOpened::Refused {
                reason: format!("this sim runs instance {}", run.instance),
            };
        }
        let Some(mode) = self.content.instances.by_id(game_mode) else {
            return InstanceOpened::Refused {
                reason: format!("unknown game mode {game_mode}"),
            };
        };
        if mode.map_of(self.settings.level.folder).is_none() {
            return InstanceOpened::Refused {
                reason: format!("game mode {game_mode} is not on this level"),
            };
        }
        let level = self
            .instance_levels
            .get(&(mode.crc, self.settings.level.folder.to_owned()))
            .copied()
            .unwrap_or(self.settings.level);
        let catacomb = open_run(&self.content, mode, level, instance);
        if mode.generated && catacomb.is_none() {
            return InstanceOpened::Refused {
                reason: format!("game mode {game_mode} has no layout"),
            };
        }
        self.end_instance_run();
        self.instance_run = Some(InstanceRun {
            instance,
            game_mode: game_mode.to_owned(),
            phase,
            members,
            ends_at_ms,
            opened_ms: now_ms,
            empty_since_ms: None,
            visited: false,
            closing: false,
            asleep: false,
            mutation: None,
            war: None,
            catacomb,
            expedition: None,
        });
        self.spawn_instance_mobs(true);
        self.place_catacomb_tiles();
        self.place_expedition_mode();
        tracing::info!(%instance, game_mode, "instance opened");
        InstanceOpened::Opened
    }

    /// The frame (x, y, width, height) whose spawns the running instance owns: the fort's frame
    /// of a war, or the `WorldBounds` of a matched map that is a part of the open world level
    /// (the Outpost Rush island, Observed: only the island's own mobs, the `OR_` point spawns of
    /// its layout, were in the retail island matches, `OPR---ISLAND-2` and `OPR_TEST3`); `None`
    /// for an instance whose level is its own, and with no instance.
    pub(super) fn instance_frame(&self) -> Option<[f32; 4]> {
        if let Some(fight) = self.war_fight() {
            return Some(fight.fort().frame);
        }
        let open_world = nw_messages::level_info::OPEN_WORLD_LEVEL.folder;
        if self.settings.level.folder != open_world {
            return None;
        }
        let run = self.instance_run.as_ref()?;
        let mode = self.content.instances.by_id(&run.game_mode)?;
        mode.map_of(open_world).map(|map| map.frame)
    }

    /// Spawns the mobs whose spawns the running instance owns ([`Self::instance_frame`]) and
    /// removes the others; `fresh` first removes every mob (a new instance: its mobs spawn
    /// again).
    pub(super) fn spawn_instance_mobs(&mut self, fresh: bool) {
        if fresh {
            self.mob_changes.add(self.mobs.set_cells(|_| false));
        }
        let frame = self.instance_frame();
        self.mob_changes.add(
            self.mobs
                .set_cells(|at| frame.is_none_or(|frame| frame_holds(frame, at.x, at.y))),
        );
        self.recheck_timed_spawns();
    }

    /// Frees this sim of its instance: the tile entities of a catacombs run and the game mode
    /// entity of an expedition go away.
    fn end_instance_run(&mut self) {
        let Some(mut run) = self.instance_run.take() else {
            return;
        };
        if let Some(catacomb) = run.catacomb_mut() {
            self.remove_catacomb_tiles(catacomb);
        }
        if let Some(expedition) = run.expedition() {
            self.stations.remove_camp(expedition.entity());
        }
    }

    /// Runs the instance `instance` of the territory war `war` (the director's opening): the
    /// open world level cut to the frame of the war's fort, with only the mobs whose spawns lie
    /// in the frame ([`super::war_fight`]).
    pub fn open_war_instance(
        &mut self,
        instance: Uuid,
        phase: u64,
        (members, ends_at_ms): (Vec<Uuid>, Option<u64>),
        war: WarInstance,
        now_ms: u64,
    ) -> InstanceOpened {
        if !self.instance_sim {
            return InstanceOpened::Refused {
                reason: "this sim has no instance role".to_owned(),
            };
        }
        if let Some(run) = &self.instance_run
            && run.instance != instance
        {
            return InstanceOpened::Refused {
                reason: format!("this sim runs instance {}", run.instance),
            };
        }
        let content = std::sync::Arc::clone(&self.content);
        let (Some(fort), Some(level)) = (
            content.war_forts.fort(war.territory),
            self.war_levels.get(&war.territory).copied(),
        ) else {
            return InstanceOpened::Refused {
                reason: format!("no capture shows the fort of territory {}", war.territory),
            };
        };
        if self.settings.level.folder != nw_messages::level_info::OPEN_WORLD_LEVEL.folder {
            return InstanceOpened::Refused {
                reason: "a war instance runs on the open world level".to_owned(),
            };
        }
        let fight = WarFight::new(war, fort.clone(), level);
        self.mob_changes.add(self.mobs.set_cells(|_| false));
        self.mob_changes
            .add(self.mobs.set_cells(|at| fight.frames(at.x, at.y)));
        self.recheck_timed_spawns();
        self.instance_run = Some(InstanceRun {
            instance,
            game_mode: WAR_GAME_MODE.to_owned(),
            phase,
            members,
            ends_at_ms,
            opened_ms: now_ms,
            empty_since_ms: None,
            visited: false,
            closing: false,
            asleep: false,
            mutation: None,
            war: Some(fight),
            catacomb: None,
            expedition: None,
        });
        tracing::info!(%instance, war = %war.war, territory = war.territory, "war instance opened");
        InstanceOpened::Opened
    }

    /// `character` joined the group after the opening and may enter.
    pub fn add_instance_member(&mut self, instance: Uuid, character: Uuid) {
        if let Some(run) = self.instance_run.as_mut()
            && run.instance == instance
            && !run.members.contains(&character)
        {
            run.members.push(character);
        }
    }

    /// Ends the instance `instance`: every player in it goes back; the sim is free once the
    /// last one left.
    pub fn close_instance(&mut self, instance: Uuid) {
        if self
            .instance_run
            .as_ref()
            .is_none_or(|run| run.instance != instance)
        {
            return;
        }
        let players: Vec<Entity> = self.by_connection.values().copied().collect();
        for entity in &players {
            self.exit_instance(*entity);
        }
        if players.is_empty() {
            tracing::info!(%instance, "instance closed");
            self.end_instance_run();
        } else if let Some(run) = self.instance_run.as_mut() {
            // No one may come in again; the last exit frees the sim.
            run.members.clear();
            run.closing = true;
        }
    }

    /// Undying (T405): whether the instance sleeps at sim ms `now_ms`: a player came, none is
    /// in it, and it stayed empty for `instance_sleep_after_ms` (0: never). A sleeping
    /// instance runs no mobs, scripts or player work; the heartbeat, the director's close and
    /// a player's return go on, and the next tick with a player runs it again.
    pub(super) fn instance_asleep(&mut self, now_ms: u64) -> bool {
        let after_ms = self.settings.instance_sleep_after_ms;
        let players = self.by_connection.len();
        let Some(run) = self.instance_run.as_mut() else {
            return false;
        };
        let asleep = sleeps(run, players, after_ms, now_ms);
        if asleep != run.asleep {
            run.asleep = asleep;
            tracing::info!(instance = %run.instance, asleep, "empty instance sleep");
        }
        asleep
    }

    /// The instance part of the heartbeat at sim time `now_ms`; `None` without the instance role.
    pub fn instance_beat(&mut self, now_ms: u64) -> Option<InstanceBeat> {
        if !self.instance_sim {
            return None;
        }
        // Its game mode's time is over: it ends here too, with or without the director.
        let unix_ms = unix_ns(self.server_ms) / NS_PER_MS;
        let ended = self
            .instance_run
            .as_ref()
            .filter(|run| !run.closing && run.ends_at_ms.is_some_and(|end| unix_ms >= end))
            .map(|run| run.instance);
        if let Some(instance) = ended {
            self.close_instance(instance);
        }
        // Mobs that spawned or respawned since the last beat get the instance's mutation.
        self.mutate_live_mobs();
        let players = u32::try_from(self.by_connection.len()).unwrap_or(u32::MAX);
        // A free instance sim still reports its role.
        let Some(run) = self.instance_run.as_mut() else {
            return Some(InstanceBeat { running: None });
        };
        if players == 0 && run.visited && run.empty_since_ms.is_none() {
            run.empty_since_ms = Some(now_ms);
        }
        // Closed and empty: free again.
        if players == 0 && run.closing {
            tracing::info!(instance = %run.instance, "instance closed");
            self.end_instance_run();
            return Some(InstanceBeat { running: None });
        }
        let war = run.war.as_ref().map(WarFight::war);
        // A war's capacity is its roster.
        let capacity = match war {
            Some(_) => u32::try_from(run.members.len()).unwrap_or(u32::MAX),
            None => self
                .content
                .instances
                .by_id(&run.game_mode)
                .map_or(0, |mode| mode.capacity),
        };
        Some(InstanceBeat {
            running: Some(RunningInstance {
                instance: run.instance,
                game_mode: run.game_mode.clone(),
                members: run.members.clone(),
                players,
                empty_for_ms: run.empty_since_ms.map(|since| now_ms.saturating_sub(since)),
                open_for_ms: now_ms.saturating_sub(run.opened_ms),
                phase: run.phase,
                capacity,
                ends_at_ms: run.ends_at_ms,
                war,
            }),
        })
    }

    /// Removes the items of player `entity` whose class the game mode of its stay takes back at
    /// the exit (`ItemClassesToRemoveOnExit`, `DungeonItem` for every expedition).
    pub(super) fn remove_instance_items(&mut self, entity: Entity) {
        let content = std::sync::Arc::clone(&self.content);
        let time_ns = unix_ns(self.server_ms);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let Some(mode) = player
            .arena
            .record
            .stay
            .as_ref()
            .and_then(|stay| content.instances.by_id(&stay.game_mode))
        else {
            return;
        };
        let Some(gear) = player.gear.as_mut() else {
            return;
        };
        let removed: Vec<String> = gear
            .carried()
            .into_iter()
            .map(|item| item.item_id)
            .filter(|item| {
                content
                    .instances
                    .item_has_class(item, &mode.items_removed_on_exit)
            })
            .collect();
        for item in removed {
            gear.remove(&item, time_ns, ItemReason::Instance);
        }
    }
}

/// Starts the counters of `record` again at their refresh times, at Unix nanosecond `now_ns`:
/// the base dungeon and group trial counts each day, the mutated count each week, at the
/// server's resets (retail refresh times: daily ones on every weekday at the reset hour, the
/// mutated one on the weekly reset day; a new character gets the three times at once).
fn refresh(record: &mut PlayerArena, clock: nw_content::resets::ResetClock, now_ns: u64) {
    if now_ns >= record.next_base_refresh_ns {
        if record.next_base_refresh_ns != 0 {
            record.base_entered = 0;
        }
        record.next_base_refresh_ns = clock.end_ns(ResetCycle::Daily, now_ns);
    }
    if now_ns >= record.next_mutated_refresh_ns {
        if record.next_mutated_refresh_ns != 0 {
            record.mutated_entered = 0;
        }
        record.next_mutated_refresh_ns = clock.end_ns(ResetCycle::Weekly, now_ns);
    }
    if now_ns >= record.next_group_trial_refresh_ns {
        if record.next_group_trial_refresh_ns != 0 {
            record.group_trials_entered = 0;
        }
        record.next_group_trial_refresh_ns = clock.end_ns(ResetCycle::Daily, now_ns);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use nw_content::instances::{InstanceMap, Teleport};
    use nw_content::resets::{ResetClock, ServerRegion};

    use super::*;

    /// The CRC of every test mode: the state and the entrances do not read it.
    const TEST_CRC: u32 = 7;

    pub(in crate::world) fn mode(id: &str, map_name: &str, kind: InstanceKind) -> InstanceMode {
        InstanceMode {
            id: id.to_owned(),
            crc: TEST_CRC,
            kind,
            map: InstanceMap {
                folder: map_name.to_lowercase(),
                map_name: map_name.to_owned(),
                coatlicue_path: format!("coatlicue/{map_name}"),
                frame: [0.0, 0.0, 1.0, 1.0],
                teleports: vec![Teleport {
                    position: [1.0, 2.0, 3.0],
                    yaw_deg: 0.0,
                }],
                formation: Vec::new(),
                map_crc: TEST_CRC,
            },
            capacity: 5,
            min_group: 3,
            required_level: None,
            remote_entry: true,
            respawns: true,
            mutable: false,
            timeout_seconds: None,
            victory_delay_seconds: None,
            items_removed_on_exit: Vec::new(),
            required_item_classes: Vec::new(),
            entry_achievement: None,
            loot_tags: Vec::new(),
            container_level: None,
            counter: EntryCounter::BaseDungeon,
            game_mode_index: NO_INDEX,
            generated: false,
            rotation: Vec::new(),
            rotation_span_seconds: None,
            difficulty_progression: None,
        }
    }

    fn clock() -> ResetClock {
        ResetClock {
            region: ServerRegion::EuCentral,
        }
    }

    /// Thursday 2026-10-22 12:00:00.25 UTC, Unix nanoseconds.
    const NOW_NS: u64 = 1_792_670_400_250_000_000;
    /// Friday 2026-10-23 03:00 UTC, Unix seconds.
    const NEXT_DAILY_S: u64 = 1_792_724_400;
    /// Tuesday 2026-10-27 04:00 UTC (05:00 CET: European summer time ended on 2026-10-25),
    /// Unix seconds.
    const NEXT_WEEKLY_S: u64 = 1_793_073_600;

    #[test]
    fn a_new_record_gets_its_refresh_times_and_an_old_one_starts_again() {
        let mut record = PlayerArena::default();
        refresh(&mut record, clock(), NOW_NS);
        let sub_second = NOW_NS % NS_PER_SECOND;
        assert_eq!(
            record.next_base_refresh_ns,
            NEXT_DAILY_S * NS_PER_SECOND + sub_second
        );
        assert_eq!(
            record.next_group_trial_refresh_ns,
            record.next_base_refresh_ns
        );
        assert_eq!(
            record.next_mutated_refresh_ns,
            NEXT_WEEKLY_S * NS_PER_SECOND + sub_second
        );
        record.base_entered = 2;
        record.group_trials_entered = 1;
        refresh(&mut record, clock(), NOW_NS + NS_PER_SECOND);
        assert_eq!(record.base_entered, 2, "before the refresh");
        refresh(
            &mut record,
            clock(),
            NEXT_DAILY_S * NS_PER_SECOND + sub_second,
        );
        assert_eq!((record.base_entered, record.group_trials_entered), (0, 0));
    }

    #[test]
    fn the_state_follows_the_activation_the_teleport_and_the_exit() {
        let trial = mode(
            "TrialSeason04Q06",
            "NW_Trial_Season_04_DeviceRoom",
            InstanceKind::SoloTrial,
        );
        let trial = InstanceMode {
            game_mode_index: 48,
            ..trial
        };
        let mut arena = ArenaPlayer::default();
        refresh(&mut arena.record, clock(), NOW_NS);
        // The first state: the three refresh times only (retail newchar).
        let first = arena.change(None).expect("first");
        assert!(first.in_arena.is_none() && first.queued.is_none());
        assert!(first.next_base_refresh_ns.is_some());
        assert!(arena.change(None).is_none(), "nothing moved");
        // Activated: queued with the trial's state 3, time and index.
        arena.reservation = Some(Reservation {
            instance: Uuid::from_u128(7),
            sim: SimSlot {
                id: nw_bus::BusId::try_from("inst-1".to_owned()).expect("id"),
                generation: 1,
            },
            phase: 9,
            crc: trial.crc,
            activated_ns: NOW_NS,
            mutation_difficulty: None,
            arena: None,
        });
        arena.touched = true;
        let queued = arena.change(Some(&trial)).expect("queued");
        assert_eq!(queued.queued, Some(true));
        assert_eq!(queued.in_arena, Some(false));
        assert_eq!(
            queued.single_player_state,
            Some(nw_messages::arena::SINGLE_PLAYER_ACTIVATED)
        );
        assert_eq!(queued.game_mode_index, Some(48));
        assert_eq!(queued.single_player_time_ns, Some(NOW_NS));
        // Inside: in arena, not queued, state 4.
        arena.record.stay = Some(InstanceStay {
            instance: Uuid::from_u128(7),
            game_mode: trial.id.clone(),
            phase: 9,
            return_level: "newworld_vitaeeterna".to_owned(),
            return_layer: 1,
            return_position: StoredPoint::default(),
            activated_ns: NOW_NS,
            mutation_difficulty: None,
            seat: None,
        });
        arena.record.dungeon_cooldown_since_2000_ns = 5;
        let inside = arena.change(Some(&trial)).expect("inside");
        assert_eq!((inside.in_arena, inside.queued), (Some(true), Some(false)));
        assert_eq!(
            inside.single_player_state,
            Some(nw_messages::arena::SINGLE_PLAYER_ENTERED)
        );
        assert_eq!(inside.dungeon_cooldown_since_2000_ns, Some(5));
        // Back in the open world: not in arena, the trial ends with state 0 and no index, the
        // cooldown is cleared.
        arena.record.stay = None;
        arena.reservation = None;
        arena.record.dungeon_cooldown_since_2000_ns = 0;
        let out = arena.change(None).expect("out");
        assert_eq!(out.in_arena, Some(false));
        assert_eq!(out.single_player_state, Some(SINGLE_PLAYER_ENDED));
        assert_eq!(out.game_mode_index, Some(NO_INDEX));
        assert_eq!(out.dungeon_cooldown_since_2000_ns, Some(0));
    }

    /// A mutated entry sets the last mutated instance and its counter, not the last instance
    /// (retail `arvaysa_empyrean_m1_first_time` 15.192 s); a normal entry sets the last instance.
    #[test]
    fn a_mutated_entry_sets_the_last_mutated_instance_alone() {
        use crate::world::tests::{join, world_with_spawns};

        let entered = |difficulty: Option<u8>| {
            let mut world = world_with_spawns(Vec::new());
            world.content = content();
            join(&mut world, PLAYER, ENTRY_X);
            let entity = world.player_by_number(PLAYER).expect("player");
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .arena
                .reservation = Some(Reservation {
                instance: Uuid::from_u128(7),
                sim: crate::world::tests::slot("inst-1"),
                phase: PHASE,
                crc: trial().crc,
                activated_ns: NOW_NS,
                mutation_difficulty: difficulty,
                arena: None,
            });
            world.teleport_in(entity, crate::world::tests::NOW);
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .arena
                .record
                .clone()
        };
        let mutated = entered(Some(1));
        assert_eq!(mutated.last_dungeon, None);
        assert_eq!(
            (mutated.last_mutated_dungeon, mutated.mutated_entered),
            (Some(*Uuid::from_u128(7).as_bytes()), 1)
        );
        let normal = entered(None);
        assert_eq!(normal.last_dungeon, Some(*Uuid::from_u128(7).as_bytes()));
        assert_eq!((normal.last_mutated_dungeon, normal.mutated_entered), (None, 0));
    }

    #[test]
    fn refusals_answer_with_the_closest_response() {
        assert_eq!(
            response_of(InstanceRefusal::NotEnoughMembers),
            ActivateResponse::NotEnoughMembers
        );
        assert_eq!(
            response_of(InstanceRefusal::GroupInOtherInstance),
            ActivateResponse::GroupAlreadyInDungeon
        );
        assert_eq!(
            response_of(InstanceRefusal::NoInstanceSim),
            ActivateResponse::EntranceBusy
        );
    }

    /// The solo trial of the end-to-end test: one player, its level and teleport spot.
    pub(in crate::world) fn trial() -> InstanceMode {
        InstanceMode {
            capacity: 1,
            min_group: 0,
            counter: EntryCounter::Uncounted,
            game_mode_index: TRIAL_INDEX,
            ..mode(
                "TrialSeason04Q06",
                "NW_Trial_Season_04_DeviceRoom",
                InstanceKind::SoloTrial,
            )
        }
    }

    /// The captured index of the trial.
    const TRIAL_INDEX: u8 = 48;
    /// The test instance's phase.
    const PHASE: u64 = 0x8b2c_bbb8_6aa9_8fd9;
    /// Where the player stands in the open world.
    const ENTRY_X: f32 = 100.0;

    fn content() -> std::sync::Arc<crate::player_content::PlayerContent> {
        std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([trial()]),
            ..crate::player_content::PlayerContent::default()
        })
    }

    fn arena_messages(world: &mut SimWorld, now: u64) -> Vec<ServerMessage> {
        let out = crate::world::tests::tick(world, now);
        crate::world::tests::messages_to(&out.messages, PLAYER)
    }

    const PLAYER: u64 = 41;

    #[test]
    fn a_player_goes_into_a_solo_trial_and_back_by_the_handoff_path() {
        trial_round_trip(|inside, who, header| {
            inside.arena_call(
                who,
                ArenaClientMsg::ForfeitArena { header, flag: 0 },
                crate::world::tests::NOW,
            );
        });
    }

    /// Undying (T012): a game master's request needs no group; a player's keeps the mode's.
    #[test]
    fn a_game_master_asks_for_a_group_expedition_alone() {
        use crate::world::tests::{NOW, connection, join, world_with_spawns};

        const GM: u64 = PLAYER + 1;
        let expedition = mode("DungeonAmrine", "NW_Dungeon_Amrine", InstanceKind::Expedition);
        let mut world = world_with_spawns(Vec::new());
        world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([expedition.clone()]),
            ..crate::player_content::PlayerContent::default()
        });
        join(&mut world, PLAYER, ENTRY_X);
        join(&mut world, GM, ENTRY_X);
        let gm = world.player_by_number(GM).expect("gm");
        world.world.get_mut::<Player>(gm).expect("gm").game_master = true;
        let mut min_group = |number: u64| {
            let header = SimWorld::arena_header(number);
            let who = connection(number);
            world.arena_call(
                &who,
                ArenaClientMsg::RequestRemoteInteract {
                    header,
                    game_mode: expedition.crc,
                },
                NOW,
            );
            world.arena_call(
                &who,
                ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
                NOW,
            );
            let requests = world.take_instance_requests();
            assert_eq!(requests.len(), 1);
            requests[0].1.min_group
        };
        assert_eq!(min_group(PLAYER), expedition.min_group);
        assert_eq!(min_group(GM), 0);
    }

    /// Undying: with `small_group_entry` every player asks for no minimum group.
    #[test]
    fn small_group_entry_lets_a_player_ask_alone() {
        use crate::world::tests::{NOW, connection, join, world_with_spawns};

        let expedition = mode("DungeonAmrine", "NW_Dungeon_Amrine", InstanceKind::Expedition);
        let mut world = world_with_spawns(Vec::new());
        world.settings.small_group_entry = true;
        world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([expedition.clone()]),
            ..crate::player_content::PlayerContent::default()
        });
        join(&mut world, PLAYER, ENTRY_X);
        let header = SimWorld::arena_header(PLAYER);
        let who = connection(PLAYER);
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteInteract {
                header,
                game_mode: expedition.crc,
            },
            NOW,
        );
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
            NOW,
        );
        let requests = world.take_instance_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1.min_group, 0);
        assert_eq!(requests[0].1.capacity, expedition.capacity);
    }

    /// Undying (`small_group_entry`): a granted expedition takes the player and its member on
    /// this sim in with no 946 (live 2026-12-07: the real client never sent one alone); off,
    /// both wait for their 946 as before.
    #[test]
    fn a_granted_expedition_takes_the_group_in_at_once() {
        use crate::world::tests::{NOW, connection, join, world_with_spawns};

        const MEMBER: u64 = PLAYER + 1;
        for at_once in [true, false] {
            let expedition =
                mode("DungeonAmrine", "NW_Dungeon_Amrine", InstanceKind::Expedition);
            let mut world = world_with_spawns(Vec::new());
            world.settings.small_group_entry = at_once;
            world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
                instances: InstanceCatalog::build([expedition.clone()]),
                ..crate::player_content::PlayerContent::default()
            });
            join(&mut world, PLAYER, ENTRY_X);
            join(&mut world, MEMBER, ENTRY_X);
            let header = SimWorld::arena_header(PLAYER);
            let who = connection(PLAYER);
            world.arena_call(
                &who,
                ArenaClientMsg::RequestRemoteInteract {
                    header,
                    game_mode: expedition.crc,
                },
                NOW,
            );
            world.arena_call(
                &who,
                ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
                NOW,
            );
            assert_eq!(world.take_instance_requests().len(), 1);
            let character_of = |world: &mut SimWorld, number| {
                let entity = world.player_by_number(number).expect("player");
                world.world.get::<Player>(entity).expect("player").character
            };
            let members = vec![character_of(&mut world, PLAYER), character_of(&mut world, MEMBER)];
            world.instance_reply(
                &who,
                Ok(InstanceReply::Granted {
                    instance: Uuid::from_u128(7),
                    sim: crate::world::tests::slot("inst-1"),
                    phase: PHASE,
                    members,
                    opened: true,
                }),
            );
            for number in [PLAYER, MEMBER] {
                let entity = world.player_by_number(number).expect("player");
                let arena = &world.world.get::<Player>(entity).expect("player").arena;
                assert_eq!(arena.transfer.is_some(), at_once, "player {number}");
                assert!(arena.reservation.is_some(), "player {number} holds its place");
            }
        }
    }

    /// Undying: a mutated lobby (`gameModeDifficulty` 2) asks for its difficulty as a 5037 with
    /// that byte does: with no mutation this week the player gets the refusal, and no instance.
    #[test]
    fn a_mutated_group_finder_start_asks_for_its_difficulty() {
        use crate::world::tests::{NOW, join, world_with_spawns};

        let expedition = mode("DungeonAmrine", "NW_Dungeon_Amrine", InstanceKind::Expedition);
        let mut world = world_with_spawns(Vec::new());
        world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([expedition.clone()]),
            ..crate::player_content::PlayerContent::default()
        });
        join(&mut world, PLAYER, ENTRY_X);
        let entity = world.player_by_number(PLAYER).expect("player");
        let character = world.world.get::<Player>(entity).expect("player").character;
        world.group_finder_started(&[GroupFinderStart {
            character,
            game_mode_crc: expedition.crc,
            mutator_crc: 2,
        }]);
        assert_eq!(
            world.world.get::<Player>(entity).expect("player").arena.difficulty,
            Some(2)
        );
        assert!(world.take_instance_requests().is_empty());
        let sent = arena_messages(&mut world, NOW);
        assert!(sent.contains(&ServerMessage::Arena(ArenaServerMsg::ActivateResult {
            header: SimWorld::arena_header(PLAYER),
            response: ActivateResponse::ScheduledNotAvailable,
        })));
    }

    /// Undying (T042), retail post 1566049684898713680 (Starstone 1.683 s, Dynasty 2.824 s,
    /// Tempest 4.055 s, Ennead 3.035 s, Empyrean 10.213 s, Glacial 1.659 s): a Group Finder
    /// start queues the member with no call of its own and no 6776; its 946 then enters.
    #[test]
    fn a_group_finder_start_queues_the_member_for_the_lobby_mode() {
        use crate::world::tests::{NOW, connection, join, world_with_spawns};

        let expedition = mode("DungeonAmrine", "NW_Dungeon_Amrine", InstanceKind::Expedition);
        let mut world = world_with_spawns(Vec::new());
        world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([expedition.clone()]),
            ..crate::player_content::PlayerContent::default()
        });
        join(&mut world, PLAYER, ENTRY_X);
        join(&mut world, PLAYER + 1, ENTRY_X);
        let entity = world.player_by_number(PLAYER).expect("player");
        let character = world.world.get::<Player>(entity).expect("player").character;
        let other = world.player_by_number(PLAYER + 1).expect("member");
        let other = world.world.get::<Player>(other).expect("member").character;
        // A number that is no difficulty starts nothing.
        world.group_finder_started(&[GroupFinderStart {
            character,
            game_mode_crc: expedition.crc,
            mutator_crc: 0x1_0000,
        }]);
        assert!(world.take_instance_requests().is_empty());
        world.group_finder_started(&[GroupFinderStart {
            character,
            game_mode_crc: expedition.crc,
            mutator_crc: 0,
        }]);
        let requests = world.take_instance_requests();
        assert_eq!(requests.len(), 1, "no 5039 or 5037 of the member");
        assert_eq!(requests[0].1.game_mode, expedition.id);
        let header = SimWorld::arena_header(PLAYER);
        let participant = super::super::queue::participant_header(PLAYER);
        let sent = arena_messages(&mut world, NOW);
        assert!(sent.contains(&ServerMessage::GameMode(
            nw_messages::GameModeServerMsg::QueueGroupRemoved {
                header: participant
            }
        )));
        assert!(sent.contains(&ServerMessage::LeftGameModeQueue(
            nw_messages::LeftGameModeQueueMsg::of(participant, nw_messages::facet::NO_GAME_MODE)
        )));
        let who = connection(PLAYER);
        world.instance_reply(
            &who,
            Ok(InstanceReply::Granted {
                instance: Uuid::from_u128(7),
                sim: crate::world::tests::slot("inst-1"),
                phase: 9,
                members: vec![character, other],
                opened: true,
            }),
        );
        let sent = arena_messages(&mut world, NOW);
        assert!(
            !sent.iter().any(|m| matches!(
                m,
                ServerMessage::Arena(ArenaServerMsg::ActivateResult { .. })
            )),
            "no 6776 for a Group Finder member"
        );
        let member = world.player_by_number(PLAYER + 1).expect("member");
        let player = world.world.get::<Player>(entity).expect("player");
        assert!(player.arena.reservation.is_some(), "queued: its 946 enters");
        assert!(!player.arena.group_finder_start);
        let queued = &world.world.get::<Player>(member).expect("member").arena;
        assert_eq!(
            queued.reservation, player.arena.reservation,
            "the other member is queued for the opened instance"
        );
        // The member's own 5037 with its 946 asks for nothing more.
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
            NOW,
        );
        assert!(world.take_instance_requests().is_empty());
    }

    #[test]
    fn expedition_short_names() {
        assert_eq!(short_name("DungeonAmrine"), "amrine");
        assert_eq!(short_name("DungeonShatterMtn00"), "tempest");
        assert_eq!(short_name("dungeongreatcleave00"), "glacial");
        assert_eq!(short_name("Dungeon"), "dungeon");
    }

    /// The chat line `line` of player `number`.
    fn say(world: &mut SimWorld, number: u64, line: &str) -> Option<crate::world::gm_chat::GmChat> {
        use crate::world::tests::{NOW, connection};
        use nw_messages::social::chat::SEND_CHAT_MESSAGE_TYPE_INDEX;
        use nw_messages::social::{ChatCall, ChatChannel};
        let body = ChatCall::Send {
            channel: ChatChannel::Area.wire(),
            body: line.to_owned(),
            recipient_name: String::new(),
            links: Vec::new(),
        }
        .encode(FacetHeader {
            target: 0,
            entity: 0,
        })
        .expect("line");
        world.gm_chat(&connection(number), SEND_CHAT_MESSAGE_TYPE_INDEX, &body, NOW)
    }

    /// The chat answers of player `number`.
    fn said(world: &mut SimWorld, number: u64) -> Vec<String> {
        crate::world::gm_chat::tests::answers(world, number)
            .into_iter()
            .map(|line| line.body)
            .collect()
    }

    /// Undying: `!expedition` lists the names, asks the director with no minimum group, moves
    /// the GM and its group members on this sim in at once on the grant, answers a refusal in
    /// chat, and `leave` drops a reservation. A player's line is chat.
    #[test]
    fn the_expedition_command_takes_a_game_master_and_its_group_in() {
        use crate::world::gm_chat::GmChat;
        use crate::world::tests::{NOW, connection, join, world_with_spawns};

        const GM: u64 = PLAYER + 1;
        const MEMBER: u64 = PLAYER + 2;
        let expedition = mode("DungeonAmrine", "NW_Dungeon_Amrine", InstanceKind::Expedition);
        let mut world = world_with_spawns(Vec::new());
        world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([expedition.clone()]),
            ..crate::player_content::PlayerContent::default()
        });
        for number in [PLAYER, GM, MEMBER] {
            join(&mut world, number, ENTRY_X);
        }
        let gm = world.player_by_number(GM).expect("gm");
        world.world.get_mut::<Player>(gm).expect("gm").game_master = true;
        let member = world.player_by_number(MEMBER).expect("member");
        let character = |world: &SimWorld, entity: Entity| {
            world.world.get::<Player>(entity).expect("player").character
        };
        let (gm_character, member_character) = (character(&world, gm), character(&world, member));
        let _ = said(&mut world, GM);
        // A player without the rank: chat, no request.
        assert_eq!(say(&mut world, PLAYER, "!expedition amrine"), None);
        assert!(world.take_instance_requests().is_empty());
        // The names.
        assert_eq!(say(&mut world, GM, "!expedition"), Some(GmChat::Answered));
        assert_eq!(said(&mut world, GM), vec!["amrine (DungeonAmrine)".to_owned()]);
        assert_eq!(say(&mut world, GM, "!expedition nothing"), Some(GmChat::Answered));
        assert_eq!(said(&mut world, GM), vec![GM_EXPEDITION_UNKNOWN.to_owned()]);
        // A refusal for want of a sim is answered in chat.
        assert_eq!(say(&mut world, GM, "!expedition amrine"), Some(GmChat::Answered));
        let requests = world.take_instance_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            (requests[0].1.game_mode.as_str(), requests[0].1.min_group),
            ("DungeonAmrine", 0)
        );
        let _ = said(&mut world, GM);
        world.instance_reply(
            &connection(GM),
            Ok(InstanceReply::Refused {
                reason: InstanceRefusal::NoInstanceSim,
            }),
        );
        assert!(said(&mut world, GM).contains(&GM_EXPEDITION_NO_SIM.to_owned()));
        // The grant takes the GM and the member on this sim in, with no 946.
        assert_eq!(
            say(&mut world, GM, "!expedition DungeonAmrine"),
            Some(GmChat::Answered)
        );
        assert_eq!(world.take_instance_requests().len(), 1);
        world.instance_reply(
            &connection(GM),
            Ok(InstanceReply::Granted {
                instance: Uuid::from_u128(7),
                sim: crate::world::tests::slot("dng-1"),
                phase: 9,
                members: vec![gm_character, member_character],
                opened: true,
            }),
        );
        let target = |world: &SimWorld, entity: Entity| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .arena
                .transfer
                .as_ref()
                .and_then(|transfer| transfer.target.clone())
        };
        let dungeon_sim = Some(crate::world::tests::slot("dng-1"));
        assert_eq!(target(&world, gm), dungeon_sim);
        assert_eq!(target(&world, member), dungeon_sim);
        assert!(said(&mut world, GM).contains(&GM_EXPEDITION_ENTERING.to_owned()));
        assert_eq!(say(&mut world, GM, "!expedition amrine"), Some(GmChat::Answered));
        assert_eq!(said(&mut world, GM), vec![GM_EXPEDITION_QUEUED.to_owned()]);
        // `leave` drops a reservation of a player who is not in yet.
        let header = SimWorld::arena_header(PLAYER);
        let who = connection(PLAYER);
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteInteract {
                header,
                game_mode: expedition.crc,
            },
            NOW,
        );
        world.arena_call(&who, ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 }, NOW);
        let player = world.player_by_number(PLAYER).expect("player");
        let player_character = character(&world, player);
        world.instance_reply(
            &who,
            Ok(InstanceReply::Granted {
                instance: Uuid::from_u128(8),
                sim: crate::world::tests::slot("dng-2"),
                phase: 10,
                members: vec![player_character],
                opened: true,
            }),
        );
        world.world.get_mut::<Player>(player).expect("player").game_master = true;
        let _ = said(&mut world, PLAYER);
        assert_eq!(say(&mut world, PLAYER, "!expedition leave"), Some(GmChat::Answered));
        assert_eq!(said(&mut world, PLAYER), vec![GM_EXPEDITION_DEQUEUED.to_owned()]);
        assert!(world.world.get::<Player>(player).expect("player").arena.reservation.is_none());
        assert_eq!(say(&mut world, PLAYER, "!expedition leave"), Some(GmChat::Answered));
        assert_eq!(said(&mut world, PLAYER), vec![GM_EXPEDITION_NOT_IN.to_owned()]);
    }

    /// Undying (T329): an entry asked for inside an instance gets a refusal, not silence.
    #[test]
    fn an_entry_from_inside_an_instance_is_refused() {
        use crate::world::tests::{NOW, connection, join, world_with_spawns};

        let expedition = mode("DungeonAmrine", "NW_Dungeon_Amrine", InstanceKind::Expedition);
        let mut world = world_with_spawns(Vec::new());
        world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([expedition.clone()]),
            ..crate::player_content::PlayerContent::default()
        });
        join(&mut world, PLAYER, ENTRY_X);
        world.instance_sim = true;
        let header = SimWorld::arena_header(PLAYER);
        let who = connection(PLAYER);
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteInteract {
                header,
                game_mode: expedition.crc,
            },
            NOW,
        );
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
            NOW,
        );
        assert!(world.take_instance_requests().is_empty());
        assert!(
            arena_messages(&mut world, NOW).contains(&ServerMessage::Arena(
                ArenaServerMsg::ActivateResult {
                    header,
                    response: ActivateResponse::GroupAlreadyInDungeon,
                }
            ))
        );
    }

    /// Retail `M1-TEMPEST-HEART` and `CATACOMBS2`: a 3309 leaves the instance as a 926 does (the
    /// loading screen, then the open world level).
    #[test]
    fn a_game_mode_leave_takes_the_player_out_of_its_instance() {
        trial_round_trip(|inside, who, header| {
            inside.game_mode_call(
                who,
                nw_messages::GameModeClientMsg::LeaveGameMode {
                    header,
                    first: [1; nw_messages::RAW_ID_LEN],
                    second: [2; nw_messages::RAW_ID_LEN],
                },
            );
        });
    }

    /// A player goes into a solo trial and back by the handoff path; `exit` makes it leave the
    /// instance.
    fn trial_round_trip(exit: impl Fn(&mut SimWorld, &ConnectionRef, FacetHeader)) {
        trial_round_trip_on(1, exit);
    }

    /// Undying (T060): a player of layer 2 goes into a solo trial and back to layer 2; with layer
    /// 2 gone, back to layer 1.
    #[test]
    fn an_instance_exit_goes_back_to_the_layer_of_the_entry() {
        trial_round_trip_on(2, |inside, who, _| {
            let entity = inside.by_connection[who];
            inside.exit_instance(entity);
        });
    }

    /// [`trial_round_trip`] from an open-world sim of layer `layer`.
    fn trial_round_trip_on(layer: u16, exit: impl Fn(&mut SimWorld, &ConnectionRef, FacetHeader)) {
        use crate::world::tests::{
            NOW, SERVER_TIME, connection, join, slot, table, world_with_spawns,
        };

        let header = SimWorld::arena_header(PLAYER);
        let mode = trial();
        // The open world.
        let mut open = world_with_spawns(Vec::new());
        open.content = content();
        open.settings.layer = layer;
        join(&mut open, PLAYER, ENTRY_X);
        let who = connection(PLAYER);
        open.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteInteract {
                header,
                game_mode: mode.crc,
            },
            NOW,
        );
        assert!(
            arena_messages(&mut open, NOW).contains(&ServerMessage::Arena(
                ArenaServerMsg::RemoteInteractResult {
                    header,
                    game_mode: mode.crc,
                    allowed: true,
                }
            ))
        );
        open.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
            NOW,
        );
        let requests = open.take_instance_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1.game_mode, mode.id);
        assert_eq!(requests[0].1.capacity, 1);
        let instance = Uuid::from_u128(7);
        let entity = open.player_by_number(PLAYER).expect("player");
        let character = open.world.get::<Player>(entity).expect("player").character;
        open.instance_reply(
            &who,
            Ok(InstanceReply::Granted {
                instance,
                sim: crate::world::tests::slot("inst-1"),
                phase: PHASE,
                members: vec![character],
                opened: true,
            }),
        );
        assert!(
            arena_messages(&mut open, NOW).contains(&ServerMessage::Arena(
                ArenaServerMsg::ActivateResult {
                    header,
                    response: ActivateResponse::Success,
                }
            ))
        );
        // The 946: the loading screen, then the empty phasing, then the handoff.
        open.arena_call(&who, ArenaClientMsg::TeleportIntoDungeon { header }, NOW);
        let first = crate::world::tests::tick(&mut open, NOW + 1);
        assert!(first.handoffs.is_empty(), "the empty phasing goes first");
        let later = crate::world::tests::tick(&mut open, NOW + 1 + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(later.handoffs.len(), 1);
        let start = later.handoffs[0].clone();
        assert_eq!(start.target, crate::world::tests::slot("inst-1"));
        assert!(start.offer.enter_level);
        assert_eq!(
            start.offer.position,
            Point {
                x: 1.0,
                y: 2.0,
                z: 3.0
            }
        );
        let stay = start.offer.progression.arena.stay.clone().expect("stay");
        assert_eq!((stay.instance, stay.phase), (instance, PHASE));
        assert_eq!(stay.return_position.point().x, ENTRY_X);
        assert_eq!(stay.return_layer, layer);
        assert_ne!(
            start
                .offer
                .progression
                .arena
                .solo_trial_cooldown_since_2000_ns,
            0
        );
        assert_eq!(
            open.handoff_done(&who, true, NOW + 2 + PHASING_BEFORE_HANDOFF_MS),
            super::super::HandoffEnd::Moved
        );
        // Undying: every mode closes after the entry; the run and the way back stay whole.
        let all_closed = crate::config::ClosedModes::of(&crate::config::ClosedMode::ALL);
        open.settings.closed_modes = all_closed;
        // The instance sim.
        let map = &mode.map;
        let mut settings = crate::world::tests::settings(MANY_PLAYERS, MANY_PLAYERS as u32);
        settings.instance_role = true;
        settings.closed_modes = all_closed;
        settings.level =
            LevelSpec::instance(&map.folder, &map.map_name, &map.coatlicue_path, map.frame);
        let mut inside = SimWorld::new(
            settings,
            crate::login::WorldIds::random(0).expect("ids"),
            std::sync::Arc::new(nw_sim_core::test_support::NoGround),
            crate::world::tests::slot("inst-1"),
            crate::combat::tests::test_combat(),
            content(),
        );
        assert_eq!(
            inside.open_instance(instance, &mode.id, PHASE, vec![character], None, NOW),
            InstanceOpened::Opened
        );
        let level_change = inside
            .take(&start.offer, NOW, SERVER_TIME)
            .expect("take")
            .expect("level change");
        let level_info = level_change
            .envelopes
            .iter()
            .map(|bytes| nw_reflect::Envelope::decode(bytes).expect("envelope"))
            .find(|envelope| {
                envelope.type_index() == Some(nw_messages::LEVEL_INFO_CHANGED_MSG_TYPE_INDEX)
            })
            .expect("level info");
        let body = &level_info.body;
        assert_eq!(&body[1..1 + map.map_name.len()], map.map_name.as_bytes());
        assert!(
            body.windows(8).any(|window| window == PHASE.to_be_bytes()),
            "the instance phase"
        );
        let beat = inside.instance_beat(NOW).expect("instance role");
        let running = beat.running.expect("running");
        assert_eq!((running.instance, running.players), (instance, 1));
        // The exit: back to the open-world sim of the return spot, in the layer of the entry. An
        // instance sim keeps every layer's table; each names every sim.
        let mut first = table(&["sim-a"]);
        first.sims.push(slot("l2-sim-a"));
        let mut second = table(&["l2-sim-a"]);
        second.layer = 2;
        second.sims.push(slot("sim-a"));
        let back_to = if layer == 1 { "sim-a" } else { "l2-sim-a" };
        inside.set_table(&first).expect("table");
        inside.set_table(&second).expect("other layer");
        if layer == 2 {
            // Layer 2 went away and came back: its table goes with its sims and comes again.
            inside
                .set_table(&table(&["sim-a"]))
                .expect("own layer alone");
            assert!(inside.other_tables.is_empty());
            assert_eq!(inside.table_of_layer(2).map(|own| own.layer), Some(1));
            inside.set_table(&first).expect("table");
            inside.set_table(&second).expect("other layer");
        }
        exit(&mut inside, &who, header);
        // After the taker's retry wait of the handoff that brought the player in.
        let exit_ms = NOW + AFTER_RETRY_MS;
        assert!(
            crate::world::tests::tick(&mut inside, exit_ms)
                .handoffs
                .is_empty()
        );
        let back = crate::world::tests::tick(&mut inside, exit_ms + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(back.handoffs.len(), 1);
        let home = back.handoffs[0].clone();
        assert_eq!(home.target, slot(back_to));
        assert_eq!(home.offer.position.x, ENTRY_X);
        // The open world takes it back with its grid cell and no stay.
        let returned = open
            .take(&home.offer, exit_ms + AFTER_RETRY_MS, SERVER_TIME)
            .expect("take back")
            .expect("level change");
        let level_info = returned
            .envelopes
            .iter()
            .map(|bytes| nw_reflect::Envelope::decode(bytes).expect("envelope"))
            .find_map(|envelope| match ServerMessage::from_envelope(&envelope) {
                Some(Ok(ServerMessage::LevelInfoChanged(level_info))) => Some(level_info),
                _ => None,
            })
            .expect("open world level info");
        assert_eq!(level_info.phasing.len(), 1);
        let entity = open.player_by_number(PLAYER).expect("player");
        let player = open.world.get::<Player>(entity).expect("player");
        assert!(player.arena.carried().stay.is_none());
    }

    /// Players a test sim takes.
    const MANY_PLAYERS: usize = 10;
    /// Past the retry wait of a taken handoff in the test settings.
    const AFTER_RETRY_MS: u64 = 60_000;

    /// Undying (T405): a run that a player came to, empty since `since_ms`.
    fn left_run(since_ms: Option<u64>) -> InstanceRun {
        InstanceRun {
            instance: Uuid::from_u128(405),
            game_mode: "DungeonShatteredObelisk".to_owned(),
            phase: 1,
            members: Vec::new(),
            ends_at_ms: None,
            opened_ms: 0,
            empty_since_ms: since_ms,
            visited: true,
            closing: false,
            asleep: false,
            mutation: None,
            war: None,
            catacomb: None,
            expedition: None,
        }
    }

    /// Undying (T405): an instance sleeps once a player came and it stayed empty its wait.
    #[test]
    fn an_empty_instance_sleeps_after_its_wait_and_never_before_a_visit() {
        const AFTER_MS: u64 = 30_000;
        let mut run = left_run(Some(10_000));
        assert!(!sleeps(&run, 0, AFTER_MS, 39_999));
        assert!(sleeps(&run, 0, AFTER_MS, 40_000));
        // A player is back, or sleep is off.
        assert!(!sleeps(&run, 1, AFTER_MS, 40_000));
        assert!(!sleeps(&run, 0, 0, 40_000));
        // No player came yet: the group is still on its way.
        run.visited = false;
        assert!(!sleeps(&run, 0, AFTER_MS, 100_000));
    }

    /// Undying (T405): a sleeping instance's tick runs nothing; a player's arrival (which
    /// clears the empty time) wakes it.
    #[test]
    fn a_sleeping_instance_ticks_nothing_and_wakes_when_it_is_not_empty() {
        let mut settings = crate::world::tests::settings(MANY_PLAYERS, MANY_PLAYERS as u32);
        settings.instance_role = true;
        settings.instance_sleep_after_ms = 1_000;
        let mut inside = SimWorld::new(
            settings,
            crate::login::WorldIds::random(0).expect("ids"),
            std::sync::Arc::new(nw_sim_core::test_support::NoGround),
            crate::world::tests::slot("inst-1"),
            crate::combat::tests::test_combat(),
            content(),
        );
        const NOW: u64 = 100_000;
        inside.instance_run = Some(left_run(Some(NOW)));
        let awake = crate::world::tests::tick(&mut inside, NOW + 999);
        assert!(!inside.instance_run.as_ref().expect("run").asleep);
        assert!(awake.parts.gameplay > 0.0);
        let asleep = crate::world::tests::tick(&mut inside, NOW + 1_000);
        assert!(inside.instance_run.as_ref().expect("run").asleep);
        assert_eq!(asleep.parts, super::super::TickParts::default());
        if let Some(run) = inside.instance_run.as_mut() {
            run.empty_since_ms = None;
        }
        let woken = crate::world::tests::tick(&mut inside, NOW + 2_000);
        assert!(!inside.instance_run.as_ref().expect("run").asleep);
        assert!(woken.parts.gameplay > 0.0);
    }
}
