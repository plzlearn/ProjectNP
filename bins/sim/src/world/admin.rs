// SPDX-License-Identifier: AGPL-3.0-or-later
//! GM commands that the admin tool sends to this sim (admin studio spec sections 8.1, 8.2).
//! `Kick` needs the server loop (it saves and closes the connection): see
//! [`SimWorld::connection_of`].

use crate::mob_ai::SpawnAi;
use std::sync::Arc;

use crate::mobs::ring;
use bevy_ecs::component::Component;
use nw_bus::{AdminAction, AdminCommand, AdminReply, ConnectionRef, Point};
use nw_formats::objectstream::lowercase_crc32;
use nw_world::records::VitalsSpawn;

use super::attack::Vitals;
use super::gear::{ItemReason, unix_ns};
use super::{Placement, Player, QuestRefusal, SimWorld};

/// How far above a GM teleport's asked point a floor may be and still be the one it lands on
/// (our choice: a point from the data sits at most a few tenths of a metre off its floor, and
/// no floor is stacked within 1 m above another).
const TELEPORT_FLOOR_ABOVE_M: f32 = 1.0;
/// How far under a GM teleport's asked point a floor may be and still be the one it lands on
/// at once (our choice: the lift a game master gives a point from the data; a floor farther
/// down is a drop). A body dropped from above its floor comes down only with its player's next
/// inputs, and a client sends them all the time. Live 2026-11-25 19:43Z: a bot that stood
/// still after its teleport hung 1.1 m over the vault floor of `1624_0303_accursedalchemy`,
/// above the 1 m high quest volume `TriggerVol_16_SearchVault`, and the step never ended.
const TELEPORT_FLOOR_BELOW_M: f32 = 2.0;

/// The answer for a player whose character has no bag (no starter kit row for it).
pub const NO_BAG: &str = "the player has no bag (its character has no starter kit)";

/// A player that takes no damage (GM god mode).
#[derive(Component, Debug, Clone, Copy)]
pub(super) struct GodMode;

/// Undying (T473): a player whose hits on mobs are multiplied (GM `!power`). Like [`GodMode`]
/// it lives on the player's entity: a logout or a move to another sim ends it.
#[derive(Component, Debug, Clone, Copy)]
pub(super) struct Power(f32);

/// `!power on`: enough to kill any mob in one hit.
pub(super) const POWER_ON: f32 = 1_000.0;
/// The largest `!power` multiplier.
pub(super) const POWER_MAX: f32 = 1_000_000.0;
/// `!slay` reaches the mobs this near the GM, in metres.
const SLAY_REACH_M: f32 = 6.0;

impl SimWorld {
    /// Carries out `command` at `now_ms`. A target this sim does not own gives
    /// [`AdminReply::NotMine`]. `Kick` is the server's: here it is refused.
    pub fn admin(&mut self, command: &AdminCommand, now_ms: u64) -> AdminReply {
        self.admin_action(&command.action, now_ms)
    }

    /// Carries out `action` at `now_ms`, as [`SimWorld::admin`].
    pub(super) fn admin_action(&mut self, action: &AdminAction, now_ms: u64) -> AdminReply {
        match action {
            AdminAction::TeleportPlayer { entity, to } => {
                self.teleport_player(*entity, *to, now_ms)
            }
            AdminAction::Heal { entity } => self.admin_heal(*entity),
            AdminAction::Kill { entity } => self.kill_player(*entity, now_ms),
            AdminAction::GodMode { entity, on } => self.god_mode(*entity, *on),
            AdminAction::GiveItem {
                entity,
                item,
                quantity,
            } => self.give_item(*entity, item, *quantity),
            AdminAction::TakeItem { entity, item } => self.admin_take_item(*entity, item),
            AdminAction::GearUp { entity } => self.gear_up(*entity),
            AdminAction::StartQuest { entity, objective } => {
                match self.start_quest(*entity, objective, now_ms) {
                    Ok(()) => AdminReply::Done,
                    Err(QuestRefusal::NoPlayer) => AdminReply::NotMine,
                    Err(refusal) => AdminReply::Failed {
                        reason: refusal.to_string(),
                    },
                }
            }
            AdminAction::ResetQuest { entity, objective } => {
                match self.reset_quest(*entity, objective) {
                    Ok(()) => AdminReply::Done,
                    Err(QuestRefusal::NoPlayer) => AdminReply::NotMine,
                    Err(refusal) => AdminReply::Failed {
                        reason: refusal.to_string(),
                    },
                }
            }
            AdminAction::FinishQuest { entity, objective } => {
                match self.finish_quest(*entity, objective, now_ms) {
                    Ok(()) => AdminReply::Done,
                    Err(QuestRefusal::NoPlayer) => AdminReply::NotMine,
                    Err(refusal) => AdminReply::Failed {
                        reason: refusal.to_string(),
                    },
                }
            }
            AdminAction::SpawnMobs {
                vitals,
                level,
                at,
                count,
            } => self.spawn_gm_mobs(vitals, *level, *at, *count),
            AdminAction::DespawnMobs { entities } => self.despawn_gm_mobs(entities),
            AdminAction::StartEvent { event, at } => match self.start_event(event, *at, now_ms) {
                Ok(()) => AdminReply::Done,
                Err(reason) => AdminReply::Failed { reason },
            },
            AdminAction::StopEvent { event } => {
                if self.stop_event(event) {
                    AdminReply::Done
                } else {
                    AdminReply::NotMine
                }
            }
            AdminAction::ListEvents => AdminReply::Events {
                running: self.running_events(),
            },
            AdminAction::GiveExperience { entity, amount } => {
                self.give_experience(*entity, *amount)
            }
            AdminAction::SetLevel { entity, level } => self.set_level(*entity, *level),
            AdminAction::GiveMasteryExperience {
                entity,
                mastery,
                amount,
            } => self.give_mastery_experience(*entity, mastery, *amount),
            AdminAction::SetMasteryRank {
                entity,
                mastery,
                rank,
            } => self.set_mastery_rank(*entity, mastery.as_deref(), *rank),
            AdminAction::SetCoins { entity, coins } => self.set_coins(*entity, *coins),
            AdminAction::SetAzoth { entity, azoth } => self.set_azoth(*entity, *azoth),
            AdminAction::GiveMarks { entity, amount } => self.give_marks(*entity, *amount),
            AdminAction::WarnCharacter { character, text } => self.warn_character(*character, text),
            AdminAction::SetHolds { account, holds } => self.set_holds(*account, *holds),
            AdminAction::TakeGoods {
                character,
                coins,
                items,
            } => self.take_goods(*character, *coins, items),
            AdminAction::Kick { .. }
            | AdminAction::KickAccount { .. }
            | AdminAction::TakeOverCharacter { .. } => AdminReply::Failed {
                reason: "a kick is the server loop's".to_owned(),
            },
        }
    }

    /// The entity numbers of the players of account `account` on this sim.
    pub fn numbers_of_account(&mut self, account: uuid::Uuid) -> Vec<u64> {
        self.world
            .query::<&Player>()
            .iter(&self.world)
            .filter(|player| player.account == account)
            .map(|player| player.number)
            .collect()
    }

    /// The entity number of the player of character `character`, when it is here.
    pub fn number_of_character(&mut self, character: uuid::Uuid) -> Option<u64> {
        self.world
            .query::<&Player>()
            .iter(&self.world)
            .find(|player| player.character == character)
            .map(|player| player.number)
    }

    /// The connection of the player with entity number `entity`, when it is here.
    pub fn connection_of(&mut self, entity: u64) -> Option<ConnectionRef> {
        let target = self.player_by_number(entity)?;
        self.world
            .get::<Player>(target)
            .map(|player| player.connection.clone())
    }

    /// Undying (T473): `!power` on the player with entity number `entity`.
    pub(super) fn set_power(&mut self, entity: u64, multiplier: Option<f32>) -> Vec<String> {
        let Some(target) = self.player_by_number(entity) else {
            return vec!["That player is not on this server.".to_owned()];
        };
        let mut player = self.world.entity_mut(target);
        match multiplier {
            Some(multiplier) => {
                player.insert(Power(multiplier));
                tracing::info!(player = entity, multiplier, "GM power on");
                vec![format!("Power x{multiplier} on (this server only; off at logout).")]
            }
            None => {
                player.remove::<Power>();
                vec!["Power off.".to_owned()]
            }
        }
    }

    /// Undying (T473): hit `amount` of attacker `attacker` on a mob, times its `!power`.
    pub(super) fn powered_hit(&mut self, attacker: u64, amount: u32) -> u32 {
        let Some(power) = self
            .player_by_number(attacker)
            .and_then(|entity| self.world.get::<Power>(entity).copied())
        else {
            return amount;
        };
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped to u32"
        )]
        let powered = (f64::from(amount) * f64::from(power.0)).min(f64::from(u32::MAX)) as u32;
        powered.max(amount)
    }

    /// Undying (T473): `!slay`: GM `sender` (number `number`) hits the nearest live mob within
    /// [`SLAY_REACH_M`] for its whole health. A boss rule or health floor may still hold it.
    pub(super) fn slay_nearest(
        &mut self,
        sender: bevy_ecs::entity::Entity,
        number: u64,
        now_ms: u64,
    ) -> Vec<String> {
        let Some(at) = self
            .world
            .get::<super::Body>(sender)
            .map(|body| body.motion.position())
        else {
            return Vec::new();
        };
        let nearest = self
            .mobs
            .live_entities()
            .into_iter()
            .filter_map(|mob| {
                let (place, _) = self.mobs.places(mob)?;
                let (dx, dy, dz) = (place.x - at.x, place.y - at.y, place.z - at.z);
                let distance = (dx * dx + dy * dy + dz * dz).sqrt();
                (distance <= SLAY_REACH_M && self.mobs.health(mob).is_some_and(|hp| hp > 0))
                    .then_some((mob, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let Some((mob, _)) = nearest else {
            return vec![format!("No live mob within {SLAY_REACH_M} m.")];
        };
        let health = self.mobs.health(mob).unwrap_or_default();
        tracing::info!(player = number, mob, "GM slay");
        match self.apply_hit(mob, number, health, 0, now_ms) {
            Some(crate::combat::AttackOutcome::Killed { .. }) => vec!["Slain.".to_owned()],
            _ => vec![format!(
                "Hit; {} left (a boss rule or health floor held it).",
                self.mobs.health(mob).unwrap_or_default()
            )],
        }
    }

    /// True when the player with entity number `entity` takes no damage.
    pub(super) fn is_god(&self, entity: bevy_ecs::entity::Entity) -> bool {
        self.world.get::<GodMode>(entity).is_some()
    }

    /// Moves the player with entity number `entity` to `to`. The next own state of the player
    /// carries the teleport to its client.
    pub(super) fn teleport_player(&mut self, entity: u64, to: Point, now_ms: u64) -> AdminReply {
        let bounds = self.settings.bounds;
        let inside = (bounds.min_x..=bounds.max_x).contains(&to.x)
            && (bounds.min_y..=bounds.max_y).contains(&to.y)
            && to.z.is_finite();
        if !inside {
            return AdminReply::Failed {
                reason: format!("({}, {}) is off the level", to.x, to.y),
            };
        }
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let position = nw_sim_core::Position {
            x: to.x,
            y: to.y,
            z: self.teleport_drop_start(to),
        };
        self.place_player(target, position, None, Placement::Drop, now_ms);
        AdminReply::Done
    }

    /// The height a GM teleport to `to` drops from: the floor at most
    /// [`TELEPORT_FLOOR_ABOVE_M`] above the asked point when one is there, else the floor at
    /// most [`TELEPORT_FLOOR_BELOW_M`] under it, else the asked height. A point taken from the data can sit just under its floor (live 2026-11-23: Horus's
    /// spawn point in `nw_dungeon_brimstonesands_00` is 0.3 m under the arena floor), and a drop
    /// from there fell through to the floor 61 m below.
    pub(super) fn teleport_drop_start(&self, to: Point) -> f32 {
        self.ground
            .floor_at(to.x, to.y, to.z + TELEPORT_FLOOR_ABOVE_M)
            .filter(|floor| *floor > to.z && *floor <= to.z + TELEPORT_FLOOR_ABOVE_M)
            .or_else(|| {
                self.ground
                    .floor_at(to.x, to.y, to.z)
                    .filter(|floor| *floor <= to.z && to.z - *floor <= TELEPORT_FLOOR_BELOW_M)
            })
            .unwrap_or(to.z)
    }

    /// Changes the vitals of the player `entity`; the next own state sends the health.
    fn with_vitals(&mut self, entity: u64, change: impl FnOnce(&mut Vitals)) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        match self.world.get_mut::<Vitals>(target) {
            Some(mut vitals) => {
                change(&mut vitals);
                AdminReply::Done
            }
            None => AdminReply::Failed {
                reason: "the player has no vitals".to_owned(),
            },
        }
    }

    /// Refills the health of the player `entity`. A dead or downed player comes back as at a
    /// revive ([`Vitals::rise`]): its death's door ends (so the door's end no longer kills it) and
    /// its mobs forget it; the next own state sends its alive vitals.
    fn admin_heal(&mut self, entity: u64) -> AdminReply {
        let mut fallen = false;
        let reply = self.with_vitals(entity, |vitals| {
            fallen = vitals.fallen();
            vitals.health.refill();
            vitals.rise();
        });
        if fallen {
            self.mobs.forget(entity);
        }
        reply
    }

    /// Takes all of the player's health as a hit of itself, so its client sees the death. A kill
    /// is the GM's will over god mode: it ends god mode (the log line says so), which stays off.
    fn kill_player(&mut self, entity: u64, now_ms: u64) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let Some(health) = self
            .world
            .get::<Vitals>(target)
            .map(|vitals| vitals.health.current())
        else {
            return AdminReply::Failed {
                reason: "the player has no vitals".to_owned(),
            };
        };
        if self.is_god(target) {
            self.world.entity_mut(target).remove::<GodMode>();
            tracing::info!(player = entity, "GM kill: god mode is off");
        }
        match self.apply_hit(entity, entity, health, 0, now_ms) {
            Some(_) => AdminReply::Done,
            None => AdminReply::Failed {
                reason: "the player is dead or moving between sims".to_owned(),
            },
        }
    }

    fn god_mode(&mut self, entity: u64, on: bool) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let mut player = self.world.entity_mut(target);
        if on {
            player.insert(GodMode);
        } else {
            player.remove::<GodMode>();
        }
        AdminReply::Done
    }

    fn give_item(&mut self, entity: u64, item_id: &str, quantity: u32) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let has_bag = self
            .world
            .get::<Player>(target)
            .is_some_and(|player| player.gear.is_some());
        if !has_bag {
            return AdminReply::Failed {
                reason: NO_BAG.to_owned(),
            };
        }
        let Some(item) = self.content.kits.item(item_id).cloned() else {
            return AdminReply::Failed {
                reason: format!("no item {item_id}"),
            };
        };
        let given = self
            .world
            .get_mut::<Player>(target)
            .is_some_and(|mut player| {
                player
                    .gear
                    .as_mut()
                    .is_some_and(|gear| gear.add(&item, quantity, ItemReason::GmGive))
            });
        if given {
            AdminReply::Done
        } else {
            AdminReply::Failed {
                reason: "the bag is full".to_owned(),
            }
        }
    }

    /// Wears the bag's gear in its empty worn slots ([`super::gear::Gear::wear_bag_gear`]: a new
    /// character's class head and weapons), then the best item of each worn item's kind at its
    /// highest gear score ([`nw_content::item_rolls::ItemRolls::best_of_kind`]): a test bot at
    /// the top of the game, so its gear never limits a kill. Of a kind that has a weapon with a
    /// light attack, only such a weapon goes; a kind with none (tools, shields) takes its best
    /// item. So a character that wears a weapon with no attack gets one that attacks.
    ///
    /// Bug, game VM 2026-11-28: a destroyer got `2hGreatAxeT5Damned` and
    /// `2hGreatHammerT5Damned`, the highest gear scores of the great axe and war hammer kinds.
    /// Both are mob weapons with the stance `2H_Melee,Axe,Tool`, which has no attack: the
    /// character landed no hit.
    fn gear_up(&mut self, entity: u64) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let content = Arc::clone(&self.content);
        let data = Arc::clone(&self.combat.data);
        let attacks = |item_id: &str| {
            data.weapon_of_item(item_id)
                .and_then(|weapon| data.stance(weapon.stance))
                .is_some_and(|stance| {
                    stance
                        .attack(nw_content::player_attacks::AttackKind::Light)
                        .is_some()
                })
        };
        let Some(mut player) = self.world.get_mut::<Player>(target) else {
            return AdminReply::NotMine;
        };
        let Some(gear) = player.gear.as_mut() else {
            return AdminReply::Failed {
                reason: NO_BAG.to_owned(),
            };
        };
        gear.wear_bag_gear(
            |item_id| content.is_item_disabled(item_id),
            |item_id| {
                content
                    .item_rolls
                    .item(item_id)
                    .map(|row| row.classes.clone())
                    .unwrap_or_default()
            },
        );
        for (slot_id, worn) in gear.worn_items() {
            let rolls = &content.item_rolls;
            let Some(best) = rolls
                .best_of_kind(&worn, |row| attacks(&row.item_id))
                .or_else(|| rolls.best_of_kind(&worn, |_| true))
                .filter(|best| !best.item_id.eq_ignore_ascii_case(&worn))
            else {
                continue;
            };
            let Some(mut item) = content.kits.item(&best.item_id).cloned() else {
                continue;
            };
            item.gear_score = content.item_rolls.clamp_gear_score(&best.item_id, u32::MAX);
            if let Err(refusal) = gear.wear_new(&item, slot_id) {
                return AdminReply::Failed {
                    reason: format!("{} not worn: {refusal:?}", best.item_id),
                };
            }
        }
        AdminReply::Done
    }

    fn admin_take_item(&mut self, entity: u64, item_id: &str) -> AdminReply {
        let Some(target) = self.player_by_number(entity) else {
            return AdminReply::NotMine;
        };
        let time_ns = unix_ns(self.server_ms);
        let taken = self
            .world
            .get_mut::<Player>(target)
            .is_some_and(|mut player| {
                player
                    .gear
                    .as_mut()
                    .is_some_and(|gear| gear.remove(item_id, time_ns, ItemReason::GmGive))
            });
        if taken {
            AdminReply::Done
        } else {
            AdminReply::Failed {
                reason: format!("the player has no {item_id}"),
            }
        }
    }

    /// Spawns `count` GM mobs of `vitals` on a ring around `at`. The admin sends this to the
    /// sim that owns the cell of `at`.
    fn spawn_gm_mobs(&mut self, vitals: &str, level: u32, at: Point, count: u32) -> AdminReply {
        match self.spawn_gm(vitals, level, at, count, None) {
            Ok(entities) => AdminReply::Spawned { entities },
            Err(reason) => AdminReply::Failed { reason },
        }
    }

    /// Spawns `count` GM mobs of `vitals` at `level` on a ring around `at` (GM commands, scripts
    /// and events), with the design overrides `ai`; their entity numbers, or why none spawned. The level must have a row of the
    /// mob level table (`VitalsLevelData`); the count is 1 to `[admin] max_gm_spawn`.
    pub(super) fn spawn_gm(
        &mut self,
        vitals: &str,
        level: u32,
        at: Point,
        count: u32,
        ai: Option<&SpawnAi>,
    ) -> Result<Vec<u64>, String> {
        self.spawn_gm_of_category(vitals, None, level, at, count, ai)
    }

    /// [`Self::spawn_gm`] with the vitals category `category` of the mob's spawner slice
    /// (`m_vitalsCategoryTableRowId`), which a kill task counts as the mob's spawn category:
    /// the C10A_Q3 tyrant slice `worldevent_ai_10a_q3_spectraltyrant` spawns vitals row
    /// `CK_Spectral_Lost_Fire` of category `CK_Spectral_Lost_Fire_Q3_WaveEvent`, the enemy of
    /// the task `C10A_Q3_KillTyrant`.
    pub(super) fn spawn_gm_of_category(
        &mut self,
        vitals: &str,
        category: Option<&str>,
        level: u32,
        at: Point,
        count: u32,
        ai: Option<&SpawnAi>,
    ) -> Result<Vec<u64>, String> {
        if self.combat.data.level(level).is_none() {
            let levels = self.combat.data.levels().map(|(level, _)| level);
            let (lowest, highest) = levels.fold((u32::MAX, 0), |(low, high), level| {
                (low.min(level), high.max(level))
            });
            return Err(format!(
                "level {level} has no row in the mob level data (levels {lowest} to {highest})"
            ));
        }
        let max_count = self.settings.max_gm_spawn;
        if count == 0 || count > max_count {
            return Err(format!("count {count} is not 1 to {max_count}"));
        }
        let mut entities = Vec::new();
        for (x, y) in ring(at.x, at.y, count) {
            let spawn = VitalsSpawn {
                vitals_id: lowercase_crc32(vitals),
                category_id: category.map_or(VitalsSpawn::default().category_id, lowercase_crc32),
                level,
                position: [x, y, at.z],
                ..VitalsSpawn::default()
            };
            match self.mobs.spawn_gm(spawn, ai.cloned(), None) {
                Some(entity) => entities.push(entity),
                None => {
                    self.remove_gm(&entities);
                    return Err(format!("no mob type {vitals} at level {level}"));
                }
            }
        }
        Ok(entities)
    }

    /// Removes the GM mobs `entities`; how many were here.
    pub(super) fn remove_gm(&mut self, entities: &[u64]) -> usize {
        entities
            .iter()
            .filter(|entity| self.mobs.remove_gm(**entity))
            .count()
    }

    fn despawn_gm_mobs(&mut self, entities: &[u64]) -> AdminReply {
        let targets = if entities.is_empty() {
            self.mobs.gm_mobs()
        } else {
            entities.to_vec()
        };
        let removed: Vec<u64> = targets
            .into_iter()
            .filter(|entity| self.mobs.remove_gm(*entity))
            .collect();
        if removed.is_empty() && !entities.is_empty() {
            AdminReply::NotMine
        } else {
            AdminReply::Done
        }
    }
}

#[cfg(test)]
mod tests {
    use nw_bus::{AdminAction, AdminCommand, AdminReply, Point};
    use uuid::Uuid;

    use super::*;
    use crate::combat::test_support::{TEST_LEVEL, TEST_MOB};
    use crate::world::tests::{NOW, SERVER_TIME, admit_at, world_with_spawns};

    const PLAYER: u64 = 41;
    const TARGET: Point = Point {
        x: 500.0,
        y: 600.0,
        z: 30.0,
    };

    fn command(action: AdminAction) -> AdminCommand {
        AdminCommand {
            request: Uuid::from_u128(1),
            actor: None,
            action,
        }
    }

    fn teleport(entity: u64, to: Point) -> AdminCommand {
        command(AdminAction::TeleportPlayer { entity, to })
    }

    fn admitted() -> SimWorld {
        let mut world = world_with_spawns(Vec::new());
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        world
    }

    fn health(world: &mut SimWorld) -> u32 {
        let target = world.player_by_number(PLAYER).expect("player");
        world
            .world
            .get::<Vitals>(target)
            .expect("vitals")
            .health
            .current()
    }

    #[test]
    fn a_teleport_moves_the_player() {
        let mut world = admitted();
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::Done
        );
        let (players, _, _) = world.snapshot();
        let player = players
            .iter()
            .find(|player| player.entity == PLAYER)
            .expect("player");
        assert_eq!(
            (player.x, player.y, player.z),
            (TARGET.x, TARGET.y, TARGET.z)
        );
    }

    /// A floor 0.3 m above the asked point and another 61 m below it (live 2026-11-23,
    /// `nw_dungeon_brimstonesands_00`): the teleport lands on the near floor above.
    #[test]
    fn a_teleport_just_under_a_floor_lands_on_that_floor() {
        const NEAR_FLOOR_ABOVE_M: f32 = 0.3;
        const FAR_FLOOR_BELOW_M: f32 = 61.0;
        struct TwoFloors;
        impl nw_sim_core::Ground for TwoFloors {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(TARGET.z - FAR_FLOOR_BELOW_M)
            }
            fn floor_at(&self, _: f32, _: f32, z: f32) -> Option<f32> {
                let near = TARGET.z + NEAR_FLOOR_ABOVE_M;
                Some(if z >= near {
                    near
                } else {
                    TARGET.z - FAR_FLOOR_BELOW_M
                })
            }
        }
        let mut world = admitted();
        world.ground = std::sync::Arc::new(TwoFloors);
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::Done
        );
        let (players, _, _) = world.snapshot();
        let player = players
            .iter()
            .find(|player| player.entity == PLAYER)
            .expect("player");
        assert_eq!(player.z, TARGET.z + NEAR_FLOOR_ABOVE_M);
    }

    /// `TriggerVol_16_SearchVault` (floor at z 210.2, the teleport asks for 211.3): a floor a
    /// little under the asked point is where the teleport lands; a floor far down is a drop.
    #[test]
    fn a_teleport_just_over_a_floor_lands_on_that_floor() {
        struct FloorUnder(f32);
        impl nw_sim_core::Ground for FloorUnder {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(TARGET.z - self.0)
            }
            fn floor_at(&self, _: f32, _: f32, _: f32) -> Option<f32> {
                Some(TARGET.z - self.0)
            }
        }
        const NEAR_M: f32 = 1.1;
        const FAR_M: f32 = 17.0;
        for (under_m, lands_m) in [(NEAR_M, NEAR_M), (FAR_M, 0.0)] {
            let mut world = admitted();
            world.ground = std::sync::Arc::new(FloorUnder(under_m));
            assert_eq!(
                world.admin(&teleport(PLAYER, TARGET), NOW),
                AdminReply::Done
            );
            let (players, _, _) = world.snapshot();
            let player = players
                .iter()
                .find(|player| player.entity == PLAYER)
                .expect("player");
            assert_eq!(player.z, TARGET.z - lands_m);
        }
    }

    #[test]
    fn an_unknown_player_is_not_mine() {
        let mut world = world_with_spawns(Vec::new());
        assert_eq!(
            world.admin(&teleport(PLAYER, TARGET), NOW),
            AdminReply::NotMine
        );
        assert_eq!(
            world.admin(&command(AdminAction::Heal { entity: PLAYER }), NOW),
            AdminReply::NotMine
        );
    }

    #[test]
    fn a_target_off_the_level_fails() {
        let mut world = admitted();
        let off = Point { x: -10.0, ..TARGET };
        assert!(matches!(
            world.admin(&teleport(PLAYER, off), NOW),
            AdminReply::Failed { .. }
        ));
    }

    #[test]
    fn kill_then_heal_brings_the_player_back() {
        let mut world = admitted();
        let full = health(&mut world);
        assert!(full > 0);
        assert_eq!(
            world.admin(&command(AdminAction::Kill { entity: PLAYER }), NOW),
            AdminReply::Done
        );
        assert_eq!(health(&mut world), 0);
        assert_eq!(
            world.admin(&command(AdminAction::Heal { entity: PLAYER }), NOW),
            AdminReply::Done
        );
        assert_eq!(health(&mut world), full);
    }

    /// A GM heal of a player at death's door ends the door, as a revive does: the door's end
    /// kills it no more.
    #[test]
    fn a_heal_ends_deaths_door_so_its_end_kills_no_more() {
        const DOOR_MS: u64 = 10_000;
        const DELAY_MS: u64 = 500;
        const LETHAL: u32 = 100_000;
        const OTHER: u64 = PLAYER + 1;
        let mut world = admitted();
        std::sync::Arc::make_mut(&mut world.content).deaths_door =
            nw_content::deaths_door::DeathsDoorRules::new((DOOR_MS, DELAY_MS), &[], Some(10));
        crate::world::tests::join(&mut world, OTHER, 2.0);
        world.apply_hit(PLAYER, OTHER, LETHAL, 0, NOW);
        let vitals = |world: &mut SimWorld| {
            let target = world.player_by_number(PLAYER).expect("player");
            *world.world.get::<Vitals>(target).expect("vitals")
        };
        assert!(vitals(&mut world).downed(), "at death's door");
        assert_eq!(
            world.admin(&command(AdminAction::Heal { entity: PLAYER }), NOW),
            AdminReply::Done
        );
        world.tick_deaths_door(NOW + DOOR_MS);
        let healed = vitals(&mut world);
        assert!(!healed.fallen(), "alive, the door over");
        assert_eq!(healed.health.current(), healed.health.max());
    }

    #[test]
    fn god_mode_stops_damage_until_it_is_turned_off() {
        let mut world = admitted();
        let full = health(&mut world);
        world.admin(
            &command(AdminAction::GodMode {
                entity: PLAYER,
                on: true,
            }),
            NOW,
        );
        assert_eq!(world.apply_hit(PLAYER, 1, 10, 0, NOW), None);
        assert_eq!(health(&mut world), full);
        world.admin(
            &command(AdminAction::GodMode {
                entity: PLAYER,
                on: false,
            }),
            NOW,
        );
        assert!(world.apply_hit(PLAYER, 1, 10, 0, NOW).is_some());
        assert!(health(&mut world) < full);
    }

    /// Undying (T473): `!power` multiplies a player's hits on mobs until it is off; `!slay`
    /// kills the nearest mob within reach and nothing farther.
    #[test]
    fn power_multiplies_hits_on_mobs_and_slay_kills_the_nearest_mob() {
        use crate::mobs::mob_entity;
        use crate::world::tests::{join, table, test_spawn, tick};

        const GM: u64 = 7;
        let mut world = world_with_spawns(vec![test_spawn(5.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, GM, 3.0);
        let _ = tick(&mut world, NOW);
        let mob = mob_entity(0);
        let full = world.mobs.health(mob).expect("mob");
        assert!(full > 20, "test mob health {full}");
        assert_eq!(world.set_power(GM, Some(5.0)).len(), 1);
        assert!(world.apply_hit(mob, GM, 2, 0, NOW).is_some());
        assert_eq!(world.mobs.health(mob), Some(full - 10));
        assert_eq!(world.set_power(GM, None), vec!["Power off.".to_owned()]);
        assert!(world.apply_hit(mob, GM, 2, 0, NOW).is_some());
        assert_eq!(world.mobs.health(mob), Some(full - 12));
        assert_eq!(world.set_power(GM + 1, Some(5.0)).len(), 1, "not here");
        let gm = world.player_by_number(GM).expect("gm");
        assert_eq!(world.slay_nearest(gm, GM, NOW), vec!["Slain.".to_owned()]);
        assert!(world.mobs.health(mob).is_none_or(|health| health == 0));
        let mut far = world_with_spawns(vec![test_spawn(100.0)]);
        far.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut far, GM, 3.0);
        let _ = tick(&mut far, NOW);
        let gm = far.player_by_number(GM).expect("gm");
        assert!(far.slay_nearest(gm, GM, NOW)[0].starts_with("No live mob"));
    }

    #[test]
    fn an_unknown_quest_fails_and_another_player_is_not_mine() {
        let mut world = admitted();
        let start = |entity| {
            command(AdminAction::StartQuest {
                entity,
                objective: "NoSuchQuest".to_owned(),
            })
        };
        assert_eq!(
            world.admin(&start(PLAYER), NOW),
            AdminReply::Failed {
                reason: QuestRefusal::NoQuest.to_string()
            }
        );
        assert_eq!(world.admin(&start(PLAYER + 1), NOW), AdminReply::NotMine);
        let reset = |entity| {
            command(AdminAction::ResetQuest {
                entity,
                objective: "NoSuchQuest".to_owned(),
            })
        };
        assert_eq!(
            world.admin(&reset(PLAYER), NOW),
            AdminReply::Failed {
                reason: QuestRefusal::NoQuest.to_string()
            }
        );
        assert_eq!(world.admin(&reset(PLAYER + 1), NOW), AdminReply::NotMine);
    }

    #[test]
    fn an_unknown_item_fails() {
        let mut world = admitted();
        assert!(matches!(
            world.admin(
                &command(AdminAction::GiveItem {
                    entity: PLAYER,
                    item: "NoSuchItem".to_owned(),
                    quantity: 1,
                }),
                NOW
            ),
            AdminReply::Failed { .. }
        ));
    }

    #[test]
    fn gear_up_wears_the_best_item_of_each_kind_at_its_top_gear_score() {
        use nw_content::item_rolls::{ItemRollRow, ItemRolls};
        use nw_content::perks::PerkTable;

        use crate::player_content::PlayerContent;
        use crate::world::gear::Gear;
        use crate::world::gear::tests::{BACKSTORY, CHARACTER, SWORD, kits_with};

        const LONGSWORD: &str = "Infix_Enrage_1hLongsword";
        const TOP: u32 = 800;
        const KIT_SWORD_TOP: u32 = 60;
        let sword_classes = || {
            ["EquippableMainHand", "Weapon", "Melee", "Sword"]
                .map(str::to_owned)
                .to_vec()
        };
        let mut world = admitted();
        let gear_up = command(AdminAction::GearUp { entity: PLAYER });
        // Undying (T390): a player with no archetype pick has an empty bag: nothing to wear.
        assert_eq!(world.admin(&gear_up, NOW), AdminReply::Done);
        let kits = kits_with(&[(LONGSWORD, "Weapon+EquippableMainHand+Sword+Melee")]);
        world.content = Arc::new(PlayerContent {
            kits: kits.clone(),
            item_rolls: ItemRolls::build(
                [
                    ItemRollRow {
                        item_id: SWORD.to_owned(),
                        classes: sword_classes(),
                        max_gear_score: KIT_SWORD_TOP,
                        ..ItemRollRow::default()
                    },
                    ItemRollRow {
                        item_id: LONGSWORD.to_owned(),
                        classes: sword_classes(),
                        tier: 5,
                        min_gear_score: 726,
                        max_gear_score: TOP,
                        ..ItemRollRow::default()
                    },
                ],
                PerkTable::default(),
            ),
            ..PlayerContent::default()
        });
        let entity = world.player_by_number(PLAYER).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").gear =
            Some(Gear::starter(&kits, CHARACTER, Some(BACKSTORY)).expect("kit"));
        assert_eq!(world.admin(&gear_up, NOW), AdminReply::Done);
        let player = world.world.get::<Player>(entity).expect("player");
        let gear = player.gear.as_ref().expect("gear");
        assert_eq!(gear.main_weapon(), Some((LONGSWORD, TOP)));
        assert_eq!(gear.bag_count(SWORD), 1, "the kit sword went into the bag");
        assert!(
            gear.worn_items()
                .iter()
                .any(|(_, item)| item == "MysticArchetypeChest"),
            "an item without a better one of its kind stays worn"
        );
    }

    /// Undying (T390): a character with no archetype pick saved and no saved items arrives
    /// with an empty bag and nothing worn (the loadbot characters had no gear at all, so no GM
    /// command could arm them: "the player has no bag", live 2026-12-03).
    #[test]
    fn a_character_without_an_archetype_pick_arrives_with_an_empty_bag() {
        let mut world = admitted();
        let entity = world.player_by_number(PLAYER).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(player.backstory, None, "the test player has no pick");
        let gear = player.gear.as_ref().expect("a bag");
        assert_eq!(gear.worn_items().len(), 0, "nothing worn");
        assert_ne!(
            world.admin(&command(AdminAction::GearUp { entity: PLAYER }), NOW),
            AdminReply::Failed {
                reason: NO_BAG.to_owned()
            }
        );
    }

    #[test]
    fn a_player_without_a_bag_is_told_apart_from_a_full_bag() {
        let mut world = admitted();
        // Undying (T390): every arrival has a bag now; a player whose gear is gone has none.
        let entity = world.player_by_number(PLAYER).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").gear = None;
        let reply = world.admin(
            &command(AdminAction::GiveItem {
                entity: PLAYER,
                item: "AnyItem".to_owned(),
                quantity: 1,
            }),
            NOW,
        );
        assert_eq!(
            reply,
            AdminReply::Failed {
                reason: NO_BAG.to_owned()
            }
        );
    }

    #[test]
    fn gm_mobs_spawn_on_a_ring_and_despawn() {
        let mut world = world_with_spawns(Vec::new());
        let spawned = world.admin(
            &command(AdminAction::SpawnMobs {
                vitals: TEST_MOB.to_owned(),
                level: TEST_LEVEL,
                at: TARGET,
                count: 3,
            }),
            NOW,
        );
        let AdminReply::Spawned { entities } = spawned else {
            panic!("spawned: {spawned:?}");
        };
        assert_eq!(entities.len(), 3);
        assert_eq!(world.mobs.gm_mobs(), entities);
        assert_eq!(
            world.admin(
                &command(AdminAction::DespawnMobs {
                    entities: Vec::new()
                }),
                NOW
            ),
            AdminReply::Done
        );
        assert!(world.mobs.gm_mobs().is_empty());
    }

    #[test]
    fn a_spawn_out_of_range_fails() {
        let mut world = world_with_spawns(Vec::new());
        let too_many = crate::world::tests::MAX_GM_SPAWN + 1;
        for (level, count) in [(0, 1), (TEST_LEVEL, 0), (TEST_LEVEL, too_many)] {
            assert!(matches!(
                world.admin(
                    &command(AdminAction::SpawnMobs {
                        vitals: TEST_MOB.to_owned(),
                        level,
                        at: TARGET,
                        count,
                    }),
                    NOW
                ),
                AdminReply::Failed { .. }
            ));
        }
    }

    #[test]
    fn a_ring_keeps_its_spacing() {
        let points = ring(0.0, 0.0, 4);
        let (x0, y0) = points[0];
        let (x1, y1) = points[1];
        let apart = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
        assert!(
            apart > crate::mobs::SPAWN_SPACING_M * 0.8
                && apart < crate::mobs::SPAWN_SPACING_M * 1.2
        );
        assert_eq!(ring(5.0, 6.0, 1), [(5.0, 6.0)]);
    }
}
