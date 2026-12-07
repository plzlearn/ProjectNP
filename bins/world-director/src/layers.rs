// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T060): layers, several copies of the open world under one world id (build plan
//! `~/undying/reports/layers/build-plan-1203.md`), with no I/O.
//!
//! Each layer's open-map sims share its cells as the one set of sims did before
//! ([`Assignment`]); every table names every live sim, the other layers' without cells, so a
//! gateway never takes another layer's sims for gone. A join goes to a layer first, then to the
//! owner of its cell in that layer:
//!
//! 0. (Undying, world list layers) the layer of the world list row the player logged in
//!    through, under the soft cap;
//! 1. the layer of most of its online group members (the leader's on a tie), under the hard cap;
//! 2. (slice 4) the layer of most of its online friends and company members, under the hard
//!    cap;
//! 3. its last layer, under the soft cap;
//! 4. the least full layer at its spot under the soft cap (Undying, gateway per box: a layer on
//!    the machine of the join's gateway first), then under the hard cap;
//! 5. else the least full (the sim's own `max_players` refuses, as with one layer).
//!
//! Caps are per area sim: the hard cap is the sim's `max_players`, the soft cap `[layers]
//! soft_cap`. With one layer every join goes to it, as before layers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use nw_bus::{CellTable, LayerList, LayerMove, LayerMoveReply, LayerRow, SimSlot};
use nw_login::layer_counts::LayerCount;
use nw_sim_core::{CellGrid, Position};
use uuid::Uuid;

use crate::sims::{AreaMap, Assignment, SimRegistry};

/// The default time a character's last layer is kept: a relog within it returns there.
pub const DEFAULT_LAST_LAYER_TTL_MS: u64 = 15 * 60 * 1000;
/// The default longest wait for the social service's group answer at a join.
pub const DEFAULT_GROUP_TIMEOUT_MS: u64 = 300;
/// The default time between two layer switches of a player (D7): a node cannot be farmed by
/// hopping layers.
pub const DEFAULT_SWITCH_COOLDOWN_MS: u64 = 10 * 60 * 1000;
/// Undying (layer pick): the default time between two layers a player picks by hand.
pub const DEFAULT_PICK_COOLDOWN_MS: u64 = 60 * 1000;
/// Undying (T060, slice 6): the default time a draining layer takes new players no more before
/// its sims move the rest out (build plan 2.8: 30 min).
pub const DEFAULT_DRAIN_GRACE_MS: u64 = 30 * 60 * 1000;

/// The `[layers]` settings of the director.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerSettings {
    /// Players of one area sim above which a new player goes to another layer; `None`: only the
    /// sims' own `max_players`.
    pub soft_cap: Option<u32>,
    /// How long a character's last layer is kept.
    pub last_layer_ttl: Duration,
    /// Longest wait for the group answer.
    pub group_timeout: Duration,
    /// The shortest time between two layer switches of a player (game masters have none).
    pub switch_cooldown: Duration,
    /// Undying (layer pick): the shortest time between two layers a player picks by hand.
    pub pick_cooldown: Duration,
    /// Undying (T060, slice 6): how long a draining layer waits before its players move out.
    pub drain_grace: Duration,
    /// Undying (T060, slice 6): the layers that take no new player (a game master's `!shard
    /// drain`); a join goes there only when no other layer has an owner of its spot.
    pub draining: BTreeSet<u16>,
}

impl Default for LayerSettings {
    fn default() -> Self {
        Self {
            soft_cap: None,
            last_layer_ttl: Duration::from_millis(DEFAULT_LAST_LAYER_TTL_MS),
            group_timeout: Duration::from_millis(DEFAULT_GROUP_TIMEOUT_MS),
            switch_cooldown: Duration::from_millis(DEFAULT_SWITCH_COOLDOWN_MS),
            pick_cooldown: Duration::from_millis(DEFAULT_PICK_COOLDOWN_MS),
            drain_grace: Duration::from_millis(DEFAULT_DRAIN_GRACE_MS),
            draining: BTreeSet::new(),
        }
    }
}

/// Undying (T060, slice 6): why a layer move is refused; its label names it in the metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveRefusal {
    /// The player is on that layer.
    Same(u16),
    /// No such layer.
    NoLayer(u16),
    /// The layer has no sim for the spot.
    NoOwner(u16),
    /// The layer's sim of the spot is full.
    Full(u16),
    /// The layer drains: no player goes there.
    Closing(u16),
    /// The switch cooldown runs: seconds left.
    Cooldown(u64),
    /// A draining layer's player finds no other layer with room.
    NoRoom,
}

impl MoveRefusal {
    /// The metric label.
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Same(_) => "same_layer",
            Self::NoLayer(_) => "no_layer",
            Self::NoOwner(_) => "no_owner",
            Self::Full(_) => "full",
            Self::Closing(_) => "draining",
            Self::Cooldown(_) => "cooldown",
            Self::NoRoom => "no_room",
        }
    }

    /// The line for the player.
    pub fn line(&self) -> String {
        match self {
            Self::Same(layer) => format!("You are on layer {layer} already."),
            Self::NoLayer(layer) => format!("There is no layer {layer}."),
            Self::NoOwner(layer) => format!("Layer {layer} has no server for this spot."),
            Self::Full(layer) => format!("Layer {layer} is full here."),
            Self::Closing(layer) => format!("Shard {layer} is closing; it takes no new players."),
            Self::Cooldown(seconds) => format!(
                "You changed shards recently. You can change shards again in {}.",
                wait_text(*seconds)
            ),
            Self::NoRoom => "No other shard has room here; you stay for now.".to_owned(),
        }
    }
}

/// A wait of `seconds` for the player: seconds under two minutes, else whole minutes.
fn wait_text(seconds: u64) -> String {
    if seconds < 120 {
        format!("{} s", seconds.max(1))
    } else {
        format!("{} min", seconds.div_ceil(60))
    }
}

/// The reply of a move's result.
pub fn reply_of(result: Result<SimSlot, MoveRefusal>) -> LayerMoveReply {
    match result {
        Ok(sim) => LayerMoveReply::Go { sim },
        Err(refusal) => LayerMoveReply::Refused {
            reason: refusal.line(),
        },
    }
}

/// One live open-map sim with its layer and load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AreaLoad {
    /// The sim.
    pub sim: SimSlot,
    /// Its layer.
    pub layer: u16,
    /// Players and admits in flight.
    pub taken: u32,
    /// Its `max_players`.
    pub max: u32,
}

/// The cell table of each layer.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerTables {
    layers: BTreeMap<u16, Assignment>,
}

impl LayerTables {
    /// The tables of the live sims of `level` in `sims`, version `version`, with the area map
    /// `maps` or else the stripe borders `borders_m` of each layer's count of sims.
    pub fn new(
        version: u64,
        grid: CellGrid,
        sims: &SimRegistry,
        level: &str,
        borders_m: &[Vec<f32>],
        maps: &[AreaMap],
    ) -> Self {
        let layers = sims
            .layers(level)
            .into_iter()
            .map(|layer| {
                let assignment = Assignment::with_cut(
                    version,
                    grid,
                    sims.layer_slots(level, layer),
                    sims.not_layer_slots(level, layer),
                    borders_m,
                    maps,
                )
                .in_layer(layer);
                (layer, assignment)
            })
            .collect();
        Self { layers }
    }

    /// The assignment of `layer`.
    pub fn get(&self, layer: u16) -> Option<&Assignment> {
        self.layers.get(&layer)
    }

    /// The layer numbers, lowest first.
    pub fn layers(&self) -> impl Iterator<Item = u16> + '_ {
        self.layers.keys().copied()
    }

    /// The layers.
    pub fn count(&self) -> usize {
        self.layers.len()
    }

    /// Whether `position` is on the map (every layer has the same grid).
    pub fn covers(&self, position: Position) -> bool {
        self.layers
            .values()
            .next()
            .is_some_and(|assignment| assignment.covers(position))
    }

    /// The table of each layer, by layer.
    pub fn tables(&self) -> Vec<CellTable> {
        self.layers.values().map(Assignment::table).collect()
    }

    /// Each layer's assignment, by layer.
    pub fn assignments(&self) -> impl Iterator<Item = &Assignment> {
        self.layers.values()
    }

    /// The owner of `position` in each layer that has one, by layer.
    /// Undying (intro1): the places left at `position` under the soft cap (or `max_players`),
    /// summed over its owners in layers that do not drain; `None` where no layer covers it.
    pub fn room_at(
        &self,
        loads: &[AreaLoad],
        settings: &LayerSettings,
        position: Position,
    ) -> Option<u32> {
        let owners = self.owners_at(position);
        if owners.is_empty() {
            return None;
        }
        let room = owners
            .iter()
            .filter(|(layer, _)| !settings.draining.contains(layer))
            .map(|(_, sim)| {
                let load = loads.iter().find(|load| load.sim == **sim);
                let max = load.map_or(u32::MAX, |load| load.max);
                let cap = settings.soft_cap.map_or(max, |soft| soft.min(max));
                cap.saturating_sub(load.map_or(0, |load| load.taken))
            })
            .fold(0_u32, u32::saturating_add);
        Some(room)
    }

    fn owners_at(&self, position: Position) -> Vec<(u16, &SimSlot)> {
        self.layers
            .iter()
            .filter_map(|(layer, assignment)| Some((*layer, assignment.owner_at(position)?)))
            .collect()
    }
}

/// What a join knows about a character's company on the layers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayerHints {
    /// The layer of each other online group member; `true` for the leader.
    pub group: Vec<(u16, bool)>,
    /// Undying (T060, slice 4): the layer of each online friend and company member.
    pub friends: Vec<u16>,
    /// The character's last layer, while it is kept.
    pub last: Option<u16>,
    /// Undying (gateway per box): the layers on the machine of the join's gateway; empty when
    /// the gateway names none.
    pub local: Vec<u16>,
    /// Undying (world list layers): the layer of the world list row the player logged in
    /// through.
    pub pick: Option<u16>,
}

/// One layer's owner of the arrival spot, with its load.
#[derive(Debug, Clone, Copy)]
struct Candidate<'a> {
    layer: u16,
    sim: &'a SimSlot,
    taken: u32,
    max: u32,
    layer_taken: u32,
}

/// The layer and sim of a join at `position` (module text); `None` when no layer has an owner
/// of the spot.
pub fn choose_layer(
    tables: &LayerTables,
    loads: &[AreaLoad],
    settings: &LayerSettings,
    hints: &LayerHints,
    position: Position,
) -> Option<(u16, SimSlot)> {
    let mut layer_taken: BTreeMap<u16, u32> = BTreeMap::new();
    for load in loads {
        let sum = layer_taken.entry(load.layer).or_default();
        *sum = sum.saturating_add(load.taken);
    }
    let candidates: Vec<Candidate> = tables
        .owners_at(position)
        .into_iter()
        .map(|(layer, sim)| {
            let load = loads.iter().find(|load| load.sim == *sim);
            Candidate {
                layer,
                sim,
                taken: load.map_or(0, |load| load.taken),
                max: load.map_or(u32::MAX, |load| load.max),
                layer_taken: layer_taken.get(&layer).copied().unwrap_or_default(),
            }
        })
        .collect();
    // Undying (T060, slice 6): a draining layer only when every layer of the spot drains.
    let open: Vec<Candidate> = candidates
        .iter()
        .filter(|candidate| !settings.draining.contains(&candidate.layer))
        .copied()
        .collect();
    let candidates = if open.is_empty() { candidates } else { open };
    let pick = |candidate: &Candidate| Some((candidate.layer, candidate.sim.clone()));
    if let [only] = candidates.as_slice() {
        return pick(only);
    }
    let under_hard = |candidate: &&Candidate| candidate.taken < candidate.max;
    let soft = |candidate: &Candidate| {
        settings
            .soft_cap
            .map_or(candidate.max, |soft| soft.min(candidate.max))
    };
    let under_soft = |candidate: &&Candidate| candidate.taken < soft(candidate);
    let of_layer = |layer: u16| candidates.iter().find(|candidate| candidate.layer == layer);
    // Undying (world list layers): the picked row's layer while it has room here.
    if let Some(candidate) = hints.pick.and_then(of_layer).filter(under_soft) {
        return pick(candidate);
    }
    if let Some(layer) = group_layer(&hints.group)
        && let Some(candidate) = of_layer(layer).filter(under_hard)
    {
        return pick(candidate);
    }
    if let Some(layer) = most_layer(&hints.friends)
        && let Some(candidate) = of_layer(layer).filter(under_hard)
    {
        return pick(candidate);
    }
    if let Some(candidate) = hints.last.and_then(of_layer).filter(under_soft) {
        return pick(candidate);
    }
    let least = |keep: &dyn Fn(&&Candidate) -> bool| {
        candidates
            .iter()
            .filter(|candidate| keep(candidate))
            .min_by_key(|candidate| (candidate.taken, candidate.layer_taken, candidate.layer))
    };
    // Undying (gateway per box): a layer on the gateway's machine first, so the player's
    // traffic stays on that machine.
    let local = |candidate: &&Candidate| hints.local.contains(&candidate.layer);
    least(&|candidate| local(candidate) && under_soft(candidate))
        .or_else(|| least(&under_soft))
        .or_else(|| least(&under_hard))
        .or_else(|| least(&|_| true))
        .and_then(pick)
}

/// Undying (T060, slice 4): the layer of most of `layers`; the lower layer on a tie.
fn most_layer(layers: &[u16]) -> Option<u16> {
    let group: Vec<(u16, bool)> = layers.iter().map(|layer| (*layer, false)).collect();
    group_layer(&group)
}

/// The layer of most group members; the leader's layer wins a tie, then the lower layer.
fn group_layer(group: &[(u16, bool)]) -> Option<u16> {
    let mut counts: BTreeMap<u16, (usize, bool)> = BTreeMap::new();
    for &(layer, leader) in group {
        let entry = counts.entry(layer).or_default();
        entry.0 += 1;
        entry.1 |= leader;
    }
    counts
        .into_iter()
        .max_by(|(first_layer, first), (second_layer, second)| {
            first.cmp(second).then(second_layer.cmp(first_layer))
        })
        .map(|(layer, _)| layer)
}

/// The answer to a game master's [`LayerMove`]: the owner of its spot in the asked layer, when
/// that sim is under its hard cap.
pub fn layer_move(tables: &LayerTables, loads: &[AreaLoad], request: &LayerMove) -> LayerMoveReply {
    reply_of(move_target(tables, loads, request))
}

/// The taker of [`layer_move`], or why there is none.
fn move_target(
    tables: &LayerTables,
    loads: &[AreaLoad],
    request: &LayerMove,
) -> Result<SimSlot, MoveRefusal> {
    if request.to == request.from {
        return Err(MoveRefusal::Same(request.to));
    }
    let assignment = tables
        .get(request.to)
        .ok_or(MoveRefusal::NoLayer(request.to))?;
    let owner = assignment
        .owner_at(Position::from(request.position))
        .ok_or(MoveRefusal::NoOwner(request.to))?;
    let full = loads
        .iter()
        .find(|load| load.sim == *owner)
        .is_some_and(|load| load.taken >= load.max);
    if full {
        return Err(MoveRefusal::Full(request.to));
    }
    Ok(owner.clone())
}

/// Undying (T060, slice 6): the taker of a draining layer's player ([`LayerMove::drain`]): the
/// least full owner of its spot under the hard cap on a layer that is neither its own nor
/// draining. No cooldown starts.
pub fn drain_move(
    tables: &LayerTables,
    loads: &[AreaLoad],
    draining: &BTreeSet<u16>,
    request: &LayerMove,
) -> Result<(u16, SimSlot), MoveRefusal> {
    let layer_taken = |layer: u16| -> u32 {
        loads
            .iter()
            .filter(|load| load.layer == layer)
            .map(|load| load.taken)
            .sum()
    };
    tables
        .owners_at(Position::from(request.position))
        .into_iter()
        .filter(|(layer, _)| *layer != request.from && !draining.contains(layer))
        .filter_map(|(layer, sim)| {
            let load = loads.iter().find(|load| load.sim == *sim);
            let (taken, max) = load.map_or((0, u32::MAX), |load| (load.taken, load.max));
            (taken < max).then_some((taken, layer_taken(layer), layer, sim))
        })
        .min_by_key(|(taken, layer_taken, layer, _)| (*taken, *layer_taken, *layer))
        .map(|(_, _, layer, sim)| (layer, sim.clone()))
        .ok_or(MoveRefusal::NoRoom)
}

/// Undying (t-09): a drain ask from a layer that does not drain is a sim's overflow ask: a
/// border handoff of the player was refused by a full sim. It goes as a drain move.
pub fn is_overflow(draining: &BTreeSet<u16>, request: &LayerMove) -> bool {
    request.drain && !draining.contains(&request.from)
}

/// The taker of any [`LayerMove`] and its layer: a drain or overflow ask by [`drain_move`]
/// (no cooldown), else by [`grant`].
pub fn answer_move(
    tables: &LayerTables,
    loads: &[AreaLoad],
    draining: &BTreeSet<u16>,
    request: &LayerMove,
    cooldowns: &mut SwitchCooldowns,
    now: Instant,
) -> Result<(u16, SimSlot), MoveRefusal> {
    if request.drain {
        return drain_move(tables, loads, draining, request);
    }
    grant(tables, loads, draining, request, cooldowns, now).map(|sim| (request.to, sim))
}

/// The answer to a [`LayerMove`] with the switch cooldown (D7): a player who switched less than
/// the cooldown ago is refused; a granted switch of a player starts its cooldown. The cooldown
/// is the character's, so a relog keeps it. Game masters have none.
pub fn grant_layer_move(
    tables: &LayerTables,
    loads: &[AreaLoad],
    request: &LayerMove,
    cooldowns: &mut SwitchCooldowns,
    now: Instant,
) -> LayerMoveReply {
    reply_of(grant(
        tables,
        loads,
        &BTreeSet::new(),
        request,
        cooldowns,
        now,
    ))
}

/// [`grant_layer_move`] with the draining layers: a player goes to none of them (Undying
/// T060, slice 6).
pub fn grant(
    tables: &LayerTables,
    loads: &[AreaLoad],
    draining: &BTreeSet<u16>,
    request: &LayerMove,
    cooldowns: &mut SwitchCooldowns,
    now: Instant,
) -> Result<SimSlot, MoveRefusal> {
    if !request.game_master
        && let Some(left) = cooldowns.left(request.character, now)
    {
        let seconds = u64::try_from(left.as_millis().div_ceil(1000)).unwrap_or(u64::MAX);
        return Err(MoveRefusal::Cooldown(seconds));
    }
    if !request.game_master && draining.contains(&request.to) {
        return Err(MoveRefusal::Closing(request.to));
    }
    let sim = move_target(tables, loads, request)?;
    if !request.game_master {
        cooldowns.note(request.character, now);
    }
    Ok(sim)
}

/// Undying (world list layers): each live layer with its players, the sum of the soft caps and
/// of the hard caps of its open-map sims, and whether it drains, lowest layer first. The world
/// list (`edge-http`, through Valkey) and the sim's `!layer` list ([`layer_list`]) both count
/// players here.
pub fn layer_counts(
    tables: &LayerTables,
    loads: &[AreaLoad],
    settings: &LayerSettings,
) -> Vec<LayerCount> {
    tables
        .layers()
        .map(|layer| {
            let (players, soft, hard) = loads
                .iter()
                .filter(|load| load.layer == layer)
                .fold((0_u32, 0_u32, 0_u32), |(players, soft, hard), load| {
                    let cap = settings.soft_cap.map_or(load.max, |cap| cap.min(load.max));
                    (
                        players.saturating_add(load.taken),
                        soft.saturating_add(cap),
                        hard.saturating_add(load.max),
                    )
                });
            LayerCount {
                layer,
                players,
                soft,
                hard,
                draining: settings.draining.contains(&layer),
            }
        })
        .collect()
}

/// Undying (layer pick): each live layer with its players ([`layer_counts`]) and its sim that
/// owns `position`, with that sim's players, hard and soft cap, lowest layer first.
pub fn layer_list(
    tables: &LayerTables,
    loads: &[AreaLoad],
    settings: &LayerSettings,
    position: Position,
) -> LayerList {
    let owners = tables.owners_at(position);
    let rows = layer_counts(tables, loads, settings)
        .into_iter()
        .map(|count| {
            let (layer, players) = (count.layer, count.players);
            let here = owners
                .iter()
                .find(|(owner_layer, _)| *owner_layer == layer)
                .map(|(_, sim)| {
                    loads
                        .iter()
                        .find(|load| load.sim == **sim)
                        .map_or((0, u32::MAX), |load| (load.taken, load.max))
                });
            let max = here.map_or(u32::MAX, |(_, max)| max);
            LayerRow {
                layer,
                players,
                here,
                soft: settings.soft_cap.map_or(max, |soft| soft.min(max)),
                draining: count.draining,
            }
        })
        .collect();
    LayerList { rows }
}

/// The layer of a join that goes to no area sim (the tutorial, an instance): the layer its exit
/// goes back to. The picked row's layer, else the group's layer, else the last layer, else the
/// layer with the fewest
/// players (the lowest on a tie); a layer that is gone is skipped.
pub fn choose_home_layer(
    tables: &LayerTables,
    loads: &[AreaLoad],
    draining: &BTreeSet<u16>,
    hints: &LayerHints,
) -> u16 {
    // Undying (T060, slice 6): a draining layer only when every layer drains.
    let all_drain = tables.layers().all(|layer| draining.contains(&layer));
    let open = |layer: &u16| all_drain || !draining.contains(layer);
    let live = |layer: &u16| tables.get(*layer).is_some() && open(layer);
    if let Some(layer) = hints.pick.filter(live) {
        return layer;
    }
    if let Some(layer) = group_layer(&hints.group).filter(live) {
        return layer;
    }
    if let Some(layer) = most_layer(&hints.friends).filter(live) {
        return layer;
    }
    if let Some(layer) = hints.last.filter(live) {
        return layer;
    }
    let mut taken: BTreeMap<u16, u32> = tables
        .layers()
        .filter(open)
        .map(|layer| (layer, 0))
        .collect();
    for load in loads {
        if let Some(sum) = taken.get_mut(&load.layer) {
            *sum = sum.saturating_add(load.taken);
        }
    }
    // Undying (gateway per box): the emptiest layer on the gateway's machine, when it has one.
    let fewest = |keep: &dyn Fn(u16) -> bool| {
        taken
            .iter()
            .filter(|(layer, _)| keep(**layer))
            .min_by_key(|(layer, taken)| (**taken, **layer))
            .map(|(layer, _)| *layer)
    };
    fewest(&|layer| hints.local.contains(&layer))
        .or_else(|| fewest(&|_| true))
        .unwrap_or(nw_bus::FIRST_LAYER)
}

/// When an entry of time to live `total` with `left` at `now` was made.
fn since(now: Instant, total: Duration, left: Duration) -> Instant {
    now.checked_sub(total.saturating_sub(left)).unwrap_or(now)
}

/// The last layer switch of each player, kept for the switch cooldown.
#[derive(Debug)]
pub struct SwitchCooldowns {
    cooldown: Duration,
    switched: HashMap<Uuid, Instant>,
}

impl SwitchCooldowns {
    /// A switch waits `cooldown` after the last one.
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            switched: HashMap::new(),
        }
    }

    /// `character` switched layers at `now`.
    pub fn note(&mut self, character: Uuid, now: Instant) {
        self.switched.insert(character, now);
    }

    /// Undying (T060, slice 6): a kept switch of `character` whose cooldown has `left` at
    /// `now` (a new director's start).
    pub fn restore(&mut self, character: Uuid, left: Duration, now: Instant) {
        self.note(character, since(now, self.cooldown, left));
    }

    /// The time `character` still waits at `now`; `None` when it may switch.
    pub fn left(&self, character: Uuid, now: Instant) -> Option<Duration> {
        let at = self.switched.get(&character)?;
        self.cooldown
            .checked_sub(now.saturating_duration_since(*at))
            .filter(|left| !left.is_zero())
    }

    /// Forgets the switches whose cooldown is over.
    pub fn prune(&mut self, now: Instant) {
        let cooldown = self.cooldown;
        self.switched
            .retain(|_, at| now.saturating_duration_since(*at) < cooldown);
    }

    /// The players still waiting.
    pub fn len(&self) -> usize {
        self.switched.len()
    }

    /// The cooldown.
    pub const fn cooldown(&self) -> Duration {
        self.cooldown
    }

    /// Whether no player waits.
    pub fn is_empty(&self) -> bool {
        self.switched.is_empty()
    }
}

/// The last layer of each character, kept for a time.
#[derive(Debug)]
pub struct LastLayers {
    ttl: Duration,
    layers: HashMap<Uuid, (u16, Instant)>,
}

impl LastLayers {
    /// Layers are kept for `ttl`.
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            layers: HashMap::new(),
        }
    }

    /// `character` went to `layer` at `now`.
    pub fn note(&mut self, character: Uuid, layer: u16, now: Instant) {
        self.layers.insert(character, (layer, now));
    }

    /// Undying (T060, slice 6): a kept last layer of `character` with `left` at `now`.
    pub fn restore(&mut self, character: Uuid, layer: u16, left: Duration, now: Instant) {
        self.note(character, layer, since(now, self.ttl, left));
    }

    /// How long each character's layer is kept.
    pub const fn ttl(&self) -> Duration {
        self.ttl
    }

    /// The last layer of `character` at `now`, while it is kept.
    pub fn get(&self, character: Uuid, now: Instant) -> Option<u16> {
        self.layers
            .get(&character)
            .filter(|(_, at)| now.saturating_duration_since(*at) <= self.ttl)
            .map(|(layer, _)| *layer)
    }

    /// Forgets the layers older than the time they are kept.
    pub fn prune(&mut self, now: Instant) {
        let ttl = self.ttl;
        self.layers
            .retain(|_, (_, at)| now.saturating_duration_since(*at) <= ttl);
    }

    /// The characters with a kept layer.
    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// Whether no layer is kept.
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use nw_bus::{BusId, Point, SimHeartbeat};

    use super::*;

    const LEVEL: &str = "newworld_vitaeeterna";
    const LEVEL_M: f32 = 14_336.0;
    const CELL_M: f32 = 2048.0;
    const MAX: u32 = 60;
    const STARTED: u64 = 100;
    const WEST: Position = Position {
        x: 1000.0,
        y: 7000.0,
        z: 0.0,
    };
    const EAST: Position = Position {
        x: 13_000.0,
        y: 7000.0,
        z: 0.0,
    };

    fn id(name: &str) -> BusId {
        BusId::try_from(name.to_owned()).expect("id")
    }

    fn slot(name: &str) -> SimSlot {
        SimSlot {
            id: id(name),
            generation: STARTED,
        }
    }

    fn beat(name: &str, layer: u16, players: u32) -> SimHeartbeat {
        SimHeartbeat {
            id: id(name),
            started_at_ms: STARTED,
            players,
            max_players: MAX,
            level: LEVEL.to_owned(),
            instance: None,
            layer,
        }
    }

    fn grid() -> CellGrid {
        CellGrid::new(LEVEL_M, LEVEL_M, CELL_M).expect("grid")
    }

    /// Two area sims per layer for `layers` layers, players by sim, and the tutorial sim.
    fn world(beats: &[SimHeartbeat]) -> (SimRegistry, LayerTables, Vec<AreaLoad>) {
        let mut sims = SimRegistry::new(Duration::from_secs(1), 3);
        let now = Instant::now();
        for beat in beats {
            sims.beat(beat, now);
        }
        sims.beat(
            &SimHeartbeat {
                level: nw_sim_core::TUTORIAL_FOLDER.to_owned(),
                ..beat("tut-1", 1, 0)
            },
            now,
        );
        let tables = LayerTables::new(1, grid(), &sims, LEVEL, &[vec![8192.0]], &[]);
        let loads = sims.area_loads(LEVEL);
        (sims, tables, loads)
    }

    fn two_layers(players: [u32; 4]) -> (SimRegistry, LayerTables, Vec<AreaLoad>) {
        world(&[
            beat("sim-1", 1, players[0]),
            beat("sim-2", 1, players[1]),
            beat("l2-sim-1", 2, players[2]),
            beat("l2-sim-2", 2, players[3]),
        ])
    }

    fn soft(cap: u32) -> LayerSettings {
        LayerSettings {
            soft_cap: Some(cap),
            ..LayerSettings::default()
        }
    }

    #[test]
    fn one_layer_is_todays_table_and_takes_every_join() {
        let (sims, tables, loads) = world(&[beat("sim-1", 1, MAX), beat("sim-2", 1, 0)]);
        assert_eq!(tables.count(), 1);
        let today = Assignment::with_borders(
            1,
            grid(),
            sims.slots(LEVEL),
            sims.other_slots(LEVEL),
            &[vec![8192.0]],
        );
        assert_eq!(tables.tables(), vec![today.table()]);
        assert_eq!(tables.tables()[0].layer, 1);
        // A full sim still gets the join: its own limit refuses, as before layers.
        let hints = LayerHints {
            group: vec![(2, true)],
            last: Some(2),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(10), &hints, WEST),
            Some((1, slot("sim-1")))
        );
    }

    #[test]
    fn each_layer_has_its_table_and_every_table_names_every_sim() {
        let (_, tables, _) = two_layers([0; 4]);
        let all = tables.tables();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].layer, 1);
        assert_eq!(all[1].layer, 2);
        for table in &all {
            assert_eq!(table.sims.len(), 5, "four area sims and the tutorial sim");
        }
        let layer_1 = tables.get(1).expect("layer 1");
        let layer_2 = tables.get(2).expect("layer 2");
        assert_eq!(layer_1.owner_at(WEST), Some(&slot("sim-1")));
        assert_eq!(layer_1.owner_at(EAST), Some(&slot("sim-2")));
        assert_eq!(layer_2.owner_at(WEST), Some(&slot("l2-sim-1")));
        assert_eq!(layer_2.owner_at(EAST), Some(&slot("l2-sim-2")));
        // Only a layer's own sims own cells in its table.
        let owners = |table: &CellTable| -> std::collections::BTreeSet<BusId> {
            table
                .owners
                .iter()
                .flatten()
                .map(|index| table.sims[usize::from(*index)].id.clone())
                .collect()
        };
        assert_eq!(owners(&all[0]), [id("sim-1"), id("sim-2")].into());
        assert_eq!(owners(&all[1]), [id("l2-sim-1"), id("l2-sim-2")].into());
    }

    #[test]
    fn a_world_without_open_map_sims_still_has_the_first_layer() {
        let (_, tables, _) = world(&[]);
        assert_eq!(tables.count(), 1);
        assert_eq!(tables.tables()[0].sims, vec![slot("tut-1")]);
    }

    #[test]
    fn the_room_at_a_spot_sums_its_owners_under_the_soft_cap() {
        let (_, tables, loads) = two_layers([20, 0, 5, 60]);
        assert_eq!(tables.room_at(&loads, &soft(50), WEST), Some(30 + 45));
        assert_eq!(tables.room_at(&loads, &soft(50), EAST), Some(50));
    }

    #[test]
    fn a_new_player_goes_to_the_least_full_layer_at_its_spot() {
        let (_, tables, loads) = two_layers([20, 0, 5, 30]);
        let none = LayerHints::default();
        let settings = soft(50);
        assert_eq!(
            choose_layer(&tables, &loads, &settings, &none, WEST),
            Some((2, slot("l2-sim-1")))
        );
        assert_eq!(
            choose_layer(&tables, &loads, &settings, &none, EAST),
            Some((1, slot("sim-2")))
        );
        // A tie at the spot: the emptier layer, then the lower number.
        let (_, tables, loads) = two_layers([10, 30, 10, 0]);
        assert_eq!(
            choose_layer(&tables, &loads, &settings, &none, WEST),
            Some((2, slot("l2-sim-1")))
        );
        let (_, tables, loads) = two_layers([10, 0, 10, 0]);
        assert_eq!(
            choose_layer(&tables, &loads, &settings, &none, WEST),
            Some((1, slot("sim-1")))
        );
    }

    #[test]
    fn the_last_layer_wins_under_the_soft_cap_only() {
        let (_, tables, loads) = two_layers([40, 0, 5, 0]);
        let last = LayerHints {
            group: Vec::new(),
            last: Some(1),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &last, WEST),
            Some((1, slot("sim-1")))
        );
        assert_eq!(
            choose_layer(&tables, &loads, &soft(40), &last, WEST),
            Some((2, slot("l2-sim-1"))),
            "layer 1 is at the soft cap here"
        );
    }

    /// Undying (world list layers): the picked row wins while its sim of the spot is under the
    /// soft cap, over the group and the last layer; over it, the usual order.
    #[test]
    fn the_picked_row_wins_under_the_soft_cap_only() {
        let (_, tables, loads) = two_layers([10, 0, 30, 0]);
        let picked = LayerHints {
            group: vec![(1, true)],
            last: Some(1),
            pick: Some(2),
            ..LayerHints::default()
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &picked, WEST),
            Some((2, slot("l2-sim-1")))
        );
        assert_eq!(
            choose_layer(&tables, &loads, &soft(30), &picked, WEST),
            Some((1, slot("sim-1"))),
            "layer 2 is at the soft cap here: the group"
        );
        let gone = LayerHints {
            pick: Some(3),
            ..LayerHints::default()
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &gone, WEST),
            Some((1, slot("sim-1"))),
            "no layer 3: the least full"
        );
        let mut draining = soft(50);
        draining.draining.insert(2);
        assert_eq!(
            choose_layer(&tables, &loads, &draining, &picked, WEST),
            Some((1, slot("sim-1"))),
            "a draining layer takes no pick"
        );
        // A join to no area sim goes home to the picked layer while it lives.
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &picked),
            2
        );
        assert_eq!(
            choose_home_layer(&tables, &loads, &draining.draining, &picked),
            1
        );
    }

    /// Undying (world list layers): the counts behind the world list and the `!layer` list.
    #[test]
    fn layer_counts_sum_the_players_and_caps_of_each_layer() {
        let (_, tables, loads) = two_layers([10, 5, 30, 0]);
        let mut settings = soft(50);
        settings.draining.insert(2);
        let counts = layer_counts(&tables, &loads, &settings);
        assert_eq!(
            counts,
            vec![
                LayerCount {
                    layer: 1,
                    players: 15,
                    soft: 100,
                    hard: 2 * MAX,
                    draining: false,
                },
                LayerCount {
                    layer: 2,
                    players: 30,
                    soft: 100,
                    hard: 2 * MAX,
                    draining: true,
                },
            ]
        );
        let list = layer_list(&tables, &loads, &settings, WEST);
        let players: Vec<u32> = list.rows.iter().map(|row| row.players).collect();
        assert_eq!(players, [15, 30], "the !layer list counts the same");
        let unset = layer_counts(&tables, &loads, &LayerSettings::default());
        assert_eq!(unset[0].soft, 2 * MAX, "no soft cap: the hard caps");
    }

    #[test]
    fn the_group_wins_over_the_soft_cap_but_not_the_hard_cap() {
        let (_, tables, loads) = two_layers([55, 0, 5, 0]);
        let group = LayerHints {
            group: vec![(1, false), (1, false), (2, true)],
            last: Some(2),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &group, WEST),
            Some((1, slot("sim-1"))),
            "most members are on layer 1"
        );
        let tie = LayerHints {
            group: vec![(1, false), (2, true)],
            last: None,
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &tie, WEST),
            Some((2, slot("l2-sim-1"))),
            "the leader's layer"
        );
        let (_, tables, loads) = two_layers([MAX, 0, 5, 0]);
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &group, WEST),
            Some((2, slot("l2-sim-1"))),
            "layer 1 is at the hard cap here; the last layer"
        );
    }

    #[test]
    fn over_the_soft_cap_everywhere_the_least_full_under_the_hard_cap() {
        let (_, tables, loads) = two_layers([52, 0, 51, 0]);
        let none = LayerHints::default();
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &none, WEST),
            Some((2, slot("l2-sim-1")))
        );
        let (_, tables, loads) = two_layers([MAX, 0, MAX + 1, 0]);
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &none, WEST),
            Some((1, slot("sim-1"))),
            "all full: the least full, whose own limit refuses"
        );
    }

    #[test]
    fn a_layer_without_an_owner_of_the_spot_is_skipped() {
        // Layer 2 lost its western sim: its eastern sim owns the whole map then.
        let (_, tables, loads) = world(&[
            beat("sim-1", 1, 50),
            beat("sim-2", 1, 0),
            beat("l2-sim-2", 2, 0),
        ]);
        let last = LayerHints {
            group: Vec::new(),
            last: Some(2),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &last, WEST),
            Some((2, slot("l2-sim-2")))
        );
        // Layer 2 is gone: its players are resumed on layer 1.
        let (_, tables, loads) = world(&[beat("sim-1", 1, 50), beat("sim-2", 1, 0)]);
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &last, WEST),
            Some((1, slot("sim-1")))
        );
    }

    fn request(from: u16, to: u16) -> LayerMove {
        LayerMove {
            character: Uuid::from_u128(1),
            from,
            to,
            position: Point {
                x: WEST.x,
                y: WEST.y,
                z: 0.0,
            },
            game_master: false,
            drain: false,
            pick: false,
        }
    }

    #[test]
    fn a_layer_move_goes_to_the_owner_of_the_spot_with_room() {
        let (_, tables, loads) = two_layers([0, 0, 5, 0]);
        assert_eq!(
            layer_move(&tables, &loads, &request(1, 2)),
            LayerMoveReply::Go {
                sim: slot("l2-sim-1")
            }
        );
        let refused = |reply: LayerMoveReply| matches!(reply, LayerMoveReply::Refused { .. });
        assert!(refused(layer_move(&tables, &loads, &request(2, 2))));
        assert!(refused(layer_move(&tables, &loads, &request(1, 3))));
        let (_, tables, loads) = two_layers([0, 0, MAX, 0]);
        assert!(refused(layer_move(&tables, &loads, &request(1, 2))), "full");
    }

    /// D7: a player switches once per cooldown; the cooldown is the character's, so leaving and
    /// coming back (a relog) keeps it; a refused switch starts none; a game master has none.
    #[test]
    fn a_player_switches_layers_once_per_cooldown_and_a_relog_keeps_it() {
        let (_, tables, loads) = two_layers([0; 4]);
        let start = Instant::now();
        let cooldown = Duration::from_millis(DEFAULT_SWITCH_COOLDOWN_MS);
        let mut cooldowns = SwitchCooldowns::new(cooldown);
        let go = |reply: &LayerMoveReply| matches!(reply, LayerMoveReply::Go { .. });
        // A refused switch (the same layer) starts no cooldown.
        let same = grant_layer_move(&tables, &loads, &request(1, 1), &mut cooldowns, start);
        assert!(!go(&same));
        assert!(cooldowns.is_empty());
        assert!(go(&grant_layer_move(
            &tables,
            &loads,
            &request(1, 2),
            &mut cooldowns,
            start
        )));
        // Back to layer 1 at once, or after logging out and in again (same character): refused.
        let back = grant_layer_move(
            &tables,
            &loads,
            &request(2, 1),
            &mut cooldowns,
            start + Duration::from_secs(60),
        );
        assert_eq!(
            back,
            LayerMoveReply::Refused {
                reason: "You changed shards recently. You can change shards again in 9 min."
                    .to_owned()
            }
        );
        let almost = start + cooldown - Duration::from_secs(1);
        assert!(!go(&grant_layer_move(
            &tables,
            &loads,
            &request(2, 1),
            &mut cooldowns,
            almost
        )));
        cooldowns.prune(almost);
        assert_eq!(cooldowns.len(), 1);
        // Another character is not held.
        let other = LayerMove {
            character: Uuid::from_u128(2),
            ..request(1, 2)
        };
        assert!(go(&grant_layer_move(
            &tables,
            &loads,
            &other,
            &mut cooldowns,
            almost
        )));
        assert!(go(&grant_layer_move(
            &tables,
            &loads,
            &request(2, 1),
            &mut cooldowns,
            start + cooldown
        )));
        // A game master switches at will and starts no cooldown.
        let master = LayerMove {
            character: Uuid::from_u128(3),
            game_master: true,
            ..request(1, 2)
        };
        let mut gm_cooldowns = SwitchCooldowns::new(cooldown);
        for _ in 0..2 {
            assert!(go(&grant_layer_move(
                &tables,
                &loads,
                &master,
                &mut gm_cooldowns,
                start
            )));
        }
        assert!(gm_cooldowns.is_empty());
        cooldowns.prune(start + 3 * cooldown);
        assert!(cooldowns.is_empty());
    }

    /// The tutorial's and an instance's join get the layer their exit goes back to.
    #[test]
    fn a_join_to_no_area_sim_gets_a_home_layer() {
        let (_, tables, loads) = two_layers([5, 5, 1, 2]);
        let none = LayerHints {
            group: Vec::new(),
            last: None,
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &none),
            2,
            "fewest players"
        );
        let last = LayerHints {
            group: Vec::new(),
            last: Some(1),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &last),
            1
        );
        let group = LayerHints {
            group: vec![(1, true), (2, false), (2, false)],
            last: Some(1),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &group),
            2,
            "the group"
        );
        let gone = LayerHints {
            group: Vec::new(),
            last: Some(3),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &gone),
            2,
            "layer 3 is gone"
        );
        let (_, one, loads) = world(&[beat("sim-1", 1, MAX)]);
        assert_eq!(choose_home_layer(&one, &loads, &BTreeSet::new(), &none), 1);
    }

    /// Slice 6: a draining layer takes no new join while another layer owns the spot; a
    /// player may not switch into it (a game master may); its players move to the least full
    /// other layer with room, with no cooldown.
    #[test]
    fn a_draining_layer_takes_nobody_and_sends_its_players_away() {
        let (_, tables, loads) = two_layers([0, 0, 40, 0]);
        let mut settings = soft(50);
        settings.draining.insert(1);
        let none = LayerHints::default();
        assert_eq!(
            choose_layer(&tables, &loads, &settings, &none, WEST),
            Some((2, slot("l2-sim-1")))
        );
        let last = LayerHints {
            group: vec![(1, true)],
            last: Some(1),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_layer(&tables, &loads, &settings, &last, WEST),
            Some((2, slot("l2-sim-1"))),
            "neither the group nor the last layer opens a draining layer"
        );
        assert_eq!(
            choose_home_layer(&tables, &loads, &settings.draining, &last),
            2
        );
        // Every layer drains: the joins still go somewhere.
        let mut all = settings.clone();
        all.draining.insert(2);
        assert!(choose_layer(&tables, &loads, &all, &none, WEST).is_some());
        let mut cooldowns = SwitchCooldowns::new(Duration::from_secs(600));
        let now = Instant::now();
        assert_eq!(
            grant(
                &tables,
                &loads,
                &settings.draining,
                &request(2, 1),
                &mut cooldowns,
                now
            ),
            Err(MoveRefusal::Closing(1))
        );
        let master = LayerMove {
            game_master: true,
            ..request(2, 1)
        };
        assert!(
            grant(
                &tables,
                &loads,
                &settings.draining,
                &master,
                &mut cooldowns,
                now
            )
            .is_ok()
        );
        // Out of a draining layer 1: to layer 2, no cooldown.
        let out = LayerMove {
            drain: true,
            ..request(1, 0)
        };
        assert_eq!(
            drain_move(&tables, &loads, &settings.draining, &out),
            Ok((2, slot("l2-sim-1")))
        );
        let (_, tables, loads) = two_layers([0, 0, MAX, 0]);
        assert_eq!(
            drain_move(&tables, &loads, &settings.draining, &out),
            Err(MoveRefusal::NoRoom),
            "layer 2 is full here"
        );
        assert_eq!(MoveRefusal::NoRoom.label(), "no_room");
        assert!(cooldowns.is_empty());
    }

    /// t-09: a sim's overflow ask (a full border sim) goes to the least full owner of the
    /// spot on another open layer, ignores the switch cooldown and starts none.
    #[test]
    fn an_overflow_move_takes_the_least_full_other_layer_at_the_spot() {
        let (_, tables, loads) = world(&[
            beat("sim-1", 1, MAX),
            beat("sim-2", 1, 0),
            beat("l2-sim-1", 2, 30),
            beat("l2-sim-2", 2, 0),
            beat("l3-sim-1", 3, 10),
            beat("l3-sim-2", 3, 0),
        ]);
        let out = LayerMove {
            drain: true,
            ..request(1, 0)
        };
        let none = BTreeSet::new();
        assert!(is_overflow(&none, &out));
        assert!(!is_overflow(&[1].into(), &out), "a drain");
        assert!(!is_overflow(&none, &request(1, 2)));
        let mut cooldowns = SwitchCooldowns::new(Duration::from_secs(600));
        let now = Instant::now();
        cooldowns.note(out.character, now);
        assert_eq!(
            answer_move(&tables, &loads, &none, &out, &mut cooldowns, now),
            Ok((3, slot("l3-sim-1"))),
            "least full, cooldown ignored"
        );
        assert_eq!(
            cooldowns.left(out.character, now),
            Some(Duration::from_secs(600)),
            "no new cooldown"
        );
        let other = LayerMove {
            character: Uuid::from_u128(9),
            ..out.clone()
        };
        assert!(answer_move(&tables, &loads, &none, &other, &mut cooldowns, now).is_ok());
        assert!(cooldowns.left(other.character, now).is_none());
        // Layer 3 drains: layer 2.
        assert_eq!(
            answer_move(&tables, &loads, &[3].into(), &out, &mut cooldowns, now),
            Ok((2, slot("l2-sim-1")))
        );
        // Every other owner of the spot is full: refused.
        let (_, tables, loads) = world(&[
            beat("sim-1", 1, MAX),
            beat("sim-2", 1, 0),
            beat("l2-sim-1", 2, MAX),
            beat("l2-sim-2", 2, 0),
            beat("l3-sim-1", 3, MAX + 1),
            beat("l3-sim-2", 3, 0),
        ]);
        assert_eq!(
            answer_move(&tables, &loads, &none, &out, &mut cooldowns, now),
            Err(MoveRefusal::NoRoom)
        );
        // A plain move still waits for its cooldown.
        assert_eq!(
            answer_move(&tables, &loads, &none, &request(1, 2), &mut cooldowns, now),
            Err(MoveRefusal::Cooldown(600))
        );
    }

    /// Layer pick: the list gives each layer's players and its owner of the spot with its
    /// caps; a picked move keeps to its own (short) cooldown and says it in seconds.
    #[test]
    fn the_layer_list_and_a_picked_move() {
        let (_, tables, loads) = two_layers([30, 10, 69, 0]);
        let mut settings = soft(50);
        settings.draining.insert(2);
        let list = layer_list(&tables, &loads, &settings, WEST);
        assert_eq!(
            list.rows,
            vec![
                LayerRow {
                    layer: 1,
                    players: 40,
                    here: Some((30, MAX)),
                    soft: 50,
                    draining: false,
                },
                LayerRow {
                    layer: 2,
                    players: 69,
                    here: Some((69, MAX)),
                    soft: 50,
                    draining: true,
                },
            ]
        );
        // No soft cap: the hard cap; a layer without an owner of the spot has no `here`.
        let (_, tables, loads) = world(&[
            beat("sim-1", 1, 5),
            beat("sim-2", 1, 0),
            beat("l2-sim-2", 2, 3),
        ]);
        let mut gone = layer_list(&tables, &loads, &LayerSettings::default(), WEST);
        assert_eq!(gone.rows[0].soft, MAX);
        assert_eq!(gone.rows.pop().map(|row| (row.players, row.here)), Some((3, Some((3, MAX)))));
        // A pick: refused at the hard cap, granted below it, then held for its cooldown.
        let (_, tables, loads) = two_layers([0, 0, MAX, 0]);
        let mut picks = SwitchCooldowns::new(Duration::from_millis(DEFAULT_PICK_COOLDOWN_MS));
        let pick = LayerMove {
            pick: true,
            ..request(1, 2)
        };
        let now = Instant::now();
        let none = BTreeSet::new();
        assert_eq!(
            answer_move(&tables, &loads, &none, &pick, &mut picks, now),
            Err(MoveRefusal::Full(2))
        );
        assert!(picks.is_empty(), "a refused pick starts no cooldown");
        let (_, tables, loads) = two_layers([0, 0, MAX - 1, 0]);
        assert_eq!(
            answer_move(&tables, &loads, &none, &pick, &mut picks, now),
            Ok((2, slot("l2-sim-1")))
        );
        let back = LayerMove {
            pick: true,
            ..request(2, 1)
        };
        let soon = now + Duration::from_secs(20);
        let refused = answer_move(&tables, &loads, &none, &back, &mut picks, soon);
        assert_eq!(refused, Err(MoveRefusal::Cooldown(40)));
        assert_eq!(
            refused.err().map(|refusal| refusal.line()),
            Some("You changed shards recently. You can change shards again in 40 s.".to_owned())
        );
        assert!(
            answer_move(&tables, &loads, &none, &back, &mut picks, now + Duration::from_secs(60))
                .is_ok()
        );
    }

    /// Slice 6: a new director restores the kept memory with the time each entry has left.
    #[test]
    fn kept_memory_comes_back_with_its_time_left() {
        let now = Instant::now() + Duration::from_secs(3600);
        let character = Uuid::from_u128(5);
        let mut last = LastLayers::new(Duration::from_secs(900));
        last.restore(character, 2, Duration::from_secs(60), now);
        assert_eq!(last.get(character, now + Duration::from_secs(59)), Some(2));
        assert_eq!(last.get(character, now + Duration::from_secs(61)), None);
        let mut cooldowns = SwitchCooldowns::new(Duration::from_secs(600));
        cooldowns.restore(character, Duration::from_secs(120), now);
        assert_eq!(
            cooldowns.left(character, now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            cooldowns.left(character, now + Duration::from_secs(120)),
            None
        );
    }

    /// Slice 6 (D14): the last sim of layer 2 died; a resume of its player with last layer 2
    /// goes to layer 1's owner of its spot.
    #[test]
    fn a_resume_from_a_dead_layer_goes_to_a_live_one() {
        let (_, tables, loads) = world(&[beat("sim-1", 1, 55), beat("sim-2", 1, 0)]);
        let last = LayerHints {
            group: vec![(2, true)],
            last: Some(2),
            friends: Vec::new(),
            local: Vec::new(),
            pick: None,
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &last, WEST),
            Some((1, slot("sim-1"))),
            "over the soft cap, under the hard cap"
        );
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &last),
            1
        );
    }

    /// Slice 4: with no group online, the layer of most online friends and company members wins
    /// over the last layer and the least full, under the hard cap.
    #[test]
    fn friends_and_company_pull_a_join_to_their_layer() {
        let (_, tables, loads) = two_layers([55, 0, 5, 0]);
        let friends = LayerHints {
            group: Vec::new(),
            friends: vec![1, 1, 2],
            local: Vec::new(),
            pick: None,
            last: Some(2),
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &friends, WEST),
            Some((1, slot("sim-1"))),
            "over the soft cap, under the hard cap"
        );
        let both = LayerHints {
            group: vec![(2, true)],
            ..friends.clone()
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &both, WEST),
            Some((2, slot("l2-sim-1"))),
            "the group first"
        );
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &friends),
            1
        );
        let (_, tables, loads) = two_layers([MAX, 0, 5, 0]);
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &friends, WEST),
            Some((2, slot("l2-sim-1"))),
            "the friends' layer is full here"
        );
    }

    /// Undying (gateway per box): with no group, friends or last layer, a join takes a layer
    /// on its gateway's machine while that layer's sim of the spot is under the soft cap; over
    /// it, the least full anywhere. The tutorial exit goes home to the machine's layer too.
    #[test]
    fn a_join_stays_on_the_machine_of_its_gateway_under_the_soft_cap() {
        let (_, tables, loads) = two_layers([10, 0, 40, 0]);
        let on_box_2 = LayerHints {
            local: vec![2],
            ..LayerHints::default()
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &on_box_2, WEST),
            Some((2, slot("l2-sim-1"))),
            "layer 2 is fuller, but on the gateway's machine"
        );
        assert_eq!(
            choose_layer(&tables, &loads, &soft(40), &on_box_2, WEST),
            Some((1, slot("sim-1"))),
            "layer 2's sim of the spot is at the soft cap: the least full"
        );
        let last = LayerHints {
            last: Some(1),
            ..on_box_2.clone()
        };
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &last, WEST),
            Some((1, slot("sim-1"))),
            "the last layer comes before the machine"
        );
        assert_eq!(
            choose_layer(&tables, &loads, &soft(50), &LayerHints::default(), WEST),
            Some((1, slot("sim-1"))),
            "no machine layers: the least full, as before"
        );
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &on_box_2),
            2
        );
        assert_eq!(
            choose_home_layer(&tables, &loads, &BTreeSet::new(), &LayerHints::default()),
            1
        );
    }

    #[test]
    fn last_layers_are_kept_for_their_time() {
        let start = Instant::now();
        let ttl = Duration::from_secs(60);
        let mut last = LastLayers::new(ttl);
        let character = Uuid::from_u128(7);
        assert_eq!(last.get(character, start), None);
        last.note(character, 2, start);
        assert_eq!(last.get(character, start + ttl), Some(2));
        assert_eq!(
            last.get(character, start + ttl + Duration::from_secs(1)),
            None
        );
        last.prune(start + ttl);
        assert_eq!(last.len(), 1);
        last.prune(start + ttl + Duration::from_secs(1));
        assert!(last.is_empty());
    }
}
