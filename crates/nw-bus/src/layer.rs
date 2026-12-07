// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T060): layers, several copies of the open world under one world id (the client's
//! "shards"). Each open-map sim belongs to one layer ([`crate::SimHeartbeat::layer`]); the
//! director keeps one cell table per layer ([`crate::CellTable::layer`]) and places each login
//! on a layer. A game master moves between layers with [`LayerMove`].

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::id::BusId;
use crate::message::{Point, SimSlot};

/// The layer of a world with one layer, and of every sim that names none.
pub const FIRST_LAYER: u16 = 1;

/// [`FIRST_LAYER`], for `serde` defaults.
pub const fn first_layer() -> u16 {
    FIRST_LAYER
}

/// Sim to director, request/reply: move a player to another layer at the same spot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayerMove {
    /// The character.
    pub character: Uuid,
    /// The layer it is on.
    pub from: u16,
    /// The layer it goes to.
    pub to: u16,
    /// Where it stands (and appears).
    pub position: Point,
    /// Whether a game master asks: no switch cooldown.
    #[serde(default)]
    pub game_master: bool,
    /// Undying (T060, slice 6): a draining layer's sim moves its player out: the director
    /// picks the layer (`to` is not read), with no cooldown.
    #[serde(default)]
    pub drain: bool,
    /// Undying (layer pick): the player picked the layer by hand (`!layer N`): the director
    /// holds it to the pick cooldown, not the shard invite's.
    #[serde(default)]
    pub pick: bool,
}

/// Undying (layer pick): sim to director, request/reply ([`LayerList`]): the layers and how full
/// they are, for a player at `position` on `layer`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayerListQuery {
    /// Where the player stands.
    pub position: Point,
    /// The player's layer.
    pub layer: u16,
}

/// The answer to [`LayerListQuery`], lowest layer first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerList {
    /// One row per live layer.
    pub rows: Vec<LayerRow>,
}

/// One layer of a [`LayerList`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerRow {
    /// The layer.
    pub layer: u16,
    /// Players (and admits in flight) on all its open-map sims.
    pub players: u32,
    /// Its sim that owns the asked spot: players there and its hard cap; `None` without one.
    pub here: Option<(u32, u32)>,
    /// The soft cap of that sim (the hard cap when lower or unset).
    pub soft: u32,
    /// The layer drains: it takes no new player.
    pub draining: bool,
}

/// Undying (T060, slice 6): sim to director, request/reply (a `String` line): a game master
/// opens or drains a layer. A draining layer takes no new player; after the director's grace
/// its sims move their players to the other layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerDrain {
    /// The layer.
    pub layer: u16,
    /// Drain (`true`) or open again.
    pub draining: bool,
}

/// Undying (T060, slice 6): director to every sim, each second: the draining layers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerStatus {
    /// The layers that take no new player.
    pub draining: Vec<u16>,
    /// The draining layers past their grace: their sims move their players out.
    pub moving_out: Vec<u16>,
}

/// The answer to [`LayerMove`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LayerMoveReply {
    /// The area sim of layer `to` that owns the spot takes the player.
    Go {
        /// The taker.
        sim: SimSlot,
    },
    /// No move.
    Refused {
        /// Why, for the player.
        reason: String,
    },
}

/// Director to the social service, request/reply: where the other online members of a
/// character's group are, and (slice 4) its friends and company members online.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSimsQuery {
    /// The character.
    pub character: Uuid,
}

/// The answer to [`GroupSimsQuery`]: each other online member and its sim; empty for a
/// character in no group.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSims {
    /// The leader of the group; `None` for a character in no group.
    pub leader: Option<Uuid>,
    /// The other members online, with their sims.
    pub members: Vec<(Uuid, BusId)>,
    /// Undying (T060, slice 4): the character's friends and company members online, with their
    /// sims.
    #[serde(default)]
    pub friends: Vec<(Uuid, BusId)>,
}

/// Undying (T060, slice 5): a sim to every sim, request/reply: a call about one character of
/// another sim; only the sim that holds the character answers ([`ShardCallReply`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShardCall {
    /// The client's "Invite to Shard": a generic invite of activity `Shard` to a character on
    /// another sim; an accept moves the invited player to the inviter's layer.
    Invite(ShardInvite),
    /// The client's "Join Shard": the layer of `character`.
    Where {
        /// The character asked for.
        character: Uuid,
    },
}

/// A `Shard` invite that crosses sims.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardInvite {
    /// The invite id (`m_inviteId`).
    pub id: [u8; 16],
    /// The inviting character.
    pub inviter: Uuid,
    /// The inviter's sim, for [`ShardInviteEnd`].
    pub sim: BusId,
    /// The inviter's layer: the layer an accept moves to.
    pub layer: u16,
    /// The invited character.
    pub invitee: Uuid,
    /// The CRC-32 of the lowercase activity.
    pub activity: u32,
    /// `forwardType`.
    pub forward: u8,
}

/// The answer of the sim that holds the character of a [`ShardCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShardCallReply {
    /// The invite is in the invited player's state.
    Invited,
    /// No invite: the client's `eGenericInviteEnd` reason.
    Refused {
        /// The reason.
        reason: u32,
    },
    /// The character is on an open-world sim of `layer`.
    Layer {
        /// Its layer.
        layer: u16,
    },
}

/// Undying (T060, slice 5): the invited player's sim to every sim: a [`ShardInvite`] ended by an
/// answer of the invited player; the inviter's sim clears its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardInviteEnd {
    /// The invite id.
    pub id: [u8; 16],
    /// The inviter's sim.
    pub sim: BusId,
    /// Whether it was accepted.
    pub accepted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{decode, encode};

    fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug>(
        value: T,
    ) {
        let bytes = encode(&value).expect("encode");
        assert_eq!(decode::<T>(&bytes).expect("decode"), value);
    }

    #[test]
    fn the_layer_messages_round_trip() {
        let sim = BusId::try_from("l2-sim-1".to_owned()).expect("id");
        round_trip(LayerMove {
            character: Uuid::from_u128(1),
            from: 1,
            to: 2,
            position: Point {
                x: 1.0,
                y: 2.0,
                z: 3.0,
            },
            game_master: true,
            drain: false,
            pick: true,
        });
        round_trip(LayerListQuery {
            position: Point {
                x: 1.0,
                y: 2.0,
                z: 3.0,
            },
            layer: 2,
        });
        round_trip(LayerList {
            rows: vec![
                LayerRow {
                    layer: 1,
                    players: 80,
                    here: Some((40, 70)),
                    soft: 50,
                    draining: false,
                },
                LayerRow {
                    layer: 2,
                    players: 0,
                    here: None,
                    soft: 50,
                    draining: true,
                },
            ],
        });
        round_trip(LayerDrain {
            layer: 2,
            draining: true,
        });
        round_trip(LayerStatus {
            draining: vec![2],
            moving_out: vec![2],
        });
        round_trip(LayerMoveReply::Go {
            sim: SimSlot {
                id: sim.clone(),
                generation: 9,
            },
        });
        round_trip(LayerMoveReply::Refused {
            reason: "full".to_owned(),
        });
        round_trip(GroupSimsQuery {
            character: Uuid::from_u128(1),
        });
        round_trip(GroupSims {
            leader: Some(Uuid::from_u128(2)),
            members: vec![(Uuid::from_u128(2), sim.clone())],
            friends: vec![(Uuid::from_u128(3), sim)],
        });
        assert_eq!(first_layer(), FIRST_LAYER);
        let invite = ShardInvite {
            id: [7; 16],
            inviter: Uuid::from_u128(1),
            sim: BusId::try_from("sim-1".to_owned()).expect("id"),
            layer: 1,
            invitee: Uuid::from_u128(2),
            activity: 0x1234,
            forward: 1,
        };
        round_trip(ShardCall::Invite(invite.clone()));
        round_trip(ShardCall::Where {
            character: Uuid::from_u128(2),
        });
        round_trip(ShardCallReply::Invited);
        round_trip(ShardCallReply::Refused { reason: 1 });
        round_trip(ShardCallReply::Layer { layer: 2 });
        round_trip(ShardInviteEnd {
            id: invite.id,
            sim: invite.sim,
            accepted: true,
        });
    }
}
