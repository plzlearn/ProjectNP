// SPDX-License-Identifier: AGPL-3.0-or-later
//! Groups: invites, answers, leaving, the leader, and the group's voice channel, across sims.
//!
//! The retail flow of the captures (see `nw_messages::social::groups`): an invite of an offline
//! player gets a 3453; when an invite ends, the inviter and the invitee each get a 1677; a
//! member who leaves gets a 5283 for each other member and each other member one for it. A group
//! of one member ends. An invite ends when its inviter or invitee goes offline.
//!
//! The client shows a group from the `GroupsComponentReplicatedState` (`groupId`,
//! `inboundGroupInvites`, `outboundGroupInvites`) and the group entity
//! (`GroupDataComponentReplicatedState`), which [`crate::views`] sends. The kick vote (3498)
//! stays refused: no capture holds a vote, and its messages (`OnKickVoteInitiated`,
//! `OnKickVoteEnded`) have no captured layout.
//!
//! A role choice (5390) sets the role child of the player's member block in its group entity
//! (Observed, `raid_group_influence_race` 71.624 s and 75.675 s). A group grows into a players'
//! raid by the convert-to-raid vote (5317, 5318); the raid calls (moves 3501, swaps 541,
//! permissions 2422, kicks 3500), a raid member's invites and leave are
//! [`crate::player_raids`]; a plain group refuses the raid calls. The raids of wars and matches
//! are [`crate::raids`].
//!
//! Member positions (dots1 scan of 128 retail ledgers, client use unproven): a member's slot
//! carries an anchor (absolute child, set when the member is first seen and whenever its offset
//! leaves the byte range, with the relative child at its centre: 9,800 of 10,512 new anchors) and
//! the offset from it (relative child, one byte per axis, 127 at the anchor, 50/127 m a step:
//! 11,310 of 12,514 changes within one step of the member's own entity). The relative child
//! changes every 0.8 s (800 to 850 ms) while the member moves; a member gets the positions of the others,
//! not its own, and also when they are far away. Each member's sim sends its position
//! ([`nw_bus::SocialInput::Position`]); the other raid groups of a raid view carry none.

use nw_bus::{GroupAnswer, PlayerPosition};
use nw_db::SocialGroup;
use nw_messages::social::group_data::{
    CHOOSABLE_ROLES, MEMBER_PING_LEN, RELATIVE_CENTRE, absolute_position, relative_position,
};
use nw_messages::social::groups::{
    ERROR_INVITEE_OFFLINE, INVITE_ENDED_ANSWERED, REMOVED_LEFT, REPLY_ACCEPT,
};
use nw_messages::social::{CharacterRef, GroupCall, GroupPush, SocialPush};
use uuid::Uuid;

use crate::effects::StoreOp;
use crate::throttle::GROUP_INVITE_LIMIT;
use crate::voice::new_group_channel;
use crate::world::{GroupInvite, METRIC_CALLS, REFUSED, RESULT_LABEL, SocialWorld};

/// Most members of a group: the client's `Hud.LocalPlayer.Group.MaxMembers` (Observed: 5, set in
/// `FUN_14344f6c0` beside `Hud.LocalPlayer.Raid.MaxGroups` 10) and the five member blocks of the
/// group entity.
pub(crate) const GROUP_MEMBER_LIMIT: usize = 5;
/// The last byte of every retail 1677.
pub(crate) const INVITE_REMOVED_FLAG: u8 = 0;
/// The 3453 error of an invite that the rules refuse (the invitee blocks the inviter, is in a
/// group, or the group is full) and of an accepted invite whose group filled up. Inferred: the
/// only retail 3453 error of the captures is [`ERROR_INVITEE_OFFLINE`], and the client's other
/// error values are Unknown; it also tells a blocked inviter nothing more than an offline
/// invitee would.
const ERROR_INVITE_REFUSED: u32 = ERROR_INVITEE_OFFLINE;

fn reference(character: Uuid) -> CharacterRef {
    CharacterRef(Some(*character.as_bytes()))
}

impl SocialWorld {
    /// The group of `character` for the director's [`nw_bus::GroupQuery`] (group expeditions):
    /// its id, leader and every member, the character included; [`GroupAnswer::Alone`] when it is
    /// in no group. A member of a players' raid answers with the raid: its id, leader and every
    /// member (a raid trial takes up to 10, `RaidCutlassKeys00` `TeamCapacity`; the converted
    /// group ends, so the raid is the only group its members have, `crate::player_raids`).
    pub fn group_of(&self, character: Uuid) -> GroupAnswer {
        if let Some(entity) = self.player_raid_of(character)
            && let Some(raid) = self.raids.get(&entity)
        {
            return GroupAnswer::Group {
                group: Uuid::from_bytes(entity),
                leader: raid.leader.unwrap_or(character),
                members: raid.seats.iter().map(|(member, _)| *member).collect(),
            };
        }
        self.people
            .get(&character)
            .and_then(|person| person.group)
            .and_then(|group| self.groups.get(&group))
            .filter(|group| group.members.contains(&character))
            .map_or(GroupAnswer::Alone, |group| GroupAnswer::Group {
                group: group.id,
                leader: group.leader,
                members: group.members.clone(),
            })
    }

    /// Undying (T060): the other online members of `character`'s group (or raid) and their
    /// sims, for the director's layer of a join ([`nw_bus::GroupSimsQuery`]); slice 4: its
    /// online friends and company members too.
    pub fn group_sims(&self, character: Uuid) -> nw_bus::GroupSims {
        let friends = self.friend_sims(character);
        let GroupAnswer::Group {
            leader, members, ..
        } = self.group_of(character)
        else {
            return nw_bus::GroupSims {
                friends,
                ..nw_bus::GroupSims::default()
            };
        };
        let members = members
            .into_iter()
            .filter(|member| *member != character)
            .filter_map(|member| {
                let online = self.people.get(&member)?.online.as_ref()?;
                Some((member, online.sim.clone()))
            })
            .collect();
        nw_bus::GroupSims {
            leader: Some(leader),
            members,
            friends,
        }
    }

    /// Undying (T060, slice 4): the friends and company members of `character` online, with
    /// their sims, each once.
    fn friend_sims(&self, character: Uuid) -> Vec<(Uuid, nw_bus::BusId)> {
        let Some(person) = self.people.get(&character) else {
            return Vec::new();
        };
        let company = person.company.map(|(company, _)| company);
        let mut others: std::collections::BTreeSet<Uuid> = person.friends.clone();
        if let Some(company) = company {
            others.extend(
                self.people
                    .iter()
                    .filter(|(_, other)| other.company.map(|(id, _)| id) == Some(company))
                    .map(|(other, _)| *other),
            );
        }
        others.remove(&character);
        others
            .into_iter()
            .filter_map(|other| {
                let online = self.people.get(&other)?.online.as_ref()?;
                Some((other, online.sim.clone()))
            })
            .collect()
    }

    pub(crate) fn group_call(&mut self, character: Uuid, call: GroupCall, now_ms: u64) {
        match call {
            GroupCall::Invite {
                character: invitee,
                extra,
                ..
            } => self.invite_to_group(character, &invitee, extra, now_ms),
            GroupCall::Reply { invite, answer } => self.reply_to_group(character, invite, answer),
            GroupCall::Leave { .. } => {
                if self.player_raid_of(character).is_some() {
                    self.leave_player_raid(character);
                } else {
                    self.leave_group(character);
                }
            }
            GroupCall::SetLeader { character: leader } => self.set_leader(character, &leader),
            GroupCall::KickVote { .. } => {
                // The vote messages are not in the captures, so there is no vote.
                metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            }
            GroupCall::Ping { data } => self.group_ping(character, data),
            GroupCall::MoveRaidMember {
                character: member,
                group,
            } => {
                self.move_raid_member(character, &member, group);
            }
            GroupCall::RemoveRaidMember { character: member } => {
                self.remove_raid_member(character, &member);
            }
            GroupCall::SwapRaidMembers { first, second } => {
                self.swap_raid_members(character, &first, &second);
            }
            GroupCall::ChooseRole { role } => self.choose_role(character, role),
            GroupCall::SetRaidPermission {
                character: member,
                permission,
            } => self.set_raid_permission(character, &member, permission),
            GroupCall::InitiateConvertToRaid => self.initiate_convert_to_raid(character, now_ms),
            GroupCall::ConvertToRaidVote { accept } => {
                self.vote_convert_to_raid(character, accept, now_ms);
            }
        }
    }

    /// Sets the role `role` of `character`; its group's entity shows it. A role outside
    /// [`CHOOSABLE_ROLES`] is refused.
    fn choose_role(&mut self, character: Uuid, role: u8) {
        let Some(person) = self
            .people
            .get_mut(&character)
            .filter(|_| CHOOSABLE_ROLES.contains(&role))
        else {
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            return;
        };
        person.group_role = role;
        // Its group's members see the new role in their group entity.
        self.touch(character);
    }

    /// A ping of `character`: its member slot's ping child takes the call's bytes and its call
    /// count one higher; retail sends no 2407 to a client (583 calls in 99 ledgers;
    /// `group_data` module text).
    /// A grouped player's sim told where it is: its member slot carries the step from its
    /// anchor (relative child), and a new anchor (absolute child, relative at the centre) when
    /// the step is out of range (module doc); only its group entity goes again.
    pub(crate) fn member_moved(&mut self, position: PlayerPosition) {
        let Some(person) = self.people.get_mut(&position.character) else {
            return;
        };
        let relative = person
            .group_anchor
            .and_then(|(anchor, _)| relative_position(anchor, position.at));
        let (anchor, relative) = match relative {
            Some(relative) => (person.group_anchor, relative),
            None => {
                let [x, y, z] = position.at;
                let Some(child) = absolute_position(x, y, z) else {
                    return;
                };
                (Some((position.at, child)), [RELATIVE_CENTRE; 3])
            }
        };
        if person.group_anchor == anchor && person.group_relative == Some(relative) {
            return;
        }
        person.group_anchor = anchor;
        person.group_relative = Some(relative);
        self.moved.insert(position.character);
    }

    fn group_ping(
        &mut self,
        character: Uuid,
        data: [u8; nw_messages::social::groups::PING_DATA_LEN],
    ) {
        let Some(person) = self.people.get_mut(&character) else {
            return;
        };
        let count = person
            .group_ping
            .map_or(0, |ping| ping[MEMBER_PING_LEN - 1])
            .wrapping_add(1);
        let mut ping = [0; MEMBER_PING_LEN];
        ping[..data.len()].copy_from_slice(&data);
        ping[MEMBER_PING_LEN - 1] = count;
        person.group_ping = Some(ping);
        self.touch(character);
    }

    /// The invite of `inviter` to the player of id text `invitee`; `raid_group` is the raid group
    /// id a players' raid member's invite names ([`GroupCall::Invite`]).
    fn invite_to_group(&mut self, inviter: Uuid, invitee: &str, raid_group: [u8; 16], now_ms: u64) {
        // Undying (T383): a player's invites keep GROUP_INVITE_LIMIT; over it they are dropped
        // quietly, as chat over its limit is.
        let allowed = self
            .people
            .get_mut(&inviter)
            .is_some_and(|person| person.group_invites.allow(now_ms, GROUP_INVITE_LIMIT));
        if !allowed {
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            return;
        }
        let Some(target) = self.known(invitee).filter(|target| *target != inviter) else {
            // Undying: the group flow of a real client is followed in the log.
            tracing::info!(%inviter, invitee, "group invite refused: unknown character");
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            return;
        };
        // Undying (T383): one open invite from an inviter to one target; the second is
        // dropped, so the target's replicated invite list cannot be filled.
        if self
            .group_invites
            .values()
            .any(|open| open.inviter == inviter && open.invitee == target)
        {
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            return;
        }
        if !self.is_online(target) {
            tracing::info!(%inviter, %target, "group invite refused: invitee offline");
            let push = GroupPush::Error {
                error: ERROR_INVITEE_OFFLINE,
                character: reference(target),
            };
            self.push(&[inviter], SocialPush::Group(push));
            return;
        }
        if self.player_raid_of(inviter).is_some() {
            tracing::info!(%inviter, %target, "group invite goes to the inviter's raid");
            self.invite_to_player_raid(inviter, target, raid_group, now_ms);
            return;
        }
        let blocked = self
            .people
            .get(&target)
            .is_some_and(|person| person.blocks.contains(&inviter));
        let target_grouped = self
            .people
            .get(&target)
            .is_some_and(|person| person.group.is_some());
        let full = self
            .people
            .get(&inviter)
            .and_then(|person| person.group)
            .and_then(|group| self.groups.get(&group))
            .is_some_and(|group| {
                group.leader != inviter || group.members.len() >= GROUP_MEMBER_LIMIT
            });
        // A raid member takes no group invite and sends none ([`crate::raids`]).
        let in_raid = self.raid_seat(inviter).is_some() || self.raid_seat(target).is_some();
        if blocked || target_grouped || full || in_raid {
            tracing::info!(
                %inviter,
                %target,
                blocked,
                target_grouped,
                full,
                in_raid,
                "group invite refused"
            );
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            self.refuse_group(inviter, target);
            return;
        }
        let mut id = [0; 16];
        id.copy_from_slice(Uuid::new_v4().as_bytes());
        tracing::info!(%inviter, %target, invite = %Uuid::from_bytes(id), "group invite sent");
        self.group_invites.insert(
            id,
            GroupInvite {
                inviter,
                invitee: target,
                created_ms: now_ms,
                raid_group: None,
            },
        );
        // Both see it in their groups state: the invitee's popup, the inviter's sent invites.
        self.touch(inviter);
        self.touch(target);
    }

    fn reply_to_group(&mut self, invitee: Uuid, invite: [u8; 16], answer: u32) {
        if self.reply_to_raid(invitee, invite, answer) {
            return;
        }
        let Some(open) = self
            .group_invites
            .get(&invite)
            .copied()
            .filter(|open| open.invitee == invitee)
        else {
            tracing::info!(
                %invitee,
                invite = %Uuid::from_bytes(invite),
                answer,
                "group invite answer without an open invite"
            );
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            return;
        };
        tracing::info!(
            inviter = %open.inviter,
            %invitee,
            answer,
            "group invite answered"
        );
        self.end_group_invite(invite, open);
        if answer == REPLY_ACCEPT {
            match open.raid_group {
                Some(group) => self.join_player_raid(open.inviter, invitee, group),
                None => self.join_group(open.inviter, invitee),
            }
        }
    }

    /// Ends invite `id`: both sides get the retail 1677.
    fn end_group_invite(&mut self, id: [u8; 16], invite: GroupInvite) {
        self.group_invites.remove(&id);
        self.touch(invite.inviter);
        self.touch(invite.invitee);
        for (told, other, outbound) in [
            (invite.inviter, invite.invitee, true),
            (invite.invitee, invite.inviter, false),
        ] {
            let push = GroupPush::InviteRemoved {
                invite: id,
                other: reference(other),
                kind: INVITE_ENDED_ANSWERED,
                second: CharacterRef(None),
                outbound,
                flag: INVITE_REMOVED_FLAG,
            };
            self.push(&[told], SocialPush::Group(push));
        }
    }

    /// Ends the open invites of `character` (it went offline).
    pub(crate) fn drop_group_invites_of(&mut self, character: Uuid) {
        let ended: Vec<([u8; 16], GroupInvite)> = self
            .group_invites
            .iter()
            .filter(|(_, invite)| invite.inviter == character || invite.invitee == character)
            .map(|(id, invite)| (*id, *invite))
            .collect();
        for (id, invite) in ended {
            self.end_group_invite(id, invite);
        }
    }

    /// Tells `told` that its group step with `other` was refused (3453).
    pub(crate) fn refuse_group(&mut self, told: Uuid, other: Uuid) {
        let push = GroupPush::Error {
            error: ERROR_INVITE_REFUSED,
            character: reference(other),
        };
        self.push(&[told], SocialPush::Group(push));
    }

    fn join_group(&mut self, inviter: Uuid, invitee: Uuid) {
        let invitee_grouped = self
            .people
            .get(&invitee)
            .is_some_and(|person| person.group.is_some());
        let inviter_group_full = self
            .people
            .get(&inviter)
            .and_then(|person| person.group)
            .and_then(|group| self.groups.get(&group))
            .is_some_and(|group| group.members.len() >= GROUP_MEMBER_LIMIT);
        let in_raid = self.raid_seat(inviter).is_some() || self.raid_seat(invitee).is_some();
        if invitee_grouped || inviter_group_full || in_raid {
            tracing::info!(
                %inviter,
                %invitee,
                invitee_grouped,
                inviter_group_full,
                in_raid,
                "group join refused"
            );
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            self.refuse_group(invitee, inviter);
            return;
        }
        let group_id = match self.people.get(&inviter).and_then(|person| person.group) {
            Some(group) => group,
            None => {
                let group = SocialGroup {
                    id: Uuid::new_v4(),
                    leader: inviter,
                    voice_channel: new_group_channel(),
                    members: vec![inviter],
                };
                let id = group.id;
                self.groups.insert(id, group);
                if let Some(person) = self.people.get_mut(&inviter) {
                    person.group = Some(id);
                }
                id
            }
        };
        let Some(group) = self.groups.get_mut(&group_id) else {
            return;
        };
        group.members.push(invitee);
        tracing::info!(
            group = %group_id,
            %inviter,
            %invitee,
            members = group.members.len(),
            "group joined"
        );
        let saved = group.clone();
        if let Some(person) = self.people.get_mut(&invitee) {
            person.group = Some(group_id);
        }
        self.store(StoreOp::SaveGroup(saved));
    }

    pub(crate) fn leave_group(&mut self, character: Uuid) {
        let Some(group_id) = self.people.get(&character).and_then(|person| person.group) else {
            return;
        };
        let Some(group) = self.groups.get_mut(&group_id) else {
            return;
        };
        group.members.retain(|member| *member != character);
        let others = group.members.clone();
        if group.leader == character
            && let Some(next) = others.first()
        {
            group.leader = *next;
        }
        let saved = group.clone();
        if let Some(person) = self.people.get_mut(&character) {
            person.group = None;
        }
        // Its group entity goes and its group id clears.
        self.touch(character);
        for other in &others {
            let push = GroupPush::MemberRemoved {
                character: reference(*other),
                reason: REMOVED_LEFT,
            };
            self.push(&[character], SocialPush::Group(push));
        }
        let push = GroupPush::MemberRemoved {
            character: reference(character),
            reason: REMOVED_LEFT,
        };
        self.push(&others, SocialPush::Group(push));
        if others.len() <= 1 {
            for other in &others {
                if let Some(person) = self.people.get_mut(other) {
                    person.group = None;
                }
                self.touch(*other);
            }
            self.groups.remove(&group_id);
            self.store(StoreOp::DeleteGroup(group_id));
        } else {
            self.store(StoreOp::SaveGroup(saved));
        }
    }

    fn set_leader(&mut self, character: Uuid, leader: &str) {
        let Some(leader) = Uuid::parse_str(leader).ok() else {
            return;
        };
        let Some(group) = self
            .people
            .get(&character)
            .and_then(|person| person.group)
            .and_then(|group| self.groups.get_mut(&group))
            .filter(|group| group.leader == character && group.members.contains(&leader))
        else {
            metrics::counter!(METRIC_CALLS, RESULT_LABEL => REFUSED).increment(1);
            return;
        };
        group.leader = leader;
        let saved = group.clone();
        self.store(StoreOp::SaveGroup(saved));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use nw_messages::social::ChatChannel;
    use nw_messages::social::chat::{
        RECEIVE_BATCHED_CHAT_MESSAGES_TYPE_INDEX, SEND_CHAT_MESSAGE_TYPE_INDEX,
    };
    use nw_messages::social::groups::{
        GROUP_ERROR_TYPE_INDEX, GROUP_INVITE_TYPE_INDEX, INVITE_REMOVED_TYPE_INDEX,
        LEAVE_GROUP_TYPE_INDEX, MEMBER_REMOVED_TYPE_INDEX, REPLY_TO_INVITE_TYPE_INDEX,
    };

    use super::*;
    use crate::Effect;
    use crate::world::tests::{NOW_MS, call, character, join, pushes, text, world};

    pub(crate) fn invite_args(number: u128) -> Vec<u8> {
        let mut args = text(&character(number).hyphenated().to_string());
        args.extend([0; 17]);
        args
    }

    #[test]
    fn one_open_invite_per_pair_and_a_throttle_per_inviter() {
        use crate::throttle::GROUP_INVITE_LIMIT;
        let mut world = world();
        join(&mut world, 1, "Ann", "sim-a");
        join(&mut world, 2, "Bob", "sim-a");
        join(&mut world, 3, "Cid", "sim-a");
        let invite = |world: &mut SocialWorld, to: u128, at: u64| {
            call(world, 1, "sim-a", GROUP_INVITE_TYPE_INDEX, &invite_args(to), at)
        };
        invite(&mut world, 2, NOW_MS);
        invite(&mut world, 2, NOW_MS);
        assert_eq!(world.group_invites.len(), 1, "the second to Bob is dropped");
        invite(&mut world, 3, NOW_MS);
        assert_eq!(world.group_invites.len(), 2, "Cid gets his own");
        // Over the throttle: even a new target is dropped until the window moves on.
        let used = 3;
        for _ in used..GROUP_INVITE_LIMIT.most {
            invite(&mut world, 2, NOW_MS);
        }
        // The open invites end (for the test, at once), so only the throttle is left.
        world.group_invites.clear();
        invite(&mut world, 2, NOW_MS);
        assert!(world.group_invites.is_empty(), "throttled");
        invite(&mut world, 2, NOW_MS + GROUP_INVITE_LIMIT.window_ms);
        assert_eq!(world.group_invites.len(), 1, "the window moved on");
    }

    #[test]
    fn an_accepted_invite_makes_a_group_across_sims_and_leaving_ends_it() {
        let mut world = world();
        let effects = {
            join(&mut world, 1, "Ann", "sim-a");
            call(
                &mut world,
                1,
                "sim-a",
                GROUP_INVITE_TYPE_INDEX,
                &invite_args(2),
                NOW_MS,
            )
        };
        assert_eq!(
            pushes(&effects, GROUP_ERROR_TYPE_INDEX).len(),
            1,
            "Bob is offline"
        );
        join(&mut world, 2, "Bob", "sim-b");
        call(
            &mut world,
            1,
            "sim-a",
            GROUP_INVITE_TYPE_INDEX,
            &invite_args(2),
            NOW_MS,
        );
        let invite = *world.group_invites.keys().next().expect("an open invite");
        let mut reply = invite.to_vec();
        reply.extend(REPLY_ACCEPT.to_be_bytes());
        let effects = call(
            &mut world,
            2,
            "sim-b",
            REPLY_TO_INVITE_TYPE_INDEX,
            &reply,
            NOW_MS,
        );
        assert_eq!(pushes(&effects, INVITE_REMOVED_TYPE_INDEX).len(), 2);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Store(StoreOp::SaveGroup(_))))
        );
        let group = world.people[&character(2)].group.expect("Bob's group");
        assert_eq!(world.people[&character(1)].group, Some(group));
        let mut line = ChatChannel::Group.wire().to_be_bytes().to_vec();
        line.extend(text("hi"));
        line.extend(text(""));
        line.push(0);
        let heard = call(
            &mut world,
            1,
            "sim-a",
            SEND_CHAT_MESSAGE_TYPE_INDEX,
            &line,
            NOW_MS,
        );
        assert_eq!(
            pushes(&heard, RECEIVE_BATCHED_CHAT_MESSAGES_TYPE_INDEX).len(),
            2,
            "two sims"
        );
        let effects = call(
            &mut world,
            2,
            "sim-b",
            LEAVE_GROUP_TYPE_INDEX,
            &[0; 4],
            NOW_MS,
        );
        assert_eq!(pushes(&effects, MEMBER_REMOVED_TYPE_INDEX).len(), 2);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::Store(StoreOp::DeleteGroup(_))))
        );
        assert!(world.groups.is_empty());
        assert_eq!(world.people[&character(1)].group, None);
    }

    fn group_error(effects: &[Effect]) -> Vec<(Vec<Uuid>, SocialPush)> {
        pushes(effects, GROUP_ERROR_TYPE_INDEX)
    }

    fn refused(to: u128, other: u128) -> (Vec<Uuid>, SocialPush) {
        (
            vec![character(to)],
            SocialPush::Group(GroupPush::Error {
                error: ERROR_INVITE_REFUSED,
                character: reference(character(other)),
            }),
        )
    }

    #[test]
    fn a_refused_invite_and_an_accept_into_a_full_group_are_answered() {
        let mut world = world();
        join(&mut world, 1, "Ann", "sim-a");
        join(&mut world, 2, "Bob", "sim-a");
        join(&mut world, 3, "Cid", "sim-a");
        let invite = |world: &mut SocialWorld, from: u128, to: u128| {
            call(
                world,
                from,
                "sim-a",
                GROUP_INVITE_TYPE_INDEX,
                &invite_args(to),
                NOW_MS,
            )
        };
        world
            .people
            .get_mut(&character(2))
            .expect("Bob")
            .blocks
            .insert(character(1));
        assert_eq!(
            group_error(&invite(&mut world, 1, 2)),
            [refused(1, 2)],
            "blocked"
        );
        assert!(world.group_invites.is_empty());
        // Cid invites Ann; Bob's own group (Bob and Cid's) fills up before Ann answers.
        invite(&mut world, 3, 1);
        let open = *world.group_invites.keys().next().expect("an open invite");
        let full = SocialGroup {
            id: Uuid::from_u128(900),
            leader: character(3),
            voice_channel: String::new(),
            members: (3..3 + GROUP_MEMBER_LIMIT as u128).map(character).collect(),
        };
        for member in &full.members {
            if let Some(person) = world.people.get_mut(member) {
                person.group = Some(full.id);
            }
        }
        world.groups.insert(full.id, full);
        let mut reply = open.to_vec();
        reply.extend(REPLY_ACCEPT.to_be_bytes());
        let effects = call(
            &mut world,
            1,
            "sim-a",
            REPLY_TO_INVITE_TYPE_INDEX,
            &reply,
            NOW_MS,
        );
        assert_eq!(group_error(&effects), [refused(1, 3)], "the group is full");
        assert_eq!(world.people[&character(1)].group, None, "no silent join");
        assert_eq!(
            group_error(&invite(&mut world, 1, 3)),
            [refused(1, 3)],
            "Cid is in a group"
        );
    }

    #[test]
    fn the_group_query_names_the_group_its_leader_and_every_member() {
        let mut world = world();
        join(&mut world, 1, "Ann", "sim-a");
        join(&mut world, 2, "Bob", "sim-b");
        assert_eq!(world.group_of(character(1)), GroupAnswer::Alone);
        call(
            &mut world,
            1,
            "sim-a",
            GROUP_INVITE_TYPE_INDEX,
            &invite_args(2),
            NOW_MS,
        );
        let invite = *world.group_invites.keys().next().expect("an open invite");
        let mut reply = invite.to_vec();
        reply.extend(REPLY_ACCEPT.to_be_bytes());
        call(
            &mut world,
            2,
            "sim-b",
            REPLY_TO_INVITE_TYPE_INDEX,
            &reply,
            NOW_MS,
        );
        let group = world.people[&character(2)].group.expect("Bob's group");
        let expected = GroupAnswer::Group {
            group,
            leader: character(1),
            members: vec![character(1), character(2)],
        };
        assert_eq!(world.group_of(character(1)), expected);
        assert_eq!(world.group_of(character(2)), expected);
        assert_eq!(world.group_of(character(3)), GroupAnswer::Alone);
        // Undying (T060): the other online members with their sims, for the layer of a join.
        let sim = |name: &str| nw_bus::BusId::try_from(name.to_owned()).expect("id");
        assert_eq!(
            world.group_sims(character(1)),
            nw_bus::GroupSims {
                leader: Some(character(1)),
                members: vec![(character(2), sim("sim-b"))],
                friends: Vec::new(),
            }
        );
        assert_eq!(world.group_sims(character(3)), nw_bus::GroupSims::default());
        // Undying (T060, slice 4): online friends and company members come with their sims.
        join(&mut world, 3, "Cid", "sim-c");
        world
            .people
            .get_mut(&character(3))
            .expect("Cid")
            .friends
            .insert(character(1));
        assert_eq!(
            world.group_sims(character(3)).friends,
            vec![(character(1), sim("sim-a"))]
        );
        let company = Uuid::from_u128(77);
        for number in [2, 3] {
            world
                .people
                .get_mut(&character(number))
                .expect("person")
                .company = Some((company, 0));
        }
        assert_eq!(
            world.group_sims(character(3)).friends,
            vec![(character(1), sim("sim-a")), (character(2), sim("sim-b"))]
        );
    }

    /// Undying (T288): the director asks before the joining character is online; the stored
    /// group, friends and company of an offline character still name the others' sims.
    #[test]
    fn a_join_finds_its_stored_group_friends_and_company_online() {
        use crate::world::tests::{characters, sim, world_of};
        let mut people = characters();
        people.push(nw_db::SocialCharacter {
            id: character(4),
            account: Uuid::from_u128(1004),
            name: "Dan".to_owned(),
            appearance: serde_json::json!({}),
        });
        let company = Uuid::from_u128(77);
        let group = Uuid::from_u128(88);
        let mut world = world_of(nw_db::SocialRecords {
            characters: people,
            links: vec![
                (character(1), character(2), nw_db::LinkKind::Friend),
                (character(2), character(1), nw_db::LinkKind::Friend),
            ],
            companies: vec![nw_db::Company {
                id: company,
                name: "Co".to_owned(),
                faction: 1,
                crest: [0; nw_db::CREST_LEN],
                motd: String::new(),
                motd_author: None,
                motd_at_ms: None,
                siege_hour: 0.0,
                treasury: 0,
                withdrawal_limit: None,
                renames: 0,
                crest_changes: 0,
            }],
            members: [1, 3]
                .into_iter()
                .map(|number| nw_db::CompanyMember {
                    character: character(number),
                    company,
                    rank: 3,
                })
                .collect(),
            groups: vec![nw_db::SocialGroup {
                id: group,
                leader: character(4),
                voice_channel: String::new(),
                members: vec![character(4), character(1)],
            }],
            ..nw_db::SocialRecords::default()
        });
        assert_eq!(
            world.group_sims(character(1)),
            nw_bus::GroupSims {
                leader: Some(character(4)),
                ..nw_bus::GroupSims::default()
            },
            "nobody else online"
        );
        join(&mut world, 2, "Bob", "sim-b");
        join(&mut world, 3, "Cid", "sim-c");
        join(&mut world, 4, "Dan", "sim-d");
        assert_eq!(
            world.group_sims(character(1)),
            nw_bus::GroupSims {
                leader: Some(character(4)),
                members: vec![(character(4), sim("sim-d"))],
                friends: vec![(character(2), sim("sim-b")), (character(3), sim("sim-c"))],
            },
            "Ann, still offline, finds her group, friend and company mate"
        );
    }

    #[test]
    fn a_member_position_goes_to_its_group_entity_alone() {
        use nw_bus::{BusId, SocialInput};
        use nw_messages::payload::MemberState;
        use nw_messages::social::group_data::GROUP_DATA_TYPE_INDEX;

        let mut world = world();
        for (n, name) in [(1, "Ann"), (2, "Bob"), (3, "Cid")] {
            join(&mut world, n, name, "sim-a");
        }
        world.join_group(character(1), character(2));
        world.refresh_views(NOW_MS);
        world.out.clear();
        let sim = BusId::try_from("sim-a".to_owned()).expect("id");
        let move_to = |world: &mut SocialWorld, at: [f32; 3]| {
            world.input(
                &sim,
                SocialInput::Position(PlayerPosition {
                    character: character(2),
                    at,
                }),
                NOW_MS,
            )
        };
        type Seen = (Uuid, Option<[u8; 10]>, Option<[u8; 3]>);
        let seen = |effects: &[Effect]| -> Vec<Seen> {
            effects
                .iter()
                .map(|effect| match effect {
                    Effect::GroupEntity { delivery, .. } => {
                        let view = delivery.view.as_ref().expect("a group");
                        match MemberState::decode(GROUP_DATA_TYPE_INDEX, &view.body).expect("reads")
                        {
                            MemberState::GroupData(state) => (
                                delivery.character,
                                state.places[1].position_absolute,
                                state.places[1].position_relative,
                            ),
                            other => panic!("group data: {other:?}"),
                        }
                    }
                    other => panic!("only group entities: {other:?}"),
                })
                .collect()
        };
        let at = [9000.0, 4000.0, 120.0];
        let anchor = absolute_position(at[0], at[1], at[2]);
        assert_eq!(
            seen(&move_to(&mut world, at)),
            [(character(1), anchor, Some([RELATIVE_CENTRE; 3]))],
            "the other member alone: not the mover, not the outsider"
        );
        let step = [9010.0, 4000.0, 120.0];
        assert_eq!(
            seen(&move_to(&mut world, step)),
            [(character(1), anchor, Some([152, 127, 127]))],
            "10 m east: 25 steps from the anchor"
        );
        assert!(
            move_to(&mut world, step).is_empty(),
            "no move, nothing goes"
        );
        let far = [9060.0, 4000.0, 120.0];
        assert_eq!(
            seen(&move_to(&mut world, far)),
            [(
                character(1),
                absolute_position(far[0], far[1], far[2]),
                Some([RELATIVE_CENTRE; 3])
            )],
            "out of range: a new anchor"
        );
    }

    #[test]
    fn a_ping_shows_in_the_group_entity_and_a_plain_group_refuses_raid_moves() {
        use nw_messages::payload::MemberState;
        use nw_messages::social::group_data::GROUP_DATA_TYPE_INDEX;
        use nw_messages::social::groups::{
            GROUP_PING_TYPE_INDEX, MOVE_RAID_MEMBER_TYPE_INDEX, PING_DATA_LEN,
            SWAP_RAID_MEMBERS_TYPE_INDEX,
        };

        let mut world = world();
        join(&mut world, 1, "Ann", "sim-a");
        join(&mut world, 2, "Bob", "sim-a");
        join(&mut world, 3, "Cid", "sim-a");
        for invitee in [2, 3] {
            call(
                &mut world,
                1,
                "sim-a",
                GROUP_INVITE_TYPE_INDEX,
                &invite_args(invitee),
                NOW_MS,
            );
            let invite = *world.group_invites.keys().next().expect("an open invite");
            let mut reply = invite.to_vec();
            reply.extend(REPLY_ACCEPT.to_be_bytes());
            call(
                &mut world,
                invitee,
                "sim-a",
                REPLY_TO_INVITE_TYPE_INDEX,
                &reply,
                NOW_MS,
            );
        }
        let group = world.people[&character(1)].group.expect("a group");
        assert_eq!(
            world.groups[&group].members,
            [character(1), character(2), character(3)]
        );
        // Retail call layout (`raid_group_influence_race`): kind 2, a position, a 0 byte.
        let mut data = [0; PING_DATA_LEN];
        data[0] = 2;
        data[1..13].copy_from_slice(&[0x45; 12]);
        let pings_of = |effects: &[Effect]| -> Vec<(Uuid, Option<[u8; MEMBER_PING_LEN]>)> {
            effects
                .iter()
                .filter_map(|effect| match effect {
                    Effect::GroupEntity { delivery, .. } => delivery
                        .view
                        .as_ref()
                        .map(|view| (delivery.character, view)),
                    _ => None,
                })
                .map(|(to, view)| {
                    match MemberState::decode(GROUP_DATA_TYPE_INDEX, &view.body).expect("reads") {
                        MemberState::GroupData(state) => (to, state.places[0].ping),
                        other => panic!("group data: {other:?}"),
                    }
                })
                .collect()
        };
        for (count, call_data) in [(1_u8, data), (2, [0; PING_DATA_LEN])] {
            let effects = call(
                &mut world,
                1,
                "sim-a",
                GROUP_PING_TYPE_INDEX,
                &call_data,
                NOW_MS,
            );
            assert!(
                pushes(&effects, GROUP_PING_TYPE_INDEX).is_empty(),
                "no 2407 to a client"
            );
            let mut ping = [0; MEMBER_PING_LEN];
            ping[..PING_DATA_LEN].copy_from_slice(&call_data);
            ping[PING_DATA_LEN] = count;
            let mut seen = pings_of(&effects);
            seen.sort();
            let mut want: Vec<_> = (1..=3).map(|n| (character(n), Some(ping))).collect();
            want.sort();
            assert_eq!(seen, want, "every member, the pinger too, call {count}");
        }
        let swap = [
            text(&character(2).hyphenated().to_string()),
            text(&character(3).hyphenated().to_string()),
        ]
        .concat();
        call(
            &mut world,
            1,
            "sim-a",
            SWAP_RAID_MEMBERS_TYPE_INDEX,
            &swap,
            NOW_MS,
        );
        let mut move_args = text(&character(3).hyphenated().to_string());
        move_args.push(0);
        call(
            &mut world,
            1,
            "sim-a",
            MOVE_RAID_MEMBER_TYPE_INDEX,
            &move_args,
            NOW_MS,
        );
        assert_eq!(
            world.groups[&group].members,
            [character(1), character(2), character(3)],
            "a plain group refuses the raid calls"
        );
    }

    #[test]
    fn a_chosen_role_shows_in_the_group_entity_and_an_unknown_role_is_refused() {
        use nw_messages::payload::MemberState;
        use nw_messages::social::group_data::{GROUP_DATA_TYPE_INDEX, ROLE_NONE};
        use nw_messages::social::groups::CHOOSE_ROLE_TYPE_INDEX;

        let mut world = world();
        join(&mut world, 1, "Ann", "sim-a");
        join(&mut world, 2, "Bob", "sim-a");
        call(
            &mut world,
            1,
            "sim-a",
            GROUP_INVITE_TYPE_INDEX,
            &invite_args(2),
            NOW_MS,
        );
        let invite = *world.group_invites.keys().next().expect("an open invite");
        let mut reply = invite.to_vec();
        reply.extend(REPLY_ACCEPT.to_be_bytes());
        call(
            &mut world,
            2,
            "sim-a",
            REPLY_TO_INVITE_TYPE_INDEX,
            &reply,
            NOW_MS,
        );
        let tank = *CHOOSABLE_ROLES.start();
        let effects = call(
            &mut world,
            2,
            "sim-a",
            CHOOSE_ROLE_TYPE_INDEX,
            &[tank],
            NOW_MS,
        );
        assert_eq!(world.people[&character(2)].group_role, tank);
        let roles: Vec<Option<u8>> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::GroupEntity { delivery, .. } if delivery.character == character(1) => {
                    delivery.view.as_ref()
                }
                _ => None,
            })
            .map(|view| {
                match MemberState::decode(GROUP_DATA_TYPE_INDEX, &view.body).expect("reads") {
                    MemberState::GroupData(state) => state.members[1].role,
                    other => panic!("group data: {other:?}"),
                }
            })
            .collect();
        assert_eq!(roles, [Some(tank)], "the other member sees the role");
        let past = *CHOOSABLE_ROLES.end() + 1;
        call(
            &mut world,
            2,
            "sim-a",
            CHOOSE_ROLE_TYPE_INDEX,
            &[past],
            NOW_MS,
        );
        assert_eq!(world.people[&character(2)].group_role, tank, "refused");
        call(
            &mut world,
            1,
            "sim-a",
            CHOOSE_ROLE_TYPE_INDEX,
            &[ROLE_NONE],
            NOW_MS,
        );
        assert_eq!(world.people[&character(1)].group_role, ROLE_NONE, "refused");
    }

    #[test]
    fn an_invite_ends_when_its_invitee_goes_offline() {
        let mut world = world();
        join(&mut world, 1, "Ann", "sim-a");
        join(&mut world, 2, "Bob", "sim-a");
        call(
            &mut world,
            1,
            "sim-a",
            GROUP_INVITE_TYPE_INDEX,
            &invite_args(2),
            NOW_MS,
        );
        let effects = world.sim_lost(&crate::world::tests::sim("sim-a"), NOW_MS);
        assert!(world.group_invites.is_empty());
        assert!(pushes(&effects, INVITE_REMOVED_TYPE_INDEX).len() <= 2);
    }
}
