// SPDX-License-Identifier: AGPL-3.0-or-later
//! Combat effect pushes of the server (retail `HiveDynastiHealer`, `Hive catacomes`,
//! `dungeon_dynasty_tank_`, `arvaysa_ES_attacker_war_45vs45`,
//! `Hive_gorgon_raid_second_boss` ledgers).
//!
//! Every body starts with a facet header. After the header:
//!
//! - 2832 (hitscan effects, 81 bytes in all 5,658 retail bodies of 140 ledgers): see
//!   [`HitScanEffects`].
//! - 1924: one big-endian `u64`, the attacker (a facet entity in retail).
//! - 2900, 38, 3034, 3031, 2863: the header alone.
//! - 2909: a 16-byte id, a `u64`, a second 16-byte id and a `u64` (meanings Unknown).
//! - 5322: two big-endian `u32` and two bytes (the last is 1 in retail; meanings Unknown).
//! - 2720: a position (three `f32`), a target `u64` (`u64::MAX` shifted into the high bytes
//!   when there is none, as retail sends it) and one result byte.
//! - 5269: a big-endian `u16` (0x0800 in retail) and a variable part kept whole (its inner
//!   layout is not fully traced; 10 bytes in retail).
//! - 327 (a turret's projectile, `RS_offensive_war`: 25 bodies, one 46 to 97 ms after each
//!   4274 and only to its shooter): the header names the turret's projectile spawner and the
//!   turret; one byte (1 in every body; meaning Unknown), then the `GdeRef` of the projectile
//!   entity the server spawned (its raw id and its facet entity, big-endian), whose card comes
//!   in the same tick.

use crate::facet::FacetHeader;
use crate::wire::{MessageError, RAW_ID_LEN, Reader, Writer};

/// Type index of `ActionListComponentClientFacet_PlayHitScanEffects`.
pub const PLAY_HITSCAN_EFFECTS_TYPE_INDEX: u64 = 2832;
/// Type index of `DamageReceiverComponentClientFacet_DisplayImmuneText`.
pub const DISPLAY_IMMUNE_TEXT_TYPE_INDEX: u64 = 1924;
/// Type index of `ProjectileSpawnerComponentClientFacet_OnServerSpawn`.
pub const PROJECTILE_SERVER_SPAWN_TYPE_INDEX: u64 = 2900;
/// Type index of `AutoSpellComponentClientFacet_OnSpellCast`.
pub const AUTO_SPELL_CAST_TYPE_INDEX: u64 = 38;
/// Type index of `OffenseCollisionComponentClientFacet_OnDamageDamageable`.
pub const DAMAGE_DAMAGEABLE_TYPE_INDEX: u64 = 3034;
/// Type index of `SpellComponentClientFacet_ClientSpawnSiphon`.
pub const CLIENT_SPAWN_SIPHON_TYPE_INDEX: u64 = 2909;
/// Type index of `SlayerScriptClientFacet_SendEntityEvent`.
pub const SEND_ENTITY_EVENT_TYPE_INDEX: u64 = 5322;
/// Type index of `MomentaryOffenseComponentClientFacet_OnDamageDealt`.
pub const MOMENTARY_DAMAGE_DEALT_TYPE_INDEX: u64 = 3031;
/// Type index of `AutoSpellComponentClientFacet_OnLifetimeExpire`.
pub const AUTO_SPELL_LIFETIME_EXPIRE_TYPE_INDEX: u64 = 2863;
/// Type index of `TurretComponentClientFacet_OnHitscanServerResult`.
pub const TURRET_HITSCAN_RESULT_TYPE_INDEX: u64 = 2720;
/// Type index of `VitalsComponentClientFacet_NotifyDamageNumberBusOnTrueDamageReceived`.
pub const TRUE_DAMAGE_RECEIVED_TYPE_INDEX: u64 = 5269;
/// Type index of `ProjectileSpawnerComponentClientFacet_OnServerSpawnAuthoritativeProjectile`.
pub const AUTHORITATIVE_PROJECTILE_TYPE_INDEX: u64 = 327;
/// The byte before the projectile of every retail 327 (Observed: 1).
pub const AUTHORITATIVE_PROJECTILE_FLAG: u8 = 1;
/// The `GdeRef` length of a 327: the raw id and the facet entity.
const PROJECTILE_REF_LEN: usize = RAW_ID_LEN + size_of::<u64>();

/// Bytes after the header of every retail 2832 (5,658 of 5,658).
const HITSCAN_PAYLOAD_LEN: usize = 81;
/// The `u32` after the hit volume of every retail 2832.
const HITSCAN_ZERO: u32 = 0;
/// The `u32` after it in every retail 2832.
const HITSCAN_MAX: u32 = u32::MAX;
/// The `u32` after the ranged attack, the end of every retail 2832.
const HITSCAN_TAIL_ZERO: u32 = 0;
/// The facet entity of a shot that met no entity: `00000000ffffffff` (470 retail misses, all
/// with a zero raw id and a zero hit volume).
pub const HITSCAN_NO_TARGET: u64 = 0x0000_0000_ffff_ffff;

/// 2832 `PlayHitScanEffects`: one instant-hit shot of a mob, to the players that see it.
///
/// Layout after the header (big-endian): `from` and `to` (three `f32` each), the lowercase
/// CRC-32 of the shooter's damage table and of its row, the `GdeRef` of the entity the shot
/// met (16-byte raw id and facet entity; zeros and [`HITSCAN_NO_TARGET`] for none), an 8-byte
/// hit volume id (0 on a miss), `u32` 0, `u32::MAX`, one byte ([`HitScanEffects::flags`]), the
/// lowercase CRC-32 of the ranged attack and `u32` 0.
/// Observed: `a92786f2 ff11c4d0 … 278cbc17` = `HumanBlunderbussDamageTable`, `Basic_Shot`,
/// `Basic_Blunderbuss`; `a244e0e0 11831434 … 62982871` = `UndeadPistoleerDamageTable`,
/// `Undead_1H_Ranged_Pistol_Hip_Shot`; `fd3110d0 6b7fd9f0 … 8a86b572` =
/// `UndeadNavigatorDamageTable`, `Undead_Navigator_Pistol_Hip_Shot`, `HipFire`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitScanEffects {
    /// Where the shot starts (metres).
    pub from: [f32; 3],
    /// Where the shot ends (metres).
    pub to: [f32; 3],
    /// Lowercase CRC-32 of the damage table.
    pub damage_table: u32,
    /// Lowercase CRC-32 of the damage table row.
    pub damage_row: u32,
    /// The raw id of the entity met (zeros for none).
    pub hit_raw: [u8; RAW_ID_LEN],
    /// The facet entity of the entity met ([`HITSCAN_NO_TARGET`] for none).
    pub hit_entity: u64,
    /// The hit volume id (0 on a miss; which bone each id is: Unknown).
    pub hit_volume: u64,
    /// High nibble 0 to 15, low nibble 0 or 7 in retail (meaning Unknown).
    pub flags: u8,
    /// Lowercase CRC-32 of the ranged attack.
    pub ranged_attack: u32,
}

impl HitScanEffects {
    fn write(&self, writer: &mut Writer) {
        for value in self.from.iter().chain(&self.to) {
            writer.f32(*value);
        }
        writer
            .u32(self.damage_table)
            .u32(self.damage_row)
            .bytes(&self.hit_raw)
            .u64(self.hit_entity)
            .u64(self.hit_volume)
            .u32(HITSCAN_ZERO)
            .u32(HITSCAN_MAX)
            .u8(self.flags)
            .u32(self.ranged_attack)
            .u32(HITSCAN_TAIL_ZERO);
    }

    fn read(reader: &mut Reader<'_>) -> Result<Self, MessageError> {
        let mut position = || -> Result<[f32; 3], MessageError> {
            Ok([reader.f32()?, reader.f32()?, reader.f32()?])
        };
        let from = position()?;
        let to = position()?;
        let damage_table = reader.u32()?;
        let damage_row = reader.u32()?;
        let hit_raw = reader.raw_id()?;
        let hit_entity = reader.u64()?;
        let hit_volume = reader.u64()?;
        let zero = reader.u32()?;
        let max = reader.u32()?;
        let flags = reader.u8()?;
        let ranged_attack = reader.u32()?;
        let tail = reader.u32()?;
        if zero != HITSCAN_ZERO || max != HITSCAN_MAX || tail != HITSCAN_TAIL_ZERO {
            return Err(MessageError::BadTag {
                field: "hitscan fixed words",
                tag: flags,
            });
        }
        Ok(Self {
            from,
            to,
            damage_table,
            damage_row,
            hit_raw,
            hit_entity,
            hit_volume,
            flags,
            ranged_attack,
        })
    }
}

/// The `ActionListComponent` of a mob: the 2832 target less the shooter in 5,647 of 5,658
/// retail bodies (musketeers, pistoleers, blunderbuss and navigator mobs, ghastly snipers).
pub const MOB_ACTION_LIST: u64 = 0x0042_cec0_d97d_358e;
/// The same of the shipwrecked ghost (`GhostShipwreckedDamageTable`, its 11 bodies).
pub const GHOST_ACTION_LIST: u64 = 0xf07a_ab7a_16ec_bfed;
/// Lowercase CRC-32 of `GhostShipwreckedDamageTable`.
pub const GHOST_SHIPWRECKED_TABLE: u32 = 0xd988_2f20;
/// A hit volume id of the player body: the one in retail hits on players of the most posts
/// (10 posts; which bone: Unknown).
pub const PLAYER_HIT_VOLUME: u64 = 0x56c4_c333_1515_6673;
/// The flag byte sent: 0, one of the retail values (seen on hits and misses; meaning Unknown).
pub const HITSCAN_FLAGS: u8 = 0;

/// One instant-hit shot of mob `mob` that met player `hit` (`None`: nothing).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MobHitScan {
    /// The mob's entity number.
    pub mob: u64,
    /// Its `ActionListComponent` ([`MOB_ACTION_LIST`] or [`GHOST_ACTION_LIST`]).
    pub mob_component: u64,
    /// Where the shot starts.
    pub from: [f32; 3],
    /// Where it ends.
    pub to: [f32; 3],
    /// Lowercase CRC-32 of the damage table.
    pub damage_table: u32,
    /// Lowercase CRC-32 of the row.
    pub damage_row: u32,
    /// Lowercase CRC-32 of the ranged attack.
    pub ranged_attack: u32,
    /// The player entity number it met.
    pub hit: Option<u64>,
}

impl MobHitScan {
    /// The `ActionListComponent` of a mob of damage table `table` (lowercase CRC-32).
    pub const fn component_of(table: u32) -> u64 {
        if table == GHOST_SHIPWRECKED_TABLE {
            GHOST_ACTION_LIST
        } else {
            MOB_ACTION_LIST
        }
    }

    /// The 2832 of the shot.
    pub fn message(&self) -> CombatEffectMsg {
        let (hit_raw, hit_entity, hit_volume) = match self.hit {
            Some(player) => (
                crate::wire::raw_id_of_entity(player),
                crate::facet::facet_entity(player),
                PLAYER_HIT_VOLUME,
            ),
            None => ([0; RAW_ID_LEN], HITSCAN_NO_TARGET, 0),
        };
        CombatEffectMsg::HitScanEffects {
            header: FacetHeader::of(self.mob_component, self.mob),
            effects: HitScanEffects {
                from: self.from,
                to: self.to,
                damage_table: self.damage_table,
                damage_row: self.damage_row,
                hit_raw,
                hit_entity,
                hit_volume,
                flags: HITSCAN_FLAGS,
                ranged_attack: self.ranged_attack,
            },
        }
    }
}

/// A combat effect push of the server.
#[derive(Debug, Clone, PartialEq)]
pub enum CombatEffectMsg {
    /// 2832: play the effect of an instant-hit shot.
    HitScanEffects {
        /// The header.
        header: FacetHeader,
        /// The shot.
        effects: HitScanEffects,
    },
    /// 1924: show the Immune text; the `u64` is the attacker (a facet entity in retail).
    DisplayImmuneText {
        /// The header.
        header: FacetHeader,
        /// The attacker.
        attacker: u64,
    },
    /// 2900: the server spawned a projectile.
    ProjectileServerSpawn {
        /// The header.
        header: FacetHeader,
    },
    /// 38: a placed thing cast its spell on its own.
    AutoSpellCast {
        /// The header.
        header: FacetHeader,
    },
    /// 3034: an attack hit a damageable thing.
    DamageDamageable {
        /// The header.
        header: FacetHeader,
    },
    /// 2909: start a siphon.
    ClientSpawnSiphon {
        /// The header.
        header: FacetHeader,
        /// A 16-byte id (meaning Unknown).
        first_id: [u8; RAW_ID_LEN],
        /// A value after it (meaning Unknown).
        first: u64,
        /// A second 16-byte id (meaning Unknown).
        second_id: [u8; RAW_ID_LEN],
        /// A value after it (meaning Unknown).
        second: u64,
    },
    /// 5322: an entity event of a script.
    SendEntityEvent {
        /// The header.
        header: FacetHeader,
        /// The event (meaning Unknown).
        event: u32,
        /// A second value (0 in retail; meaning Unknown).
        extra: u32,
        /// A byte (0 in retail; meaning Unknown).
        flag_a: u8,
        /// A byte (1 in retail; meaning Unknown).
        flag_b: u8,
    },
    /// 3031: damage the player just dealt.
    MomentaryDamageDealt {
        /// The header.
        header: FacetHeader,
    },
    /// 2863: a placed thing ran out of time.
    AutoSpellLifetimeExpire {
        /// The header.
        header: FacetHeader,
    },
    /// 2720: the result of a shot of a mounted weapon.
    TurretHitscanResult {
        /// The header.
        header: FacetHeader,
        /// Where the shot landed (metres).
        position: [f32; 3],
        /// The target (a facet entity; no target in retail is `0x0000_0000_ffff_ffff`).
        target: u64,
        /// The index of the target's hit volume that the shot met, `0xff` for none (Observed:
        /// the client handler at `0x144167b00` passes it to the impact handler `0x14451ab80`,
        /// which asks the target's `HitVolumeComponent` for the volume at that index).
        result: u8,
    },
    /// 327: the projectile a turret shot of the player spawned.
    AuthoritativeProjectile {
        /// The header: the turret's projectile spawner and the turret.
        header: FacetHeader,
        /// The byte before the projectile ([`AUTHORITATIVE_PROJECTILE_FLAG`]).
        flag: u8,
        /// The projectile entity's `GdeRef`.
        projectile: [u8; PROJECTILE_REF_LEN],
    },
    /// 5269: true damage the player took. The part after the `u16` is kept whole.
    TrueDamageReceived {
        /// The header.
        header: FacetHeader,
        /// The first value (0x0800 in retail; meaning Unknown).
        flags: u16,
        /// The bytes after the `u16` (kept whole; inner layout not fully traced).
        payload: Vec<u8>,
    },
}

impl CombatEffectMsg {
    /// Whether `type_index` is a combat effect push.
    pub const fn is_type(type_index: u64) -> bool {
        matches!(
            type_index,
            PLAY_HITSCAN_EFFECTS_TYPE_INDEX
                | DISPLAY_IMMUNE_TEXT_TYPE_INDEX
                | PROJECTILE_SERVER_SPAWN_TYPE_INDEX
                | AUTO_SPELL_CAST_TYPE_INDEX
                | DAMAGE_DAMAGEABLE_TYPE_INDEX
                | CLIENT_SPAWN_SIPHON_TYPE_INDEX
                | SEND_ENTITY_EVENT_TYPE_INDEX
                | MOMENTARY_DAMAGE_DEALT_TYPE_INDEX
                | AUTO_SPELL_LIFETIME_EXPIRE_TYPE_INDEX
                | TURRET_HITSCAN_RESULT_TYPE_INDEX
                | AUTHORITATIVE_PROJECTILE_TYPE_INDEX
                | TRUE_DAMAGE_RECEIVED_TYPE_INDEX
        )
    }

    /// The type index of the push.
    pub const fn type_index(&self) -> u64 {
        match self {
            Self::HitScanEffects { .. } => PLAY_HITSCAN_EFFECTS_TYPE_INDEX,
            Self::DisplayImmuneText { .. } => DISPLAY_IMMUNE_TEXT_TYPE_INDEX,
            Self::ProjectileServerSpawn { .. } => PROJECTILE_SERVER_SPAWN_TYPE_INDEX,
            Self::AutoSpellCast { .. } => AUTO_SPELL_CAST_TYPE_INDEX,
            Self::DamageDamageable { .. } => DAMAGE_DAMAGEABLE_TYPE_INDEX,
            Self::ClientSpawnSiphon { .. } => CLIENT_SPAWN_SIPHON_TYPE_INDEX,
            Self::SendEntityEvent { .. } => SEND_ENTITY_EVENT_TYPE_INDEX,
            Self::MomentaryDamageDealt { .. } => MOMENTARY_DAMAGE_DEALT_TYPE_INDEX,
            Self::AutoSpellLifetimeExpire { .. } => AUTO_SPELL_LIFETIME_EXPIRE_TYPE_INDEX,
            Self::TurretHitscanResult { .. } => TURRET_HITSCAN_RESULT_TYPE_INDEX,
            Self::AuthoritativeProjectile { .. } => AUTHORITATIVE_PROJECTILE_TYPE_INDEX,
            Self::TrueDamageReceived { .. } => TRUE_DAMAGE_RECEIVED_TYPE_INDEX,
        }
    }

    /// The header of the push.
    pub const fn header(&self) -> FacetHeader {
        match self {
            Self::HitScanEffects { header, .. }
            | Self::DisplayImmuneText { header, .. }
            | Self::ProjectileServerSpawn { header }
            | Self::AutoSpellCast { header }
            | Self::DamageDamageable { header }
            | Self::ClientSpawnSiphon { header, .. }
            | Self::SendEntityEvent { header, .. }
            | Self::MomentaryDamageDealt { header }
            | Self::AutoSpellLifetimeExpire { header }
            | Self::TurretHitscanResult { header, .. }
            | Self::AuthoritativeProjectile { header, .. }
            | Self::TrueDamageReceived { header, .. } => *header,
        }
    }

    /// Decodes the body of the push of `type_index`.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when the body does not match its layout or `type_index` is not
    /// a combat effect push.
    pub fn decode(type_index: u64, body: &[u8]) -> Result<Self, MessageError> {
        let mut reader = Reader::new(body);
        let header = FacetHeader::read(&mut reader)?;
        let message = match type_index {
            PLAY_HITSCAN_EFFECTS_TYPE_INDEX => Self::HitScanEffects {
                header,
                effects: HitScanEffects::read(&mut reader)?,
            },
            DISPLAY_IMMUNE_TEXT_TYPE_INDEX => Self::DisplayImmuneText {
                header,
                attacker: reader.u64()?,
            },
            PROJECTILE_SERVER_SPAWN_TYPE_INDEX => Self::ProjectileServerSpawn { header },
            AUTO_SPELL_CAST_TYPE_INDEX => Self::AutoSpellCast { header },
            DAMAGE_DAMAGEABLE_TYPE_INDEX => Self::DamageDamageable { header },
            CLIENT_SPAWN_SIPHON_TYPE_INDEX => Self::ClientSpawnSiphon {
                header,
                first_id: reader.raw_id()?,
                first: reader.u64()?,
                second_id: reader.raw_id()?,
                second: reader.u64()?,
            },
            SEND_ENTITY_EVENT_TYPE_INDEX => Self::SendEntityEvent {
                header,
                event: reader.u32()?,
                extra: reader.u32()?,
                flag_a: reader.u8()?,
                flag_b: reader.u8()?,
            },
            MOMENTARY_DAMAGE_DEALT_TYPE_INDEX => Self::MomentaryDamageDealt { header },
            AUTO_SPELL_LIFETIME_EXPIRE_TYPE_INDEX => Self::AutoSpellLifetimeExpire { header },
            TURRET_HITSCAN_RESULT_TYPE_INDEX => Self::TurretHitscanResult {
                header,
                position: [reader.f32()?, reader.f32()?, reader.f32()?],
                target: reader.u64()?,
                result: reader.u8()?,
            },
            AUTHORITATIVE_PROJECTILE_TYPE_INDEX => Self::AuthoritativeProjectile {
                header,
                flag: reader.u8()?,
                projectile: reader.array()?,
            },
            TRUE_DAMAGE_RECEIVED_TYPE_INDEX => Self::TrueDamageReceived {
                header,
                flags: reader.u16()?,
                payload: reader.rest().to_vec(),
            },
            _ => {
                return Err(MessageError::BadTag {
                    field: "combat effect",
                    tag: u8::try_from(type_index).unwrap_or(u8::MAX),
                });
            }
        };
        match &message {
            Self::TrueDamageReceived { .. } => {}
            _ => reader.finish()?,
        }
        Ok(message)
    }

    /// The body bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        self.header().write(&mut writer);
        match self {
            Self::HitScanEffects { effects, .. } => effects.write(&mut writer),
            Self::DisplayImmuneText { attacker, .. } => {
                writer.u64(*attacker);
            }
            Self::ProjectileServerSpawn { .. }
            | Self::AutoSpellCast { .. }
            | Self::DamageDamageable { .. }
            | Self::MomentaryDamageDealt { .. }
            | Self::AutoSpellLifetimeExpire { .. } => {}
            Self::ClientSpawnSiphon {
                first_id,
                first,
                second_id,
                second,
                ..
            } => {
                writer
                    .bytes(first_id)
                    .u64(*first)
                    .bytes(second_id)
                    .u64(*second);
            }
            Self::SendEntityEvent {
                event,
                extra,
                flag_a,
                flag_b,
                ..
            } => {
                writer.u32(*event).u32(*extra).u8(*flag_a).u8(*flag_b);
            }
            Self::TurretHitscanResult {
                position,
                target,
                result,
                ..
            } => {
                for value in position {
                    writer.f32(*value);
                }
                writer.u64(*target).u8(*result);
            }
            Self::AuthoritativeProjectile {
                flag, projectile, ..
            } => {
                writer.u8(*flag).bytes(projectile);
            }
            Self::TrueDamageReceived { flags, payload, .. } => {
                writer.u16(*flags).bytes(payload);
            }
        }
        writer.finish()
    }
}

/// The retail payload length check of a 2832 (used by the tests).
pub const HITSCAN_BODY_LEN: usize = HITSCAN_PAYLOAD_LEN + 16;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facet::facet_entity;
    use crate::gear::tests::hex;
    use crate::wire::raw_id_of_entity;

    /// The six floats 1 to 6: retail positions are not kept in tests.
    const POSITIONS: &str = "3f80000040000000404000004080000040a0000040c00000";
    /// Retail `SQ-Smell-the-Future` record 10022 (first of 5 pellets): a blunderbuss mob's
    /// miss; header and every byte after the positions as recorded.
    const HITSCAN_MISS_HEAD: &str = "1e0abd40c6435c881dc7ee7fecc626fa";
    const HITSCAN_MISS_TAIL: &str = "a92786f2ff11c4d00000000000000000000000000000000000000000ffffffff000000000000000000000000ffffffff20278cbc1700000000";
    /// Retail `Playthrough_Part_07` record 38506: a musketeer's hit; the entity it met is
    /// replaced by entity 7.
    const HITSCAN_HIT_HEAD: &str = "4adc9200faa45d2e4a99c340212727a01923ca2049046314";
    const HITSCAN_HIT_TAIL: &str = "9710aa22ba3b9b0b00000000ffffffffb7e048bcba00000000";
    /// Retail `HiveDynastiHealer`: an immune text, a projectile spawn and a damage-damageable,
    /// each with its header.
    const IMMUNE: &str = "b01294861fa0348de34e14f344a974cc2ebceaedd57c7b16";
    const SPAWN: &str = "fcf79ce85d358f6057c6de6488f3b132";
    const DAMAGEABLE: &str = "ef5e51a5066ff189fa8cac518ff0018c";
    /// Retail `Hive catacomes`: an entity event and a momentary damage.
    const EVENT: &str = "d031a70a26b37b7e17dac059d4b3c078fab6c9fe000000000001";
    const MOMENTARY: &str = "acff22485b37b72341e2606d20968b32";
    /// Retail `Hive HEALER ABILITYS`: a siphon and an auto spell cast.
    const SIPHON: &str = "ba802e4517d07334d75ad10de51c96527076546a45b286a635b1a4ecbc63725aa686b2456a5476708899ac23a7a5049f4e21845eebf40a679f04a5a723ac9988";
    const AUTO_CAST: &str = "c5ef88eb137436f7f6fd4df123504ade";
    /// Retail war: a turret result with no target and one with a target.
    const TURRET_NONE: &str =
        "b7e7192ce31a9c7d4cd31e6478d6829e45baa6d145a71f6a4262d8c000000000ffffffffff";
    const TURRET_HIT: &str =
        "b7e7192ce31a9c7d4cd31e6478d6829e45ba79a145a736b642679668a944a4750a5b26ec04";
    /// Retail `RS_offensive_war` 860.017 s: the projectile of a cannon shot.
    const PROJECTILE: &str =
        "226ffdf02d207733589db2505bb1e5c8017aee8d51865a2a2171e59f8c7d48bfd2212a5a86518dee7a";
    /// Retail `Hive_gorgon_raid_second_boss`: true damage.
    const TRUE_DAMAGE: &str = "ced4d31dedf93e30e34e14f344a974cc0800010443acf7983f800000";

    #[test]
    fn the_retail_bodies_read_and_write_back() {
        for (type_index, body) in [
            (DISPLAY_IMMUNE_TEXT_TYPE_INDEX, IMMUNE),
            (PROJECTILE_SERVER_SPAWN_TYPE_INDEX, SPAWN),
            (DAMAGE_DAMAGEABLE_TYPE_INDEX, DAMAGEABLE),
            (SEND_ENTITY_EVENT_TYPE_INDEX, EVENT),
            (MOMENTARY_DAMAGE_DEALT_TYPE_INDEX, MOMENTARY),
            (CLIENT_SPAWN_SIPHON_TYPE_INDEX, SIPHON),
            (AUTO_SPELL_CAST_TYPE_INDEX, AUTO_CAST),
            (TURRET_HITSCAN_RESULT_TYPE_INDEX, TURRET_NONE),
            (TURRET_HITSCAN_RESULT_TYPE_INDEX, TURRET_HIT),
            (AUTHORITATIVE_PROJECTILE_TYPE_INDEX, PROJECTILE),
            (TRUE_DAMAGE_RECEIVED_TYPE_INDEX, TRUE_DAMAGE),
        ] {
            let push = CombatEffectMsg::decode(type_index, &hex(body)).expect("reads");
            assert_eq!(push.type_index(), type_index);
            assert!(CombatEffectMsg::is_type(type_index));
            assert_eq!(push.encode(), hex(body), "{type_index}");
        }
        let CombatEffectMsg::SendEntityEvent { event, flag_b, .. } =
            CombatEffectMsg::decode(SEND_ENTITY_EVENT_TYPE_INDEX, &hex(EVENT)).expect("reads")
        else {
            panic!("event");
        };
        assert_eq!((event, flag_b), (0xfab6_c9fe, 1));
    }

    fn hit_body() -> Vec<u8> {
        let mut body = hex(&HITSCAN_HIT_HEAD[..32]);
        body.extend(hex(POSITIONS));
        body.extend(hex(&HITSCAN_HIT_HEAD[32..]));
        body.extend(raw_id_of_entity(7));
        body.extend(facet_entity(7).to_be_bytes());
        body.extend(hex(HITSCAN_HIT_TAIL));
        body
    }

    #[test]
    fn retail_2832_bodies_read_and_write_back() {
        let miss = hex(&format!("{HITSCAN_MISS_HEAD}{POSITIONS}{HITSCAN_MISS_TAIL}"));
        for body in [miss.clone(), hit_body()] {
            assert_eq!(body.len(), HITSCAN_BODY_LEN);
            let push = CombatEffectMsg::decode(PLAY_HITSCAN_EFFECTS_TYPE_INDEX, &body).expect("reads");
            assert_eq!(push.encode(), body);
        }
        let Ok(CombatEffectMsg::HitScanEffects { header, effects }) =
            CombatEffectMsg::decode(PLAY_HITSCAN_EFFECTS_TYPE_INDEX, &miss)
        else {
            panic!("hitscan");
        };
        assert_eq!(header.target.wrapping_sub(header.entity), MOB_ACTION_LIST);
        assert_eq!(
            (effects.damage_table, effects.damage_row, effects.ranged_attack),
            (0xa927_86f2, 0xff11_c4d0, 0x278c_bc17)
        );
        assert_eq!((effects.hit_entity, effects.hit_volume), (HITSCAN_NO_TARGET, 0));
        assert_eq!((effects.from, effects.to), ([1.0, 2.0, 3.0], [4.0, 5.0, 6.0]));
        let Ok(CombatEffectMsg::HitScanEffects { effects, .. }) =
            CombatEffectMsg::decode(PLAY_HITSCAN_EFFECTS_TYPE_INDEX, &hit_body())
        else {
            panic!("hitscan");
        };
        assert_eq!(effects.hit_entity, facet_entity(7));
        assert_eq!((effects.flags, effects.ranged_attack), (0xb7, 0xe048_bcba));
    }

    #[test]
    fn a_mob_shot_builds_the_retail_body() {
        let shot = MobHitScan {
            mob: 5,
            mob_component: MOB_ACTION_LIST,
            from: [1.0, 2.0, 3.0],
            to: [4.0, 5.0, 6.0],
            damage_table: 0xa927_86f2,
            damage_row: 0xff11_c4d0,
            ranged_attack: 0x278c_bc17,
            hit: None,
        };
        let body = shot.message().encode();
        assert_eq!(body.len(), HITSCAN_BODY_LEN);
        let header = FacetHeader::of(MOB_ACTION_LIST, 5);
        let mut want = Writer::new();
        header.write(&mut want);
        let mut want = want.finish();
        want.extend(hex(POSITIONS));
        // The recorded miss, its flag byte (0x20) set to 0.
        want.extend(hex(&HITSCAN_MISS_TAIL.replace("ffffffff20278cbc", "ffffffff00278cbc")));
        assert_eq!(body, want);
        let hit = MobHitScan {
            hit: Some(7),
            ..shot
        };
        let Ok(CombatEffectMsg::HitScanEffects { effects, .. }) =
            CombatEffectMsg::decode(PLAY_HITSCAN_EFFECTS_TYPE_INDEX, &hit.message().encode())
        else {
            panic!("hitscan");
        };
        assert_eq!(effects.hit_raw, raw_id_of_entity(7));
        assert_eq!(effects.hit_entity, facet_entity(7));
        assert_eq!(effects.hit_volume, PLAYER_HIT_VOLUME);
    }

    #[test]
    fn other_types_and_short_bodies_are_refused() {
        assert!(matches!(
            CombatEffectMsg::decode(1, &hex(IMMUNE)),
            Err(MessageError::BadTag { .. })
        ));
        assert!(CombatEffectMsg::decode(DISPLAY_IMMUNE_TEXT_TYPE_INDEX, &hex(SPAWN)).is_err());
    }
}
