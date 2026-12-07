// SPDX-License-Identifier: AGPL-3.0-or-later
//! The group entity (run 15 social2 study): `Javelin::GroupDataComponentReplicatedState` (type
//! 3451, component 1) and the group's spawn card (component 0, asset [`GROUP_ENTITY_ASSET`]).
//! Every member of a group has the group as one more entity of its own; the client's group
//! panel reads the members from it.
//!
//! Layout (constructor `FUN_1433d9c40`, child read functions at vtable `+0x30`; checked on
//! 9,033 to 20,537 retail bodies per session): slot 0 holds 49 children, slots 1 to 5 one member
//! each with 9 children.
//!
//! - Slot 0: the leader's two positions (0, 1); per member `k` (0 to 4) its role, matchmaking role,
//!   health and mana (one byte each, health and mana in percent) and flags (two bytes) as
//!   children `2 + 5k` to `6 + 5k`; the leader's ping (27); five raid positions (28 to 32, three
//!   half floats); five member cards (33 to 37: character reference, name, `PlayerIconData`);
//!   the group id (38, 16 bytes); the dungeon time (39, `u64`); eight one-byte indexes (40 to
//!   47: raid group, name, icon, colour, objective, dungeon state, game mode, difficulty) and the
//!   join-queue throttle (48, a boolean).
//! - Slots 1 to 5: the member's two positions (0, 1), game-mode index (2, optional byte),
//!   faction (3), level (4), waypoint (5), ping (6), ping target (7) and houses (8).
//!
//! The flag bits: the client reads the two bytes as one word, the first byte low (Observed,
//! `FUN_1433e2ae0` with `FUN_1433e41d0`: each member's word goes to the group notification
//! bus): bit 0 (`0x01` of the first byte) is the member's leader status
//! (`OnMemberLeaderStatusChanged`, `FUN_145c69c80`), bit 1 the raid leader and else bit 2 the
//! raid assistant (`OnMemberRaidPermissionChanged`, `FUN_145c53660`), bit 3 its death's door
//! status (`OnMemberDeathsDoorStatusChanged`, `FUN_145c679e0`), bit 4 its online status
//! (`OnMemberOnlineStatusChanged`, `FUN_145c6a790`), bits 7 to 9 its dungeon, mutated dungeon
//! and group trial limits (`Hud.LocalPlayer.Group.Members.%i.IsAt...Limit`) and bit 12 (`0x10`
//! of the second byte) its pristine status (`OnMemberPristineStatusChanged`, `FUN_145c6a820`,
//! only with `javelin.groups-enable-sync-pristine`). Observed in the captures: `0x10` is set on
//! every connected member and cleared when it disconnects; `0x08` with its deaths in the raid
//! sessions (this server sets it while the member is dead); `0x01` on the member that leads (the
//! inviter of `HiveDynastiHealer`, `OPR_TEST3` and `opr_match_2`). In a players' raid `0x02`
//! marks the raid leader and `0x04` its assistants (`Hive gorgon raid third boss`, the 2422 that
//! made a member the leader at 230.534 s moved `0x02` to that member and gave the old leader
//! `0x04` at 230.588 s; `raid_group_influence_race` one member with `0x02` all along, the
//! player's own block gained `0x04` at 39.778 s before its raid moves from 43.292 s). In a raid
//! group the leader bit marks the group's lead: the member that took a seat in the empty group,
//! or the next one when it leaves; a game mode team keeps it, a war's, an invasion's and a
//! players' raid's group clears it again about 0.8 s later (Observed over the 122 ledgers with
//! the class; `nw_social` raids module doc). The other bits seen (`0x40` of the first byte,
//! `0x04` and `0x08` of the second) are not sent.
//!
//! The other children are kept as their bytes (read over 2.8 M retail bodies of 128 ledgers,
//! soc2 scan): the positions (member 0 and 1, raid 28 to 32), the waypoint (5), the game-mode
//! index (2: a flag byte, the index only after a 1; 413 bodies carry a lone 0), the ping (6), the
//! ping target (7) and the house list (8). Slot 0 children 0, 1 and 27 are in no retail body.
//!
//! A member's ping (child 6, [`MEMBER_PING_LEN`] bytes): the 14 bytes of its last 2407 and a
//! count of its 2407 calls (Observed: `raid_group_influence_race` 23 of 24 calls, each in the
//! pinger's slot 0.25 to 1.1 s later with the call's bytes and the count one higher, the
//! all-zero calls too; the count carries over into later groups, 1,407 join bodies).

use crate::appearance::PlayerIconData;
use crate::gde::{AssetId, GDE_ID_LEN, GdeMetadataReplicatedState};
use crate::payload::{BundleMember, MemberState};
use crate::slots::{read_children_64, read_slot_byte, write_children_64};
use crate::social::text::{CharacterRef, read_text, write_text};
use crate::wire::{MessageError, RAW_ID_LEN, Reader, Writer};

/// Type index of `Javelin::GroupDataComponentReplicatedState`.
pub const GROUP_DATA_TYPE_INDEX: u64 = 3451;
/// The component of the group data on the group entity (every retail group entity).
pub const GROUP_DATA_COMPONENT: u64 = 1;
/// The component of the group entity's spawn card.
pub const GROUP_CARD_COMPONENT: u64 = 0;
/// The group entity's asset: the same in all 5,042 group cards of 19 retail sessions.
pub const GROUP_ENTITY_ASSET: AssetId = AssetId {
    id: [
        0xb4, 0x42, 0x44, 0x2b, 0x49, 0xee, 0x52, 0x4e, 0x8c, 0x5f, 0xcc, 0xe5, 0x55, 0x0e, 0xdd,
        0xad,
    ],
    sub_id: 2,
};
/// Members of a group: five member blocks in slot 0 and five member slots.
pub const GROUP_SIZE: usize = 5;
/// Flag bit (first byte): the member is connected (the client's online status, Observed).
pub const FLAG_CONNECTED: u8 = 0x10;
/// Flag bit (first byte): the member is dead (the client's death's door status, Observed; set
/// while dead: Inferred, see the module text).
pub const FLAG_DEAD: u8 = 0x08;
/// Flag bit (first byte): the member leads the group (the client's leader status, Observed, see
/// the module text).
pub const FLAG_LEADER: u8 = 0x01;
/// Flag bit (first byte): the member leads its players' raid (Observed, see the module text).
pub const FLAG_RAID_LEADER: u8 = 0x02;
/// Flag bit (first byte): the member is an assistant of its players' raid (Observed, see the
/// module text).
pub const FLAG_RAID_ASSISTANT: u8 = 0x04;
/// The matchmaking role of every member block of a retail full card, the empty ones too.
pub const MATCHMAKING_ROLE_NONE: u8 = 1;
/// The role of a member that chose none (the inviter's block of the retail join card; the
/// client's `GroupFinderRole` `Invalid`, `FUN_14345ba40`).
pub const ROLE_NONE: u8 = 0;
/// The roles a player may choose with 5390: the client's `GroupFinderRole` values 2 and 3 (two
/// short names) and 4 (`Healer`) of `FUN_14345ba40`, below `Count` (5); 0 is `Invalid` and 1
/// `Pending`. The retail calls chose 2, 3 and 4 (Observed); which of 2 and 3 is the tank is
/// Unknown.
pub const CHOOSABLE_ROLES: core::ops::RangeInclusive<u8> = 2..=4;
/// The icon and colour index of a group without one (retail join card: `ff` both).
pub const NO_GROUP_INDEX: u8 = u8::MAX;
/// Health or mana in full, in percent.
pub const FULL_PERCENT: u8 = 100;
/// A member's ping child: the 2407 bytes and the call count.
pub const MEMBER_PING_LEN: usize = 15;
/// Bytes of a relative position (slot 0 child 0, member child 0).
pub const RELATIVE_POSITION_LEN: usize = 3;
/// Bytes of an absolute position: `f32` x and y, `u16` height (big-endian).
pub const ABSOLUTE_POSITION_LEN: usize = 10;
/// The lowest height of an absolute position (its `u16` 0), metres.
pub const ABSOLUTE_HEIGHT_MIN: f32 = -100.0;
/// The highest height of an absolute position (its `u16::MAX`), metres.
pub const ABSOLUTE_HEIGHT_MAX: f32 = 1000.0;
/// Metres of a relative position's full step range on each side of its anchor: a byte is
/// `RELATIVE_CENTRE + round(offset * 127 / RELATIVE_RANGE_M)`.
pub const RELATIVE_RANGE_M: f32 = 50.0;
/// The byte of a relative position at its anchor.
pub const RELATIVE_CENTRE: u8 = 127;
/// The leader's ping (slot 0 child 27).
pub const LEADER_PING_LEN: usize = 16;
/// A raid position (slot 0 children 28 to 32).
pub const RAID_POSITION_LEN: usize = 6;
/// A member's waypoint.
pub const WAYPOINT_LEN: usize = 8;
/// A member's ping target.
pub const PING_TARGET_LEN: usize = 9;
/// One house of the house list (full form).
const HOUSE_LEN: usize = 56;
/// House list entries per delta group.
const HOUSE_GROUP: u64 = 8;

/// Slots: slot 0 and one per member.
const SLOTS: u8 = 6;
/// Children of slot 0.
const SLOT_0_CHILDREN: u8 = 49;
/// Children of a member slot.
const MEMBER_SLOT_CHILDREN: u8 = 9;
/// The first member child of slot 0.
const FIRST_MEMBER_CHILD: u8 = 2;
/// Children per member block of slot 0.
const MEMBER_BLOCK: u8 = 5;
const ROLE: u8 = 0;
const MATCHMAKING_ROLE: u8 = 1;
const HEALTH: u8 = 2;
const MANA: u8 = 3;
const FLAGS: u8 = 4;
/// The first member card of slot 0.
const FIRST_MEMBER_CARD: u8 = 33;
const GROUP_ID: u8 = 38;
const DUNGEON_TIME: u8 = 39;
/// The first of the eight one-byte indexes.
const FIRST_INDEX: u8 = 40;
/// The one-byte indexes.
const INDEXES: usize = 8;
/// Index of the raid group among the indexes.
const RAID_GROUP_INDEX: usize = 0;
/// Index of the icon among the indexes.
const ICON_INDEX: usize = 2;
/// Index of the colour among the indexes.
const COLOR_INDEX: usize = 3;
const JOIN_QUEUE_THROTTLE: u8 = 48;
const LEADER_RELATIVE: u8 = 0;
const LEADER_ABSOLUTE: u8 = 1;
const LEADER_PING: u8 = 27;
const FIRST_RAID_POSITION: u8 = 28;
/// Member slot children.
const MEMBER_FACTION: u8 = 3;
const MEMBER_LEVEL: u8 = 4;
const MEMBER_RELATIVE: u8 = 0;
const MEMBER_ABSOLUTE: u8 = 1;
const MEMBER_GAME_MODE: u8 = 2;
const MEMBER_WAYPOINT: u8 = 5;
const MEMBER_PING: u8 = 6;
const MEMBER_PING_TARGET: u8 = 7;
const MEMBER_HOUSES: u8 = 8;
const FIELD: &str = "GroupDataComponentReplicatedState";

/// A member card (`groupMemberBaseData`, `FUN_145ce7c40`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupMemberCard {
    /// The member; none for an empty block.
    pub character: CharacterRef,
    /// Its name.
    pub name: String,
    /// Its icon.
    pub icon: PlayerIconData,
}

/// One member block of slot 0.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupMemberBlock {
    /// `groupMemberRole`.
    pub role: Option<u8>,
    /// `groupMemberMatchmakingRole`.
    pub matchmaking_role: Option<u8>,
    /// `groupMemberHealth`, percent.
    pub health: Option<u8>,
    /// `groupMemberMana`, percent.
    pub mana: Option<u8>,
    /// `groupMemberFlags`, as on the wire.
    pub flags: Option<[u8; 2]>,
    /// `groupMemberBaseData`.
    pub card: Option<GroupMemberCard>,
}

/// One member slot (slots 1 to 5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupMemberPlace {
    /// `groupMemberWorldPositionRelative`, as on the wire.
    pub position_relative: Option<[u8; RELATIVE_POSITION_LEN]>,
    /// `groupMemberWorldPositionAbsolute`, as on the wire.
    pub position_absolute: Option<[u8; ABSOLUTE_POSITION_LEN]>,
    /// `groupMemberGameModeIndex`: `Some(None)` for the lone 0 flag.
    pub game_mode_index: Option<Option<u8>>,
    /// `groupMemberFaction`.
    pub faction: Option<u8>,
    /// `groupMemberLevel`.
    pub level: Option<u8>,
    /// `groupMemberWaypointPosition`, as on the wire.
    pub waypoint: Option<[u8; WAYPOINT_LEN]>,
    /// `groupMemberPingData` (module text).
    pub ping: Option<[u8; MEMBER_PING_LEN]>,
    /// `groupMemberPingTargetPosition`, as on the wire.
    pub ping_target: Option<[u8; PING_TARGET_LEN]>,
    /// `groupMemberHouseIds`, the list's bytes.
    pub houses: Option<Vec<u8>>,
}

impl GroupMemberPlace {
    fn children(&self) -> u64 {
        [
            (self.position_relative.is_some(), MEMBER_RELATIVE),
            (self.position_absolute.is_some(), MEMBER_ABSOLUTE),
            (self.game_mode_index.is_some(), MEMBER_GAME_MODE),
            (self.faction.is_some(), MEMBER_FACTION),
            (self.level.is_some(), MEMBER_LEVEL),
            (self.waypoint.is_some(), MEMBER_WAYPOINT),
            (self.ping.is_some(), MEMBER_PING),
            (self.ping_target.is_some(), MEMBER_PING_TARGET),
            (self.houses.is_some(), MEMBER_HOUSES),
        ]
        .into_iter()
        .filter(|(present, _)| *present)
        .fold(0, |children, (_, child)| children | 1 << child)
    }

    fn read_child(&mut self, reader: &mut Reader<'_>, child: u8) -> Result<(), MessageError> {
        match child {
            MEMBER_RELATIVE => self.position_relative = Some(reader.array()?),
            MEMBER_ABSOLUTE => self.position_absolute = Some(reader.array()?),
            MEMBER_GAME_MODE => {
                let flag = reader.boolean()?;
                self.game_mode_index = Some(if flag { Some(reader.u8()?) } else { None });
            }
            MEMBER_FACTION => self.faction = Some(reader.u8()?),
            MEMBER_LEVEL => self.level = Some(reader.u8()?),
            MEMBER_WAYPOINT => self.waypoint = Some(reader.array()?),
            MEMBER_PING => self.ping = Some(reader.array()?),
            MEMBER_PING_TARGET => self.ping_target = Some(reader.array()?),
            MEMBER_HOUSES => {
                let start = reader.rest();
                skip_houses(reader)?;
                self.houses = Some(start[..start.len() - reader.remaining()].to_vec());
            }
            _ => {
                return Err(MessageError::Unsized {
                    field: FIELD,
                    byte: child,
                });
            }
        }
        Ok(())
    }

    fn write_child(&self, writer: &mut Writer, child: u8) {
        match child {
            MEMBER_RELATIVE => self.position_relative.map(|bytes| writer.bytes(&bytes)),
            MEMBER_ABSOLUTE => self.position_absolute.map(|bytes| writer.bytes(&bytes)),
            MEMBER_GAME_MODE => self.game_mode_index.map(|index| match index {
                Some(index) => writer.boolean(true).u8(index),
                None => writer.boolean(false),
            }),
            MEMBER_FACTION => self.faction.map(|value| writer.u8(value)),
            MEMBER_LEVEL => self.level.map(|value| writer.u8(value)),
            MEMBER_WAYPOINT => self.waypoint.map(|bytes| writer.bytes(&bytes)),
            MEMBER_PING => self.ping.map(|bytes| writer.bytes(&bytes)),
            MEMBER_PING_TARGET => self.ping_target.map(|bytes| writer.bytes(&bytes)),
            _ => self.houses.as_ref().map(|bytes| writer.bytes(bytes)),
        };
    }
}

/// Passes a house list: a count, 0 for the full form (a version, a count and the houses), else
/// that many delta entries in groups of 8 (a mask byte, then per entry its wide key, its version
/// and, when its mask bit is set, the house); the member layout of `member_layouts`.
fn skip_houses(reader: &mut Reader<'_>) -> Result<(), MessageError> {
    fn version(reader: &mut Reader<'_>) -> Result<(), MessageError> {
        if reader.boolean()? {
            reader.wide_prefixed()?;
        }
        Ok(())
    }
    let entries = reader.prefixed()?;
    if entries == 0 {
        version(reader)?;
        let houses = usize::try_from(reader.prefixed()?).map_err(|_| MessageError::Unsized {
            field: FIELD,
            byte: MEMBER_HOUSES,
        })?;
        reader.bytes(houses.saturating_mul(HOUSE_LEN))?;
        return Ok(());
    }
    let mut left = entries;
    while left > 0 {
        let group = left.min(HOUSE_GROUP);
        let mask = reader.u8()?;
        for entry in 0..group {
            reader.wide_prefixed()?;
            version(reader)?;
            if mask & 1 << entry != 0 {
                reader.bytes(HOUSE_LEN)?;
            }
        }
        left -= group;
    }
    Ok(())
}

/// A member's absolute position child (`groupMemberWorldPositionAbsolute`) of `x` (east), `y`
/// (north) and height `z` in metres: big-endian `f32` x and y, then the height as a big-endian
/// `u16` over [`ABSOLUTE_HEIGHT_MIN`]..[`ABSOLUTE_HEIGHT_MAX`], clamped. `None` when a value is
/// not finite.
pub fn absolute_position(x: f32, y: f32, z: f32) -> Option<[u8; ABSOLUTE_POSITION_LEN]> {
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return None;
    }
    let height = crate::position::height_to_raw(z, ABSOLUTE_HEIGHT_MIN, ABSOLUTE_HEIGHT_MAX);
    let mut bytes = [0; ABSOLUTE_POSITION_LEN];
    bytes[..4].copy_from_slice(&x.to_be_bytes());
    bytes[4..8].copy_from_slice(&y.to_be_bytes());
    bytes[8..].copy_from_slice(&height.to_be_bytes());
    Some(bytes)
}

/// A member's relative position child (`groupMemberWorldPositionRelative`): the offset of `at`
/// from `anchor` (its last absolute position), east, north and height, one byte each,
/// [`RELATIVE_CENTRE`] at the anchor and one step per `RELATIVE_RANGE_M / 127` metres. `None`
/// when an axis is out of the byte's range or not finite: a new anchor is then due.
pub fn relative_position(anchor: [f32; 3], at: [f32; 3]) -> Option<[u8; RELATIVE_POSITION_LEN]> {
    let mut bytes = [0; RELATIVE_POSITION_LEN];
    for (byte, (from, to)) in bytes.iter_mut().zip(anchor.into_iter().zip(at)) {
        let step = ((to - from) * f32::from(RELATIVE_CENTRE) / RELATIVE_RANGE_M).round();
        let value = f32::from(RELATIVE_CENTRE) + step;
        if !(0.0..=f32::from(u8::MAX)).contains(&value) {
            return None;
        }
        // In 0..=255 by the check above.
        *byte = value as u8;
    }
    Some(bytes)
}

/// `Javelin::GroupDataComponentReplicatedState`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupDataState {
    /// The member blocks of slot 0.
    pub members: [GroupMemberBlock; GROUP_SIZE],
    /// The member slots.
    pub places: [GroupMemberPlace; GROUP_SIZE],
    /// `groupId`.
    pub group_id: Option<[u8; RAW_ID_LEN]>,
    /// `groupDungeonTime`, Unix nanoseconds.
    pub dungeon_time_ns: Option<u64>,
    /// The eight one-byte indexes, children 40 to 47.
    pub indexes: [Option<u8>; INDEXES],
    /// `joinQueueThrottleActive`.
    pub join_queue_throttle: Option<bool>,
    /// `groupLeaderWorldPositionRelative`, as on the wire.
    pub leader_position_relative: Option<[u8; RELATIVE_POSITION_LEN]>,
    /// `groupLeaderWorldPositionAbsolute`, as on the wire.
    pub leader_position_absolute: Option<[u8; ABSOLUTE_POSITION_LEN]>,
    /// `groupLeaderPingData`, as on the wire.
    pub leader_ping: Option<[u8; LEADER_PING_LEN]>,
    /// `raidMemberPosition` 0 to 4, as on the wire.
    pub raid_positions: [Option<[u8; RAID_POSITION_LEN]>; GROUP_SIZE],
}

/// What the group entity shows of one member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMemberView {
    /// The character id.
    pub character: [u8; RAW_ID_LEN],
    /// Its name.
    pub name: String,
    /// Its icon.
    pub icon: PlayerIconData,
    /// Its role ([`ROLE_NONE`] or one of [`CHOOSABLE_ROLES`]).
    pub role: u8,
    /// Health in percent.
    pub health: u8,
    /// Mana in percent.
    pub mana: u8,
    /// Connected.
    pub connected: bool,
    /// Dead.
    pub dead: bool,
    /// Leads the group.
    pub leader: bool,
    /// Leads its players' raid.
    pub raid_leader: bool,
    /// Is an assistant of its players' raid.
    pub raid_assistant: bool,
    /// The faction (0 none).
    pub faction: u8,
    /// The level as the client's player data shows it.
    pub level: u8,
    /// Its ping child; `None` before its first 2407.
    pub ping: Option<[u8; MEMBER_PING_LEN]>,
    /// Its absolute position child ([`absolute_position`]); `None` before its sim told one.
    pub position: Option<[u8; ABSOLUTE_POSITION_LEN]>,
    /// Its relative position child ([`relative_position`]); `None` before its sim told one.
    pub relative: Option<[u8; RELATIVE_POSITION_LEN]>,
}

impl GroupMemberView {
    fn flags(&self) -> [u8; 2] {
        let mut first = 0;
        for (set, bit) in [
            (self.connected, FLAG_CONNECTED),
            (self.dead, FLAG_DEAD),
            (self.leader, FLAG_LEADER),
            (self.raid_leader, FLAG_RAID_LEADER),
            (self.raid_assistant, FLAG_RAID_ASSISTANT),
        ] {
            if set {
                first |= bit;
            }
        }
        [first, 0]
    }
}

impl GroupDataState {
    /// The whole state of group `group` with `members` in join order (at most [`GROUP_SIZE`];
    /// more are left out): every block is set, an empty one with no member, no flags and the
    /// matchmaking role of retail's empty blocks, so a member who left is cleared.
    pub fn whole(group: [u8; RAW_ID_LEN], members: &[GroupMemberView]) -> Self {
        let mut state = Self {
            group_id: Some(group),
            ..Self::default()
        };
        state.indexes[ICON_INDEX] = Some(NO_GROUP_INDEX);
        state.indexes[COLOR_INDEX] = Some(NO_GROUP_INDEX);
        for (index, block) in state.members.iter_mut().enumerate() {
            *block = match members.get(index) {
                Some(member) => GroupMemberBlock {
                    role: Some(member.role),
                    matchmaking_role: Some(MATCHMAKING_ROLE_NONE),
                    health: Some(member.health),
                    mana: Some(member.mana),
                    flags: Some(member.flags()),
                    card: Some(GroupMemberCard {
                        character: CharacterRef(Some(member.character)),
                        name: member.name.clone(),
                        icon: member.icon,
                    }),
                },
                None => GroupMemberBlock {
                    matchmaking_role: Some(MATCHMAKING_ROLE_NONE),
                    flags: Some([0; 2]),
                    card: Some(GroupMemberCard::default()),
                    ..GroupMemberBlock::default()
                },
            };
        }
        for (place, member) in state.places.iter_mut().zip(members) {
            *place = GroupMemberPlace {
                faction: Some(member.faction),
                level: Some(member.level),
                ping: member.ping,
                position_absolute: member.position,
                position_relative: member.relative,
                ..GroupMemberPlace::default()
            };
        }
        state
    }

    /// The state of group `index` of a raid (from 0): its raid group, icon and colour indexes
    /// are `index` (Observed: the ten group entities of the war raid of
    /// `arvaysa_ES_attacker_war_45vs45` 27.039 s carry their place in the raid's group list in
    /// all three; group 0 sends no icon and colour, the client's default 0).
    #[must_use]
    pub fn in_raid_group(mut self, index: u8) -> Self {
        for child in [RAID_GROUP_INDEX, ICON_INDEX, COLOR_INDEX] {
            self.indexes[child] = Some(index);
        }
        self
    }

    /// The change from `sent` (what the client has) to `self`: the member positions that changed
    /// alone when nothing else did (retail sends a member's position child by itself), else the
    /// whole state; `None` when nothing changed.
    #[must_use]
    pub fn change_from(&self, sent: &Self) -> Option<Self> {
        if self == sent {
            return None;
        }
        let mut rest = self.clone();
        for (place, old) in rest.places.iter_mut().zip(&sent.places) {
            place.position_absolute = old.position_absolute;
            place.position_relative = old.position_relative;
        }
        if rest != *sent {
            return Some(self.clone());
        }
        let mut change = Self::default();
        for ((place, new), old) in change.places.iter_mut().zip(&self.places).zip(&sent.places) {
            // A cleared child cannot be sent as a change: the whole state goes.
            if (new.position_absolute.is_none() && old.position_absolute.is_some())
                || (new.position_relative.is_none() && old.position_relative.is_some())
            {
                return Some(self.clone());
            }
            if new.position_absolute != old.position_absolute {
                place.position_absolute = new.position_absolute;
            }
            if new.position_relative != old.position_relative {
                place.position_relative = new.position_relative;
            }
        }
        Some(change)
    }

    /// Reads the state.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when the body ends early or sets a child not sized here.
    pub fn read(reader: &mut Reader<'_>) -> Result<Self, MessageError> {
        let slots = read_slot_byte(reader, FIELD, SLOTS)?;
        let mut state = Self::default();
        if slots & 1 != 0 {
            read_children_64(reader, FIELD, SLOT_0_CHILDREN, |reader, child| {
                state.read_slot_0_child(reader, child)
            })?;
        }
        for (index, place) in state.places.iter_mut().enumerate() {
            if slots & 1 << (index + 1) == 0 {
                continue;
            }
            read_children_64(reader, FIELD, MEMBER_SLOT_CHILDREN, |reader, child| {
                place.read_child(reader, child)
            })?;
        }
        Ok(state)
    }

    fn read_slot_0_child(
        &mut self,
        reader: &mut Reader<'_>,
        child: u8,
    ) -> Result<(), MessageError> {
        let unsized_child = MessageError::Unsized {
            field: FIELD,
            byte: child,
        };
        let member_end = FIRST_MEMBER_CHILD + MEMBER_BLOCK * GROUP_SIZE as u8;
        if (FIRST_MEMBER_CHILD..member_end).contains(&child) {
            let offset = child - FIRST_MEMBER_CHILD;
            let block = &mut self.members[usize::from(offset / MEMBER_BLOCK)];
            match offset % MEMBER_BLOCK {
                ROLE => block.role = Some(reader.u8()?),
                MATCHMAKING_ROLE => block.matchmaking_role = Some(reader.u8()?),
                HEALTH => block.health = Some(reader.u8()?),
                MANA => block.mana = Some(reader.u8()?),
                FLAGS => block.flags = Some(reader.array()?),
                _ => return Err(unsized_child),
            }
            return Ok(());
        }
        let cards_end = FIRST_MEMBER_CARD + GROUP_SIZE as u8;
        if (FIRST_MEMBER_CARD..cards_end).contains(&child) {
            self.members[usize::from(child - FIRST_MEMBER_CARD)].card = Some(GroupMemberCard {
                character: CharacterRef::read(reader)?,
                name: read_text(reader)?,
                icon: PlayerIconData::read(reader)?,
            });
            return Ok(());
        }
        let indexes_end = FIRST_INDEX + INDEXES as u8;
        if (FIRST_INDEX..indexes_end).contains(&child) {
            self.indexes[usize::from(child - FIRST_INDEX)] = Some(reader.u8()?);
            return Ok(());
        }
        let raid_end = FIRST_RAID_POSITION + GROUP_SIZE as u8;
        if (FIRST_RAID_POSITION..raid_end).contains(&child) {
            self.raid_positions[usize::from(child - FIRST_RAID_POSITION)] = Some(reader.array()?);
            return Ok(());
        }
        match child {
            LEADER_RELATIVE => self.leader_position_relative = Some(reader.array()?),
            LEADER_ABSOLUTE => self.leader_position_absolute = Some(reader.array()?),
            LEADER_PING => self.leader_ping = Some(reader.array()?),
            GROUP_ID => self.group_id = Some(reader.raw_id()?),
            DUNGEON_TIME => self.dungeon_time_ns = Some(reader.u64()?),
            JOIN_QUEUE_THROTTLE => self.join_queue_throttle = Some(reader.boolean()?),
            _ => return Err(unsized_child),
        }
        Ok(())
    }

    fn slot_0_children(&self) -> u64 {
        let mut children = 0_u64;
        for (index, block) in self.members.iter().enumerate() {
            // Five blocks: the index fits a byte.
            let first = FIRST_MEMBER_CHILD + MEMBER_BLOCK * index as u8;
            for (offset, present) in [
                block.role.is_some(),
                block.matchmaking_role.is_some(),
                block.health.is_some(),
                block.mana.is_some(),
                block.flags.is_some(),
            ]
            .into_iter()
            .enumerate()
            {
                if present {
                    children |= 1 << (u64::from(first) + offset as u64);
                }
            }
            if block.card.is_some() {
                children |= 1 << (u64::from(FIRST_MEMBER_CARD) + index as u64);
            }
        }
        for (index, position) in self.raid_positions.iter().enumerate() {
            if position.is_some() {
                children |= 1 << (u64::from(FIRST_RAID_POSITION) + index as u64);
            }
        }
        for (present, child) in [
            (self.leader_position_relative.is_some(), LEADER_RELATIVE),
            (self.leader_position_absolute.is_some(), LEADER_ABSOLUTE),
            (self.leader_ping.is_some(), LEADER_PING),
            (self.group_id.is_some(), GROUP_ID),
            (self.dungeon_time_ns.is_some(), DUNGEON_TIME),
            (self.join_queue_throttle.is_some(), JOIN_QUEUE_THROTTLE),
        ] {
            if present {
                children |= 1 << child;
            }
        }
        for (index, value) in self.indexes.iter().enumerate() {
            if value.is_some() {
                children |= 1 << (u64::from(FIRST_INDEX) + index as u64);
            }
        }
        children
    }

    fn write_slot_0_child(&self, writer: &mut Writer, child: u8) -> Result<(), MessageError> {
        let member_end = FIRST_MEMBER_CHILD + MEMBER_BLOCK * GROUP_SIZE as u8;
        if (FIRST_MEMBER_CHILD..member_end).contains(&child) {
            let offset = child - FIRST_MEMBER_CHILD;
            let block = &self.members[usize::from(offset / MEMBER_BLOCK)];
            let byte = match offset % MEMBER_BLOCK {
                ROLE => block.role,
                MATCHMAKING_ROLE => block.matchmaking_role,
                HEALTH => block.health,
                MANA => block.mana,
                FLAGS => {
                    block.flags.map(|flags| writer.bytes(&flags));
                    return Ok(());
                }
                _ => {
                    return Err(MessageError::Unsized {
                        field: FIELD,
                        byte: child,
                    });
                }
            };
            byte.map(|byte| writer.u8(byte));
            return Ok(());
        }
        let cards_end = FIRST_MEMBER_CARD + GROUP_SIZE as u8;
        if (FIRST_MEMBER_CARD..cards_end).contains(&child) {
            if let Some(card) = &self.members[usize::from(child - FIRST_MEMBER_CARD)].card {
                card.character.write(writer);
                write_text(writer, &card.name)?;
                card.icon.write(writer);
            }
            return Ok(());
        }
        let indexes_end = FIRST_INDEX + INDEXES as u8;
        if (FIRST_INDEX..indexes_end).contains(&child) {
            self.indexes[usize::from(child - FIRST_INDEX)].map(|value| writer.u8(value));
            return Ok(());
        }
        let raid_end = FIRST_RAID_POSITION + GROUP_SIZE as u8;
        if (FIRST_RAID_POSITION..raid_end).contains(&child) {
            self.raid_positions[usize::from(child - FIRST_RAID_POSITION)]
                .map(|bytes| writer.bytes(&bytes));
            return Ok(());
        }
        match child {
            LEADER_RELATIVE => {
                self.leader_position_relative
                    .map(|bytes| writer.bytes(&bytes));
            }
            LEADER_ABSOLUTE => {
                self.leader_position_absolute
                    .map(|bytes| writer.bytes(&bytes));
            }
            LEADER_PING => {
                self.leader_ping.map(|bytes| writer.bytes(&bytes));
            }
            GROUP_ID => {
                self.group_id.map(|id| writer.bytes(&id));
            }
            DUNGEON_TIME => {
                self.dungeon_time_ns.map(|time| writer.u64(time));
            }
            _ => {
                self.join_queue_throttle.map(|value| writer.boolean(value));
            }
        }
        Ok(())
    }

    /// Writes the state.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when a name is too long.
    pub fn write(&self, writer: &mut Writer) -> Result<(), MessageError> {
        let slot_0 = self.slot_0_children();
        let places: Vec<u64> = self.places.iter().map(GroupMemberPlace::children).collect();
        let mut slots = u8::from(slot_0 != 0);
        for (index, children) in places.iter().enumerate() {
            if *children != 0 {
                slots |= 1 << (index + 1);
            }
        }
        writer.u8(slots);
        if slot_0 != 0 {
            write_children_64(writer, slot_0, SLOT_0_CHILDREN, |writer, child| {
                self.write_slot_0_child(writer, child)
            })?;
        }
        for (place, children) in self.places.iter().zip(places) {
            if children == 0 {
                continue;
            }
            write_children_64::<MessageError>(
                writer,
                children,
                MEMBER_SLOT_CHILDREN,
                |writer, child| {
                    place.write_child(writer, child);
                    Ok(())
                },
            )?;
        }
        Ok(())
    }
}

/// The members of the group entity of group `group` with state `state`: the group data, then,
/// with `carded`, the spawn card whose entity reference is the group id (retail order: the data
/// first, the card after it).
pub fn group_entity_members(
    group: [u8; GDE_ID_LEN],
    state: GroupDataState,
    carded: bool,
) -> Vec<BundleMember> {
    let mut members = vec![BundleMember {
        component: GROUP_DATA_COMPONENT,
        state: MemberState::GroupData(Box::new(state)),
    }];
    if carded {
        members.push(BundleMember {
            component: GROUP_CARD_COMPONENT,
            state: MemberState::GdeMetadata(GdeMetadataReplicatedState {
                asset: Some(GROUP_ENTITY_ASSET),
                gde_ref: Some(group),
            }),
        });
    }
    members
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gear::tests::hex;

    /// The retail card of a group of three after its third member joined (HiveDynastiHealer,
    /// slot 0 only; names and ids replaced, the third member's level and faction of its slot).
    const RETAIL_JOIN_CARD: &str = concat!(
        "01",
        "f8016464",
        "1104",
        "df02016464",
        "1000",
        "00",
        "97646410",
        "0001",
        "8401",
        "e0",
        "05c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1",
        "03416e6e",
        "011b0331000018",
        "0000",
        "05c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2",
        "03426f62",
        "001a0028180318",
        "0000",
        "89",
        "05c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3",
        "03436964",
        "00170306100110",
        "0000",
        "a1a2a3a4a5a6a7a8a9aaabacadaeafb0",
        "03",
        "ffff",
    );

    #[test]
    fn a_retail_group_card_reads_and_writes_back() {
        let bytes = hex(RETAIL_JOIN_CARD);
        let mut reader = Reader::new(&bytes);
        let state = GroupDataState::read(&mut reader).expect("reads");
        reader.finish().expect("whole body");
        assert_eq!(state.members[0].flags, Some([0x11, 0x04]));
        assert_eq!(state.members[1].role, Some(2));
        assert_eq!(state.members[2].health, Some(FULL_PERCENT));
        assert_eq!(
            state.members[2]
                .card
                .as_ref()
                .map(|card| card.name.as_str()),
            Some("Cid")
        );
        assert_eq!(state.indexes[ICON_INDEX], Some(NO_GROUP_INDEX));
        let mut writer = Writer::new();
        state.write(&mut writer).expect("writes");
        assert_eq!(writer.finish(), bytes);
    }

    #[test]
    fn retail_health_and_flag_changes_read_and_write_back() {
        // Raid session changes: member 2 health and mana, member 4 health and mana; member 3
        // health, member 3 flags (dead) and member 4 health.
        for body in ["01808083635218611c", "018080a0000918005d"] {
            let bytes = hex(body);
            let mut reader = Reader::new(&bytes);
            let state = GroupDataState::read(&mut reader).expect("reads");
            reader.finish().expect("whole body");
            let mut writer = Writer::new();
            state.write(&mut writer).expect("writes");
            assert_eq!(writer.finish(), bytes, "{body}");
        }
    }

    /// Retail layouts of the children this server does not send (soc2 scan, 2,845,305 bodies of
    /// 128 ledgers read and written back the same; values replaced): a member slot with its
    /// positions, the lone game-mode flag, waypoint, ping and one house; slot 0 with the five
    /// raid positions; a member slot with game-mode index 3 and a ping target.
    #[test]
    fn retail_position_ping_and_house_children_read_and_write_back() {
        let member = concat!(
            "02",
            "ff",
            "807f81",
            "4545454545454545a0b0",
            "00",
            "01",
            "3c",
            "4646464646464646",
            "02474747474747474747474747000d",
            "02",
            "000001",
            "4848484848484848484848484848484848484848484848484848484848484848",
            "484848484848484848484848484848484848484848484848"
        );
        let raid = concat!(
            "01",
            "808080801f",
            "010203040506",
            "111213141516",
            "212223242526",
            "313233343536",
            "414243444546"
        );
        let target = concat!("04", "84", "0103", "01", "494949494949494902");
        for body in [member, raid, target] {
            let bytes = hex(body);
            let mut reader = Reader::new(&bytes);
            let state = GroupDataState::read(&mut reader).expect("reads");
            reader.finish().expect("whole body");
            let mut writer = Writer::new();
            state.write(&mut writer).expect("writes");
            assert_eq!(writer.finish(), bytes, "{body}");
        }
        let bytes = hex(member);
        let state = GroupDataState::read(&mut Reader::new(&bytes)).expect("reads");
        let place = &state.places[0];
        assert_eq!(place.game_mode_index, Some(None));
        assert_eq!(place.level, Some(0x3c));
        assert_eq!(place.ping.map(|ping| (ping[0], ping[14])), Some((2, 13)));
        assert_eq!(place.houses.as_ref().map(Vec::len), Some(3 + HOUSE_LEN));
        let bytes = hex(target);
        let state = GroupDataState::read(&mut Reader::new(&bytes)).expect("reads");
        assert_eq!(state.places[1].game_mode_index, Some(Some(3)));
        assert_eq!(state.places[1].ping_target.map(|t| t[8]), Some(2));
    }

    #[test]
    fn a_member_position_is_the_retail_absolute_child_and_goes_alone() {
        let bytes = absolute_position(8000.5, -12.25, 1000.0).expect("finite");
        assert_eq!(&bytes[..4], &8000.5f32.to_be_bytes());
        assert_eq!(&bytes[4..8], &(-12.25f32).to_be_bytes());
        assert_eq!(&bytes[8..], &u16::MAX.to_be_bytes());
        let low = absolute_position(0.0, 0.0, -500.0).expect("finite");
        assert_eq!(&low[8..], &[0, 0], "clamped to the range");
        let mid = absolute_position(0.0, 0.0, 450.0).expect("finite");
        let raw = u16::from_be_bytes([mid[8], mid[9]]);
        let back = f32::from(raw) / f32::from(u16::MAX) * 1100.0 - 100.0;
        assert!((back - 450.0).abs() < 0.01, "{back}");
        assert_eq!(absolute_position(f32::NAN, 0.0, 0.0), None);

        let mut sent = GroupDataState::default();
        sent.places[0].level = Some(5);
        sent.places[1].position_absolute = Some(bytes);
        assert_eq!(sent.change_from(&sent), None);
        let mut moved = sent.clone();
        moved.places[1].position_absolute = Some(low);
        let change = moved.change_from(&sent).expect("a change");
        let mut only = GroupDataState::default();
        only.places[1].position_absolute = Some(low);
        assert_eq!(change, only, "the position child alone");
        let mut writer = Writer::new();
        change.write(&mut writer).expect("writes");
        assert_eq!(writer.finish().len(), 1 + 1 + ABSOLUTE_POSITION_LEN);
        let mut healed = moved.clone();
        healed.members[0].health = Some(50);
        assert_eq!(
            healed.change_from(&sent),
            Some(healed.clone()),
            "else the whole state"
        );
        let mut cleared = sent.clone();
        cleared.places[1].position_absolute = None;
        assert_eq!(cleared.change_from(&sent), Some(cleared.clone()));
    }

    #[test]
    fn a_relative_position_is_the_retail_step_from_its_anchor() {
        let anchor = [100.0, 200.0, 30.0];
        assert_eq!(relative_position(anchor, anchor), Some([127; 3]));
        // Retail steps (dots1 scan): +2.86 m is 134, -49.04 m is 2, +48.95 m is 251.
        let at = [102.86, 200.0 - 49.04, 30.0 + 48.95];
        assert_eq!(relative_position(anchor, at), Some([134, 2, 251]));
        assert_eq!(
            relative_position(anchor, [100.0, 200.0, 30.0 - 50.1]),
            Some([127, 127, 0])
        );
        assert_eq!(
            relative_position(anchor, [100.0, 200.0, 30.0 - 50.5]),
            None,
            "out of range"
        );
        assert_eq!(
            relative_position(anchor, [151.0, 200.0, 30.0]),
            None,
            "out of range"
        );
        assert_eq!(relative_position(anchor, [f32::NAN, 200.0, 30.0]), None);

        let mut sent = GroupDataState::default();
        sent.places[2].position_absolute = absolute_position(1.0, 2.0, 3.0);
        sent.places[2].position_relative = Some([127; 3]);
        let mut moved = sent.clone();
        moved.places[2].position_relative = Some([130, 127, 127]);
        let mut only = GroupDataState::default();
        only.places[2].position_relative = Some([130, 127, 127]);
        assert_eq!(
            moved.change_from(&sent),
            Some(only),
            "the relative child alone"
        );
    }

    #[test]
    fn a_whole_state_sets_every_block_and_clears_the_empty_ones() {
        let member = |id: u8, leader: bool| GroupMemberView {
            character: [id; RAW_ID_LEN],
            name: format!("M{id}"),
            icon: PlayerIconData::default(),
            role: if leader {
                ROLE_NONE
            } else {
                *CHOOSABLE_ROLES.end()
            },
            health: FULL_PERCENT,
            mana: FULL_PERCENT,
            connected: true,
            dead: false,
            leader,
            raid_leader: false,
            raid_assistant: false,
            faction: 0,
            level: 5,
            ping: None,
            position: absolute_position(1.0, 2.0, 0.0),
            relative: Some([RELATIVE_CENTRE; 3]),
        };
        let group = [9; RAW_ID_LEN];
        let raid_assistant = GroupMemberView {
            raid_assistant: true,
            ..member(3, false)
        };
        let raid_leader = GroupMemberView {
            raid_leader: true,
            ..member(4, false)
        };
        let state = GroupDataState::whole(group, &[member(1, true), member(2, false)]);
        let raid = GroupDataState::whole(group, &[raid_leader, raid_assistant]);
        assert_eq!(
            raid.members[0].flags,
            Some([FLAG_CONNECTED | FLAG_RAID_LEADER, 0])
        );
        assert_eq!(
            raid.members[1].flags,
            Some([FLAG_CONNECTED | FLAG_RAID_ASSISTANT, 0])
        );
        assert_eq!(
            state.members[0].flags,
            Some([FLAG_CONNECTED | FLAG_LEADER, 0])
        );
        assert_eq!(state.members[1].flags, Some([FLAG_CONNECTED, 0]));
        assert_eq!(state.members[0].role, Some(ROLE_NONE));
        assert_eq!(state.members[1].role, Some(*CHOOSABLE_ROLES.end()));
        assert_eq!(state.members[2].role, None, "an empty block sends no role");
        assert_eq!(state.members[2].flags, Some([0, 0]));
        assert_eq!(state.members[2].card, Some(GroupMemberCard::default()));
        assert_eq!(state.places[1].level, Some(5));
        assert_eq!(state.places[2], GroupMemberPlace::default());
        let mut writer = Writer::new();
        state.write(&mut writer).expect("writes");
        let bytes = writer.finish();
        let mut reader = Reader::new(&bytes);
        assert_eq!(GroupDataState::read(&mut reader).expect("reads"), state);
        reader.finish().expect("whole body");
        let members = group_entity_members(group, state, true);
        assert_eq!(members.len(), 2);
        assert_eq!(members[1].component, GROUP_CARD_COMPONENT);
    }
}
