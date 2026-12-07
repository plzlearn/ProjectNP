// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T060, slice 5): the client's shard buttons (layers build plan, section 2.5).
//!
//! "Invite to Shard" is a generic invite (3404) of activity `Shard` to a character on another
//! sim. The inviter's sim asks every sim ([`nw_bus::ShardCall::Invite`]); the sim that holds the
//! invited character answers. It refuses when that sim is no open-world sim, is on the
//! inviter's layer, or the player has another invite, a trade or a duel; else the invite goes
//! into the invited player's state (3408, the inviter as its participant) and the inviter's
//! sim puts it into the inviter's state too, as a local invite. A refusal or no answer is 2454
//! to the inviter. The invited player's answer (3406) ends the invite on both sims
//! ([`nw_bus::ShardInviteEnd`]; a decline is 2454 [`end::INSUFFICIENT_PARTICIPANTS`] to the
//! inviter, as a local decline). An accept asks the director for a move of the invited player
//! to the inviter's layer at its own spot ([`SimWorld::layer_move_request`]): the director
//! holds a player to one switch per cooldown and answers its refusal as a line.
//!
//! "Join Shard" is most likely 6386 `JoinCharacterPhase`, whose layout no capture shows
//! ([`nw_messages::social::players::JoinPhaseCall`]). A body that reads as one of the known
//! character layouts asks every sim for that character's layer
//! ([`nw_bus::ShardCall::Where`]) and then the director for the move; every body is logged
//! with its bytes for the capture.

use std::collections::HashMap;

use bevy_ecs::entity::Entity;
use nw_bus::{
    BusId, ConnectionRef, LayerMove, ShardCall, ShardCallReply, ShardInvite, ShardInviteEnd,
};
use nw_messages::generic_invite::{
    GenericInviteState, InviteDetails, InviteExpiry, InviteParticipant, NO_PLATFORM, end,
};
use nw_messages::social::players::JoinPhaseCall;
use nw_messages::wire::RAW_ID_LEN;
use uuid::Uuid;

use super::{Player, SimWorld};

/// The `GenericInvites` activity of the client's shard invite.
pub(super) const SHARD_ACTIVITY: &str = "Shard";
/// Nanoseconds per millisecond: the expiry is server nanoseconds since 2000-01-01.
const NS_PER_MS: u64 = 1_000_000;
/// The answer to a "Join Shard" whose body this sim cannot read.
pub(super) const JOIN_NOT_READ: &str =
    "Join Shard is not available yet. Ask your friend for a shard invite.";
/// The answer to a "Join Shard" for a player in no open world.
pub(super) const JOIN_NOWHERE: &str = "That player is not in the open world.";
/// The answer to a "Join Shard" for a player on the own shard.
pub(super) const JOIN_SAME: &str = "You are on that player's shard already.";

/// What the server loop does for the layers.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerWork {
    /// Ask every sim; the answer goes to [`SimWorld::shard_call_answered`].
    Call {
        /// What the answer is for.
        ask: ShardAsk,
        /// The call.
        call: ShardCall,
    },
    /// Tell every sim.
    End(ShardInviteEnd),
    /// Ask the director for this move of the player of `connection`; the answer goes to
    /// [`SimWorld::layer_move_answered`].
    Move {
        /// The player.
        connection: ConnectionRef,
        /// The move.
        request: LayerMove,
    },
}

/// What a [`ShardCall`] of this sim is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShardAsk {
    /// The shard invite of this id.
    Invite([u8; RAW_ID_LEN]),
    /// The "Join Shard" of the player of this connection.
    Where(ConnectionRef),
}

/// An invite of a player of this sim to a character of another sim.
#[derive(Debug, Clone, Copy)]
struct OutInvite {
    /// The inviter's number and entity.
    inviter: (u64, Entity),
    activity: u32,
    forward: u8,
    /// Server time (ms since 2000-01-01) when it runs out.
    expires_ms: u64,
}

/// An invite of another sim's player to a player of this sim.
#[derive(Debug, Clone)]
struct InInvite {
    /// The invited player's number and entity.
    invitee: (u64, Entity),
    /// The inviter's layer.
    layer: u16,
    /// The inviter's sim.
    sim: BusId,
    activity: u32,
    expires_ms: u64,
}

/// The shard invites that cross sims.
#[derive(Debug, Default)]
pub(super) struct ShardInvites {
    out: HashMap<[u8; RAW_ID_LEN], OutInvite>,
    into: HashMap<[u8; RAW_ID_LEN], InInvite>,
}

impl ShardInvites {
    /// Whether player `number` takes part in one.
    pub(super) fn has(&self, number: u64) -> bool {
        self.out.values().any(|invite| invite.inviter.0 == number)
            || self.into.values().any(|invite| invite.invitee.0 == number)
    }
}

impl SimWorld {
    /// The layer work since the last call, for the server loop.
    pub fn take_layer_work(&mut self) -> Vec<LayerWork> {
        std::mem::take(&mut self.layer_work)
    }

    /// The connection of the player of `character`, when it is here.
    pub fn connection_of_character(&self, character: Uuid) -> Option<ConnectionRef> {
        let entity = self.player_of_character(character)?;
        self.world
            .get::<Player>(entity)
            .map(|player| player.connection.clone())
    }

    /// Player `number` (`entity`) invites `character` to its shard ([`ShardInvite`]).
    pub(super) fn send_shard_invite(
        &mut self,
        (entity, number): (Entity, u64),
        activity: u32,
        forward: u8,
        character: Uuid,
        duration_ms: u64,
    ) -> Result<(), (u32, &'static str)> {
        const NOT_ELIGIBLE: u32 = end::ELIGIBILITY_FAILED;
        if !self.area_sim() {
            return Err((NOT_ELIGIBLE, "no shards here"));
        }
        if self.player_of_character(character).is_some() {
            return Err((NOT_ELIGIBLE, "target on this shard"));
        }
        if self.busy_with(number).is_some() {
            return Err((NOT_ELIGIBLE, "inviter busy"));
        }
        let inviter = self
            .world
            .get::<Player>(entity)
            .map(|player| player.character)
            .ok_or((NOT_ELIGIBLE, "inviter gone"))?;
        let id = *Uuid::new_v4().as_bytes();
        self.shard_invites.out.insert(
            id,
            OutInvite {
                inviter: (number, entity),
                activity,
                forward,
                expires_ms: self.server_ms.saturating_add(duration_ms),
            },
        );
        self.layer_work.push(LayerWork::Call {
            ask: ShardAsk::Invite(id),
            call: ShardCall::Invite(ShardInvite {
                id,
                inviter,
                sim: self.me.id.clone(),
                layer: self.settings.layer,
                invitee: character,
                activity,
                forward,
            }),
        });
        tracing::info!(player = number, %character, "shard invite asked");
        Ok(())
    }

    /// Another sim's [`ShardCall`]: answered only when its character is here.
    pub fn shard_call_in(&mut self, call: &ShardCall) -> Option<ShardCallReply> {
        match call {
            ShardCall::Where { character } => {
                self.player_of_character(*character)?;
                Some(if self.area_sim() {
                    ShardCallReply::Layer {
                        layer: self.settings.layer,
                    }
                } else {
                    ShardCallReply::Refused {
                        reason: end::ELIGIBILITY_FAILED,
                    }
                })
            }
            ShardCall::Invite(invite) => {
                let entity = self.player_of_character(invite.invitee)?;
                Some(self.take_shard_invite(entity, invite))
            }
        }
    }

    /// The invited player `entity` gets `invite` into its state, or the refusal.
    fn take_shard_invite(&mut self, entity: Entity, invite: &ShardInvite) -> ShardCallReply {
        let refuse = |why: &str| {
            tracing::info!(invitee = %invite.invitee, why, "shard invite refused");
            ShardCallReply::Refused {
                reason: end::ELIGIBILITY_FAILED,
            }
        };
        let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) else {
            return refuse("invitee gone");
        };
        if !self.area_sim() {
            return refuse("invitee in no open world");
        }
        if invite.layer == self.settings.layer {
            return refuse("same shard");
        }
        if self.busy_with(number).is_some() {
            return refuse("invitee busy");
        }
        let Some(duration_ms) = self
            .content
            .invites
            .activity(invite.activity)
            .map(|rules| rules.duration_ms)
        else {
            return ShardCallReply::Refused {
                reason: end::SYSTEM_ERROR,
            };
        };
        let expires_ms = self.server_ms.saturating_add(duration_ms);
        self.shard_invites.into.insert(
            invite.id,
            InInvite {
                invitee: (number, entity),
                layer: invite.layer,
                sim: invite.sim.clone(),
                activity: invite.activity,
                expires_ms,
            },
        );
        let state = invite_state(
            invite.id,
            invite.activity,
            invite.forward,
            invite.inviter,
            expires_ms,
        );
        self.put_invite_state(entity, state);
        tracing::info!(
            invitee = number,
            layer = invite.layer,
            "shard invite placed"
        );
        ShardCallReply::Invited
    }

    /// The other sims' answer to a [`ShardCall`] of this sim; `None`: no sim answered.
    pub fn shard_call_answered(&mut self, ask: ShardAsk, reply: Option<ShardCallReply>) {
        match ask {
            ShardAsk::Invite(id) => {
                let Some(invite) = self.shard_invites.out.get(&id).copied() else {
                    return;
                };
                let (number, entity) = invite.inviter;
                let reason = match reply {
                    Some(ShardCallReply::Invited) => {
                        let Some(inviter) = self
                            .world
                            .get::<Player>(entity)
                            .map(|player| player.character)
                        else {
                            self.shard_invites.out.remove(&id);
                            return;
                        };
                        let state = invite_state(
                            id,
                            invite.activity,
                            invite.forward,
                            inviter,
                            invite.expires_ms,
                        );
                        self.put_invite_state(entity, state);
                        return;
                    }
                    Some(ShardCallReply::Refused { reason }) => reason,
                    Some(ShardCallReply::Layer { .. }) | None => end::ELIGIBILITY_FAILED,
                };
                self.shard_invites.out.remove(&id);
                tracing::info!(player = number, reason, "shard invite failed");
                self.invite_failed(entity, number, invite.activity, reason);
            }
            ShardAsk::Where(connection) => {
                let line = match reply {
                    Some(ShardCallReply::Layer { layer }) => {
                        let Some(&entity) = self.by_connection.get(&connection) else {
                            return;
                        };
                        match self.layer_move_request(entity, layer, None) {
                            Ok(request) => {
                                self.channel_layer_move(connection, request);
                                return;
                            }
                            Err(line) => line,
                        }
                    }
                    _ => JOIN_NOWHERE.to_owned(),
                };
                self.answer_gm_chat(&connection, vec![line]);
            }
        }
    }

    /// Player `number` (`entity`) answers a shard invite of another sim's player, when it has
    /// one; `false` otherwise.
    pub(super) fn reply_to_shard_invite(
        &mut self,
        entity: Entity,
        number: u64,
        accept: bool,
    ) -> bool {
        let Some(id) = self
            .shard_invites
            .into
            .iter()
            .find(|(_, invite)| invite.invitee.0 == number)
            .map(|(id, _)| *id)
        else {
            return false;
        };
        let Some(invite) = self.shard_invites.into.remove(&id) else {
            return false;
        };
        self.put_invite_state(entity, GenericInviteState::cleared());
        self.layer_work.push(LayerWork::End(ShardInviteEnd {
            id,
            sim: invite.sim.clone(),
            accepted: accept,
        }));
        tracing::info!(
            invitee = number,
            accept,
            layer = invite.layer,
            "shard invite answered"
        );
        if !accept {
            return true;
        }
        if invite.expires_ms <= self.server_ms {
            self.invite_failed(entity, number, invite.activity, end::ELIGIBILITY_FAILED);
            return true;
        }
        let Some(connection) = self
            .world
            .get::<Player>(entity)
            .map(|player| player.connection.clone())
        else {
            return true;
        };
        match self.layer_move_request(entity, invite.layer, None) {
            Ok(request) => self.channel_layer_move(connection, request),
            Err(line) => {
                self.invite_failed(entity, number, invite.activity, end::ELIGIBILITY_FAILED);
                self.answer_gm_chat(&connection, vec![line]);
            }
        }
        true
    }

    /// The invited player's sim ended a shard invite of this sim.
    pub fn shard_invite_ended(&mut self, ended: &ShardInviteEnd) {
        if ended.sim != self.me.id {
            return;
        }
        let Some(invite) = self.shard_invites.out.remove(&ended.id) else {
            return;
        };
        let (number, entity) = invite.inviter;
        self.put_invite_state(entity, GenericInviteState::cleared());
        if !ended.accepted {
            self.invite_failed(
                entity,
                number,
                invite.activity,
                end::INSUFFICIENT_PARTICIPANTS,
            );
        }
    }

    /// Clears the shard invites that ran out by now.
    pub(super) fn expire_shard_invites(&mut self) {
        let now_ms = self.server_ms;
        let out: Vec<_> = self
            .shard_invites
            .out
            .iter()
            .filter(|(_, invite)| invite.expires_ms <= now_ms)
            .map(|(id, invite)| (*id, invite.inviter.1))
            .collect();
        let into: Vec<_> = self
            .shard_invites
            .into
            .iter()
            .filter(|(_, invite)| invite.expires_ms <= now_ms)
            .map(|(id, invite)| (*id, invite.invitee.1))
            .collect();
        for (id, entity) in out {
            self.shard_invites.out.remove(&id);
            self.put_invite_state(entity, GenericInviteState::cleared());
        }
        for (id, entity) in into {
            self.shard_invites.into.remove(&id);
            self.put_invite_state(entity, GenericInviteState::cleared());
        }
    }

    /// Player `number` left: its shard invites end (an invited player's as a decline).
    pub(super) fn shard_invites_left(&mut self, number: u64) {
        self.shard_invites
            .out
            .retain(|_, invite| invite.inviter.0 != number);
        let gone: Vec<_> = self
            .shard_invites
            .into
            .iter()
            .filter(|(_, invite)| invite.invitee.0 == number)
            .map(|(id, invite)| (*id, invite.sim.clone()))
            .collect();
        for (id, sim) in gone {
            self.shard_invites.into.remove(&id);
            self.layer_work.push(LayerWork::End(ShardInviteEnd {
                id,
                sim,
                accepted: false,
            }));
        }
    }

    /// Undying (T060): a "Join Shard" call (6386) of the player of `connection`
    /// ([`JoinPhaseCall`], Inferred layout): its bytes go to the log; a readable one asks for the
    /// character's layer.
    pub fn join_shard_call(&mut self, connection: &ConnectionRef, body: &[u8]) {
        let call = JoinPhaseCall::decode(body);
        let bytes: String = body.iter().map(|byte| format!("{byte:02x}")).collect();
        tracing::info!(read = call.is_some(), body = %bytes, "join shard call (6386)");
        let line = match call {
            None => JOIN_NOT_READ,
            Some(call) => {
                let character = Uuid::from_bytes(call.character);
                if self.player_of_character(character).is_some() {
                    JOIN_SAME
                } else if !self.area_sim() {
                    super::layers::NO_LAYERS_HERE
                } else {
                    self.layer_work.push(LayerWork::Call {
                        ask: ShardAsk::Where(connection.clone()),
                        call: ShardCall::Where { character },
                    });
                    return;
                }
            }
        };
        self.answer_gm_chat(connection, vec![line.to_owned()]);
    }
}

/// The state of a shard invite `id` of `inviter`, running out at `expires_ms`.
fn invite_state(
    id: [u8; RAW_ID_LEN],
    activity: u32,
    forward: u8,
    inviter: Uuid,
    expires_ms: u64,
) -> GenericInviteState {
    GenericInviteState {
        invite_id: Some(id),
        details: Some(InviteDetails {
            activity,
            forward,
            participants: vec![InviteParticipant {
                character: *inviter.as_bytes(),
                platform: NO_PLATFORM,
                platform_id: Vec::new(),
            }],
            expiry: InviteExpiry {
                word: 0,
                since_2000_ns: expires_ms.saturating_mul(NS_PER_MS),
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nw_formats::objectstream::lowercase_crc32;
    use nw_messages::generic_invite::{GENERIC_INVITE_COMPONENT, InviteCall};
    use nw_messages::{BundleMember, EconomyMessage, FacetHeader, MemberState, ServerMessage};

    use super::*;
    use crate::invite_rules::{InviteActivity, InviteRules};
    use crate::player_content::PlayerContent;
    use crate::world::WorldSettings;
    use crate::world::tests::{
        MANY, MAX_PLAYERS, NOW, connection, join, settings, slot, table, world_with_spawns_in,
    };

    const INVITER: u64 = 1;
    const INVITEE: u64 = 2;
    const SHARD_MS: u64 = 30_000;
    const FORWARD: u8 = 1;

    fn shard() -> u32 {
        lowercase_crc32(SHARD_ACTIVITY)
    }

    /// An area sim of `layer` with the shard rule and player `number` at x 100.
    fn area(layer: u16, name: &str, number: u64) -> SimWorld {
        let mut world = world_with_spawns_in(
            WorldSettings {
                layer,
                ..settings(MANY, MAX_PLAYERS)
            },
            Vec::new(),
        );
        world.me = slot(name);
        world.content = Arc::new(PlayerContent {
            invites: InviteRules::of([InviteActivity {
                name: SHARD_ACTIVITY.to_owned(),
                duration_ms: SHARD_MS,
                max_distance_m: 0.0,
            }]),
            ..PlayerContent::default()
        });
        let mut own = table(&[name]);
        own.layer = layer;
        world.set_table(&own).expect("table");
        join(&mut world, number, 100.0);
        world
    }

    fn character(world: &mut SimWorld, number: u64) -> Uuid {
        let entity = world.player_by_number(number).expect("player");
        world.world.get::<Player>(entity).expect("player").character
    }

    fn invite(world: &mut SimWorld, target: Uuid) {
        let entity = world.player_by_number(INVITER).expect("inviter");
        let call = InviteCall::Send {
            header: FacetHeader::of(GENERIC_INVITE_COMPONENT, INVITER),
            activity: shard(),
            forward: FORWARD,
            target: target.hyphenated().to_string().into_bytes(),
        };
        world.invite_call(entity, &call);
    }

    fn reply(world: &mut SimWorld, accept: bool) {
        let entity = world.player_by_number(INVITEE).expect("invitee");
        let call = InviteCall::Reply {
            header: FacetHeader::of(GENERIC_INVITE_COMPONENT, INVITEE),
            accept,
        };
        world.invite_call(entity, &call);
    }

    fn states(world: &mut SimWorld, number: u64) -> Vec<GenericInviteState> {
        let entity = world.player_by_number(number).expect("player");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .extra_members
            .iter()
            .filter_map(|member: &BundleMember| match &member.state {
                MemberState::GenericInvite(state) => Some(state.clone()),
                _ => None,
            })
            .collect()
    }

    /// The 2454 reasons to player `number` (its chat lines are skipped).
    fn failures(world: &mut SimWorld, number: u64) -> Vec<u32> {
        world
            .take_messages()
            .iter()
            .filter(|out| out.connection == connection(number))
            .flat_map(|out| &out.envelopes)
            .filter_map(|bytes| {
                let envelope = nw_reflect::Envelope::decode(bytes).ok()?;
                match ServerMessage::from_envelope(&envelope)? {
                    Ok(ServerMessage::Economy(EconomyMessage::InviteFailed(failed))) => {
                        Some(failed.reason)
                    }
                    _ => None,
                }
            })
            .collect()
    }

    /// The layer work of a layer move's channel (l-07): nothing while it kneels, the director's
    /// ask at its end.
    fn after_the_channel(world: &mut SimWorld) -> Vec<LayerWork> {
        let channel_ms = world.content.travel.channel_ms;
        world.tick_travel(NOW);
        assert!(world.take_layer_work().is_empty(), "kneels first");
        world.tick_travel(NOW + channel_ms);
        world.take_layer_work()
    }

    /// The one bus call of `world`.
    fn the_call(world: &mut SimWorld) -> (ShardAsk, ShardCall) {
        match world.take_layer_work().as_slice() {
            [LayerWork::Call { ask, call }] => (ask.clone(), call.clone()),
            other => panic!("one call: {other:?}"),
        }
    }

    /// An invite crosses to the invited player's sim on another layer; the accept there asks
    /// the director for the move to the inviter's layer (a player's move: with the cooldown),
    /// and the inviter's state is cleared when that sim tells the end.
    #[test]
    fn a_shard_invite_crosses_sims_and_an_accept_moves_to_the_inviters_layer() {
        let mut first = area(1, "sim-a", INVITER);
        let mut second = area(2, "l2-sim-a", INVITEE);
        let target = character(&mut second, INVITEE);
        invite(&mut first, target);
        assert!(failures(&mut first, INVITER).is_empty());
        let (ask, call) = the_call(&mut first);
        let ShardCall::Invite(sent) = &call else {
            panic!("an invite");
        };
        assert_eq!((sent.layer, sent.invitee), (1, target));
        assert_eq!(sent.sim, slot("sim-a").id);
        // A sim without the character does not answer.
        assert_eq!(first.shard_call_in(&call), None);
        let answer = second.shard_call_in(&call);
        assert_eq!(answer, Some(ShardCallReply::Invited));
        let placed = states(&mut second, INVITEE);
        let details = placed[0].details.clone().expect("details");
        assert_eq!(details.activity, shard());
        assert_eq!(
            details.participants[0].character,
            *character(&mut first, INVITER).as_bytes()
        );
        first.shard_call_answered(ask, answer);
        assert_eq!(
            states(&mut first, INVITER).len(),
            1,
            "the inviter's state too"
        );
        reply(&mut second, true);
        assert_eq!(
            states(&mut second, INVITEE).last(),
            Some(&GenericInviteState::cleared())
        );
        let work = second.take_layer_work();
        let [LayerWork::End(ended)] = work.as_slice() else {
            panic!("the end: {work:?}");
        };
        let moves = after_the_channel(&mut second);
        let [
            LayerWork::Move {
                connection: moved,
                request,
            },
        ] = moves.as_slice()
        else {
            panic!("the move: {moves:?}");
        };
        assert!(ended.accepted);
        assert_eq!(*moved, connection(INVITEE));
        assert_eq!((request.from, request.to), (2, 1));
        assert!(!request.game_master, "the director's cooldown holds");
        first.shard_invite_ended(ended);
        assert_eq!(
            states(&mut first, INVITER).last(),
            Some(&GenericInviteState::cleared())
        );
        assert!(failures(&mut first, INVITER).is_empty());
    }

    /// A decline is 2454 to the inviter; an invite to the own layer, a busy player or nobody
    /// fails at the inviter.
    #[test]
    fn a_decline_or_a_refusal_fails_at_the_inviter() {
        let mut first = area(1, "sim-a", INVITER);
        let mut second = area(2, "l2-sim-a", INVITEE);
        invite(&mut first, character(&mut second, INVITEE));
        let (ask, call) = the_call(&mut first);
        let answer = second.shard_call_in(&call);
        first.shard_call_answered(ask, answer);
        reply(&mut second, false);
        let work = second.take_layer_work();
        let [LayerWork::End(ended)] = work.as_slice() else {
            panic!("only the end: {work:?}");
        };
        first.shard_invite_ended(ended);
        assert_eq!(
            failures(&mut first, INVITER),
            vec![end::INSUFFICIENT_PARTICIPANTS]
        );
        // The same layer on another sim refuses.
        let mut same = area(1, "sim-b", INVITEE);
        invite(&mut first, character(&mut same, INVITEE));
        let (ask, call) = the_call(&mut first);
        let answer = same.shard_call_in(&call);
        assert_eq!(
            answer,
            Some(ShardCallReply::Refused {
                reason: end::ELIGIBILITY_FAILED
            })
        );
        first.shard_call_answered(ask, answer);
        assert_eq!(failures(&mut first, INVITER), vec![end::ELIGIBILITY_FAILED]);
        // Nobody answers (offline).
        invite(&mut first, Uuid::from_u128(77));
        let (ask, _) = the_call(&mut first);
        first.shard_call_answered(ask, None);
        assert_eq!(failures(&mut first, INVITER), vec![end::ELIGIBILITY_FAILED]);
        // A player of this sim is on this shard.
        join(&mut first, 3, 120.0);
        let here = character(&mut first, 3);
        invite(&mut first, here);
        assert!(first.take_layer_work().is_empty());
        assert_eq!(failures(&mut first, INVITER), vec![end::ELIGIBILITY_FAILED]);
    }

    /// An accept in a fight is refused at once with 2454 and a line; nothing reaches the
    /// director.
    #[test]
    fn an_accept_in_a_fight_moves_nobody() {
        let mut first = area(1, "sim-a", INVITER);
        let mut second = area(2, "l2-sim-a", INVITEE);
        invite(&mut first, character(&mut second, INVITEE));
        let (_, call) = the_call(&mut first);
        second.shard_call_in(&call);
        let entity = second.player_by_number(INVITEE).expect("invitee");
        second
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .combat
            .hit(NOW, false);
        reply(&mut second, true);
        let work = second.take_layer_work();
        assert!(matches!(work.as_slice(), [LayerWork::End(_)]), "{work:?}");
        assert_eq!(
            failures(&mut second, INVITEE),
            vec![end::ELIGIBILITY_FAILED]
        );
    }

    /// "Join Shard": a readable body asks every sim for the character's layer, and the answer
    /// asks the director for the move; an unreadable one is answered with a line.
    #[test]
    fn join_shard_asks_for_the_layer_then_the_move() {
        let mut first = area(1, "sim-a", INVITER);
        let mut second = area(2, "l2-sim-a", INVITEE);
        let target = character(&mut second, INVITEE);
        let mut writer = nw_messages::wire::Writer::new();
        FacetHeader::of(0, INVITER).write(&mut writer);
        let mut body = writer.finish();
        body.push(5);
        body.extend_from_slice(target.as_bytes());
        first.join_shard_call(&connection(INVITER), &body);
        let (ask, call) = the_call(&mut first);
        assert_eq!(call, ShardCall::Where { character: target });
        let mut holder = second;
        let answer = holder.shard_call_in(&call);
        assert_eq!(answer, Some(ShardCallReply::Layer { layer: 2 }));
        first.shard_call_answered(ask, answer);
        let work = after_the_channel(&mut first);
        let [LayerWork::Move { request, .. }] = work.as_slice() else {
            panic!("a move: {work:?}");
        };
        assert_eq!((request.from, request.to), (1, 2));
        first.join_shard_call(&connection(INVITER), &[1, 2, 3]);
        assert!(first.take_layer_work().is_empty());
    }
}
