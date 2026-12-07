// SPDX-License-Identifier: AGPL-3.0-or-later
//! Other players' states at the half tick. Retail sent a player's states to the players who
//! see it on a steady 16 ms beat: a new state number came with each input record of its client
//! (33 or 50 ms), the first state of a new number reached a viewer 12 ms (median) after the
//! player's own record, and the gaps between states were 12 to 16 ms in 66 % of them, under
//! 8 ms in under 1 % (Observed, 2026-11-18 timing study of 398 ledgers). The viewer's client
//! sets its delay for another player from the gaps between that player's arrivals
//! (`FUN_144873bf0`, `FUN_144872440`, RTT study 2026-11-18). Ours built a player's state once per
//! tick, and then sent each new state at its input and once more 16 ms later: a third of the
//! gaps fell under 8 ms (live 2026-11-18).
//!
//! Half a tick after each tick, the players whose input gave them a new state number since
//! that tick send it to their viewers ([`SimWorld::states_now`]); the next tick sends the next
//! one. Only players' states go at the half tick: no mob, card or other entity, and no mob work.
//! The states without a change count against the next tick's budget of remote states
//! ([`super::replica`]).
//!
//! Undying (T363): the player whose state moves on at the half tick gets its own state of that
//! step at once; its client starts the server's attacks from it ([`super::slayer`]). Held for
//! the tick, it left 27 to 50 ms (median 43) after the record (live 2026-12-03). A newer record
//! after that is stepped at the tick, after the viewers' states, and the viewers get it at the
//! next half tick, as before.

use std::collections::HashMap;

use bevy_ecs::change_detection::Mut;
use nw_messages::wire::RAW_ID_LEN;
use nw_messages::{BundleGroup, MessageError, PlayerStates};
use nw_sim_core::Position;

use super::members::{OwnCard, OwnTick, log_player_state, own_group};
use super::replica::{RemoteCandidate, Replica};
use super::{
    Body, Outgoing, Player, SimWorld, Vitals, others_held, positions_only, reliable_bundles,
    replication_outgoing, sequenced_bundles,
};

/// Undying (loop1): a viewer of the half tick, with its own state of this step.
type Viewer<'w> = (Mut<'w, Player>, &'w Body, &'w Vitals, Option<BundleGroup>);

impl SimWorld {
    /// The states of the players whose input since the last tick gave them a new state number,
    /// at the half tick `now_ms` (server time `server_time`), for the players who see them:
    /// each viewer gets them in one bundle. A player whose state already moved on since its last
    /// own state waits for the tick, so each own state carries one step of its slayer state.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when a state cannot be encoded.
    pub fn states_now(
        &mut self,
        now_ms: u64,
        server_time: u64,
    ) -> Result<Vec<Outgoing>, MessageError> {
        let progression = &self.content.progression;
        let status_effects = &self.content.status_effects;
        let mut sources: Vec<(u64, Position, Replica)> = Vec::new();
        let mut own_groups: HashMap<u64, BundleGroup> = HashMap::new();
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        for (mut player, body, vitals) in query.iter_mut(&mut self.world) {
            // Undying (T363): a state the tick stepped after its viewers' states goes now.
            let behind = std::mem::take(&mut player.remote_behind);
            let new_number = player.has_new_number();
            if player.state_stepped || !(new_number || behind) {
                continue;
            }
            let position = body.motion.position();
            if new_number {
                Self::step_state(&mut player, position, now_ms, server_time);
                // Undying (T363): the own state of this step goes now, not at the tick.
                if let Some(group) = Self::own_between_ticks(
                    &mut player,
                    position,
                    vitals.spawned,
                    now_ms,
                    server_time,
                )? {
                    own_groups.insert(player.number, group);
                    player.own_state_sent = true;
                }
            } else {
                // Undying (T363): its own state went at the tick; the tick repeats it.
                player.own_state_sent = true;
            }
            player.state_stepped = true;
            // Undying (T363): the place of the state's number (the tick's, when behind).
            let position = player.state_place().unwrap_or(position);
            let source =
                Self::replica_source(&player, vitals, server_time, progression, status_effects);
            let seen = self.replica_memory.get(&player.number);
            let (replica, memory) = Replica::new(source, position, seen, server_time);
            self.replica_memory.insert(player.number, memory);
            sources.push((player.number, position, replica));
        }
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let home_world = *self.settings.world_id.as_bytes();
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        // Undying (loop1): each viewer with its own state of this step.
        let mut viewers: Vec<Viewer<'_>> = query
            .iter_mut(&mut self.world)
            .filter(|(viewer, ..)| !viewer.frozen)
            .map(|(viewer, body, vitals)| {
                let own = own_groups.remove(&viewer.number);
                (viewer, body, vitals, own)
            })
            .collect();
        // Undying (loop1): the viewers on the tick threads, as the bundles of the tick: each
        // viewer changes only its own player and reads the sources, so a chunk of viewers is
        // the same work in the same order as on one thread, and the chunks' bundles join in
        // the viewers' order.
        let threads = self
            .settings
            .tick_threads
            .min(viewers.len() / self.settings.bundle_min_players.max(1))
            .max(1);
        let views = |part: &mut [Viewer<'_>]| {
            Self::viewer_states(part, &sources, home_world, now_ms)
        };
        if threads == 1 {
            return views(&mut viewers);
        }
        if crate::tick_pool::on() {
            // Undying (t-04): small runs of viewers to whichever thread is free, in their order.
            let site = crate::tail_trace::JOIN_HALF;
            let piece = crate::tick_pool::piece(site, viewers.len(), threads);
            let mut outgoing = Vec::new();
            for part in crate::tick_pool::map_pieces(site, viewers, threads, piece, |mut part| {
                views(&mut part)
            }) {
                outgoing.extend(part?);
            }
            return Ok(outgoing);
        }
        let chunk = viewers.len().div_ceil(threads);
        let parts: Vec<Result<Vec<Outgoing>, MessageError>> = std::thread::scope(|scope| {
            let mut chunks = viewers.chunks_mut(chunk);
            let first = chunks.next();
            let spawning = std::time::Instant::now();
            let handles: Vec<_> = chunks
                .map(|part| {
                    scope.spawn(|| {
                        crate::tail_trace::pin(crate::tail_trace::Role::Work);
                        views(part)
                    })
                })
                .collect();
            crate::tail_trace::spawned(spawning);
            let mut parts = vec![first.map_or_else(|| Ok(Vec::new()), |part| views(part))];
            let waiting = std::time::Instant::now();
            parts.extend(handles.into_iter().map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            }));
            crate::tail_trace::join_wait(crate::tail_trace::JOIN_HALF, waiting);
            parts
        });
        let mut outgoing = Vec::new();
        for part in parts {
            outgoing.extend(part?);
        }
        Ok(outgoing)
    }

    /// The half-tick bundles of `viewers`, in their order: each one's own state of this step
    /// first, then the new states of `sources` it sees.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when a state cannot be encoded.
    fn viewer_states(
        viewers: &mut [Viewer<'_>],
        sources: &[(u64, Position, Replica)],
        home_world: [u8; RAW_ID_LEN],
        now_ms: u64,
    ) -> Result<Vec<Outgoing>, MessageError> {
        let mut outgoing = Vec::new();
        for (viewer, body, vitals, own_group) in viewers.iter_mut() {
            let own = viewer.number;
            let own_at = body.motion.position();
            // Undying (T363): its own state first, in the same bundle as the others'.
            let mut groups: Vec<BundleGroup> = own_group.take().into_iter().collect();
            let others_hidden =
                positions_only() || others_held(vitals.spawned, viewer.others_due_ms, now_ms);
            for (number, position, replica) in sources
                .iter()
                .filter(|(number, ..)| *number != own && !others_hidden)
            {
                // A player without a slot yet gets its card with the tick.
                let Some(&interest) = viewer.slots.assigned().get(number) else {
                    continue;
                };
                let candidate = RemoteCandidate {
                    number: *number,
                    distance_m: own_at.horizontal_distance(*position),
                    replica,
                    new: false,
                };
                if !viewer.remote_plan.send_now(&candidate) {
                    continue;
                }
                let sight = viewer.remote_plan.sight(*number);
                let Some(group) =
                    replica.group(interest, *number, *position, false, home_world, sight)?
                else {
                    continue;
                };
                log_player_state(own, *number, &group);
                groups.push(group);
            }
            outgoing.extend(Self::remote_bundles(&mut *viewer, groups)?);
        }
        Ok(outgoing)
    }

    /// Undying (T363): the own state of `player`'s step at the half tick `now_ms` (server time
    /// `server_time`), at `position`: its number, its place and the slayer change of the step.
    /// `None` while the tick must send it: before the spawn, with the first card due or a server
    /// move.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when the state cannot be encoded.
    fn own_between_ticks(
        player: &mut Player,
        position: Position,
        spawned: bool,
        now_ms: u64,
        server_time: u64,
    ) -> Result<Option<BundleGroup>, MessageError> {
        let first_card_due = !player.own_card_sent && now_ms >= player.own_card_due_ms;
        if player.frozen
            || !spawned
            || first_card_due
            || player.moved
            || player.teleport_step.is_some()
        {
            return Ok(None);
        }
        let clock = Self::alc_clock(player, server_time);
        let slayer = player.slayer.take_due();
        if slayer.state.is_some() || slayer.slots.is_some() {
            tracing::debug!(
                player = player.number,
                half = true,
                number = ?clock.number,
                counter = ?player.input_counter,
                since_input_ms = ?player.since_input_ms(now_ms),
                state = ?slayer.state,
                time = ?slayer.time,
                slots = ?slayer.slots,
                "own slayer state"
            );
        }
        let tick = OwnTick {
            clock,
            with_position: player.refused_since_ms.is_none() || player.push.is_some(),
            clear_throttle: false,
            slayer,
            view: None,
            footing: (None, None),
            facing: None,
        };
        // Only the ALC state: every other change waits for the tick.
        let states = PlayerStates {
            character_id: *player.character.as_bytes(),
            identity: None,
            look: None,
            health: None,
            gear: None,
            achievements: None,
            objectives: None,
            progression: None,
            categorical_progression: None,
            progression_points: None,
            currency: None,
            health_change: None,
            cooldowns: None,
            entitlements: None,
            stamina: None,
            combat_status: None,
            mana: None,
        };
        let number = player.number;
        own_group(
            number,
            states,
            position,
            OwnCard::Without,
            None,
            tick,
            &mut player.own_places,
        )
    }

    /// The bundles of the remote states `groups` for `viewer`, on the replication channel.
    fn remote_bundles(
        viewer: &mut Player,
        groups: Vec<BundleGroup>,
    ) -> Result<Vec<Outgoing>, MessageError> {
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        let envelopes = sequenced_bundles(viewer, groups)?;
        Ok(replication_outgoing(&viewer.connection, reliable_bundles(), envelopes).collect())
    }
}
