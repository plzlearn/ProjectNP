// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T060): the layers of the open world in the sim (build plan
//! `~/undying/reports/layers/build-plan-1203.md`). An area sim takes only its layer's cell table
//! ([`SimWorld::set_table`]), so its handoffs, ghosts, hits and kill credits stay in the layer.
//! A tutorial or instance sim belongs to no layer: it keeps every layer's table, and its exits
//! go to the layer the player came from ([`SimWorld::table_of_layer`]).
//!
//! A move between layers ([`SimWorld::layer_move_request`]) asks the director
//! ([`nw_bus::LayerMove`]), which answers the area sim of that layer that owns the spot and
//! holds a player to one switch per cooldown; the player then goes there as into an instance:
//! the loading screen, the empty phasing, the handoff with the level change at the same spot
//! and an empty slot table ([`SimWorld::move_to_layer`]). Game masters move with `!shard
//! <layer>`, and `!tp <player>` follows the player into its layer.

use std::collections::{BTreeMap, HashMap, HashSet};

use bevy_ecs::entity::Entity;
use nw_bus::{
    CellTable, ConnectionRef, LayerList, LayerListQuery, LayerMove, LayerMoveReply, LayerStatus,
    Point,
};
use nw_sim_core::StartBeach;

use super::{Body, Player, SimWorld, Vitals, owner_in};

/// The answer when a player cannot change layers here.
pub(super) const NO_LAYERS_HERE: &str = "Layers change only in the open world.";
/// The answer when the player is in a move, an instance, a fight, a gather, a trade or dead.
pub(super) const CANNOT_MOVE_NOW: &str = "You cannot change layers now.";

/// Layer pick: the command words a player types (the client keeps every `/` line to itself).
const PICK_WORDS: [&str; 2] = ["layer", "layers"];
/// Layer pick: the usage line.
pub(super) const PICK_USAGE: &str = "Usage: !layer (the list) | !layer <number> (change layer)";

/// Layer pick: what a `!layer` line asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LayerPick {
    /// The layers and how full they are.
    List,
    /// A move to this layer.
    To(u16),
}

/// Layer pick: the [`LayerPick`] of chat line `line`; `None` when it is no `!layer` line, the
/// usage when its words do not read.
pub(super) fn read_pick(line: &str) -> Option<Result<LayerPick, String>> {
    let rest = line
        .trim()
        .strip_prefix(super::gm_chat::GM_COMMAND_PREFIX)?;
    let mut words = rest.split_whitespace();
    let word = words.next()?;
    if !PICK_WORDS.iter().any(|pick| pick.eq_ignore_ascii_case(word)) {
        return None;
    }
    let words: Vec<&str> = words.collect();
    Some(match words.as_slice() {
        [] => Ok(LayerPick::List),
        [layer] => layer
            .parse::<u16>()
            .ok()
            .filter(|layer| *layer > 0)
            .map(LayerPick::To)
            .ok_or_else(|| PICK_USAGE.to_owned()),
        _ => Err(PICK_USAGE.to_owned()),
    })
}

/// Undying (T060, slice 6): time between two rounds of moves out of a draining layer.
const DRAIN_ROUND_MS: u64 = 1_000;
/// Undying (T060, slice 6): players a draining layer's sim moves out per round, so the other
/// layers' sims take them a few at a time.
pub(super) const DRAIN_MOVES_PER_ROUND: usize = 4;
/// Undying (T060, slice 6): a player asked out (refused, or busy) is asked again after this.
const DRAIN_RETRY_MS: u64 = 15_000;

/// Undying (t-09): time between two rounds of overflow asks.
const OVERFLOW_ROUND_MS: u64 = 1_000;
/// Undying (t-09): overflow asks per round, so a crowd at a full border does not stampede.
pub(super) const OVERFLOW_MOVES_PER_ROUND: usize = DRAIN_MOVES_PER_ROUND;
/// Undying (t-09): one overflow ask per player per this long.
pub(super) const OVERFLOW_RETRY_MS: u64 = 15_000;
/// Undying (t-09): a full refusal not renewed by the handoff retries for this long is stale.
const OVERFLOW_REFUSAL_TTL_MS: u64 = 5_000;
/// Undying (t-09): an asked player's border handoffs wait this long for the director.
const OVERFLOW_HOLD_MS: u64 = 2_000;

/// Undying (t-09): players whose border handoff a full sim refused, moved to another layer at
/// their spot as a drain moves them (the director picks the layer, no cooldown).
#[derive(Debug, Default)]
pub(super) struct OverflowState {
    /// Refused for a full taker, by number, with the time of the last refusal.
    refused: HashMap<u64, u64>,
    /// Asked, by number, with the time of the ask.
    asked: HashMap<u64, u64>,
    /// Asks without an answer yet.
    waiting: HashSet<u64>,
    /// The time of the next round.
    next_round_ms: u64,
}

/// Undying (T060, slice 6): the moves out of this sim's layer while it drains.
#[derive(Debug, Default)]
pub(super) struct DrainState {
    /// The director moves this layer's players out ([`LayerStatus::moving_out`]).
    moving_out: bool,
    /// The players asked out, by number, with the time of the ask.
    asked: HashMap<u64, u64>,
    /// The time of the next round.
    next_round_ms: u64,
}

/// The table of `layer` for a sim of layer `own` with its table `applied` and the other layers'
/// tables `others`; its own table for a layer it does not know (gone, or none yet).
pub(super) fn table_in<'a>(
    applied: &'a Option<CellTable>,
    others: &'a BTreeMap<u16, CellTable>,
    own: u16,
    layer: u16,
) -> Option<&'a CellTable> {
    if layer != own
        && let Some(table) = others.get(&layer)
    {
        return Some(table);
    }
    applied.as_ref()
}

impl SimWorld {
    /// An open-world area sim with a cell table: one that has a layer.
    pub(super) fn area_sim(&self) -> bool {
        self.cells.is_some() && !self.is_tutorial() && !self.instance_sim
    }

    /// Where player `entity` stands.
    fn point_of_entity(&self, entity: Entity) -> Option<Point> {
        let at = self.world.get::<Body>(entity)?.motion.position();
        Some(Point::from(at))
    }

    /// The table that names the sims of `layer` ([`table_in`]).
    pub(super) fn table_of_layer(&self, layer: u16) -> Option<&CellTable> {
        table_in(
            &self.applied_table,
            &self.other_tables,
            self.settings.layer,
            layer,
        )
    }

    /// A tutorial or instance sim keeps another layer's `table` for its exits.
    pub(super) fn keep_other_table(&mut self, table: &CellTable) {
        if self.other_tables.get(&table.layer) == Some(table) {
            return;
        }
        if self.is_tutorial() {
            let only = self.settings.start_beach;
            let beaches = StartBeach::ALL
                .into_iter()
                .filter(|beach| only.is_none_or(|only| only == *beach))
                .filter_map(|beach| Some((beach, owner_in(table, beach.start())?)))
                .collect();
            self.other_exit_targets.insert(table.layer, beaches);
        }
        self.other_tables.insert(table.layer, table.clone());
    }

    /// Every table names every live sim: a kept table that names a sim the own table does not
    /// is of a layer whose sims went away (or changed); it goes until its layer's next table,
    /// and its exits go to the own layer meanwhile (D14).
    pub(super) fn drop_gone_layers(&mut self) {
        let Some(own) = &self.applied_table else {
            return;
        };
        let gone: Vec<u16> = self
            .other_tables
            .iter()
            .filter(|(_, table)| table.sims.iter().any(|sim| !own.sims.contains(sim)))
            .map(|(layer, _)| *layer)
            .collect();
        for layer in gone {
            self.other_tables.remove(&layer);
            self.other_exit_targets.remove(&layer);
        }
    }

    /// Layer pick: the system lines of the director's layer list for a player on layer `own`.
    pub fn layer_list_lines(list: Result<LayerList, String>, own: u16) -> Vec<String> {
        let list = match list {
            Ok(list) if !list.rows.is_empty() => list,
            Ok(_) => return vec!["The layers are starting; try again soon.".to_owned()],
            Err(error) => return vec![format!("The director did not answer: {error}")],
        };
        let mut lines = vec![format!("Layers (you are on layer {own}):")];
        for row in &list.rows {
            let state = match row.here {
                _ if row.draining => "closing".to_owned(),
                None => "no server here".to_owned(),
                Some((taken, max)) if taken >= max => format!("FULL here ({taken}/{max})"),
                Some((taken, max)) if taken >= row.soft => format!("busy here ({taken}/{max})"),
                Some((taken, max)) => format!("open here ({taken}/{max})"),
            };
            let you = if row.layer == own { "  <- you" } else { "" };
            lines.push(format!(
                "Layer {}: {} players, {state}{you}",
                row.layer, row.players
            ));
        }
        lines.push("Type !layer <number> to change layer (out of combat).".to_owned());
        lines
    }

    /// Esc menu layers: the player on `connection` sent the client's feedback form; it gets
    /// what `!layer` gives (`None` when no player plays on that connection).
    pub fn feedback_layer_list(
        &mut self,
        connection: &ConnectionRef,
    ) -> Option<super::gm_chat::GmChat> {
        let sender = *self.by_connection.get(connection)?;
        Some(self.layer_pick(sender, connection, Ok(LayerPick::List)))
    }

    /// Layer pick: a `!layer` line of player `sender`: the list asks the director; a move
    /// plays the layer move's channel (a fast travel's), then asks the director, which holds
    /// the player to the pick cooldown and refuses a full layer.
    pub(super) fn layer_pick(
        &mut self,
        sender: Entity,
        connection: &ConnectionRef,
        pick: Result<LayerPick, String>,
    ) -> super::gm_chat::GmChat {
        use super::gm_chat::GmChat;
        let answer = |world: &mut Self, line: String| {
            world.answer_gm_chat(connection, vec![line]);
            GmChat::Answered
        };
        if !self.area_sim() {
            return answer(self, NO_LAYERS_HERE.to_owned());
        }
        match pick {
            Err(usage) => answer(self, usage),
            Ok(LayerPick::List) => match self.point_of_entity(sender) {
                Some(position) => GmChat::LayerList(LayerListQuery {
                    position,
                    layer: self.settings.layer,
                }),
                None => answer(self, CANNOT_MOVE_NOW.to_owned()),
            },
            Ok(LayerPick::To(to)) => match self.layer_move_request(sender, to, None) {
                Ok(mut request) => {
                    request.pick = true;
                    tracing::info!(character = %request.character, from = request.from, to, "layer pick");
                    self.answer_gm_chat(
                        connection,
                        vec![format!("Changing to layer {to}; stand still.")],
                    );
                    GmChat::Layer(request)
                }
                Err(line) => answer(self, line),
            },
        }
    }

    /// The `!shard` line: this sim's layer and id.
    pub(super) fn layer_line(&self) -> String {
        if !self.area_sim() {
            return format!("Server {} has no layer (not the open world).", self.me.id);
        }
        format!("Layer {}, server {}.", self.settings.layer, self.me.id)
    }

    /// The director request of a move of player `sender` to layer `to`, appearing at `at` (where
    /// it stands when `None`); the answer line when it may not move. A player moves only out of
    /// a fight, a gather and a trade (D7); a game master anyway, and the director gives it no
    /// switch cooldown.
    pub(super) fn layer_move_request(
        &self,
        sender: Entity,
        to: u16,
        at: Option<Point>,
    ) -> Result<LayerMove, String> {
        if !self.area_sim() {
            return Err(NO_LAYERS_HERE.to_owned());
        }
        if to == self.settings.layer {
            return Err(format!("You are on layer {to} already."));
        }
        let player = self
            .world
            .get::<Player>(sender)
            .ok_or_else(|| CANNOT_MOVE_NOW.to_owned())?;
        let dead = self
            .world
            .get::<Vitals>(sender)
            .is_none_or(|vitals| vitals.health.is_dead());
        if player.frozen || dead || self.in_transfer_or_stay(sender) {
            return Err(CANNOT_MOVE_NOW.to_owned());
        }
        // Layer pick: a duel holds the player too.
        let busy = player.combat.in_combat()
            || self.is_gathering(player.number)
            || self.in_trade(player.number)
            || self.duels.dueling(player.number);
        if busy && !player.game_master {
            return Err(CANNOT_MOVE_NOW.to_owned());
        }
        let position = at
            .or_else(|| self.point_of_entity(sender))
            .ok_or_else(|| CANNOT_MOVE_NOW.to_owned())?;
        Ok(LayerMove {
            character: player.character,
            from: self.settings.layer,
            to,
            position,
            game_master: player.game_master,
            drain: false,
            pick: false,
        })
    }

    /// `!tp <player>` to a player on layer `layer` at `at`: the director request of the move of
    /// the game master of `connection` into that layer, at the player; `None` on the same layer
    /// (the teleport does it) or when it may not move.
    pub(super) fn follow_into_layer(
        &self,
        connection: &ConnectionRef,
        layer: u16,
        at: Point,
    ) -> Option<LayerMove> {
        if layer == self.settings.layer || !self.area_sim() {
            return None;
        }
        let entity = *self.by_connection.get(connection)?;
        self.layer_move_request(entity, layer, Some(at)).ok()
    }

    /// Undying (T060, slice 6): the director's draining layers; this area sim's players move
    /// out while its layer is past its grace.
    pub fn layer_status(&mut self, status: &LayerStatus) {
        let moving_out = self.area_sim() && status.moving_out.contains(&self.settings.layer);
        if moving_out != self.layer_drain.moving_out {
            tracing::warn!(layer = self.settings.layer, moving_out, "layer drain");
            self.layer_drain.asked.clear();
        }
        self.layer_drain.moving_out = moving_out;
    }

    /// Undying (T060, slice 6): once per round while the layer moves out, asks the director to
    /// move up to [`DRAIN_MOVES_PER_ROUND`] players that may move now (out of a fight, a
    /// gather, a trade, a transfer) to another layer at their spot; a busy or refused player is
    /// asked again later.
    pub fn drain_round(&mut self, now_ms: u64) {
        if !self.layer_drain.moving_out || now_ms < self.layer_drain.next_round_ms {
            return;
        }
        self.layer_drain.next_round_ms = now_ms.saturating_add(DRAIN_ROUND_MS);
        self.layer_drain
            .asked
            .retain(|_, at| now_ms.saturating_sub(*at) < DRAIN_RETRY_MS);
        let players: Vec<(Entity, u64, ConnectionRef)> = self
            .by_connection
            .iter()
            .filter_map(|(connection, entity)| {
                let number = self.world.get::<Player>(*entity)?.number;
                Some((*entity, number, connection.clone()))
            })
            .collect();
        let mut asked = 0;
        for (entity, number, connection) in players {
            if asked >= DRAIN_MOVES_PER_ROUND {
                break;
            }
            if self.layer_drain.asked.contains_key(&number) {
                continue;
            }
            // The director picks the layer.
            let Ok(mut request) = self.layer_move_request(entity, 0, None) else {
                continue;
            };
            request.drain = true;
            self.layer_drain.asked.insert(number, now_ms);
            self.layer_work.push(super::shard_invites::LayerWork::Move {
                connection,
                request,
            });
            asked += 1;
        }
    }

    /// Undying (t-09): a full sim refused the border handoff of the player of `connection`.
    pub fn handoff_refused_full(&mut self, connection: &ConnectionRef, now_ms: u64) {
        if !self.settings.layer_overflow || !self.area_sim() {
            return;
        }
        let number = self
            .by_connection
            .get(connection)
            .and_then(|entity| self.world.get::<Player>(*entity))
            .map(|player| player.number);
        if let Some(number) = number {
            self.layer_overflow.refused.insert(number, now_ms);
        }
    }

    /// Whether player `entity` stands past its border, in another sim's cells.
    fn past_border(&self, entity: Entity) -> bool {
        let (Some(cells), Some(body)) = (&self.cells, self.world.get::<Body>(entity)) else {
            return false;
        };
        let margin = self.settings.handoff_margin_m;
        cells
            .owners
            .handoff_target(cells.me, body.motion.position(), margin)
            .is_some()
    }

    /// Undying (t-09): once per round, asks the director to move up to
    /// [`OVERFLOW_MOVES_PER_ROUND`] players refused by a full border sim to another layer at
    /// their spot, each at most once per [`OVERFLOW_RETRY_MS`]. A busy player (fight, gather,
    /// trade, dead, in a move) is not asked: its handoff retries go on as before.
    pub fn overflow_round(&mut self, now_ms: u64) {
        let state = &mut self.layer_overflow;
        if state.refused.is_empty() || now_ms < state.next_round_ms {
            return;
        }
        state.next_round_ms = now_ms.saturating_add(OVERFLOW_ROUND_MS);
        state
            .asked
            .retain(|_, at| now_ms.saturating_sub(*at) < OVERFLOW_RETRY_MS);
        state
            .refused
            .retain(|_, at| now_ms.saturating_sub(*at) < OVERFLOW_REFUSAL_TTL_MS);
        let mut due: Vec<(u64, u64)> = state
            .refused
            .iter()
            .filter(|(number, _)| !state.asked.contains_key(*number))
            .map(|(number, at)| (*at, *number))
            .collect();
        due.sort_unstable();
        let mut asked = 0;
        for (_, number) in due {
            if asked >= OVERFLOW_MOVES_PER_ROUND {
                break;
            }
            let Some(entity) = self.player_by_number(number) else {
                self.layer_overflow.refused.remove(&number);
                continue;
            };
            if !self.past_border(entity) {
                self.layer_overflow.refused.remove(&number);
                continue;
            }
            // The director picks the layer, as for a drain.
            let Ok(mut request) = self.layer_move_request(entity, 0, None) else {
                continue;
            };
            request.drain = true;
            let Some(mut player) = self.world.get_mut::<Player>(entity) else {
                continue;
            };
            let hold = now_ms.saturating_add(OVERFLOW_HOLD_MS);
            player.no_handoff_before_ms = player.no_handoff_before_ms.max(hold);
            let connection = player.connection.clone();
            let state = &mut self.layer_overflow;
            state.refused.remove(&number);
            state.asked.insert(number, now_ms);
            state.waiting.insert(number);
            tracing::info!(
                player = number,
                layer = self.settings.layer,
                "overflow: the next sim is full, asking for another layer"
            );
            self.layer_work.push(super::shard_invites::LayerWork::Move {
                connection,
                request,
            });
            asked += 1;
        }
    }

    /// Whether the player of `entity` waited for an overflow answer; the wait and its hold on
    /// the handoffs end here.
    fn overflow_answered(&mut self, entity: Entity) -> bool {
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return false;
        };
        if !self.layer_overflow.waiting.remove(&player.number) {
            return false;
        }
        player.no_handoff_before_ms = 0;
        true
    }

    /// l-07: a player that kneels for a refused layer move stands up, its fast travel failed.
    fn layer_channel_failed(&mut self, entity: Entity) {
        if self.layer_kneel_ends(entity) {
            self.layer_travel_answer(entity, false);
        }
    }

    /// Whether the player of `entity` waits for a move out of a draining layer.
    fn drain_asked(&self, entity: Entity) -> bool {
        self.world
            .get::<Player>(entity)
            .is_some_and(|player| self.layer_drain.asked.contains_key(&player.number))
    }

    /// The director's answer to the layer move of the player of `connection` to `at`: a granted
    /// move starts, any other answer goes to the player as a line.
    pub fn layer_move_answered(
        &mut self,
        connection: &ConnectionRef,
        reply: Result<LayerMoveReply, String>,
        at: Point,
    ) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        // t-09: an overflow answer moves the player or keeps it, without a line.
        if self.overflow_answered(entity) {
            self.overflow_move_answered(entity, reply, at);
            return;
        }
        let line = match reply {
            Ok(LayerMoveReply::Go { sim }) => {
                let alive = self
                    .world
                    .get::<Vitals>(entity)
                    .is_some_and(|vitals| !vitals.health.is_dead());
                let id = sim.id.clone();
                // l-07: the kneel ends before the loading screen, as a fast travel's.
                let kneeled = self.layer_kneel_ends(entity);
                let moved = alive && self.move_to_layer(entity, sim, at);
                if kneeled {
                    self.layer_travel_answer(entity, moved);
                }
                if moved {
                    tracing::info!(%id, "player moves to another layer");
                    format!("Moving to server {id}.")
                } else {
                    CANNOT_MOVE_NOW.to_owned()
                }
            }
            // A refused move out of a draining layer is asked again later, without a line.
            Ok(LayerMoveReply::Refused { .. }) if self.drain_asked(entity) => return,
            Ok(LayerMoveReply::Refused { reason }) => {
                self.layer_channel_failed(entity);
                reason
            }
            Err(error) => {
                self.layer_channel_failed(entity);
                format!("The director did not answer: {error}")
            }
        };
        self.answer_gm_chat(connection, vec![line]);
    }

    /// Undying (t-09): the director's answer to an overflow ask: a granted move starts unless
    /// the player went busy or into a handoff meanwhile; a refusal keeps today's retries.
    fn overflow_move_answered(
        &mut self,
        entity: Entity,
        reply: Result<LayerMoveReply, String>,
        at: Point,
    ) {
        let sim = match reply {
            Ok(LayerMoveReply::Go { sim }) => sim,
            Ok(LayerMoveReply::Refused { reason }) => {
                tracing::debug!(%reason, "overflow: no other layer has room");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "overflow: the director did not answer");
                return;
            }
        };
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        let (character, number, frozen) = (player.character, player.number, player.frozen);
        // Still free and still past the border: the same checks as the ask.
        if frozen || !self.past_border(entity) || self.layer_move_request(entity, 0, None).is_err()
        {
            return;
        }
        let at = self.point_of_entity(entity).unwrap_or(at);
        let id = sim.id.clone();
        if self.move_to_layer(entity, sim, at) {
            tracing::info!(
                %character,
                player = number,
                from = self.settings.layer,
                %id,
                "overflow layer move"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nw_bus::{CellTable, HandoffOffer, LayerMoveReply};
    use nw_messages::FacetHeader;
    use nw_messages::social::chat::SEND_CHAT_MESSAGE_TYPE_INDEX;
    use nw_messages::social::{ChatCall, ChatChannel};
    use nw_messages::{LevelInfoChangedMsg, ServerMessage};

    use super::*;
    use crate::player_content::TUTORIAL_OBJECTIVE;
    use crate::world::gm_chat::GmChat;
    use crate::world::gm_chat::tests::answers;
    use crate::world::tests::{
        BORDER_X, MANY, MAX_PLAYERS, NOW, SERVER_TIME, admit_at, connection, join, settings, slot,
        table, test_spawn, tick, world_with_spawns_in,
    };
    use crate::world::{PHASING_BEFORE_HANDOFF_MS, WorldSettings};

    const GM: u64 = 41;
    const SPOT_X: f32 = 100.0;

    fn spot() -> nw_bus::Point {
        nw_bus::Point {
            x: SPOT_X,
            y: 0.0,
            z: 0.0,
        }
    }

    fn layer_settings(layer: u16) -> WorldSettings {
        WorldSettings {
            layer,
            ..settings(MANY, MAX_PLAYERS)
        }
    }

    fn in_layer(mut table: CellTable, layer: u16) -> CellTable {
        table.layer = layer;
        table
    }

    /// A sim of layer 2 takes no table of layer 1, which never names it: its players stay. Its
    /// own layer's table without it still empties it, as with one layer.
    #[test]
    fn a_sim_takes_only_its_layers_table() {
        let mut world = world_with_spawns_in(layer_settings(2), Vec::new());
        world
            .set_table(&in_layer(table(&["sim-a"]), 2))
            .expect("own table");
        join(&mut world, 1, SPOT_X);
        let other = world.set_table(&table(&["sim-b"])).expect("other layer");
        assert!(other.is_empty());
        assert!(world.player_by_number(1).is_some());
        let own = world
            .set_table(&in_layer(table(&["sim-b"]), 2))
            .expect("own layer");
        assert_eq!(own.len(), 1, "its own layer's table without it");
        // A sim of layer 1 (the default) leaves on a layer-1 table without it, as before.
        let mut first = world_with_spawns_in(settings(MANY, MAX_PLAYERS), Vec::new());
        first.set_table(&table(&["sim-a"])).expect("table");
        join(&mut first, 1, SPOT_X);
        assert_eq!(first.set_table(&table(&["sim-b"])).expect("table").len(), 1);
    }

    /// A layer's table also names the other layers' sims, without cells: handoffs and ghosts
    /// still go only to the sims of the layer.
    #[test]
    fn handoffs_and_ghosts_stay_in_the_layer() {
        let mut world = world_with_spawns_in(
            settings(MANY, MAX_PLAYERS),
            vec![test_spawn(BORDER_X - 20.0)],
        );
        let mut layered = table(&["sim-a", "sim-b"]);
        layered.sims.push(slot("l2-sim-a"));
        layered.sims.push(slot("l2-sim-b"));
        world.set_table(&layered).expect("table");
        join(&mut world, 1, BORDER_X - 60.0);
        join(&mut world, 2, BORDER_X + 50.0);
        let first = tick(&mut world, NOW);
        assert_eq!(first.handoffs.len(), 1);
        assert_eq!(first.handoffs[0].target, slot("sim-b"));
        let ghosts = tick(&mut world, NOW + 33).ghosts;
        assert!(!ghosts.is_empty());
        assert!(ghosts.iter().all(|(target, _)| *target == slot("sim-b").id));
    }

    fn say(world: &mut SimWorld, line: &str) -> Option<GmChat> {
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
        world.gm_chat(&connection(GM), SEND_CHAT_MESSAGE_TYPE_INDEX, &body, NOW)
    }

    fn bodies(world: &mut SimWorld) -> Vec<String> {
        answers(world, GM)
            .into_iter()
            .map(|line| line.body)
            .collect()
    }

    /// A game master on layer 1 at `SPOT_X`, with the layer-1 table of two sims.
    fn gm_world() -> SimWorld {
        let mut world = world_with_spawns_in(settings(MANY, MAX_PLAYERS), Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let gm = nw_bus::Admit {
            game_master: true,
            ..admit_at(GM, SPOT_X, true)
        };
        world.admit(&gm, NOW, SERVER_TIME).expect("gm");
        world
    }

    /// The level change of a taken offer.
    fn level_info(world: &mut SimWorld, offer: &HandoffOffer, now_ms: u64) -> LevelInfoChangedMsg {
        world
            .take(offer, now_ms, SERVER_TIME)
            .expect("take")
            .expect("level change")
            .envelopes
            .iter()
            .map(|bytes| nw_reflect::Envelope::decode(bytes).expect("envelope"))
            .find_map(|envelope| match ServerMessage::from_envelope(&envelope) {
                Some(Ok(ServerMessage::LevelInfoChanged(level_info))) => Some(level_info),
                _ => None,
            })
            .expect("level info")
    }

    fn taker() -> SimWorld {
        let mut world = SimWorld::new(
            layer_settings(2),
            crate::login::WorldIds::random(0).expect("ids"),
            Arc::new(nw_sim_core::test_support::NoGround),
            slot("l2-sim-a"),
            crate::combat::tests::test_combat(),
            Arc::default(),
        );
        world
            .set_table(&in_layer(table(&["l2-sim-a", "l2-sim-b"]), 2))
            .expect("table");
        world
    }

    fn done_tutorial(world: &mut SimWorld) -> bool {
        let entity = world.player_by_number(GM).expect("taken");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .done_quests
            .iter()
            .any(|quest| quest == TUTORIAL_OBJECTIVE)
    }

    #[test]
    fn shard_shows_the_layer_and_asks_the_director_for_another() {
        let mut world = gm_world();
        assert_eq!(say(&mut world, "!shard"), Some(GmChat::Answered));
        assert_eq!(bodies(&mut world), ["Layer 1, server sim-a."]);
        assert_eq!(say(&mut world, "!shard 1"), Some(GmChat::Answered));
        assert_eq!(bodies(&mut world), ["You are on layer 1 already."]);
        assert_eq!(say(&mut world, "!shard 0"), Some(GmChat::Answered));
        assert_eq!(
            bodies(&mut world),
            ["Usage: !shard [layer [player]] | !shard drain|open <layer>"]
        );
        let Some(GmChat::Layer(request)) = say(&mut world, "!shard 2") else {
            panic!("a director request");
        };
        assert_eq!((request.from, request.to), (1, 2));
        assert_eq!(request.position.x, SPOT_X);
        assert!(request.game_master, "no switch cooldown");
        world.layer_move_answered(
            &connection(GM),
            Ok(LayerMoveReply::Refused {
                reason: "Layer 2 is full here.".to_owned(),
            }),
            spot(),
        );
        assert_eq!(bodies(&mut world), ["Layer 2 is full here."]);
        world.layer_move_answered(&connection(GM), Err("timed out".to_owned()), spot());
        assert_eq!(
            bodies(&mut world),
            ["The director did not answer: timed out"]
        );
        // Not in an instance sim or the tutorial: no table, no layer.
        let mut lone = world_with_spawns_in(settings(MANY, MAX_PLAYERS), Vec::new());
        let gm = nw_bus::Admit {
            game_master: true,
            ..admit_at(GM, SPOT_X, true)
        };
        lone.admit(&gm, NOW, SERVER_TIME).expect("gm");
        assert_eq!(say(&mut lone, "!shard 2"), Some(GmChat::Answered));
        assert_eq!(bodies(&mut lone), [NO_LAYERS_HERE]);
    }

    /// A granted move goes as an instance entry: the loading screen and the empty phasing,
    /// then the handoff to the other layer's sim at the same spot; the taker sends the open
    /// world's level change there and takes it for no tutorial exit.
    #[test]
    fn a_granted_layer_move_is_a_loading_screen_handoff_at_the_same_spot() {
        let mut world = gm_world();
        world.layer_move_answered(
            &connection(GM),
            Ok(LayerMoveReply::Go {
                sim: slot("l2-sim-a"),
            }),
            spot(),
        );
        assert_eq!(bodies(&mut world), ["Moving to server l2-sim-a."]);
        // A second move waits for this one.
        assert_eq!(say(&mut world, "!shard 2"), Some(GmChat::Answered));
        assert_eq!(bodies(&mut world), [CANNOT_MOVE_NOW]);
        let first = tick(&mut world, NOW + 1);
        assert!(first.handoffs.is_empty(), "the empty phasing goes first");
        let later = tick(&mut world, NOW + 1 + PHASING_BEFORE_HANDOFF_MS);
        assert_eq!(later.handoffs.len(), 1);
        let start = later.handoffs[0].clone();
        assert_eq!(start.target, slot("l2-sim-a"));
        assert!(start.offer.enter_level);
        assert!(start.offer.layer_move);
        assert_eq!(start.offer.position.x, SPOT_X);
        assert!(start.offer.progression.arena.stay.is_none());
        // The taker: the open world's level change at the spot (one phasing entry: the grid
        // cell), and no tutorial exit.
        let mut layer_2 = taker();
        let level = level_info(&mut layer_2, &start.offer, NOW);
        assert_eq!(level.phasing.len(), 1);
        assert!(!done_tutorial(&mut layer_2));
        // The same arrival without the flag is a tutorial exit.
        let mut plain = start.offer.clone();
        plain.layer_move = false;
        let mut tutorial_exit = taker();
        level_info(&mut tutorial_exit, &plain, NOW);
        assert!(done_tutorial(&mut tutorial_exit));
    }

    /// D7: a player changes layers only out of a fight (a gather and a trade likewise), and
    /// asks with no game master's exemption from the director's cooldown; a game master moves
    /// in a fight too.
    #[test]
    fn a_player_moves_only_out_of_a_fight_and_a_game_master_anyway() {
        const PLAYER: u64 = 42;
        let mut world = gm_world();
        join(&mut world, PLAYER, SPOT_X);
        let player = world.player_by_number(PLAYER).expect("player");
        let gm = world.player_by_number(GM).expect("gm");
        let request = world.layer_move_request(player, 2, None).expect("free");
        assert!(!request.game_master);
        assert_eq!((request.from, request.to), (1, 2));
        for entity in [player, gm] {
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .combat
                .hit(NOW, false);
        }
        assert_eq!(
            world.layer_move_request(player, 2, None),
            Err(CANNOT_MOVE_NOW.to_owned())
        );
        assert!(world.layer_move_request(gm, 2, None).is_ok());
        // Layer pick: a duel holds a player as a fight does.
        const DUELIST: u64 = 43;
        join(&mut world, DUELIST, SPOT_X);
        let duelist = world.player_by_number(DUELIST).expect("player");
        assert!(world.layer_move_request(duelist, 2, None).is_ok());
        let fighter = world.player_by_number(PLAYER).expect("player");
        world
            .world
            .get_mut::<Player>(fighter)
            .expect("player")
            .combat = Default::default();
        assert!(world.start_duel(duelist, fighter));
        assert_eq!(
            world.layer_move_request(duelist, 2, None),
            Err(CANNOT_MOVE_NOW.to_owned())
        );
    }

    /// `!shard <layer> <player>` moves a named player as the game master's move (no switch
    /// cooldown): here at once, on another sim through the forwarded command.
    #[test]
    fn shard_moves_a_named_player_without_a_cooldown() {
        const PLAYER: u64 = 42;
        let mut world = gm_world();
        join(&mut world, PLAYER, SPOT_X);
        let entity = world.player_by_number(PLAYER).expect("player");
        let character = world.world.get::<Player>(entity).expect("player").character;
        let Some(GmChat::Layer(request)) = say(&mut world, "!shard 2 player42") else {
            panic!("a director request");
        };
        assert_eq!(request.character, character);
        assert_eq!((request.from, request.to), (1, 2));
        assert!(request.game_master);
        assert_eq!(bodies(&mut world), ["Moving player42 to layer 2."]);
        assert_eq!(
            world.connection_of_character(character),
            Some(connection(PLAYER))
        );
        // The player's sim runs the forwarded line and gives the move to its server loop.
        let run = world
            .forwarded_gm_command(
                &nw_bus::GmForward {
                    game_master: "Ada".to_owned(),
                    line: "!shard 2 Player42".to_owned(),
                },
                NOW,
            )
            .expect("held here");
        assert_eq!(run.layer.map(|request| request.character), Some(character));
        assert_eq!(run.lines, ["Moving Player42 to layer 2."]);
        // Not here: the command is forwarded.
        assert!(matches!(
            say(&mut world, "!shard 2 Nobody"),
            Some(GmChat::Forward { .. })
        ));
    }

    /// Slice 6: past its grace a draining layer's sim asks the director to move its free
    /// players out, a few per round, and asks a refused one again only later.
    #[test]
    fn a_draining_layer_moves_its_free_players_out_a_few_at_a_time() {
        let mut world = world_with_spawns_in(settings(MANY, 20), Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        for number in 0..6 {
            join(&mut world, 100 + number, SPOT_X);
        }
        let busy = world.player_by_number(100).expect("player");
        world
            .world
            .get_mut::<Player>(busy)
            .expect("player")
            .combat
            .hit(NOW, false);
        world.drain_round(NOW);
        assert!(world.take_layer_work().is_empty(), "not moving out yet");
        world.layer_status(&LayerStatus {
            draining: vec![2],
            moving_out: vec![2],
        });
        world.drain_round(NOW);
        assert!(world.take_layer_work().is_empty(), "another layer drains");
        world.layer_status(&LayerStatus {
            draining: vec![1],
            moving_out: vec![1],
        });
        world.drain_round(NOW);
        let first = world.take_layer_work();
        assert_eq!(first.len(), DRAIN_MOVES_PER_ROUND);
        for work in &first {
            let super::super::shard_invites::LayerWork::Move { request, .. } = work else {
                panic!("a move: {work:?}");
            };
            assert!(request.drain);
            assert_eq!(request.from, 1);
        }
        world.drain_round(NOW + 500);
        assert!(world.take_layer_work().is_empty(), "one round per second");
        world.drain_round(NOW + 1_000);
        let second = world.take_layer_work();
        assert_eq!(second.len(), 1, "the rest but the fighting player");
        // A refused move out goes to the player without a line.
        let super::super::shard_invites::LayerWork::Move { connection, .. } = &second[0] else {
            panic!("a move");
        };
        world.layer_move_answered(
            connection,
            Ok(LayerMoveReply::Refused {
                reason: "No room.".to_owned(),
            }),
            spot(),
        );
        world.drain_round(NOW + 2_000);
        assert!(world.take_layer_work().is_empty());
    }

    /// t-09: players past the border, on a layer-1 sim whose neighbour is full.
    fn overflow_world(players: u64) -> SimWorld {
        let mut world = world_with_spawns_in(settings(MANY, 20), Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        for number in 0..players {
            join(&mut world, 100 + number, BORDER_X + 50.0);
        }
        world
    }

    fn overflow_asks(world: &mut SimWorld) -> Vec<(ConnectionRef, LayerMove)> {
        world
            .take_layer_work()
            .into_iter()
            .map(|work| match work {
                super::super::shard_invites::LayerWork::Move {
                    connection,
                    request,
                } => (connection, request),
                other => panic!("a move: {other:?}"),
            })
            .collect()
    }

    /// t-09: a border handoff refused by a full sim leads to one overflow ask (a drain ask
    /// from an open layer: the director picks the layer, no cooldown), asked again only after
    /// the retry time; a refusal keeps the player here without a line, a grant moves it as a
    /// layer move.
    #[test]
    fn a_full_border_refusal_asks_once_for_another_layer() {
        let mut world = overflow_world(1);
        let mover = connection(100);
        let first = tick(&mut world, NOW);
        assert_eq!(first.handoffs.len(), 1);
        assert_eq!(first.handoffs[0].target, slot("sim-b"));
        assert_eq!(
            world.handoff_done(&mover, false, NOW),
            crate::world::HandoffEnd::Kept
        );
        world.overflow_round(NOW);
        assert!(world.take_layer_work().is_empty(), "no full refusal yet");
        world.handoff_refused_full(&mover, NOW);
        world.overflow_round(NOW);
        let asks = overflow_asks(&mut world);
        assert_eq!(asks.len(), 1);
        let (connection_of, request) = &asks[0];
        assert_eq!(*connection_of, mover);
        assert!(request.drain);
        assert_eq!(request.from, 1);
        assert!((request.position.x - (BORDER_X + 50.0)).abs() < 1.0);
        // The handoff waits for the director's answer.
        assert!(tick(&mut world, NOW + 1_000).handoffs.is_empty());
        world.layer_move_answered(
            &mover,
            Ok(LayerMoveReply::Refused {
                reason: "No other shard has room here; you stay for now.".to_owned(),
            }),
            spot(),
        );
        assert!(answers(&mut world, 100).is_empty(), "no line");
        // Today's retries go on; their refusals ask again only after the retry time.
        let mut now = NOW + 2_000;
        while now < NOW + OVERFLOW_RETRY_MS {
            world.handoff_refused_full(&mover, now);
            world.overflow_round(now);
            assert!(world.take_layer_work().is_empty(), "one ask per {OVERFLOW_RETRY_MS} ms");
            now += 1_000;
        }
        world.handoff_refused_full(&mover, now);
        world.overflow_round(now);
        let again = overflow_asks(&mut world);
        assert_eq!(again.len(), 1);
        world.layer_move_answered(
            &mover,
            Ok(LayerMoveReply::Go {
                sim: slot("l2-sim-b"),
            }),
            spot(),
        );
        assert!(answers(&mut world, 100).is_empty(), "the loading screen says it");
        tick(&mut world, now + 1);
        let moved = tick(&mut world, now + 1 + PHASING_BEFORE_HANDOFF_MS).handoffs;
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].target, slot("l2-sim-b"));
        assert!(moved[0].offer.layer_move);
        assert!((moved[0].offer.position.x - (BORDER_X + 50.0)).abs() < 1.0);
    }

    /// t-09: a sim asks for a few players per round only, so a crowd at a full border does not
    /// stampede the director.
    #[test]
    fn overflow_asks_go_a_few_per_round() {
        let mut world = overflow_world(6);
        for number in 0..6 {
            world.handoff_refused_full(&connection(100 + number), NOW);
        }
        world.overflow_round(NOW);
        assert_eq!(overflow_asks(&mut world).len(), OVERFLOW_MOVES_PER_ROUND);
        for number in 0..6 {
            world.handoff_refused_full(&connection(100 + number), NOW + 500);
        }
        world.overflow_round(NOW + 500);
        assert!(world.take_layer_work().is_empty(), "one round per second");
        world.overflow_round(NOW + 1_000);
        assert_eq!(overflow_asks(&mut world).len(), 2, "the rest");
    }

    /// t-09: a player in a fight, dead, or back on its own side is not asked; with the
    /// switch off nobody is; a busy player is asked once it is free.
    #[test]
    fn busy_players_and_the_off_switch_keep_todays_retries() {
        let mut world = overflow_world(3);
        let fighter = world.player_by_number(100).expect("player");
        world
            .world
            .get_mut::<Player>(fighter)
            .expect("player")
            .combat
            .hit(NOW, false);
        let dead = world.player_by_number(101).expect("player");
        let mut vitals = world.world.get_mut::<Vitals>(dead).expect("vitals");
        let max = vitals.health.max();
        vitals.health.take(max);
        join(&mut world, 200, SPOT_X);
        for number in [100, 101, 200] {
            world.handoff_refused_full(&connection(number), NOW);
        }
        world.overflow_round(NOW);
        assert!(world.take_layer_work().is_empty());
        // The fighter's fight ends; its renewed refusal asks then.
        world
            .world
            .get_mut::<Player>(fighter)
            .expect("player")
            .combat = Default::default();
        world.handoff_refused_full(&connection(100), NOW + 1_000);
        world.overflow_round(NOW + 1_000);
        assert_eq!(overflow_asks(&mut world).len(), 1);
        let mut off = world_with_spawns_in(
            WorldSettings {
                layer_overflow: false,
                ..settings(MANY, 20)
            },
            Vec::new(),
        );
        off.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut off, 100, BORDER_X + 50.0);
        off.handoff_refused_full(&connection(100), NOW);
        off.overflow_round(NOW);
        assert!(off.take_layer_work().is_empty(), "switched off");
    }

    fn say_as(world: &mut SimWorld, number: u64, line: &str) -> Option<GmChat> {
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

    #[test]
    fn layer_lines_read() {
        assert_eq!(read_pick("!layer"), Some(Ok(LayerPick::List)));
        assert_eq!(read_pick("  !LAYERS "), Some(Ok(LayerPick::List)));
        assert_eq!(read_pick("!layer 3"), Some(Ok(LayerPick::To(3))));
        assert_eq!(read_pick("!layer 0"), Some(Err(PICK_USAGE.to_owned())));
        assert_eq!(read_pick("!layer two"), Some(Err(PICK_USAGE.to_owned())));
        assert_eq!(read_pick("!layer 2 3"), Some(Err(PICK_USAGE.to_owned())));
        assert_eq!(read_pick("!layered"), None);
        assert_eq!(read_pick("/layer"), None);
        assert_eq!(read_pick("layer 2"), None);
        assert_eq!(read_pick("!shard 2"), None);
    }

    /// Esc menu layers: a feedback form of a player here asks the director for the list, as
    /// `!layer` does; an unknown connection gets nothing.
    #[test]
    fn a_feedback_form_asks_for_the_layer_list() {
        const PLAYER: u64 = 42;
        let mut world = gm_world();
        join(&mut world, PLAYER, SPOT_X);
        let Some(GmChat::LayerList(query)) = world.feedback_layer_list(&connection(PLAYER)) else {
            panic!("a list query");
        };
        assert_eq!((query.layer, query.position.x), (1, SPOT_X));
        assert_eq!(world.feedback_layer_list(&connection(PLAYER + 1)), None);
    }

    /// Layer pick: a player's `!layer` asks the director for the list, `!layer N` for a
    /// picked move (no game master's exemption) after the channel; a fight, the own layer or
    /// a bad number are answered here; the line is no chat.
    #[test]
    fn a_player_lists_and_picks_layers_by_chat() {
        const PLAYER: u64 = 42;
        let mut world = gm_world();
        join(&mut world, PLAYER, SPOT_X);
        let Some(GmChat::LayerList(query)) = say_as(&mut world, PLAYER, "!layer") else {
            panic!("a list query");
        };
        assert_eq!(query.layer, 1);
        assert_eq!(query.position.x, SPOT_X);
        let Some(GmChat::Layer(request)) = say_as(&mut world, PLAYER, "!layer 2") else {
            panic!("a director request");
        };
        assert!(request.pick);
        assert!(!request.game_master);
        assert!(!request.drain);
        assert_eq!((request.from, request.to), (1, 2));
        assert_eq!(
            answers(&mut world, PLAYER)
                .into_iter()
                .map(|line| line.body)
                .collect::<Vec<_>>(),
            ["Changing to layer 2; stand still."]
        );
        let line = |world: &mut SimWorld, said: &str| {
            assert_eq!(say_as(world, PLAYER, said), Some(GmChat::Answered));
            answers(world, PLAYER)
                .into_iter()
                .map(|line| line.body)
                .collect::<Vec<_>>()
        };
        assert_eq!(line(&mut world, "!layer 1"), ["You are on layer 1 already."]);
        assert_eq!(line(&mut world, "!layer x"), [PICK_USAGE]);
        let entity = world.player_by_number(PLAYER).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .combat
            .hit(NOW, false);
        assert_eq!(line(&mut world, "!layer 2"), [CANNOT_MOVE_NOW]);
        // A game master's pick has no cooldown (the director reads `game_master`).
        let Some(GmChat::Layer(master)) = say(&mut world, "!layer 2") else {
            panic!("a director request");
        };
        assert!(master.pick && master.game_master);
        // Not in the open world: no layers.
        let mut lone = world_with_spawns_in(settings(MANY, MAX_PLAYERS), Vec::new());
        join(&mut lone, PLAYER, SPOT_X);
        assert_eq!(line(&mut lone, "!layer"), [NO_LAYERS_HERE]);
    }

    #[test]
    fn the_layer_list_reads_as_lines() {
        let row = |layer: u16, players: u32, here: Option<(u32, u32)>, draining: bool| {
            nw_bus::LayerRow {
                layer,
                players,
                here,
                soft: 50,
                draining,
            }
        };
        let list = LayerList {
            rows: vec![
                row(1, 120, Some((48, 70)), false),
                row(2, 30, Some((55, 70)), false),
                row(3, 200, Some((70, 70)), false),
                row(4, 0, None, false),
                row(5, 9, Some((9, 70)), true),
            ],
        };
        assert_eq!(
            SimWorld::layer_list_lines(Ok(list), 1),
            [
                "Layers (you are on layer 1):",
                "Layer 1: 120 players, open here (48/70)  <- you",
                "Layer 2: 30 players, busy here (55/70)",
                "Layer 3: 200 players, FULL here (70/70)",
                "Layer 4: 0 players, no server here",
                "Layer 5: 9 players, closing",
                "Type !layer <number> to change layer (out of combat).",
            ]
        );
        assert_eq!(
            SimWorld::layer_list_lines(Err("timed out".to_owned()), 1),
            ["The director did not answer: timed out"]
        );
        assert_eq!(
            SimWorld::layer_list_lines(Ok(LayerList::default()), 1).len(),
            1
        );
    }

    /// Slice 6: `!shard drain <layer>` and `!shard open <layer>` ask the director.
    #[test]
    fn shard_drain_and_open_ask_the_director() {
        let mut world = gm_world();
        assert_eq!(
            say(&mut world, "!shard drain 2"),
            Some(GmChat::LayerDrain(nw_bus::LayerDrain {
                layer: 2,
                draining: true
            }))
        );
        assert_eq!(
            say(&mut world, "!shard open 2"),
            Some(GmChat::LayerDrain(nw_bus::LayerDrain {
                layer: 2,
                draining: false
            }))
        );
    }

    /// `!tp <player>` to a player on another layer moves the game master into that layer at the
    /// player; on its own layer the teleport does it.
    #[test]
    fn tp_follows_a_player_into_another_layer() {
        let mut world = gm_world();
        let at = nw_bus::Point {
            x: 3000.0,
            y: 500.0,
            z: 0.0,
        };
        let reply = |layer: u16| nw_bus::GmForwardReply {
            sim: slot("l2-sim-b").id,
            lines: Vec::new(),
            at: Some(at),
            layer: Some(layer),
        };
        let request = world
            .gm_forward_answered(&connection(GM), true, Some(reply(2)), NOW)
            .expect("a layer move");
        assert_eq!((request.from, request.to, request.position), (1, 2, at));
        assert!(request.game_master);
        assert_eq!(
            bodies(&mut world),
            ["Following to layer 2, server l2-sim-b."]
        );
        // A granted follow arrives at the player.
        world.layer_move_answered(
            &connection(GM),
            Ok(LayerMoveReply::Go {
                sim: slot("l2-sim-b"),
            }),
            at,
        );
        tick(&mut world, NOW + 1);
        let start = tick(&mut world, NOW + 1 + PHASING_BEFORE_HANDOFF_MS).handoffs;
        assert_eq!(start.len(), 1);
        assert_eq!(start[0].offer.position, at);
        let mut same = gm_world();
        assert_eq!(
            same.gm_forward_answered(&connection(GM), true, Some(reply(1)), NOW),
            None
        );
    }
}
