//! Undying: a PvP camp under attack (camp raid study 2026-12-04). Retail
//! `destroying_losing_camp_pvp`: one camp T5 PvP (`HP` 22000) broken by one attacker in 10 hits,
//! the attacker's view (`pvp_destroying_enemy_camp`) and the owner's
//! (`enemy_pvp_destroying_camp`); `Hivecamp` for the placement.
//!
//! - **Health.** A PvP camp that comes back with its owner has its whole health in its card:
//!   health and `healthMax` its blueprint's `HP`, `healthChangeFlags` 3 (both destroy views at
//!   login, and `Hivecamp` 166.290 s after a relog). A placed one comes with health 0 of 1 and
//!   gets the whole health 83 ms later (`Hivecamp` 102.939 s, a camp built at placement); here
//!   it gets it when built ([`super::camps`]; Inferred for the build stage).
//! - **A hit** (attacker 25.977 to 34.082 s): the attacker gets a 2071 that names the camp by its
//!   `GdeRef` and facet, no hit volume, no camera shake, flags `0x20` (`0x60` on a crit, `0x68`
//!   on the last hit), the attack's damage type (4). The camp's vitals change sends the health
//!   alone: the health less the 2071's amount (10 of 10 hits).
//! - **Regeneration**: 1 % of the whole health every second on a fixed phase (26.037 to
//!   34.004 s, 9 of 9 steps of 220).
//! - **The committed list** keeps round(health / whole x units) of the blueprint's units, the
//!   first committed going first (`WoodT1` 5, then `FlintT1` 1): a change of the item's count,
//!   down to 0 (9 of 9 points in the attacker's view, 6 of 6 in the owner's).
//! - **The owner's camping state** (1292) shows the camp under attack at the first hit (11.024 s
//!   in the owner's view) and no longer at the break (29.288 s).
//! - **The break**: the buildable controller goes to state 6 with an empty committed list and the
//!   last hit's damage type as `ruinDamageType`; the vitals go to health 0 with the dead head
//!   and the break's time (34.104 s); the owner's home points lose the camp (29.288 s). 2.994 s
//!   later the owner gets 4249 (`01`) and the camping state names no camp (zero id, facet
//!   `0xffffffff`) with a bind cooldown 121 s on (32.282 to 32.289 s).
//!
//! Inferred: who may hit (a PvP-flagged attacker of another faction than the owner, not of its
//! group; a built camp), the damage (a siege structure's, [`SimWorld::level_hit_amount`]: the
//! retail amounts, 1977.8 to 3521.0 at a scale of 0.72 to 0.75, are not explained), no crit, a
//! regeneration on whole server seconds, the under-attack state's end when the camp is whole
//! again, the camp's body, a bind cooldown of 120 s, and the ruin leaving the world at the 4249
//! (no capture shows it go).
//!
//! CPU: one map lookup per camp hit; the tick walks the camps under attack only.

use std::collections::BTreeMap;

use bevy_ecs::entity::Entity;
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::travel::component;
use nw_messages::keyed_list::{KeyedList, MapChange};
use nw_messages::travel_states::{CampRef, CampingState};
use nw_messages::{
    BuildableControllerState, BundleMember, DamageDealtMsg, DamageItem, FacetHeader, HIT_TAG,
    MemberState, ServerMessage, TravelServerMsg, VitalsData, VitalsSlot0, VitalsState,
    committed_resource,
};
use nw_sim_core::Position;

use super::camps::CampEntity;
use super::crafting::committed;
use super::{Player, SimWorld};
use crate::combat::{AttackOutcome, AttackRefusal};
use crate::mobs::Capsule;

/// `healthChangeFlags` of a PvP camp with its whole health (module doc).
pub(super) const PVP_CAMP_HEALTH_FLAGS: u8 = 3;
/// The share of the whole health a camp gets back each [`REGEN_INTERVAL_MS`] (Observed: 220 of
/// 22000).
const REGEN_SHARE: f32 = 0.01;
const REGEN_INTERVAL_MS: u64 = 1_000;
/// The buildable controller state of a broken camp (Observed).
const BROKEN_STATE: u8 = 6;
/// How long after the break the owner loses the camp (Observed: 2.994 s).
pub(super) const LOST_DELAY_MS: u64 = 3_000;
/// The byte of the 4249 (Observed: 1).
const RECONNECT_FAILED: u8 = 1;
/// The facet of the camping state's camp when there is none (Observed).
pub(super) const NO_CAMP_FACET: u64 = 0xffff_ffff;
/// The bind cooldown after the loss (Observed 121 s by the capture's clock; Inferred 120 s).
const LOST_BIND_COOLDOWN_MS: u64 = 120_000;
/// The 2071's hit volume and camera shake on a camp (Observed: 0 in 10 of 10).
const CAMP_HIT_VOLUME: u32 = 0;
const CAMP_CAMERA_SHAKE: u32 = 0;
/// The 2071's scale on a camp (Inferred; retail 0.72 to 0.75, Unknown).
const CAMP_HIT_SCALE: f32 = 1.0;
/// The body an attack meets on a camp (Inferred: a tent's size).
const CAMP_BODY: Capsule = Capsule {
    radius_m: 2.0,
    height_m: 3.0,
};

/// The PvP camps under attack in this sim, by slot key.
#[derive(Debug, Default)]
pub(super) struct CampRaids {
    raids: BTreeMap<u64, CampRaid>,
}

/// A camp under attack.
#[derive(Debug, Clone, PartialEq)]
struct CampRaid {
    owner: Entity,
    camp: CampEntity,
    health: f32,
    whole: f32,
    /// The blueprint's costs (item id, quantity), in commit order.
    costs: Vec<(String, u32)>,
    /// The units its committed list holds.
    left: u32,
    list_version: u64,
    /// The server time of the next regeneration step.
    regen_ms: u64,
    /// The server time of the break.
    broken_ms: Option<u64>,
}

/// The units a camp of `units` keeps at `health` of `whole` (module doc).
fn units_left(health: f32, whole: f32, units: u32) -> u32 {
    if whole <= 0.0 {
        return 0;
    }
    // A camp costs a few units.
    ((health / whole).clamp(0.0, 1.0) * units as f32).round() as u32
}

/// The counts of `costs` that hold `left` units, the first committed going first.
fn counts_left(costs: &[(String, u32)], left: u32) -> Vec<(String, u32)> {
    let mut rest = left;
    let mut counts: Vec<(String, u32)> = costs
        .iter()
        .rev()
        .map(|(item, quantity)| {
            let kept = rest.min(*quantity);
            rest -= kept;
            (item.clone(), kept)
        })
        .collect();
    counts.reverse();
    counts
}

/// The health after one regeneration step.
fn regenerated(health: f32, whole: f32) -> f32 {
    (health + whole * REGEN_SHARE).min(whole)
}

/// The next whole regeneration step after server time `server_ms`.
const fn next_step(server_ms: u64) -> u64 {
    (server_ms / REGEN_INTERVAL_MS + 1) * REGEN_INTERVAL_MS
}

/// The vitals change of a camp: `slot` over the set fields.
fn vitals_member(component: u64, slot: VitalsSlot0) -> BundleMember {
    BundleMember {
        component,
        state: MemberState::Vitals(VitalsState {
            slot_0: Some(slot),
            slot_1: None,
        }),
    }
}

/// Puts the set fields of `change` over `slot`.
fn merge_vitals(slot: &mut VitalsSlot0, change: &VitalsSlot0) {
    slot.health_amount = change.health_amount.or(slot.health_amount);
    slot.vitals_data = change.vitals_data.or(slot.vitals_data);
    slot.health_change_flags = change.health_change_flags.or(slot.health_change_flags);
    slot.health_max = change.health_max.or(slot.health_max);
}

impl SimWorld {
    /// The PvP camp of slot key `number`: its owner and entity, when it is built.
    fn pvp_camp(&mut self, number: u64) -> Option<(Entity, CampEntity)> {
        self.stations
            .members(number)?
            .iter()
            .any(|member| matches!(member.state, MemberState::Vitals(_)))
            .then_some(())?;
        let mut query = self.world.query::<(Entity, &Player)>();
        query.iter(&self.world).find_map(|(owner, player)| {
            player
                .travel
                .camp
                .filter(|camp| camp.number == number && player.travel.camp_build.is_none())
                .map(|camp| (owner, camp))
        })
    }

    /// Whether player `entity` may hit the camp of `owner` (module doc, Inferred): it holds the
    /// PvP flag, the owner is of another faction and not of its group.
    fn raids_camp_of(&self, entity: Entity, owner: Entity) -> bool {
        let (Some(attacker), Some(camper)) = (
            self.world.get::<Player>(entity),
            self.world.get::<Player>(owner),
        ) else {
            return false;
        };
        let group = attacker.social.group_entity_number();
        entity != owner
            && attacker.pvp_flagged
            && attacker.faction.faction != camper.faction.faction
            && (group.is_none() || group != camper.social.group_entity_number())
    }

    /// The PvP camps an attack of player `entity` can meet, whole or hurt, by slot key.
    pub(super) fn camp_places(&mut self, entity: Entity) -> Vec<(u64, Position, Capsule)> {
        let mut query = self.world.query::<(Entity, &Player)>();
        let camps: Vec<(Entity, u64)> = query
            .iter(&self.world)
            .filter(|(_, player)| player.travel.camp_build.is_none())
            .filter_map(|(owner, player)| player.travel.camp.map(|camp| (owner, camp.number)))
            .collect();
        let mut places = Vec::new();
        for (owner, number) in camps {
            let open = self.raids_camp_of(entity, owner)
                && self.pvp_camp(number).is_some()
                && self
                    .camp_raids
                    .raids
                    .get(&number)
                    .is_none_or(|raid| raid.broken_ms.is_none());
            if let Some(at) = self.stations.camp_position(number).filter(|_| open) {
                places.push((number, at, CAMP_BODY));
            }
        }
        places
    }

    /// A hit of player `entity` (`shooter`) with its attack `damage_id` on `target` (module
    /// doc): `None` when `target` is no PvP camp.
    pub(super) fn camp_hit(
        &mut self,
        entity: Entity,
        shooter: u64,
        target: u64,
        damage_id: &str,
    ) -> Option<Result<AttackOutcome, AttackRefusal>> {
        if let Some(raid) = self.camp_raids.raids.get(&target)
            && raid.broken_ms.is_some()
        {
            return Some(Err(AttackRefusal::TargetDead));
        }
        let (owner, camp) = self.pvp_camp(target)?;
        if !self.raids_camp_of(entity, owner) {
            return Some(Err(AttackRefusal::UnknownTarget));
        }
        let Some(row) = self.combat.data.attack(damage_id).cloned() else {
            return Some(Err(AttackRefusal::NotWeaponAttack));
        };
        let amount = self.level_hit_amount(shooter, row.coefficient);
        let tag = row.damage_type.unwrap_or(HIT_TAG);
        let killed = self.hurt_camp(owner, camp, amount as f32, tag);
        let item = DamageItem {
            tag,
            amount: amount as f32,
            scale: CAMP_HIT_SCALE,
        };
        let message = DamageDealtMsg {
            raw_16: camp.gde_ref,
            u64_c: camp.facet(),
            u32_d: CAMP_HIT_VOLUME,
            u32_e: CAMP_CAMERA_SHAKE,
            ..DamageDealtMsg::melee(shooter, camp.facet(), item, false, killed)
        };
        if let Some(connection) = self
            .world
            .get::<Player>(entity)
            .map(|player| player.connection.clone())
        {
            self.send_reliable(connection, &ServerMessage::DamageDealt(message));
        }
        Some(Ok(AttackOutcome::Hit { target, amount }))
    }

    /// The camp `camp` of `owner` takes `amount` of a hit of damage type `tag`; returns whether
    /// it broke.
    pub(super) fn hurt_camp(&mut self, owner: Entity, camp: CampEntity, amount: f32, tag: u8) -> bool {
        let server_ms = self.server_ms;
        let first = !self.camp_raids.raids.contains_key(&camp.number);
        if first {
            let Some(blueprint) = self.camp_blueprint_of(&camp) else {
                return false;
            };
            let whole = self
                .content
                .camps
                .blueprint(&blueprint)
                .map_or(0.0, |blueprint| blueprint.hp as f32);
            let costs = self.content.structure_costs.of(&blueprint).to_vec();
            let units = costs.iter().map(|(_, quantity)| quantity).sum();
            let list_version = self.camp_list_version(camp.number);
            self.camp_raids.raids.insert(
                camp.number,
                CampRaid {
                    owner,
                    camp,
                    health: whole,
                    whole,
                    costs,
                    left: units,
                    list_version,
                    regen_ms: next_step(server_ms),
                    broken_ms: None,
                },
            );
            self.camp_under_attack(owner, true);
        }
        let Some(raid) = self.camp_raids.raids.get_mut(&camp.number) else {
            return false;
        };
        raid.health = (raid.health - amount).max(0.0);
        let health = raid.health;
        if health > 0.0 {
            self.change_camp_vitals(
                camp.number,
                VitalsSlot0 {
                    health_amount: Some(health),
                    ..VitalsSlot0::default()
                },
            );
            self.shrink_committed(camp.number);
            return false;
        }
        raid.broken_ms = Some(server_ms);
        let version = raid.list_version.saturating_add(1);
        raid.list_version = version;
        self.change_buildable_of(
            camp.number,
            BuildableControllerState {
                current_state: Some(BROKEN_STATE),
                committed_resources: Some(KeyedList::full(version, Vec::new())),
                ruin_damage_type: Some(tag),
                ..BuildableControllerState::default()
            },
        );
        self.change_camp_vitals(
            camp.number,
            VitalsSlot0 {
                health_amount: Some(0.0),
                vitals_data: Some(VitalsData::alive_since(server_ms).broken()),
                ..VitalsSlot0::default()
            },
        );
        self.camp_under_attack(owner, false);
        if let Some(mut player) = self.world.get_mut::<Player>(owner)
            && player.travel.camp.is_some_and(|own| own.number == camp.number)
        {
            player.travel.lose_camp();
        }
        tracing::info!(camp = camp.number, "camp broken");
        true
    }

    /// The version of the committed list of the camp of slot key `number`.
    fn camp_list_version(&self, number: u64) -> u64 {
        self.stations
            .members(number)
            .and_then(|members| {
                members.iter().find_map(|member| match &member.state {
                    MemberState::BuildableController(state) => {
                        match state.committed_resources.as_ref()? {
                            KeyedList::Full(list) => list.version,
                            KeyedList::Changes(_) => None,
                        }
                    }
                    _ => None,
                })
            })
            .unwrap_or_default()
    }

    /// The committed list of the camp under attack `number` shrinks to its health (module doc):
    /// each item whose count changed goes out as a change.
    fn shrink_committed(&mut self, number: u64) {
        let Some(raid) = self.camp_raids.raids.get_mut(&number) else {
            return;
        };
        let units = raid.costs.iter().map(|(_, quantity)| quantity).sum();
        let left = units_left(raid.health, raid.whole, units).min(raid.left);
        if left == raid.left {
            return;
        }
        let before = counts_left(&raid.costs, raid.left);
        let after = counts_left(&raid.costs, left);
        raid.left = left;
        let mut changes = Vec::new();
        for ((item, old), (_, new)) in before.iter().zip(&after) {
            if old == new {
                continue;
            }
            raid.list_version = raid.list_version.saturating_add(1);
            let (key, value) = committed_resource(item, lowercase_crc32(item), *new);
            changes.push(MapChange {
                key,
                version: Some(raid.list_version),
                value: Some(value),
            });
        }
        let full = KeyedList::full(raid.list_version, committed(&after));
        let merged = BuildableControllerState {
            committed_resources: Some(full),
            ..BuildableControllerState::default()
        };
        let sent = BuildableControllerState {
            committed_resources: Some(KeyedList::Changes(changes)),
            ..BuildableControllerState::default()
        };
        self.change_buildable_members(number, merged, sent);
    }

    /// The buildable controller of the camp `number` changes to the set fields of `change`.
    fn change_buildable_of(&mut self, number: u64, change: BuildableControllerState) {
        self.change_buildable_members(number, change.clone(), change);
    }

    /// Puts the set fields of `merged` over the camp's buildable controller and sends `sent`.
    fn change_buildable_members(
        &mut self,
        number: u64,
        merged: BuildableControllerState,
        sent: BuildableControllerState,
    ) {
        let Some(component) = self.stations.members(number).and_then(|members| {
            members.iter().find_map(|member| match &member.state {
                MemberState::BuildableController(_) => Some(member.component),
                _ => None,
            })
        }) else {
            return;
        };
        self.stations.change_camp(
            number,
            |members| {
                for member in members.iter_mut() {
                    if let MemberState::BuildableController(state) = &mut member.state {
                        state.current_state = merged.current_state.or(state.current_state);
                        state.committed_resources = merged
                            .committed_resources
                            .clone()
                            .or(state.committed_resources.take());
                        state.ruin_damage_type = merged.ruin_damage_type.or(state.ruin_damage_type);
                    }
                }
            },
            vec![BundleMember {
                component,
                state: MemberState::BuildableController(sent),
            }],
        );
    }

    /// The vitals of the camp of slot key `number` change to the set fields of `change`.
    pub(super) fn change_camp_vitals(&mut self, number: u64, change: VitalsSlot0) {
        let Some(component) = self.stations.members(number).and_then(|members| {
            members.iter().find_map(|member| match &member.state {
                MemberState::Vitals(_) => Some(member.component),
                _ => None,
            })
        }) else {
            return;
        };
        let merged = change.clone();
        self.stations.change_camp(
            number,
            |members| {
                for member in members.iter_mut() {
                    if let MemberState::Vitals(VitalsState {
                        slot_0: Some(slot), ..
                    }) = &mut member.state
                    {
                        merge_vitals(slot, &merged);
                    }
                }
            },
            vec![vitals_member(component, change)],
        );
    }

    /// The camp `camp`, built, gets its whole health (module doc): a PvP camp only.
    pub(super) fn camp_health_whole(&mut self, camp: &CampEntity) {
        let Some(whole) = self
            .camp_blueprint_of(camp)
            .and_then(|blueprint| self.content.camps.blueprint(&blueprint))
            .map(|blueprint| blueprint.hp as f32)
        else {
            return;
        };
        self.change_camp_vitals(
            camp.number,
            VitalsSlot0 {
                health_amount: Some(whole),
                health_change_flags: Some(PVP_CAMP_HEALTH_FLAGS),
                health_max: Some(whole),
                ..VitalsSlot0::default()
            },
        );
    }

    /// The owner's camping state shows its camp under attack or not.
    fn camp_under_attack(&mut self, owner: Entity, under_attack: bool) {
        if let Some(mut player) = self.world.get_mut::<Player>(owner) {
            player.travel.camping_changed(CampingState {
                under_attack: Some(under_attack),
                ..CampingState::default()
            });
        }
    }

    /// Each camp under attack regenerates on its steps; one whole again is no longer under
    /// attack; [`LOST_DELAY_MS`] after a break its owner loses it and the ruin leaves the world.
    pub(super) fn tick_camp_raids(&mut self) {
        if self.camp_raids.raids.is_empty() {
            return;
        }
        let server_ms = self.server_ms;
        let numbers: Vec<u64> = self.camp_raids.raids.keys().copied().collect();
        for number in numbers {
            if self.stations.members(number).is_none() {
                self.camp_raids.raids.remove(&number);
                continue;
            }
            let Some(raid) = self.camp_raids.raids.get_mut(&number) else {
                continue;
            };
            if let Some(broken_ms) = raid.broken_ms {
                if server_ms >= broken_ms.saturating_add(LOST_DELAY_MS) {
                    let owner = raid.owner;
                    self.camp_raids.raids.remove(&number);
                    self.camp_lost(owner, number);
                }
                continue;
            }
            if server_ms < raid.regen_ms {
                continue;
            }
            raid.regen_ms = next_step(server_ms);
            raid.health = regenerated(raid.health, raid.whole);
            let (health, whole, owner) = (raid.health, raid.whole, raid.owner);
            self.change_camp_vitals(
                number,
                VitalsSlot0 {
                    health_amount: Some(health),
                    ..VitalsSlot0::default()
                },
            );
            if health >= whole {
                self.camp_raids.raids.remove(&number);
                self.camp_under_attack(owner, false);
            }
        }
    }

    /// The owner of the broken camp `number` loses it: 4249 and a camping state with no camp
    /// (module doc); the ruin leaves the world.
    fn camp_lost(&mut self, owner: Entity, number: u64) {
        self.stations.remove_camp(number);
        let unix_ms = self.unix_ms();
        let Some(mut player) = self.world.get_mut::<Player>(owner) else {
            return;
        };
        let player_number = player.number;
        player.travel.camping_changed(CampingState {
            current_camp: Some(CampRef {
                id: [0; nw_messages::wire::RAW_ID_LEN],
                facet: NO_CAMP_FACET,
            }),
            bind_cooldown_end_ns: Some(
                unix_ms
                    .saturating_add(LOST_BIND_COOLDOWN_MS)
                    .saturating_mul(nw_messages::NS_PER_MS),
            ),
            ..CampingState::default()
        });
        let failure = ServerMessage::Travel(TravelServerMsg::CampReconnectFailure {
            header: FacetHeader::of(component::CAMPING, player_number),
            flag: RECONNECT_FAILED,
        });
        self.send_travel(owner, &[failure]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Retail `pvp_destroying_enemy_camp`: the camp T5 PvP's whole health and units.
    const WHOLE: f32 = 22_000.0;
    const UNITS: u32 = 6;

    fn costs() -> Vec<(String, u32)> {
        vec![("WoodT1".to_owned(), 5), ("FlintT1".to_owned(), 1)]
    }

    /// The retail healths after each hit and the units the list held then (25.977 to 33.310 s).
    #[test]
    fn the_committed_list_keeps_the_retail_units() {
        let points = [
            (20_022.17, 5),
            (18_016.09, 5),
            (15_951.03, 4),
            (12_649.36, 3),
            (10_373.10, 3),
            (7_824.07, 2),
            (5_332.98, 1),
            (2_659.03, 1),
            (48.33, 0),
        ];
        for (health, units) in points {
            assert_eq!(units_left(health, WHOLE, UNITS), units, "{health}");
        }
        assert_eq!(
            counts_left(&costs(), 4),
            [("WoodT1".to_owned(), 3), ("FlintT1".to_owned(), 1)]
        );
        assert_eq!(
            counts_left(&costs(), 1),
            [("WoodT1".to_owned(), 0), ("FlintT1".to_owned(), 1)]
        );
        assert_eq!(
            counts_left(&costs(), 0),
            [("WoodT1".to_owned(), 0), ("FlintT1".to_owned(), 0)]
        );
    }

    /// Retail: 20022.17 to 20242.17 at 26.037 s, a step of 1 % on whole seconds.
    #[test]
    fn a_camp_regenerates_one_percent_a_second() {
        assert!((regenerated(20_022.17, WHOLE) - 20_242.17).abs() < 0.01);
        assert_eq!(regenerated(21_900.0, WHOLE), WHOLE);
        assert_eq!(next_step(26_004), 27_000);
        assert_eq!(next_step(27_000), 28_000);
    }

    #[test]
    fn a_vitals_change_keeps_the_fields_it_does_not_set() {
        let mut slot = VitalsSlot0 {
            health_amount: Some(WHOLE),
            health_change_flags: Some(PVP_CAMP_HEALTH_FLAGS),
            health_max: Some(WHOLE),
            ..VitalsSlot0::default()
        };
        merge_vitals(
            &mut slot,
            &VitalsSlot0 {
                health_amount: Some(100.0),
                ..VitalsSlot0::default()
            },
        );
        assert_eq!(
            (slot.health_amount, slot.health_change_flags, slot.health_max),
            (Some(100.0), Some(PVP_CAMP_HEALTH_FLAGS), Some(WHOLE))
        );
    }
}
