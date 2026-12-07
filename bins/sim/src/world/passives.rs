// SPDX-License-Identifier: AGPL-3.0-or-later
//! The passive abilities that combat events fire on players ([`nw_content::passive_abilities`]):
//! a player's hit on a mob (`OnHit`, `OnCrit`, `OnKill`; on a mob whose block stops it,
//! `OnBlockedHit`, and `OnTargetBlockBreak` when it breaks the mob's guard), a mob's hit on a
//! player (`OnHitTaken`; `OnCritTaken` too for a crit of another player), its block
//! (`OnBlockedHitTaken`), its guard break (`OnBlockBreak`) and a hit that its dodge's
//! invulnerable time took (`OnHitTakenWhileInvulnerable`); and the player's own events with no
//! other side: a consumable's use (`OnUsedConsumable`) and a weapon swap (`OnWeaponSwap`).
//!
//! A player holds the abilities of its mastery points, worn perks and attribute thresholds
//! ([`super::abilities::held_abilities`]), and the helpers of those
//! ([`nw_content::passive_abilities::PassiveAbility::helps`]). An event fires each held ability whose trigger it
//! is, whose required abilities the player also holds, whose `ActivationCooldown` ran out and
//! whose conditions the event meets.
//!
//! Two passes, both **Inferred** (no retail capture of a passive): before the hit lands, the
//! fired abilities' hit changes (`BaseDamage`, `BaseDamageReduction`, `CritChance`,
//! `CritDamage`) change it, with the state before the hit; after it lands, the fired abilities'
//! other effects run with the state after it, and their cooldowns start. A stackable ability
//! counts each held copy up to its `IsStackableMax`: its numbers grow with the copies.
//!
//! The other side of an event is a mob or, in PvP, a player of this sim: its view, its status
//! effects and its distance are read the same way, and an ability's effect on the other side
//! goes on that player.
//!
//! Not run: the passives of mobs (`AIAbilityTable`), a knockback of a player (Unknown), and a
//! hit on a mob of another sim gives no effect to that mob.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bevy_ecs::entity::Entity;
use nw_content::combat::CombatData;
use nw_content::passive_abilities::{
    Condition, CooldownScope, Effect, EffectMatch, PassiveAbilities, PassiveAbility, Side,
    TRACKED_ATTACK_MS, Trigger, Vital,
};
use nw_content::status_effects::{RowKey, StatusEffectRules};
use nw_formats::objectstream::lowercase_crc32;
use nw_sim_core::EquipLoad;

use super::abilities::held_abilities_scaled;
use super::attack::Vitals;
use super::gear::Gear;
use super::status_effects::{Application, StatusEffects};
use super::{Body, Player, SimWorld};
use crate::mobs::spawn_index;
use crate::player_content::PlayerContent;

/// The vitals category of every player (`VitalsCategories` of `Player`), lowercase.
const PLAYER_CATEGORY: &str = "player";
/// Undying (perks1): the coefficient of a damage-based effect's hit when neither an override
/// row nor the event's hit row names one (Inferred: the plain weapon hit).
const PLAIN_COEFFICIENT: f64 = 1.0;
/// Undying (perks1): what an up block runs (`InAction` `Block_UpperBody`; `InSequence`
/// `Block_UpperBody_Raise,Block_UpperBody`).
const BLOCK_ACTIVITY: [&str; 2] = ["block_upperbody", "block_upperbody_raise"];
/// Undying (perks1): what a dodge roll runs (`InAction` `Dodge`; `InSequence`
/// `Dodge_Roll,Dodge_Roll_Fast,Dodge_Roll_Slow`).
const DODGE_ACTIVITY: [&str; 1] = ["dodge"];
/// Undying (perks1): the effect category of grit.
const GRIT_CATEGORY: &str = "Grit";
/// Undying (perks1): the least multiple of a hit's threat (Read: the threat perks' texts, "Max 99%
/// from all sources").
const MIN_THREAT_SCALE: f64 = 0.01;
/// The copies of a helper ability: one with its helped ability.
const ONE_HELPER: u32 = 1;
/// An `ExcludeFromGameModes` entry that names every mutated instance.
const MUTATION_MODE: &str = "Mutation";
/// The other side of an event that has none (a consumable's use, a weapon swap): no player or
/// mob has this number (the world's entity sequence starts at 1, `nw_db::next_entity_number`),
/// so the other side's conditions do not hold and its effects go nowhere.
const NO_OTHER: u64 = 0;

/// One side of a combat event, as the engine reads it.
#[derive(Debug, Clone)]
pub(super) struct SideView {
    /// Its entity number.
    pub(super) number: u64,
    /// Its health as a share of its max.
    pub(super) health: f64,
    /// Its stamina as a share of its max; `None` for a mob.
    pub(super) stamina: Option<f64>,
    /// Its mana as a share of its max; `None` for a mob.
    pub(super) mana: Option<f64>,
    /// Its vitals categories, lowercase.
    pub(super) categories: Vec<String>,
}

/// One combat event, as the engine reads it.
#[derive(Debug, Clone)]
pub(super) struct PassiveEvent<'a> {
    /// The triggers it is.
    pub(super) triggers: &'a [Trigger],
    /// The hit's damage row.
    pub(super) row: Option<RowKey>,
    /// The hit dealt damage (`RequireReaction`).
    pub(super) dealt: bool,
    /// The distance between the two sides.
    pub(super) distance_m: f32,
    /// The ability's holder.
    pub(super) holder: SideView,
    /// The other side; `None` for a mob of another sim (its conditions do not hold).
    pub(super) other: Option<SideView>,
    /// The stance tags of the holder's weapon.
    pub(super) weapon_tags: &'a [String],
    /// The holder's equip load.
    pub(super) equip_load: Option<EquipLoad>,
    /// The game mode of this sim's instance; `None` in the open world.
    pub(super) game_mode: Option<&'a str>,
    /// This sim's instance is mutated.
    pub(super) mutated: bool,
    /// What the event applied or used.
    pub(super) cause: EventCause,
    /// Undying (perks1): the holder's running actions and fragments, lowercase
    /// ([`Condition::Activity`]).
    pub(super) activity: Vec<String>,
    /// Undying (perks1): grit is on for the holder, and for the other side (`None`: unknown).
    pub(super) grit: (bool, Option<bool>),
    /// Undying (perks1): the holder's weapon is out ([`Condition::Unsheathed`]).
    pub(super) unsheathed: bool,
    /// Undying (perks1): the multiple of the numbers of each held ability whose multiple is not
    /// 1, by lowercase id ([`Fired::scale`]).
    pub(super) scales: HashMap<String, f64>,
}

/// What an event applied or used, for the rows that name it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct EventCause {
    /// The status effect applied to the holder (`OnStatusEffectApplied`), by CRC-32 of the
    /// lowercase id ([`Condition::BeingApplied`]).
    pub(super) applied: Option<u32>,
    /// The ability the holder used or ended (`AbilityTrigger`), by CRC-32 of the lowercase id
    /// ([`Condition::Performed`]).
    pub(super) performed: Option<u32>,
}

/// When each passive ability of a player may fire again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PassiveReady {
    /// Server time from which each ability (lowercase id) fires again.
    ready_ms: HashMap<String, u64>,
    /// Undying (perks1): the attack each tracking ability (lowercase id) counts hits of: its
    /// first counted hit's time and the hits counted ([`PassiveAbility::tracked_hits`]). A
    /// crossing does not carry it.
    tracked: HashMap<String, (u64, u32)>,
}

impl PassiveReady {
    /// Undying: the waits a sim border carries (server ms).
    pub(super) fn carried(&self) -> Vec<(String, u64)> {
        let mut ready: Vec<(String, u64)> = self
            .ready_ms
            .iter()
            .map(|(id, at)| (id.clone(), *at))
            .collect();
        ready.sort_unstable();
        ready
    }

    /// Undying: the taker's waits from `carried`.
    pub(super) fn continued(carried: &[(String, u64)]) -> Self {
        Self {
            ready_ms: carried.iter().cloned().collect(),
            tracked: HashMap::new(),
        }
    }

    fn ready(&self, id: &str, now_ms: u64) -> bool {
        self.ready_ms
            .get(&id.to_lowercase())
            .is_none_or(|ready| *ready <= now_ms)
    }

    fn fired(&mut self, ability: &PassiveAbility, now_ms: u64) {
        if ability.cooldown_ms > 0 {
            self.ready_ms
                .insert(ability.id.to_lowercase(), now_ms + ability.cooldown_ms);
        }
        if ability.tracked_hits.is_some() {
            let next = self.hit_count(ability, now_ms);
            let started = self
                .tracked
                .get(&ability.id.to_lowercase())
                .filter(|_| next > 1)
                .map_or(now_ms, |(started, _)| *started);
            self.tracked
                .insert(ability.id.to_lowercase(), (started, next));
        }
    }

    /// Undying (perks1): the count a hit of `ability` at `now_ms` has in its attack: 1 for the
    /// first, or for one after [`TRACKED_ATTACK_MS`].
    fn hit_count(&self, ability: &PassiveAbility, now_ms: u64) -> u32 {
        self.tracked
            .get(&ability.id.to_lowercase())
            .filter(|(started, _)| now_ms.saturating_sub(*started) < TRACKED_ATTACK_MS)
            .map_or(1, |(_, counted)| counted + 1)
    }

    /// Undying (perks1): whether a hit at `now_ms` is within `ability`'s tracked hits.
    fn within_tracked(&self, ability: &PassiveAbility, now_ms: u64) -> bool {
        ability
            .tracked_hits
            .is_none_or(|(compare, hits)| {
                compare.holds(f64::from(self.hit_count(ability, now_ms)), f64::from(hits))
            })
    }
}

/// A fired ability and the copies of it that count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Fired<'a> {
    pub(super) ability: &'a PassiveAbility,
    pub(super) copies: u32,
    /// Undying (perks1): the multiple of its numbers (a perk's gear score potency).
    pub(super) scale: f64,
}

impl Fired<'_> {
    /// Undying (perks1): what its numbers are multiplied by: its copies times its scale.
    pub(super) fn weight(&self) -> f64 {
        f64::from(self.copies) * self.scale
    }
}

/// Where a hit met its target: on the head (a ranged head shot), from behind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct HitAim {
    pub(super) headshot: bool,
    pub(super) behind: bool,
}

impl HitAim {
    /// The passive triggers of a hit so aimed, besides `OnHit`.
    pub(super) fn triggers(self) -> impl Iterator<Item = Trigger> {
        [
            self.headshot.then_some(Trigger::HeadShot),
            self.behind.then_some(Trigger::HitBehind),
        ]
        .into_iter()
        .flatten()
    }
}

/// What the fired abilities change in a hit.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct HitMods {
    /// A share added to the holder's hit.
    pub(super) damage_share: f64,
    /// A share taken from a hit on the holder.
    pub(super) taken_share: f64,
    /// Added to the holder's crit chance.
    pub(super) crit_chance: f64,
    /// Added to the holder's crit multiplier.
    pub(super) crit_damage: f64,
    /// A share added to the holder's head shot.
    pub(super) headshot_share: f64,
    /// A share added to the holder's hit from behind.
    pub(super) behind_share: f64,
    /// Undying (perks1): a share added to the holder's heal ([`Effect::HealShare`]).
    pub(super) heal_share: f64,
    /// Undying (perks1): the share of the target's armor the holder's hit ignores
    /// ([`Effect::ArmorPenetration`]).
    pub(super) armor_penetration: f64,
    /// Undying (perks1): a share added to the threat of the holder's hit ([`Effect::Threat`]).
    pub(super) threat_share: f64,
}

impl HitMods {
    /// The changes of the hit-changing effects of `fired`.
    pub(super) fn of(fired: &[Fired<'_>]) -> Self {
        let mut mods = Self::default();
        for fired in fired {
            let (ability, copies) = (fired.ability, fired.weight());
            for effect in &ability.effects {
                match effect {
                    Effect::DamageShare(share) => mods.damage_share += share * copies,
                    Effect::TakenShare(share) => mods.taken_share += share * copies,
                    Effect::CritChance(chance) => mods.crit_chance += chance * copies,
                    Effect::CritDamage(damage) => mods.crit_damage += damage * copies,
                    Effect::HeadshotShare(share) => mods.headshot_share += share * copies,
                    Effect::BehindShare(share) => mods.behind_share += share * copies,
                    Effect::HealShare(share) => mods.heal_share += share * copies,
                    Effect::ArmorPenetration(share) => mods.armor_penetration += share * copies,
                    Effect::Threat(share) => mods.threat_share += share * copies,
                    _ => {}
                }
            }
        }
        mods
    }

    /// The share these abilities add to the holder's hit aimed as `aim`: its head shot and
    /// from-behind shares count only on such a hit. It goes into the additive sum of the hit's
    /// modifiers ([`nw_sim_core::player_hit`]; Observed: retail's attribute threshold abilities
    /// and base damage perks add there, as a crit does).
    pub(super) fn dealt_share_for(self, aim: HitAim) -> f64 {
        let headshot = if aim.headshot {
            self.headshot_share
        } else {
            0.0
        };
        let behind = if aim.behind { self.behind_share } else { 0.0 };
        self.damage_share + headshot + behind
    }

    /// Undying (perks1): the multiple of the target's armor against the holder's hit with these
    /// and `crit` (its crit's mods): one less their armor penetration, at least 0.
    pub(super) fn armor_scale_with(self, crit: Self) -> f64 {
        (1.0 - self.armor_penetration - crit.armor_penetration).max(0.0)
    }

    /// Undying (perks1): the multiple of the threat of the holder's hit with these and `crit`
    /// (its crit's mods): one plus their threat shares, at least [`MIN_THREAT_SCALE`] ("Max 99%
    /// from all sources").
    pub(super) fn threat_scale_with(self, crit: Self) -> f64 {
        (1.0 + self.threat_share + crit.threat_share).max(MIN_THREAT_SCALE)
    }

    /// The multiple of a hit on the holder.
    pub(super) fn taken_scale(self) -> f64 {
        (1.0 - self.taken_share).max(0.0)
    }
}

/// The abilities of `held` (ids, a copy per entry) that `event` fires at `now_ms` by `book`,
/// with the effects of each side read from `effects` (holder, other) by `rules`.
pub(super) fn fired<'a>(
    book: &'a PassiveAbilities,
    held: &[&str],
    ready: &PassiveReady,
    event: &PassiveEvent<'_>,
    (rules, effects): (
        &StatusEffectRules,
        (Option<&StatusEffects>, Option<&StatusEffects>),
    ),
    now_ms: u64,
) -> Vec<Fired<'a>> {
    let held_set: HashSet<String> = held.iter().map(|id| id.to_lowercase()).collect();
    let mut copies: HashMap<String, u32> = HashMap::new();
    for id in held {
        *copies.entry(id.to_lowercase()).or_default() += 1;
    }
    // A helper ability comes with the ability it helps.
    let helpers: Vec<(String, u32)> = held_set
        .iter()
        .flat_map(|id| book.helpers_of(id))
        .map(|helper| (helper.id.to_lowercase(), ONE_HELPER))
        .collect();
    for (id, count) in helpers {
        copies.entry(id).or_insert(count);
    }
    let mut ids: Vec<&String> = copies.keys().collect();
    ids.sort();
    ids.into_iter()
        .filter_map(|id| {
            let ability = book.get(id)?;
            let fires = ability.fires()
                && event
                    .triggers
                    .iter()
                    .any(|trigger| ability.fired_by(*trigger))
                && ready.ready(&ability.id, now_ms)
                && ready.within_tracked(ability, now_ms)
                && ability
                    .requires
                    .iter()
                    .all(|required| held_set.contains(&required.to_lowercase()))
                && ability
                    .conditions
                    .iter()
                    .all(|condition| holds(condition, event, book, (rules, effects)));
            fires.then(|| Fired {
                ability,
                copies: copies[id].min(ability.stack_max),
                scale: event.scales.get(id.as_str()).copied().unwrap_or(1.0),
            })
        })
        .collect()
}

/// Whether `event` meets `condition`.
fn holds(
    condition: &Condition,
    event: &PassiveEvent<'_>,
    book: &PassiveAbilities,
    (rules, (holder_effects, other_effects)): (
        &StatusEffectRules,
        (Option<&StatusEffects>, Option<&StatusEffects>),
    ),
) -> bool {
    let traits = event.row.and_then(|row| book.hit(row));
    let named = |names: &[String], name: Option<&str>| {
        name.is_some_and(|name| names.iter().any(|entry| entry.eq_ignore_ascii_case(name)))
    };
    let side = |side: Side| match side {
        Side::Holder => (Some(&event.holder), holder_effects),
        Side::Other => (event.other.as_ref(), other_effects),
    };
    match condition {
        Condition::WeaponTag(tag) => event
            .weapon_tags
            .iter()
            .any(|own| own.eq_ignore_ascii_case(tag)),
        Condition::AttackTypes(types) => named(
            types,
            traits.and_then(|traits| traits.attack_type.as_deref()),
        ),
        Condition::NotAttackTypes(types) => !named(
            types,
            traits.and_then(|traits| traits.attack_type.as_deref()),
        ),
        Condition::DamageRows(rows) => event.row.is_some_and(|row| rows.contains(&row.row)),
        Condition::Melee => traits.is_some_and(|traits| !traits.ranged),
        Condition::Ranged => traits.is_some_and(|traits| traits.ranged),
        Condition::DamageTypes(types) => named(
            types,
            traits.and_then(|traits| traits.damage_type.as_deref()),
        ),
        Condition::Vital {
            side: which,
            vital,
            compare,
            share,
        } => {
            let (view, _) = side(*which);
            let value = view.and_then(|view| match vital {
                Vital::Health => Some(view.health),
                Vital::Stamina => view.stamina,
                Vital::Mana => view.mana,
            });
            value.is_some_and(|value| compare.holds(value, *share))
        }
        Condition::Effects {
            side: which,
            matched,
            stacks,
            owned,
        } => {
            let (_, effects) = side(*which);
            let source = owned.then_some(event.holder.number);
            let held = effects.map_or(0, |effects| effects.stacks_of(rules, matched, source));
            stacks.holds(held)
        }
        Condition::LacksEffects(ids) => holder_effects.is_none_or(|effects| {
            effects.stacks_of(rules, &EffectMatch::Ids(ids.clone()), None) == 0
        }),
        Condition::Category {
            side: which,
            category,
        } => {
            let (view, _) = side(*which);
            view.is_some_and(|view| {
                view.categories
                    .iter()
                    .any(|own| own.eq_ignore_ascii_case(category))
            })
        }
        Condition::Distance { compare, metres } => {
            compare.holds(f64::from(event.distance_m), *metres)
        }
        Condition::Reaction => event.dealt,
        Condition::NotInGameModes(modes) => !modes.iter().any(|mode| {
            (event.mutated && mode.eq_ignore_ascii_case(MUTATION_MODE))
                || event.game_mode.is_some_and(|own| {
                    own.eq_ignore_ascii_case(mode)
                        || own.to_lowercase().starts_with(&mode.to_lowercase())
                })
        }),
        Condition::EquipLoads(loads) => event
            .equip_load
            .is_some_and(|load| named(loads, Some(equip_load_name(load)))),
        Condition::BeingApplied(effects) => event
            .cause
            .applied
            .is_some_and(|effect| effects.contains(&effect)),
        Condition::Performed(abilities) => event
            .cause
            .performed
            .is_some_and(|ability| abilities.contains(&ability)),
        // Either list may name what runs (Inferred: the rows name an action and its
        // fragment; the times are not checked).
        Condition::Activity { actions, sequences } => event
            .activity
            .iter()
            .any(|name| actions.contains(name) || sequences.contains(name)),
        Condition::Grit(Side::Holder) => event.grit.0,
        Condition::Grit(Side::Other) => event.grit.1.unwrap_or(false),
        Condition::Unsheathed => event.unsheathed,
    }
}

/// The `EquipLoadCategory` name of `load`.
const fn equip_load_name(load: EquipLoad) -> &'static str {
    match load {
        EquipLoad::Fast => "Fast",
        EquipLoad::Normal => "Normal",
        EquipLoad::Slow => "Slow",
        EquipLoad::Overburdened => "Overburdened",
    }
}

/// Undying (perks1): whether `effects` hold an effect of the `Grit` category.
fn has_grit_effect(effects: &StatusEffects, rules: &StatusEffectRules) -> bool {
    effects.stacks_of(rules, &EffectMatch::Categories(vec![GRIT_CATEGORY.to_owned()]), None) > 0
}

/// Undying (perks1): the hit whose share the damage-based effects (`HealthModifierDamageBased`)
/// that `ability` applies take each tick: the holder's weapon damage `weapon_base` times the
/// `DmgCoef` of the ability's `StatusEffectDamageTableRowOverride` row, else of the event's
/// own hit row (`event_coefficient`), else 1. Before, a passive applied them with no hit, and
/// its bleeds, burns and heals over time changed no health. Inferred from the data: 105 rows
/// name an override, 86 of them `Common_DamageOverTime_Override*` (`DmgCoef` 1); retail's
/// attribute scaling of the base is not in it.
fn effect_hit_amount(
    book: &PassiveAbilities,
    ability: &PassiveAbility,
    weapon_base: f64,
    event_coefficient: Option<f64>,
) -> f64 {
    let coefficient = ability
        .effect_row
        .and_then(|row| book.hit_by_name(row))
        .and_then(|hit| hit.coefficient)
        .or(event_coefficient)
        .unwrap_or(PLAIN_COEFFICIENT);
    weapon_base * coefficient
}

/// The CRC-32s of the lowercase ability ids of the cooldowns of the ability lists of weapon item
/// `item`.
fn weapon_cooldowns(data: &CombatData, item: &str) -> HashSet<u32> {
    data.ability_lists_of_item(item)
        .into_iter()
        .flat_map(|list| list.cooldowns_ms.keys())
        .map(|id| lowercase_crc32(id))
        .collect()
}

/// What a player's side of an event is: its view, its abilities (borrowed from the player and
/// the content), its weapon's tags and its equip load.
struct PlayerFacts<'a> {
    view: SideView,
    abilities: Vec<&'a str>,
    /// Undying (perks1): [`PassiveEvent::scales`].
    scales: HashMap<String, f64>,
    weapon_tags: Vec<String>,
    equip_load: Option<EquipLoad>,
}

impl SimWorld {
    /// The view of player `entity`, its abilities by `content` and its weapon's tags.
    fn player_facts<'a>(
        &'a self,
        entity: Entity,
        content: &'a PlayerContent,
    ) -> Option<PlayerFacts<'a>> {
        let player = self.world.get::<Player>(entity)?;
        let vitals = self.world.get::<Vitals>(entity)?;
        let share = |current: f64, max: f64| if max > 0.0 { current / max } else { 0.0 };
        let view = SideView {
            number: player.number,
            health: share(
                f64::from(vitals.health.current()),
                f64::from(vitals.health.max()),
            ),
            stamina: Some(player.stamina.share()),
            mana: Some(share(
                f64::from(player.abilities.mana.current),
                f64::from(player.abilities.mana.max),
            )),
            categories: vec![PLAYER_CATEGORY.to_owned()],
        };
        let scaled = held_abilities_scaled(
            (
                &player.masteries,
                player.gear.as_ref(),
                &player.attributes,
                &player.status_effects,
            ),
            content,
        );
        let mut scales: HashMap<String, f64> = HashMap::new();
        for (ability, scale) in &scaled {
            if (*scale - 1.0).abs() > f64::EPSILON {
                let entry = scales.entry(ability.to_lowercase()).or_insert(*scale);
                *entry = entry.max(*scale);
            }
        }
        let abilities = scaled.into_iter().map(|(ability, _)| ability).collect();
        let weapon_tags = player
            .gear
            .as_ref()
            .and_then(Gear::main_weapon)
            .and_then(|(item, _)| super::abilities::weapon_tags(&self.combat.data, item))
            .unwrap_or_default();
        Some(PlayerFacts {
            view,
            abilities,
            scales,
            weapon_tags,
            equip_load: player.status_effects.equip_load(),
        })
    }

    /// The view of mob `mob` of this sim.
    fn mob_view(&self, mob: u64) -> Option<SideView> {
        let live = self.mobs.get(mob)?;
        let max = f64::from(live.health.max());
        let categories = self
            .mobs
            .vitals_of(mob)
            .and_then(|vitals| self.content.kill_types.of(vitals))
            .map_or_else(Vec::new, |(_, categories)| {
                categories
                    .iter()
                    .map(|category| category.to_lowercase())
                    .collect()
            });
        Some(SideView {
            number: mob,
            health: if max > 0.0 {
                f64::from(live.health.current()) / max
            } else {
                0.0
            },
            stamina: None,
            mana: None,
            categories,
        })
    }

    /// The player of this sim with entity number `number`.
    fn player_entity(&self, number: u64) -> Option<Entity> {
        self.by_connection.values().copied().find(|entity| {
            self.world
                .get::<Player>(*entity)
                .is_some_and(|player| player.number == number)
        })
    }

    /// The view of the other side `other` of an event: a mob of this sim, or a player.
    fn other_view(&self, other: u64, content: &PlayerContent) -> Option<SideView> {
        if spawn_index(other).is_some() {
            return self.mob_view(other);
        }
        let entity = self.player_entity(other)?;
        self.player_facts(entity, content).map(|facts| facts.view)
    }

    /// The status effects the other side `other` of an event holds.
    fn other_effects(&self, other: u64) -> Option<&StatusEffects> {
        if spawn_index(other).is_some() {
            return self.mob_effects.get(&other);
        }
        let entity = self.player_entity(other)?;
        self.world
            .get::<Player>(entity)
            .map(|player| &player.status_effects)
    }

    /// The distance in the ground plane between player `entity` and the other side `other` of
    /// an event (Inferred: the data's distances are a few metres, as reaches are).
    /// Undying (perks1): what player `entity` runs, lowercase: the running actions and
    /// fragments of its weapon's and heart rune's lists, `block_upperbody` while its block is
    /// up, and `dodge` for a hit its dodge's invulnerable time took (`triggers`; Inferred: the
    /// 18 rows with `InAction` `Dodge` fire on `OnHitTakenWhileInvulnerable`).
    fn player_activity(&self, entity: Entity, triggers: &[Trigger]) -> Vec<String> {
        let Some(player) = self.world.get::<Player>(entity) else {
            return Vec::new();
        };
        let data = &self.combat.data;
        let lists: Vec<_> = player
            .gear
            .as_ref()
            .into_iter()
            .flat_map(|gear| {
                gear.main_weapon()
                    .map(|(item, _)| item)
                    .into_iter()
                    .chain(gear.worn_item(nw_messages::paperdoll::slot::HEART_GEM))
            })
            .flat_map(|item| data.ability_lists_of_item(item))
            .collect();
        let mut activity = player.abilities.activity(&lists);
        if self
            .world
            .get::<Vitals>(entity)
            .is_some_and(Vitals::blocking)
        {
            activity.extend(BLOCK_ACTIVITY.iter().map(|name| (*name).to_owned()));
        }
        if triggers.contains(&Trigger::HitTakenWhileInvulnerable) {
            activity.extend(DODGE_ACTIVITY.iter().map(|name| (*name).to_owned()));
        }
        activity
    }

    /// Undying (perks1): whether player `entity` has grit on at `now_ms`: its playing attack's
    /// grit window, or an effect of the `Grit` category (`PotionGritT5`,
    /// `Hatchet_Berserk_Uninterruptible`: every effect of the category is `Uninterruptible`
    /// too).
    fn player_grit(&self, entity: Entity, now_ms: u64) -> bool {
        let Some(player) = self.world.get::<Player>(entity) else {
            return false;
        };
        player
            .attack_playing
            .as_ref()
            .is_some_and(|playing| playing.grit_on(now_ms))
            || has_grit_effect(&player.status_effects, &self.content.status_effects)
    }

    /// Undying (perks1): whether the other side `other` has grit on: a player as
    /// [`Self::player_grit`], a mob of this sim by its `Grit` effects (a mob's attack grit is not
    /// read); `None` for a side this sim does not hold.
    fn other_grit(&self, other: u64, now_ms: u64) -> Option<bool> {
        if spawn_index(other).is_some() {
            self.mobs.get(other)?;
            return Some(self.mob_effects.get(&other).is_some_and(|effects| {
                has_grit_effect(effects, &self.content.status_effects)
            }));
        }
        let entity = self.player_entity(other)?;
        Some(self.player_grit(entity, now_ms))
    }

    fn distance_to_other(&self, entity: Entity, other: u64) -> f32 {
        let place = |entity: Entity| {
            self.world
                .get::<Body>(entity)
                .map(|body| body.motion.position())
        };
        let other_at = if spawn_index(other).is_some() {
            self.mobs.get(other).map(|live| live.position)
        } else {
            self.player_entity(other).and_then(place)
        };
        place(entity)
            .zip(other_at)
            .map_or(f32::MAX, |(at, other_at)| at.horizontal_distance(other_at))
    }

    /// The abilities of player `entity` that `triggers` of a hit between it and the other side
    /// `mob` (a mob, or a player in PvP; of damage row `row`; `dealt` whether it dealt damage)
    /// fire at `now_ms`, by `content`.
    fn fired_on_player<'a>(
        &self,
        content: &'a PlayerContent,
        (entity, mob): (Entity, u64),
        (triggers, cause): (&[Trigger], EventCause),
        (row, dealt): (Option<RowKey>, bool),
        now_ms: u64,
    ) -> Vec<Fired<'a>> {
        let Some(facts) = self.player_facts(entity, content) else {
            return Vec::new();
        };
        if facts.abilities.is_empty() {
            return Vec::new();
        }
        let other = self.other_view(mob, content);
        let Some(player) = self.world.get::<Player>(entity) else {
            return Vec::new();
        };
        let event = PassiveEvent {
            triggers,
            row,
            dealt,
            distance_m: self.distance_to_other(entity, mob),
            holder: facts.view,
            other,
            weapon_tags: &facts.weapon_tags,
            equip_load: facts.equip_load,
            game_mode: self.instance_run.as_ref().map(|run| run.game_mode()),
            mutated: self.instance_mutation().is_some(),
            cause,
            activity: self.player_activity(entity, triggers),
            grit: (
                self.player_grit(entity, now_ms),
                self.other_grit(mob, now_ms),
            ),
            unsheathed: player
                .gear
                .as_ref()
                .is_some_and(|gear| gear.drawn().is_some()),
            scales: facts.scales,
        };
        fired(
            &content.passive_abilities,
            &facts.abilities,
            &player.passives,
            &event,
            (
                &content.status_effects,
                (Some(&player.status_effects), self.other_effects(mob)),
            ),
            now_ms,
        )
    }

    /// What the passives of player `entity` change in its hit on mob `mob` (damage row `row`)
    /// before it lands at `now_ms`.
    pub(super) fn passive_hit_mods(
        &self,
        entity: Entity,
        mob: u64,
        triggers: &[Trigger],
        row: Option<RowKey>,
        now_ms: u64,
    ) -> HitMods {
        let content = Arc::clone(&self.content);
        HitMods::of(&self.fired_on_player(
            &content,
            (entity, mob),
            (triggers, EventCause::default()),
            (row, true),
            now_ms,
        ))
    }

    /// Runs the passives of player `entity` that `triggers` of a landed hit between it and mob
    /// `mob` fire at `now_ms`: the hit was of damage row `row` and dealt `amount` (0: none). Their
    /// effects other than the hit's changes run, and their cooldowns start.
    pub(super) fn run_passives(
        &mut self,
        (entity, mob): (Entity, u64),
        triggers: &[Trigger],
        (row, amount): (Option<RowKey>, u32),
        now_ms: u64,
    ) {
        self.run_caused_passives(
            (entity, mob),
            (triggers, EventCause::default()),
            (row, amount),
            now_ms,
        );
    }

    /// As [`SimWorld::run_passives`], for an event that applied or used `cause`.
    fn run_caused_passives(
        &mut self,
        (entity, mob): (Entity, u64),
        (triggers, cause): (&[Trigger], EventCause),
        (row, amount): (Option<RowKey>, u32),
        now_ms: u64,
    ) {
        let content = Arc::clone(&self.content);
        let fired = self.fired_on_player(
            &content,
            (entity, mob),
            (triggers, cause),
            (row, amount > 0),
            now_ms,
        );
        if fired.is_empty() {
            return;
        }
        let rules = &content.status_effects;
        let server_ms = self.server_ms;
        let data = Arc::clone(&self.combat.data);
        let weapon_cooldowns = self
            .world
            .get::<Player>(entity)
            .and_then(|player| {
                player
                    .gear
                    .as_ref()
                    .and_then(Gear::main_weapon)
                    .map(|(item, _)| weapon_cooldowns(&data, item))
            })
            .unwrap_or_default();
        let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) else {
            return;
        };
        let by_holder = triggers.iter().any(|trigger| trigger.by_holder());
        // Undying (perks1): the base of the damage-based effects the passives apply.
        let weapon_base = self.spell_heal_base(entity);
        let event_coefficient = row
            .filter(|_| by_holder)
            .and_then(|row| content.passive_abilities.hit(row))
            .and_then(|hit| hit.coefficient);
        let mut knockback_m = 0.0;
        for fired_one in &fired {
            let (ability, copies_f) = (fired_one.ability, fired_one.weight());
            let effect_amount = effect_hit_amount(
                &content.passive_abilities,
                ability,
                weapon_base,
                event_coefficient,
            );
            for effect in &ability.effects {
                match effect {
                    Effect::Knockback(metres) => {
                        if by_holder {
                            knockback_m += metres * copies_f;
                        }
                    }
                    Effect::Apply {
                        side: Side::Holder,
                        ids,
                    } => {
                        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                            for id in ids {
                                player.status_effects.add_spell_effect(
                                    rules,
                                    id,
                                    number,
                                    effect_amount,
                                    server_ms,
                                );
                            }
                        }
                    }
                    Effect::Apply {
                        side: Side::Other,
                        ids,
                    } => {
                        // Undying (perks1): the holder's abilities change what it puts on.
                        let scales: Vec<f64> = ids
                            .iter()
                            .map(|id| {
                                rules.by_id(id).map_or(1.0, |rule| {
                                    self.world.get::<Player>(entity).map_or(1.0, |player| {
                                        player.status_effects.outgoing_duration_scale(rule)
                                    })
                                })
                            })
                            .collect();
                        let effects = if spawn_index(mob).is_some() {
                            self.mobs
                                .get(mob)
                                .is_some()
                                .then(|| self.mob_effects.entry(mob).or_default())
                        } else {
                            self.player_entity(mob)
                                .and_then(|other| self.world.get_mut::<Player>(other))
                                .map(|player| &mut player.into_inner().status_effects)
                        };
                        let Some(effects) = effects else {
                            continue;
                        };
                        for (id, duration_scale) in ids.iter().zip(scales) {
                            let application = Application {
                                hit_amount: effect_amount,
                                duration_scale,
                                ..Application::plain(number)
                            };
                            effects.add_named(rules, id, application, server_ms);
                        }
                    }
                    Effect::OwnDurations {
                        categories,
                        share,
                        seconds,
                    } => {
                        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                            player.status_effects.change_time_left(
                                rules,
                                categories,
                                (share * copies_f, seconds * copies_f),
                                None,
                                server_ms,
                            );
                        }
                    }
                    Effect::OtherDurations {
                        names,
                        share,
                        seconds,
                        owned,
                    } => {
                        let effects = if spawn_index(mob).is_some() {
                            self.mob_effects.get_mut(&mob)
                        } else {
                            self.player_entity(mob)
                                .and_then(|other| self.world.get_mut::<Player>(other))
                                .map(|player| &mut player.into_inner().status_effects)
                        };
                        if let Some(effects) = effects {
                            effects.change_time_left(
                                rules,
                                names,
                                (share * copies_f, seconds * copies_f),
                                owned.then_some(number),
                                server_ms,
                            );
                        }
                    }
                    Effect::RemoveOwn { ids, stacks } => {
                        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                            for id in ids {
                                player
                                    .status_effects
                                    .remove_stacks(lowercase_crc32(id), *stacks);
                            }
                        }
                    }
                    Effect::LifeSteal(share) => {
                        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
                            && !vitals.health.is_dead()
                        {
                            // A share of a hit of a few thousand points.
                            let healed = (f64::from(amount) * share * copies_f).round() as u32;
                            vitals.health.heal(healed);
                        }
                    }
                    Effect::ManaShare(share) => {
                        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                            let max = player.abilities.mana.max;
                            // A share of a mana max of about a hundred.
                            player.abilities.mana.add(max * (share * copies_f) as f32);
                        }
                    }
                    Effect::Stamina(points) => {
                        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                            // A few dozen stamina points.
                            player.stamina.gain((points * copies_f) as f32);
                        }
                    }
                    Effect::Cooldown { scope, seconds } => {
                        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                            let cut = |ability: u32| match scope {
                                CooldownScope::Ability(id) => ability == lowercase_crc32(id),
                                CooldownScope::ActiveWeapon => weapon_cooldowns.contains(&ability),
                                CooldownScope::AllExcept(id) => {
                                    weapon_cooldowns.contains(&ability)
                                        && ability != lowercase_crc32(id)
                                }
                            };
                            player.abilities.cut_cooldowns(
                                cut,
                                seconds * copies_f,
                                (now_ms, server_ms),
                            );
                        }
                    }
                    Effect::DamageShare(_)
                    | Effect::HealShare(_)
                    | Effect::ArmorPenetration(_)
                    | Effect::Threat(_)
                    | Effect::TakenShare(_)
                    | Effect::CritChance(_)
                    | Effect::CritDamage(_)
                    | Effect::HeadshotShare(_)
                    | Effect::BehindShare(_) => {}
                }
            }
            if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                player.passives.fired(ability, now_ms);
            }
        }
        if knockback_m > 0.0 && spawn_index(mob).is_some() {
            self.knock_back_mob(entity, mob, knockback_m);
        }
    }

    /// Runs the passives of player `entity` that `trigger`, an event of its own with no other
    /// side, fires at `now_ms`: a consumable's use (`OnUsedConsumable`), a weapon swap
    /// (`OnWeaponSwap`).
    pub(super) fn run_own_passives(
        &mut self,
        entity: Entity,
        (trigger, cause): (Trigger, EventCause),
        now_ms: u64,
    ) {
        self.run_caused_passives((entity, NO_OTHER), (&[trigger], cause), (None, 0), now_ms);
    }

    /// The use or the end of ability `ability` (CRC-32 of the lowercase id) by player `entity`
    /// at `now_ms` fires its passives of `trigger` (`AbilityTrigger` `OnPerform`,
    /// `AfterPerform`) whose `AbilityList` holds it (or that name none).
    ///
    /// Observed (own status effect maps and ability key presses of 1,220 retail ledgers,
    /// 2026-11-29): the `OnPerform` effects came soon after the press: `Status_SkillPerk_Rapier_
    /// Evade` a median 180 ms (66 times, p90 331 ms), `Status_SkillPerk_Rapier_Flurry_DmgRed`
    /// 202 ms (30), `VoidGauntlet_VoidBlade_Fortify` 220 ms, `Blunderbuss_ClawShot_Mod1`
    /// 443 ms; the `AfterPerform` effect `Status_Perk_Musket_Traps_Haste` later, a median
    /// 1,367 ms (153 times, p10 783, p90 1,517 ms). Inferred: `AfterPerform` is the end of the
    /// ability's action ([`super::abilities::AbilityEvent::Ended`]).
    pub(super) fn performed_passives(
        &mut self,
        entity: Entity,
        (trigger, ability): (Trigger, u32),
        now_ms: u64,
    ) {
        let cause = EventCause {
            performed: Some(ability),
            ..EventCause::default()
        };
        self.run_own_passives(entity, (trigger, cause), now_ms);
    }

    /// Undying (perks1): the multiple of the heal player number `healer` gives player number
    /// `target` at `now_ms` that its `OnHealed` passives add (`HealScalingValueMultiplier`:
    /// Blessed, Savior); 1 for a heal of itself, as no `OnHealed` fires for one
    /// ([`SimWorld::healed_passives`]).
    pub(super) fn passive_heal_scale(&self, healer: u64, target: u64, now_ms: u64) -> f64 {
        if healer == target {
            return 1.0;
        }
        let Some(entity) = self.player_entity(healer) else {
            return 1.0;
        };
        let content = Arc::clone(&self.content);
        let mods = HitMods::of(&self.fired_on_player(
            &content,
            (entity, target),
            (&[Trigger::Healed], EventCause::default()),
            (None, true),
            now_ms,
        ));
        (1.0 + mods.heal_share).max(0.0)
    }

    /// The heal of `healed` points that player `healer` gave player `target` at `now_ms` fires
    /// the healer's `OnHealed` passives, the target being the other side. Observed
    /// (`general-other-01`, findings 2026-10-31 ability use wire): retail sent the healer a
    /// 4298 `OnHealed` 70 to 95 ms after each tick of its Sacred Ground heal, and no 4298 of
    /// 8,991 in 14 ledgers named the player it went to; Inferred: the rows fire at the same
    /// event, for a heal of another player only.
    pub(super) fn healed_passives(
        &mut self,
        (healer, target): (u64, u64),
        healed: u32,
        now_ms: u64,
    ) {
        if healer == target || healed == 0 {
            return;
        }
        let Some(entity) = self.player_entity(healer) else {
            return;
        };
        self.run_passives((entity, target), &[Trigger::Healed], (None, healed), now_ms);
    }

    /// Runs the passives of the players whose status effects were applied since the last call
    /// (`OnStatusEffectApplied`), one event per application, with the effects held after it.
    /// Observed (heavy hold study 2026-11-29, own status effect maps of 1,220 retail ledgers):
    /// `Passive_Greatsword_Off_4` (`StatusEffectBeingApplied` `Greatsword_Stance_Offense`)
    /// added `Greatsword_Passive_NextHitCrit` a median 52 ms after the stance (3,461 times,
    /// p90 230 ms), `Passive_Greatsword_Def_4` `Greatsword_Passive_NextHitReduce` 50 ms after
    /// `Greatsword_Stance_Defense` (1,293). An effect a passive applies here fires the next
    /// call's events.
    pub(super) fn run_applied_passives(&mut self, now_ms: u64) {
        let mut query = self.world.query::<(Entity, &mut Player)>();
        let applied: Vec<(Entity, Vec<u32>)> = query
            .iter_mut(&mut self.world)
            .map(|(entity, mut player)| (entity, player.status_effects.take_applied()))
            .filter(|(_, applied)| !applied.is_empty())
            .collect();
        for (entity, effects) in applied {
            for effect in effects {
                let cause = EventCause {
                    applied: Some(effect),
                    ..EventCause::default()
                };
                self.run_own_passives(entity, (Trigger::StatusEffectApplied, cause), now_ms);
            }
        }
    }

    /// Undying (perks1): the multiple the abilities of player number `source` give the
    /// duration of effect `crc` it puts on another; 1 for a mob or a player not here.
    pub(super) fn outgoing_duration_scale(&self, source: u64, crc: u32) -> f64 {
        let Some(rule) = self.content.status_effects.get(crc) else {
            return 1.0;
        };
        if spawn_index(source).is_some() {
            return 1.0;
        }
        self.player_entity(source)
            .and_then(|entity| self.world.get::<Player>(entity))
            .map_or(1.0, |player| {
                player.status_effects.outgoing_duration_scale(rule)
            })
    }

    /// Undying (perks1): reads again the lasting mods of each player's held abilities whose
    /// read is due ([`StatusEffects::ability_mods_due`]): their duration shares
    /// ([`nw_content::attribute_bonuses::DurationMods`]) and max health share. Run before the max
    /// health.
    pub(super) fn refresh_ability_mods(&mut self) {
        let content = Arc::clone(&self.content);
        let now_ms = self.server_ms;
        let mut query = self.world.query::<&mut Player>();
        for mut player in query.iter_mut(&mut self.world) {
            if !player.status_effects.ability_mods_due(now_ms) {
                continue;
            }
            let player = &mut *player;
            let mods = {
                let scaled = held_abilities_scaled(
                    (
                        &player.masteries,
                        player.gear.as_ref(),
                        &player.attributes,
                        &player.status_effects,
                    ),
                    &content,
                );
                let bonuses = &content.attribute_bonuses;
                (
                    bonuses.durations_of_scaled(scaled.iter().copied()),
                    bonuses.stats_of_scaled(scaled.iter().copied()).max_health,
                )
            };
            player.status_effects.set_ability_mods(mods, now_ms);
        }
    }

    /// Mob `mob` goes `metres` back from player `entity`, stopped by the first wall on its way
    /// ([`crate::mobs::Mobs::knock_back`]).
    fn knock_back_mob(&mut self, entity: Entity, mob: u64, metres: f64) {
        let Some(from) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return;
        };
        // A knockback of a few metres.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a knockback of a few metres"
        )]
        let landed = self
            .mobs
            .knock_back(mob, from, metres as f32, &*self.mob_ground);
        tracing::debug!(mob, metres, ?landed, "mob knocked back");
    }
}

#[cfg(test)]
mod tests {
    use nw_content::generated::AbilityData;

    use super::*;

    const NOW: u64 = 10_000;
    const EXECUTE: &str = "Passive_Test_Execute";
    const PARENT: &str = "Passive_Test_Parent";
    const HELPER: &str = "Passive_Test_Parent_Helper";
    const KILL: &str = "Passive_Test_OnKill";

    fn row(fields: serde_json::Value) -> AbilityData {
        serde_json::from_value(fields).expect("row")
    }

    /// An execute (more damage on a target below 30 %, stackable twice, a 2 s cooldown), a
    /// parent and its helper, and a kill passive that needs the parent.
    fn book() -> PassiveAbilities {
        let rows = [
            row(serde_json::json!({
                "ability_id": EXECUTE,
                "on_hit": true,
                "base_damage": 0.1,
                "target_comparison_type": "LessThan",
                "target_health_percent": 30,
                "is_stackable_ability": true,
                "is_stackable_max": 2,
                "activation_cooldown": 2.0
            })),
            row(serde_json::json!({
                "ability_id": PARENT,
                "on_hit_taken": true,
                "stamina": 5
            })),
            row(serde_json::json!({
                "ability_id": HELPER,
                "on_hit_taken": true,
                "required_equipped_ability_id": PARENT,
                "mana": 0.05
            })),
            row(serde_json::json!({
                "ability_id": KILL,
                "on_kill": true,
                "required_ability_id": PARENT,
                "dmg_pct_to_health": 0.1
            })),
        ];
        PassiveAbilities::build(&rows, [])
    }

    fn side(number: u64, health: f64) -> SideView {
        SideView {
            number,
            health,
            stamina: Some(1.0),
            mana: Some(1.0),
            categories: Vec::new(),
        }
    }

    fn event(triggers: &[Trigger], other_health: f64) -> PassiveEvent<'_> {
        PassiveEvent {
            triggers,
            row: None,
            dealt: true,
            distance_m: 1.0,
            holder: side(1, 1.0),
            other: Some(side(2, other_health)),
            weapon_tags: &[],
            equip_load: None,
            game_mode: None,
            mutated: false,
            cause: EventCause::default(),
            activity: Vec::new(),
            grit: (false, None),
            unsheathed: true,
            scales: HashMap::new(),
        }
    }

    /// Undying (perks1): an action window holds while the action or its fragment runs, and
    /// a grit condition while that side's grit is on.
    #[test]
    fn an_action_window_and_grit_hold_by_the_event() {
        let rows = [
            row(serde_json::json!({
                "ability_id": "Gavel",
                "on_hit": true,
                "in_action": "Ability_WarHammer_MightyGavel",
                "in_sequence": "Ability_WarHammer_MightyGavel",
                "base_damage": 0.1
            })),
            row(serde_json::json!({
                "ability_id": "Grit",
                "on_hit": true,
                "has_grit_active": true,
                "base_damage": 0.1
            })),
            row(serde_json::json!({
                "ability_id": "VsGrit",
                "on_hit": true,
                "target_has_grit_active": true,
                "base_damage": 0.1
            })),
        ];
        let book = PassiveAbilities::build(&rows, []);
        let ready = PassiveReady::default();
        let held = ["Gavel", "Grit", "VsGrit"];
        let mut hit = event(&[Trigger::Hit], 1.0);
        assert!(fired_ids(&book, &held, &ready, &hit).is_empty());
        hit.activity = vec!["ability_warhammer_mightygavel".to_owned()];
        hit.grit = (true, None);
        assert_eq!(
            fired_ids(&book, &held, &ready, &hit),
            [("Gavel".to_owned(), 1), ("Grit".to_owned(), 1)],
            "an unknown other side has no grit"
        );
        hit.activity.clear();
        hit.grit = (false, Some(true));
        assert_eq!(
            fired_ids(&book, &held, &ready, &hit),
            [("VsGrit".to_owned(), 1)]
        );
    }

    fn fired_ids(
        book: &PassiveAbilities,
        held: &[&str],
        ready: &PassiveReady,
        event: &PassiveEvent<'_>,
    ) -> Vec<(String, u32)> {
        fired(
            book,
            held,
            ready,
            event,
            (&StatusEffectRules::default(), (None, None)),
            NOW,
        )
        .into_iter()
        .map(|fired| (fired.ability.id.clone(), fired.copies))
        .collect()
    }

    /// Undying (perks1): an `EquipWhenUnsheathed` row fires only with the weapon out.
    #[test]
    fn an_unsheathed_row_needs_the_weapon_out() {
        let rows = [row(serde_json::json!({
            "ability_id": "Passive_Sword_Defender_DmgOnFinal_Helper",
            "equip_when_unsheathed": true,
            "on_hit": true,
            "base_damage": 0.1
        }))];
        let book = PassiveAbilities::build(&rows, []);
        let held = ["Passive_Sword_Defender_DmgOnFinal_Helper"];
        let mut hit = event(&[Trigger::Hit], 1.0);
        assert_eq!(fired_ids(&book, &held, &PassiveReady::default(), &hit).len(), 1);
        hit.unsheathed = false;
        assert!(fired_ids(&book, &held, &PassiveReady::default(), &hit).is_empty());
    }

    /// Undying (perks1): a perk's ability counts its numbers times its gear score potency.
    #[test]
    fn a_scaled_ability_weighs_its_copies_times_its_scale() {
        let book = book();
        let mut hit = event(&[Trigger::Hit], 0.2);
        hit.scales.insert(EXECUTE.to_lowercase(), 1.5);
        let fired = fired(
            &book,
            &[EXECUTE, EXECUTE],
            &PassiveReady::default(),
            &hit,
            (&StatusEffectRules::default(), (None, None)),
            NOW,
        );
        assert!((fired[0].weight() - 3.0).abs() < 1e-9);
        assert!((HitMods::of(&fired).damage_share - 0.3).abs() < 1e-9);
    }

    #[test]
    fn a_hit_fires_the_held_ability_whose_condition_holds_with_its_copies_capped() {
        let book = book();
        let ready = PassiveReady::default();
        let held = [EXECUTE, EXECUTE, EXECUTE];
        assert!(
            fired_ids(&book, &held, &ready, &event(&[Trigger::Hit], 0.5)).is_empty(),
            "a target above 30 %"
        );
        assert_eq!(
            fired_ids(&book, &held, &ready, &event(&[Trigger::Hit], 0.2)),
            [(EXECUTE.to_owned(), 2)],
            "three copies, at most two count"
        );
        assert!(
            fired_ids(&book, &[], &ready, &event(&[Trigger::Hit], 0.2)).is_empty(),
            "not held"
        );
        assert!(
            fired_ids(&book, &held, &ready, &event(&[Trigger::HitTaken], 0.2)).is_empty(),
            "another trigger"
        );
    }

    #[test]
    fn a_fired_ability_waits_its_activation_cooldown() {
        let book = book();
        let mut ready = PassiveReady::default();
        let execute = book.get(EXECUTE).expect("execute");
        ready.fired(execute, NOW - 1);
        assert!(
            fired_ids(&book, &[EXECUTE], &ready, &event(&[Trigger::Hit], 0.2)).is_empty(),
            "inside its 2 s"
        );
        ready.fired(execute, NOW - 2_000);
        assert_eq!(
            fired_ids(&book, &[EXECUTE], &ready, &event(&[Trigger::Hit], 0.2)).len(),
            1,
            "after it"
        );
    }

    #[test]
    fn a_helper_comes_with_its_ability_and_a_required_ability_must_be_held() {
        let book = book();
        let ready = PassiveReady::default();
        assert_eq!(
            fired_ids(&book, &[PARENT], &ready, &event(&[Trigger::HitTaken], 1.0)),
            [(PARENT.to_owned(), 1), (HELPER.to_owned(), 1)]
        );
        assert!(
            fired_ids(&book, &[KILL], &ready, &event(&[Trigger::Kill], 0.0)).is_empty(),
            "the kill passive needs its parent"
        );
        assert_eq!(
            fired_ids(
                &book,
                &[KILL, PARENT],
                &ready,
                &event(&[Trigger::Kill], 0.0)
            ),
            [(KILL.to_owned(), 1)]
        );
    }

    #[test]
    fn the_hit_changes_add_up_by_copies() {
        let book = book();
        let execute = book.get(EXECUTE).expect("execute");
        let mods = HitMods::of(&[Fired {
            ability: execute,
            copies: 2,
            scale: 1.0,
        }]);
        assert!((mods.damage_share - 0.2).abs() < 1e-9);
        assert!((mods.dealt_share_for(HitAim::default()) - 0.2).abs() < 1e-9);
        let pierce = HitMods {
            armor_penetration: 0.3,
            ..HitMods::default()
        };
        assert!((pierce.armor_scale_with(pierce) - 0.4).abs() < 1e-9, "Undying (perks1)");
        assert!((pierce.armor_scale_with(HitMods::default()) - 0.7).abs() < 1e-9);
        let threat = HitMods {
            threat_share: 1.5,
            ..HitMods::default()
        };
        assert!((threat.threat_scale_with(HitMods::default()) - 2.5).abs() < 1e-9);
        let calm = HitMods {
            threat_share: -0.7,
            ..HitMods::default()
        };
        assert!((calm.threat_scale_with(calm) - MIN_THREAT_SCALE).abs() < 1e-9, "max 99%");
        let aimed = HitMods {
            headshot_share: 0.1,
            behind_share: 0.3,
            ..mods
        };
        assert!(
            (aimed.dealt_share_for(HitAim::default()) - 0.2).abs() < 1e-9,
            "a plain hit"
        );
        let head = HitAim {
            headshot: true,
            behind: false,
        };
        assert!((aimed.dealt_share_for(head) - 0.3).abs() < 1e-9);
        assert_eq!(
            head.triggers().collect::<Vec<_>>(),
            [Trigger::HeadShot],
            "its own trigger"
        );
        assert!((mods.taken_scale() - 1.0).abs() < 1e-9);
    }

    #[test]
    fn a_condition_on_a_mob_of_another_sim_does_not_hold() {
        let book = book();
        let mut remote = event(&[Trigger::Hit], 0.2);
        remote.other = None;
        assert!(fired_ids(&book, &[EXECUTE], &PassiveReady::default(), &remote).is_empty());
    }

    /// Undying: a sim border carries the passives' waits.
    /// Undying (perks1): an applied DoT takes its override row's share of the weapon damage,
    /// else the event hit row's, else the plain weapon damage.
    #[test]
    fn an_applied_effect_takes_its_hit_from_the_override_row_else_the_event() {
        use nw_content::passive_abilities::HitTraits;
        let rows = [
            row(serde_json::json!({
                "ability_id": "Override",
                "on_hit": true,
                "status_effect_damage_table_row_override": "Common_DamageOverTime_Override",
                "other_apply_status_effect": "Bleed"
            })),
            row(serde_json::json!({
                "ability_id": "Plain",
                "on_hit": true,
                "other_apply_status_effect": "Bleed"
            })),
        ];
        let hit = |coefficient| HitTraits {
            coefficient: Some(coefficient),
            ..HitTraits::default()
        };
        let book = PassiveAbilities::build(
            &rows,
            [("DamageTable", "Common_DamageOverTime_Override", hit(0.5))],
        );
        let ability = |id| book.get(id).expect("ability");
        assert!((effect_hit_amount(&book, ability("Override"), 200.0, Some(1.5)) - 100.0).abs() < 1e-9);
        assert!((effect_hit_amount(&book, ability("Plain"), 200.0, Some(1.5)) - 300.0).abs() < 1e-9);
        assert!((effect_hit_amount(&book, ability("Plain"), 200.0, None) - 200.0).abs() < 1e-9);
    }

    /// Undying (perks1): `PassiveRapier02` cuts cooldowns on the first five hits of an attack
    /// only; a hit after the attack's window counts from one again.
    #[test]
    fn tracked_hits_fire_up_to_their_count_per_attack() {
        let rows = [row(serde_json::json!({
            "ability_id": "PassiveRapier02",
            "on_hit": true,
            "track_hit_count": true,
            "number_of_tracked_hits": 2,
            "number_of_hits_comparison_type": "LessthanOrEqual&#160;",
            "stamina": 5
        }))];
        let book = PassiveAbilities::build(&rows, []);
        let ability = book.get("PassiveRapier02").expect("ability");
        assert!(ability.unread_conditions.is_empty());
        let mut ready = PassiveReady::default();
        let hit = event(&[Trigger::Hit], 1.0);
        let fires_at = |ready: &PassiveReady, now: u64| {
            !fired(
                &book,
                &["PassiveRapier02"],
                ready,
                &hit,
                (&StatusEffectRules::default(), (None, None)),
                now,
            )
            .is_empty()
        };
        assert!(fires_at(&ready, NOW));
        ready.fired(ability, NOW);
        assert!(fires_at(&ready, NOW + 10), "the second hit");
        ready.fired(ability, NOW + 10);
        assert!(!fires_at(&ready, NOW + 20), "the third hit of the attack");
        assert!(fires_at(&ready, NOW + TRACKED_ATTACK_MS), "a new attack");
    }

    #[test]
    fn a_crossing_keeps_the_passive_waits() {
        let mut old = PassiveReady::default();
        old.ready_ms.insert("a".to_owned(), 9_000);
        old.ready_ms.insert("b".to_owned(), 12_000);
        assert_eq!(PassiveReady::continued(&old.carried()), old);
    }
}
