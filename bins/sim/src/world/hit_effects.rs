// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: combat effect pushes found in the retail recordings
//! (`reports/recordings/combat-effects.md`).
//!
//! **2832 `PlayHitScanEffects`.** A mob's hit scan shot (musket, pistol, blunderbuss, ghost
//! bolt) goes to the players that see the mob, hit or miss. Observed: 5,658 bodies in 140
//! ledgers, every shooter a mob (never the recording player, whose own shots get none); 947
//! met the recording player, 4,241 another entity, 470 nothing. On a hit on the player, its
//! 3601 came first and the 2832 a median 55 ms later (802 of 947 within 100 ms). Each pellet
//! of a blunderbuss has its own 2832 (`SQ-Smell-the-Future` record 10022: 5); the sim fires
//! one ray, so one is sent.
//!
//! **4298 `OnHealedPlayer`.** Goes to the healer only, when it heals another player: 12,557 of
//! 12,557 retail bodies (28 ledgers) name the recording player in the header and another
//! player as healed; none has an amount of 0 (amounts down to 2.3: the health restored).

use nw_formats::objectstream::lowercase_crc32;
use nw_messages::combat_effects::MobHitScan;
use nw_messages::{OnHealedMsg, ServerMessage};
use nw_sim_core::Position;

use super::{Player, SimWorld, send_now};
use crate::mob_ai::RangedClip;
use crate::mobs::MobAttackIntent;

/// The 2832 of a hit scan the mob of `intent` fires with `clip` from `muzzle` at `aim`, before it
/// lands; `None` without a damage table row.
pub(super) fn mob_hit_scan(
    intent: &MobAttackIntent,
    clip: &RangedClip,
    muzzle: Position,
    aim: Position,
) -> Option<MobHitScan> {
    let strike = intent.strike.as_ref()?;
    let table = lowercase_crc32(&strike.table);
    Some(MobHitScan {
        mob: intent.mob,
        mob_component: MobHitScan::component_of(table),
        from: [muzzle.x, muzzle.y, muzzle.z],
        to: [aim.x, aim.y, aim.z],
        damage_table: table,
        damage_row: lowercase_crc32(&strike.row),
        ranged_attack: lowercase_crc32(&clip.attack),
        hit: None,
    })
}

impl SimWorld {
    /// Sends `scan` when it lands: on player `met.0` at `met.1`, else at its aim.
    pub(super) fn send_mob_hit_scan(&mut self, scan: MobHitScan, met: Option<(u64, Position)>) {
        let scan = match met {
            Some((player, at)) => MobHitScan {
                hit: Some(player),
                to: [at.x, at.y, at.z],
                ..scan
            },
            None => scan,
        };
        // The client drops a call for a mob it does not see.
        self.send_to_all(&[ServerMessage::CombatEffect(scan.message())]);
    }

    /// Player `healer` restored `amount` health of player `healed`: the healer's heal number.
    pub(super) fn send_heal_number(&mut self, healer: u64, healed: u64, amount: u32) {
        if healer == healed || amount == 0 {
            return;
        }
        let connection = self.by_connection.values().find_map(|entity| {
            self.world
                .get::<Player>(*entity)
                .filter(|player| player.number == healer)
                .map(|player| player.connection.clone())
        });
        let Some(connection) = connection else {
            return;
        };
        // Health of a few thousand: f32 holds it.
        let message = OnHealedMsg::of(healer, healed, amount as f32);
        send_now(
            &mut self.combat_messages,
            &connection,
            &[ServerMessage::OnHealed(message)],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nw_messages::BodyCodec;
    use nw_messages::combat_effects::{
        CombatEffectMsg, HITSCAN_NO_TARGET, MOB_ACTION_LIST, PLAYER_HIT_VOLUME,
    };

    use crate::world::tests::{join, messages_to, table, world_with_spawns};

    /// Retail `Hatchery` record 22727: a 4298 to the healer of 271.32227 (`4387a940`); its
    /// header and healed entity are players 1 and 2 here.
    #[test]
    fn a_heal_number_has_the_retail_layout() {
        let body = OnHealedMsg::of(1, 2, 271.322_27).encode().expect("encodes");
        assert_eq!(body.len(), 28, "all 12,557 retail bodies are 28 bytes");
        let header = nw_messages::FacetHeader::of_child(
            nw_messages::facet::component::VITALS,
            nw_messages::facet::component::STATS_CHILD,
            1,
        );
        assert_eq!(body[..8], header.target.to_be_bytes());
        assert_eq!(body[8..16], header.entity.to_be_bytes());
        assert_eq!(body[16..24], nw_messages::facet::facet_entity(2).to_be_bytes());
        assert_eq!(body[24..], [0x43, 0x87, 0xa9, 0x40]);
    }

    #[test]
    fn only_the_healer_of_another_player_gets_a_heal_number() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, 1000.0);
        join(&mut world, 2, 1002.0);
        let _ = world.take_messages();
        world.send_heal_number(1, 2, 250);
        world.send_heal_number(2, 2, 250);
        world.send_heal_number(1, 2, 0);
        let out = world.take_messages();
        assert_eq!(
            messages_to(&out, 1),
            vec![ServerMessage::OnHealed(OnHealedMsg::of(1, 2, 250.0))]
        );
        assert!(
            !messages_to(&out, 2)
                .iter()
                .any(|message| matches!(message, ServerMessage::OnHealed(_)))
        );
    }

    #[test]
    fn a_hit_scan_names_the_player_it_met_and_its_body() {
        let scan = MobHitScan {
            mob: 9,
            mob_component: MOB_ACTION_LIST,
            from: [1.0, 2.0, 3.0],
            to: [4.0, 5.0, 6.0],
            damage_table: 1,
            damage_row: 2,
            ranged_attack: 3,
            hit: None,
        };
        let CombatEffectMsg::HitScanEffects { effects, .. } = scan.message() else {
            panic!("2832");
        };
        assert_eq!((effects.hit_entity, effects.hit_volume), (HITSCAN_NO_TARGET, 0));
        let hit = MobHitScan {
            hit: Some(4),
            ..scan
        };
        let CombatEffectMsg::HitScanEffects { effects, .. } = hit.message() else {
            panic!("2832");
        };
        assert_eq!(effects.hit_volume, PLAYER_HIT_VOLUME);
        assert_eq!(effects.hit_entity, nw_messages::facet::facet_entity(4));
    }
}
