// SPDX-License-Identifier: AGPL-3.0-or-later
//! Weapon abilities (abilities design note and ability-use-wire note, 2026-10-31): the server runs
//! the ability list of the weapon in the hand as the client does. A press of ability key 1, 2 or 3
//! (input 402, 115, 139) names the ability mapped to that key; the list's actions start while
//! their activation holds and stop when their deactivation holds, tested against the player
//! ([`CageWorld`]). The action that tests the pressed ability starts a chain; its follow-ups (the
//! actions that test what the chain runs) belong to the same chain, and each action starts at
//! most once per chain. A running action starts its cooldowns and applies its status effects
//! when it starts, and casts each of its spells once, when the cast's branch conditions hold;
//! a cast spends its spell's mana (retail: the cost is the `SpellData` `ManaCost`).
//!
//! Observed (general-other-01): the cooldown change (2932 `cdmapN`, N the pressed key) and the
//! mana spend go out in one bundle; mana comes back at 3.259 per second in steps every 50 ms,
//! with no pause after a spend. Inferred: the cooldown starts when its action starts (retail
//! sends it at the cast, 160 to 935 ms after the press).

use std::collections::HashMap;
use std::sync::Arc;

use bevy_ecs::entity::Entity;
use nw_bus::{ConnectionRef, PlayerAbilityCooldown};
use nw_content::attribute_bonuses::AbilityStats;
use nw_content::character_points::FOCUS;
use nw_content::combat::CombatData;
use nw_content::passive_abilities::Trigger;
use nw_content::player_abilities::{
    AbilityList, FragmentRow, FragmentTransition, ListAction, SpellProjectile, SpellRow,
    TransitionTo,
};
use nw_content::player_attacks::{AttackHit, BasicAttack, stance_tags};
use nw_content::status_effects::StatusEffectRules;
use nw_formats::mannequin::{
    CageWorld, CastKind, Condition, GroupClear, ManaCompare, MoveClear, TagCase, TagChange,
    TagGroup,
};
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::paperdoll::slot;
use nw_messages::player_components::{CHARGE_COMPONENT, CHARGE_TYPE_INDEX};
use nw_messages::{AbilityCooldown, BundleMember, InputRecord, LookDir, MemberState};
use nw_sim_core::{Ground, Position, weapon_damage_scale};

use super::ability_instances::AbilityInstances;
use super::gear::Gear;
use super::hit_shape::PLAYER_CAPSULE;
use super::points::Attributes;
use super::progression::Masteries;
use super::attack::{Aim, Vitals};
use super::projectile::{AimLine, Shot, ShotEnd, ShotHit, first_on_line, flight_ms, meets_head};
use super::spell_areas::SpellArea;
use super::status_effects::{Application, StatusEffects};
use super::turrets::{GROUND_STEP_M, ground_along, point_on};
use super::{Player, SimWorld};
use crate::combat::{AttackOutcome, AttackRefusal};
use crate::mobs::Capsule;
use crate::player_content::PlayerContent;

/// Mana back per second at Focus 250 (Observed, general-other-01 and target-lock-test).
const RETAIL_MANA_REGEN_PER_S: f32 = 3.259;
/// The `ManaRate` share that Focus 250 holds: `Foc_Bonus_100_1` (0.2).
const RETAIL_MANA_RATE_SHARE: f32 = 0.2;
/// Mana back per second without a `ManaRate` share: the retail rate less its share (Inferred:
/// `ManaBaseRegenRate` is 2, the rule that gives the rest is Unknown).
pub(super) const MANA_REGEN_PER_S: f32 = RETAIL_MANA_REGEN_PER_S / (1.0 + RETAIL_MANA_RATE_SHARE);
/// `VitalsBaseData` row `Player`: `ManaBaseMax`.
pub(super) const MANA_MAX: f32 = 100.0;
/// Retail sends the mana every 50 ms while it changes (Observed).
const MANA_STEP_MS: u64 = 50;
/// One client frame, the unit of an `IfActiveAbilityMoveName BackTicks` count (input note: 34 ms
/// median; Inferred): `BackTicks="20"` names the press for 680 ms, a test without the count only
/// in the tick of the press.
const CLIENT_FRAME_MS: u64 = 34;
/// Milliseconds per second.
const MS_PER_S: f32 = 1_000.0;
/// Microseconds per millisecond.
const US_PER_MS: u64 = 1_000;
/// The end and the start of a cooldown that does not run, in a whole cooldown map (Observed:
/// every entry of retail's login maps is `(1, 1)`).
const NO_COOLDOWN_US: u64 = 1;
/// Tests the server takes as passing for a standing player with a weapon in the hand, by element
/// name (Inferred: the client's character fits its controller, the weapon its requirements and
/// its slot (the abilities run only while a weapon is in the hand), and the client checks its own
/// aim point, which it does not send).
const PASSING_TESTS: [&str; 3] = [
    "IfCanResizeCharacterController",
    "IfHasWeaponPrerequisites",
    "IfItemInSlotEquippable",
];
/// The test that the aim's raycast placed the spell. An aimed ability's cast action starts on it
/// (the life staff's `Ability_Life_Staff_HealingWave_Loop` after the click of
/// `Ability_Life_Staff_HealingWave`; retail `general-other-01`: the click at 79.458 s, the spell
/// at 79.792 s, the 0.333 s of the cast fragment's `CAGE-CastSpell` clip). It holds once the
/// chain cast a spell.
const SPELL_PLACED_TEST: &str = "ActionConditionSpellSpawnLocationState";
/// Undying (skillb): the test that picks the upper-body form of Net Shot and Social Distancing
/// (`IfAnalogInput`). Observed (1,217 ledgers, the move keys of the press record): Net Shot's
/// full-body `8/4466` in 0 of 258 presses with the forward key and 4 of 37 with a side key alone,
/// against 100 of 151 with the back key and 76 of 96 with none; Social Distancing's `8/2235` in 3
/// of 134 forward, 0 of 5 side, 51 of 58 back (with or without a side key), 26 of 31 none.
/// Inferred: it holds while the forward key, or a side key without the back key, is down.
const ANALOG_INPUT_TEST: &str = "IfAnalogInput";
/// Undying (skillb): the marker whose end starts an action's cooldowns. Observed (12,000
/// cooldowns of 1,217 retail ledgers, the 2932 change after the ability's start state): at the
/// median it comes at the end of the action fragment's `Ability_Startup` (Sword Bash 300 ms,
/// Reap 267, Mighty Gavel 567, Shockwave 767, Fireball 333, Ice Spikes 167, Traps 267), and at
/// once for an action without it (Riposte, Final Stand).
const STARTUP_MARKER: &str = "Ability_Startup";
/// The CAGE inputs of the move keys (the input record's bits of [`InputRecord::move_keys`]).
const MOVE_FORWARD_INPUT: &str = "moveforward";
const MOVE_BACK_INPUT: &str = "move_backward";
const MOVE_SIDE_INPUTS: [&str; 2] = ["moveleft", "move_right"];
/// Undying (skillc): the test that a hit of any power level that is not `NoReaction` landed on
/// the player (`IfDamagedByPowerLevel`; Riposte's loop goes on to its counter
/// `Ability_Rapier_Riposte_Out` on it). The value it compares is not parsed: it holds for any.
const DAMAGED_TEST: &str = "IfDamagedByPowerLevel";
/// How long a landed hit holds [`DAMAGED_TEST`]: its tick and the next.
const DAMAGED_HOLD_MS: u64 = 66;
/// The test that the entity a cast spawned (the ice pylon) told its owner it is there. It holds
/// once a cast clip of the chain cast its spell (Observed: Ice Pylon's cooldown 649 ms after
/// the press, p50 of 5 retail casts; its clip casts at 600 ms).
const OWNERSHIP_TEST: &str = "IfOwnershipMessageReceived";

/// The client settings that `IfStackConfigVar` tests and that are on: each one's client default
/// is on (the creation site of `NewWorld.exe` build 25810808 passes 1) and the retail remote
/// configuration of 2026-09-18 does not set it. Weapons need no ammo
/// (`javelin.enable-ammoless-weapons`). A setting not listed is off.
const CLIENT_SETTINGS_ON: [&str; 4] = [
    "javelin.enable-ammoless-weapons",
    "javelin.enable-inventory-while-running",
    "javelin.enable-running-on-roads",
    "javelin.musical-performances.enabled",
];
/// The slot alias of the weapon in the hand.
const ACTIVE_MAIN_HAND: &str = "ACTIVE_MAIN_HAND_WEAPON";
/// The slot alias of the off-hand item worn with it (Observed: 19 `IfItemInSlot` tests of the
/// player ability lists name it).
const ACTIVE_OFF_HAND: &str = "ACTIVE_OFF_HAND_WEAPON";
/// The slot aliases of the main-hand options, with their paperdoll slots.
const MAIN_HAND_OPTIONS: [(&str, u32); 3] = [
    ("MAIN_HAND_OPTION_1", slot::MAIN_HAND_OPTION_1),
    ("MAIN_HAND_OPTION_2", slot::MAIN_HAND_OPTION_2),
    ("MAIN_HAND_OPTION_3", slot::MAIN_HAND_OPTION_3),
];

/// Status effects an ability puts on a player are of this potency (the data's own).
const OWN_EFFECT_POTENCY: f64 = 1.0;
/// The multiple of a heal that its healer does not scale.
const PLAIN_HEAL_SCALING: f64 = 1.0;
/// `TargetTypes` that take enemies, and those that take friends.
pub(super) const ENEMY_TARGETS: [&str; 2] = ["Enemy", "All"];
pub(super) const FRIEND_TARGETS: [&str; 4] = ["Friend", SELF_TARGET, "Group", "All"];
/// The `TargetTypes` of a spell on its caster only.
pub(super) const SELF_TARGET: &str = "Self";

/// What the action list reads from the player besides the run.
pub(super) trait Holder {
    /// Its Mannequin tags (the weapon stance's).
    fn tags(&self) -> Vec<&str>;
    /// It has status effect `effect`.
    fn has_effect(&self, effect: &str) -> bool;
    /// An item is in slot `slot` (`ACTIVE_MAIN_HAND_WEAPON`, ...).
    fn item_in_slot(&self, slot: &str) -> bool;
    /// The Mannequin tags of the item in slot `slot`: those of its weapon stance. By default
    /// the weapon in the hand has the holder's tags and no other slot has any.
    fn tags_in_slot(&self, slot: &str) -> Vec<&str> {
        if slot == ACTIVE_MAIN_HAND {
            self.tags()
        } else {
            Vec::new()
        }
    }
    /// Its passive ability or upgrade `ability` is on.
    fn ability_active(&self, ability: &str) -> bool;
    /// An item it holds in a hand (the weapon in the hand or its off-hand shield) has one of the
    /// item classes `classes` (`ActionConditionHasRequiredEquipment`). By default none does.
    fn required_equipment(&self, _classes: &[String]) -> bool {
        false
    }
    /// What its abilities that are on add to its mana and cooldowns.
    fn stats(&self) -> AbilityStats;
}

/// A press of an ability key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Press {
    /// The key: 0, 1 or 2.
    key: usize,
    /// The client frame of its input record.
    frame: u16,
    /// CRC-32 of the lowercase id of the ability mapped to it.
    ability: u32,
    /// The time of the first tick that read it; `None` until that tick. A press comes with its
    /// input message, between two ticks, and is of the frame of the tick that reads it first.
    read_ms: Option<u64>,
    /// It started a chain: it still names its ability to the chain's tests within the frames
    /// each test counts back (`BackTicks`), but starts no other chain.
    used: bool,
    /// An action cleared it (`ClearActiveAbilityMoveInput`, [`MoveClear`]): it names its ability
    /// to no test any more.
    cleared: bool,
}

/// An action that runs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Running {
    /// It took its heart rune charge ([`ListAction::charge_take`]).
    charge_taken: bool,
    /// Its list ([`list_key`]): a weapon has up to three lists (the spear's own and the shared
    /// `Ranged+Magic+Spear+Hatchet` one), each with its own action indices.
    list: usize,
    /// Its index in the list.
    action: usize,
    /// The fragment a transition clip switched it to ([`TransitionTo::Fragment`]); `None` while
    /// it plays its action's own.
    fragment: Option<String>,
    /// When the fragment it plays started.
    started_ms: u64,
    /// Each of its tag activities: off, or on with the case it started with (`None`: no case).
    tag_activities: Vec<Option<Option<TagCase>>>,
    /// The transitions of its fragment, by index, whose input and condition held while their
    /// buffered clip played ([`FragmentTransition::buffer_start_ms`]), each with the ability
    /// press of then: each is taken once its instant clip starts, for that press.
    buffered: Vec<(usize, Option<Press>)>,
    /// The clip casts of its fragment, by index, whose clip started ([`FragmentRow::casts`]):
    /// each is tested once, as its clip starts.
    clip_casts: Vec<usize>,
}

/// A running cooldown.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cooldown {
    /// CRC-32 of the lowercase ability id.
    ability: u32,
    /// When it ends.
    end_ms: u64,
    /// The key (0, 1 or 2) of the press that started it.
    key: usize,
    /// When it started on the client's clock (µs since 2000-01-01).
    start_us: u64,
    /// When it ends on the client's clock (µs since 2000-01-01).
    end_us: u64,
}

impl Running {
    /// The entry of the fragment it plays now, of its list `list`, for the tag state `tags`
    /// ([`AbilityList::fragment_for`]). The entry follows the tag state while the fragment plays
    /// (Inferred: Mannequin picks the entry when the fragment starts, after the tags its action
    /// sets as it starts, which the server sets in the same tick; the bow's ability shots pick
    /// theirs by the `PenetratingAim`, `HeavyAim` and `SmokeAim` tags of their ready actions).
    fn fragment_in<'a>(&'a self, list: &'a AbilityList, tags: &[&str]) -> Option<&'a FragmentRow> {
        let name = self
            .fragment
            .as_deref()
            .or_else(|| Some(list.actions.get(self.action)?.fragment.as_str()))?;
        list.fragment_for(name, tags)
    }
}

/// What a transition clip of a running action does.
enum Step<'a> {
    /// The action stops and this action of this list starts, for the press a buffered clip kept
    /// (`None`: the newest press).
    Action(&'a AbilityList, usize, Option<Press>),
    /// The action goes on with this fragment.
    Fragment(&'a str),
}

/// What a tick of the run asks the world to do.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum AbilityEvent {
    /// Cast `spell` (aimed as `kind`) for action `action`.
    Cast {
        /// The action.
        action: String,
        /// The spell.
        spell: Box<SpellRow>,
        /// How it aims.
        kind: CastKind,
    },
    /// Apply the status effects `effects` to the player.
    Effects(Vec<String>),
    /// The ability whose lowercase id has CRC-32 `ability` started for the key press of client
    /// frame `frame`: its animation starts (`SlayerTrack::ability_started`).
    Started {
        /// CRC-32 of the lowercase ability id.
        ability: u32,
        /// The press's client frame.
        frame: u16,
        /// Undying (skillb): the action that started it (its animation form).
        action: String,
    },
    /// The action that plays ability `ability` cast its first spell, or the aim that plays it
    /// moved on to its shot ([`AbilityRun::tick_list`]): the ability fires.
    Casting {
        /// CRC-32 of the lowercase ability id.
        ability: u32,
    },
    /// The action that plays the newest pressed ability started a fragment with a hit (its
    /// `CAGE-Damage` clips, or the shot of an action that casts no spell): the hit sweeps or
    /// fires as a basic attack's (`SimWorld::start_ability_strike`). Observed in the data: the
    /// abilities' damage rows (`1h_Flail_Ability_Trip`, `1H_Sword_Attack_Spin`, ...) are named
    /// only by these clips, and no spell of the action deals them.
    Strike(Box<BasicAttack>),
    /// The action that played ability `ability` stopped, and no transition handed it on.
    Ended {
        /// CRC-32 of the lowercase ability id.
        ability: u32,
    },
}

/// The running action that plays the ability of the newest chain started by a press: the
/// chain's start action, or the action a transition moved it on to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AbilityOwner {
    /// Its list ([`list_key`]).
    list: usize,
    /// Its index in the list.
    action: usize,
    /// CRC-32 of the lowercase ability id.
    ability: u32,
    /// It cast a spell.
    cast: bool,
}

/// The most heart rune charge, in points: a point is a percent of the client's `chrgPcnt` (the
/// rune list tests `IfChargeAmount Equal 100`, a full charge).
const MAX_CHARGE: f32 = 100.0;

/// A player's heart rune charge (`MB::ChargeComponentReplicatedState`, own component 48): the
/// damage rows' `AttackRuneCharge` and `HitRuneCharge` points fill it (Observed: player attack
/// rows hold 0.3 to 2 points a hit, mob rows 0.1625 for the player they hit, and retail's own
/// `chrgPcnt` rose 1 to 4 a step in a fight), and a rune action's `ConsumeCharge` takes it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct RuneCharge {
    points: f32,
    /// The whole percent the client has; `None` before the first send.
    sent: Option<u8>,
}

impl RuneCharge {
    /// The charge now, points.
    pub(super) const fn points(&self) -> f32 {
        self.points
    }

    /// Adds `points` (a hit's rune charge), up to the most.
    pub(super) fn gain(&mut self, points: f32) {
        if points > 0.0 {
            self.points = (self.points + points).min(MAX_CHARGE);
        }
    }

    /// Takes `amount` points (a rune's `ConsumeCharge`), down to 0.
    fn take(&mut self, amount: u32) {
        // A charge of some tens of points.
        #[allow(clippy::cast_precision_loss, reason = "charge points up to 100")]
        let amount = amount as f32;
        self.points = (self.points - amount).max(0.0);
    }

    /// The whole percent to send when it changed since the last send.
    pub(super) fn take_change(&mut self) -> Option<u8> {
        // The charge is clamped to 0 ..= 100.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a percent from 0 to 100"
        )]
        let percent = self.points.floor() as u8;
        (self.sent != Some(percent)).then(|| {
            self.sent = Some(percent);
            percent
        })
    }
}

/// The ability lists on for a player with `gear` and weapon item `item` in hand: the weapon's,
/// and the heart rune's while a rune is in its slot.
fn lists_on<'a>(data: &'a CombatData, gear: Option<&Gear>, item: &str) -> Vec<&'a AbilityList> {
    let mut lists = data.ability_lists_of_item(item);
    if gear.is_some_and(|gear| gear.worn_item(slot::HEART_GEM).is_some()) {
        lists.extend(data.rune_lists());
    }
    lists
}

/// The own charge state of `percent` (`chrgPcnt`; the own card's is `01 01 00`).
pub(super) fn charge_member(percent: u8) -> BundleMember {
    BundleMember {
        component: CHARGE_COMPONENT,
        state: MemberState::Recorded {
            class: CHARGE_TYPE_INDEX,
            body: vec![CHARGE_SLOT, CHARGE_CHILD, percent],
        },
    }
}

/// The slot byte of a charge state: slot 0.
const CHARGE_SLOT: u8 = 0x01;
/// The child mask of a charge state: child 0, `chrgPcnt`.
const CHARGE_CHILD: u8 = 0x01;

/// A player's mana.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Mana {
    /// Now.
    pub current: f32,
    /// Its max.
    pub max: f32,
    /// The value the client has; `None` before the first send.
    sent: Option<f32>,
    /// The time of its last regen step.
    regen_ms: Option<u64>,
    /// Mana back per second.
    regen_per_s: f32,
}

impl Default for Mana {
    fn default() -> Self {
        Self {
            current: MANA_MAX,
            max: MANA_MAX,
            sent: None,
            regen_ms: None,
            regen_per_s: MANA_REGEN_PER_S,
        }
    }
}

impl Mana {
    /// Sets the max and the regen to the shares of `stats` (`MaxMana`, `ManaRate`) of the base;
    /// the mana above a lower max is gone.
    fn set_stats(&mut self, stats: AbilityStats) {
        // Shares of a few tenths.
        #[allow(clippy::cast_possible_truncation)]
        let (max_share, rate_share) = (stats.max_mana as f32, stats.mana_rate as f32);
        self.max = MANA_MAX * (1.0 + max_share);
        self.regen_per_s = MANA_REGEN_PER_S * (1.0 + rate_share);
        self.current = self.current.min(self.max);
    }

    /// Gives back mana for the steps of [`MANA_STEP_MS`] since the last one, up to the max.
    fn regen(&mut self, now_ms: u64) {
        let from = *self.regen_ms.get_or_insert(now_ms);
        let steps = now_ms.saturating_sub(from) / MANA_STEP_MS;
        if steps == 0 {
            return;
        }
        self.regen_ms = Some(from + steps * MANA_STEP_MS);
        // A count of 50 ms steps is small.
        #[allow(clippy::cast_precision_loss)]
        let back = self.regen_per_s * (steps * MANA_STEP_MS) as f32 / MS_PER_S;
        self.current = (self.current + back).min(self.max);
    }

    /// Keeps the mana as it is at `now_ms`: the steps up to now give nothing (a dead player).
    pub(super) const fn hold(&mut self, now_ms: u64) {
        self.regen_ms = Some(now_ms);
    }

    /// Full mana (a respawn).
    pub(super) const fn refill(&mut self) {
        self.current = self.max;
    }

    /// Sets the mana a saved player had, from 0 to the max (a login).
    pub(super) fn restore(&mut self, current: f32) {
        self.current = current.clamp(0.0, self.max);
    }

    /// Undying: the mana a sim border crossing carried, with its max, its regen and what the
    /// client has; its regen goes on from `now_ms` (a part of one step is lost at most).
    pub(super) fn continue_from(&mut self, carried: &nw_bus::CarriedMana, now_ms: u64) {
        self.max = carried.max;
        self.current = carried.current.clamp(0.0, carried.max);
        self.sent = carried.sent;
        self.regen_per_s = carried.regen_per_s;
        self.regen_ms = Some(now_ms);
    }

    /// Gives `amount` of mana (below 0: takes it), from 0 to the max.
    pub(super) fn add(&mut self, amount: f32) {
        self.current = (self.current + amount).clamp(0.0, self.max);
    }

    /// The mana to send when it changed since the last send.
    pub fn take_change(&mut self) -> Option<f32> {
        (self.sent != Some(self.current)).then(|| {
            self.sent = Some(self.current);
            self.current
        })
    }
}

/// The stance tags of weapon item `item` (`1H_Melee,Sword`); `None` for an item of no stance.
pub(super) fn weapon_tags(data: &CombatData, item: &str) -> Option<Vec<String>> {
    data.weapon_of_item(item)
        .and_then(|weapon| data.stance(weapon.stance))
        .map(|stance| stance_tags(&stance.tags))
}

/// The abilities player `player` holds now: the points it spent in its weapon masteries (each an
/// `AbilityID`), the `EquipAbility` of its worn perks and the threshold abilities of its
/// attributes (food adds its points).
/// The parts are the player's fields, so a caller may hold others of them.
pub(super) fn held_abilities<'a>(
    (masteries, gear, attributes, effects): (
        &'a Masteries,
        Option<&'a Gear>,
        &Attributes,
        &StatusEffects,
    ),
    content: &'a PlayerContent,
) -> Vec<&'a str> {
    held_abilities_scaled((masteries, gear, attributes, effects), content)
        .into_iter()
        .map(|(ability, _)| ability)
        .collect()
}

/// Undying (perks1): [`held_abilities`], each with the multiple of its numbers: a perk's
/// ability its perk's gear score potency
/// ([`nw_content::perk_effects::PerkEffects::ability_potency`]), any other 1.
pub(super) fn held_abilities_scaled<'a>(
    (masteries, gear, attributes, effects): (
        &'a Masteries,
        Option<&'a Gear>,
        &Attributes,
        &StatusEffects,
    ),
    content: &'a PlayerContent,
) -> Vec<(&'a str, f64)> {
    let rules = &content.status_effects;
    let perks = &content.perk_effects;
    let mut abilities: Vec<(&str, f64)> = masteries.spent_points().map(|id| (id, 1.0)).collect();
    // Undying (perks1): each ability of a perk's list, a class entry only on its class.
    abilities.extend(gear.into_iter().flat_map(|gear| {
        gear.worn_perk_items()
            .into_iter()
            .flat_map(|(perk, gear_score, item)| {
                let potency = perks.ability_potency(perk, gear_score);
                perks.abilities_on(perk, item).map(move |id| (id, potency))
            })
    }));
    // Undying (perks1): the perks of the worn equipment sets.
    if let Some(gear) = gear {
        let worn = gear.worn_items();
        abilities.extend(
            perks
                .set_perks(worn.iter().map(|(_, item)| item.as_str()))
                .into_iter()
                .flat_map(|perk| perks.abilities_on(perk, ""))
                .map(|id| (id, 1.0)),
        );
    }
    // An attribute id is its place in `ATTRIBUTE_NAMES`.
    abilities.extend(
        content
            .attribute_bonuses
            .abilities(|attribute| {
                attributes
                    .value(&content.progression.points, attribute)
                    .saturating_add(effects.attribute_bonus(rules, attribute as usize))
            })
            .into_iter()
            .map(|id| (id, 1.0)),
    );
    abilities
}

impl AbilityRun {
    /// Undying (perks1): the names of the running actions of `lists` and of the fragments they
    /// play, lowercase (the passive rows' `InAction`, `InSequence`).
    pub(super) fn activity(&self, lists: &[&AbilityList]) -> Vec<String> {
        self.running
            .iter()
            .filter_map(|running| {
                let list = lists.iter().find(|list| list_key(list) == running.list)?;
                let action = list.actions.get(running.action)?;
                let fragment = running.fragment.as_deref().unwrap_or(&action.fragment);
                Some([action.name.to_lowercase(), fragment.to_lowercase()])
            })
            .flatten()
            .filter(|name| !name.is_empty())
            .collect()
    }
}

/// The ability state of one player.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct AbilityRun {
    /// The newest input frame read.
    last_frame: Option<u16>,
    /// The newest ability key press.
    press: Option<Press>,
    /// The CAGE names of the inputs on in any new frame of the input messages read since the
    /// tick before the last ([`AbilityRun::press`]).
    inputs_on: Vec<String>,
    /// A tick read [`AbilityRun::inputs_on`]: the next message's inputs take their place.
    inputs_ticked: bool,
    /// The running actions.
    running: Vec<Running>,
    /// The Mannequin tags its actions set and did not unset.
    tags_on: Vec<String>,
    /// The chain each action started in last, by list ([`list_key`]) and action index.
    started_in: HashMap<(usize, usize), u64>,
    /// The current chain.
    chain: u64,
    /// The spells the current chain cast. A chain casts each spell once: its list may cast one
    /// spell in two aim forms and in two actions (Sacred Ground: `CastSpellTargeting` while the
    /// staff readies, `CastSpellRaycast` once it is ready, and its loop action), and retail
    /// spends the mana and spawns the spell once per press (ability-use-wire note).
    chain_cast: Vec<String>,
    /// A raycast cast of the current chain placed its spell ([`SPELL_PLACED_TEST`]).
    chain_placed: bool,
    /// A cast clip of the current chain spawned its spell ([`OWNERSHIP_TEST`]).
    chain_owned: bool,
    /// The cooldowns the current chain started.
    chain_cooldowns: Vec<u32>,
    /// The running cooldowns.
    cooldowns: Vec<Cooldown>,
    /// The cooldowns started since the last send, with the key of their press.
    cooldown_changes: Vec<(usize, AbilityCooldown)>,
    /// Undying (skillb): the cooldowns whose start the client gets later, at the end of their
    /// action's startup ([`STARTUP_MARKER`]): when (sim ms) and which ability.
    cooldowns_due: Vec<(u64, u32)>,
    /// The action that plays the newest pressed ability.
    owner: Option<AbilityOwner>,
    /// The abilities whose action stopped since the last tick's events.
    ended: Vec<u32>,
    /// After the last tick: a running action's fragment shows the ability's aim view
    /// ([`AbilityRun::aims`]).
    aiming: bool,
    /// The mana.
    pub mana: Mana,
    /// The heart rune charge.
    pub charge: RuneCharge,
    /// The placed ability instances that are in the world ([`AbilityInstances`]).
    pub instances: AbilityInstances,
    /// Undying (skillc): when the last hit that is not `NoReaction` landed ([`DAMAGED_TEST`]).
    damaged_ms: Option<u64>,
}

/// The tests of a list, for the run of one player and the action `current` that tests. The lists
/// of the weapon run as one: a test of a fragment, a marker or an action sees the actions of
/// every list (the bow's ability list aims with the archery list's `Bow_Aim_UpperBody`).
struct RunWorld<'a> {
    run: &'a AbilityRun,
    lists: &'a [&'a AbilityList],
    list: &'a AbilityList,
    holder: &'a dyn Holder,
    tags: Vec<&'a str>,
    current: Option<usize>,
    now_ms: u64,
}

impl RunWorld<'_> {
    /// The running actions of every list, with their list and action.
    fn all_running(&self) -> impl Iterator<Item = (&Running, &AbilityList, &ListAction)> {
        self.run.running.iter().filter_map(|running| {
            let list = self
                .lists
                .iter()
                .find(|list| list_key(list) == running.list)?;
            Some((running, *list, list.actions.get(running.action)?))
        })
    }

    /// The running actions that play fragment `fragment` now (any case; `None`: the testing
    /// action), each with its fragment's row (`None` for an action whose fragment the table
    /// does not hold) and how long it plays it.
    fn playing(&self, fragment: Option<&str>) -> Vec<(Option<&FragmentRow>, u64)> {
        let elapsed = |running: &Running| self.now_ms.saturating_sub(running.started_ms);
        match fragment {
            None => self
                .run
                .running_in(self.list)
                .filter(|running| Some(running.action) == self.current)
                .map(|running| (running.fragment_in(self.list, &self.tags), elapsed(running)))
                .collect(),
            Some(name) => self
                .all_running()
                .filter(|(running, list, action)| {
                    running
                        .fragment
                        .as_deref()
                        .unwrap_or(&action.fragment)
                        .eq_ignore_ascii_case(name)
                        && list.fragment(name).is_some()
                })
                .map(|(running, list, _)| (running.fragment_in(list, &self.tags), elapsed(running)))
                .collect(),
        }
    }
}

/// The tests of a clip of a basic attack, for one player: what its [`Holder`] knows (tags,
/// status effects, slots, abilities on, equipment); no running action, marker or input.
struct HolderWorld<'a> {
    holder: &'a dyn Holder,
    tags: Vec<&'a str>,
}

impl CageWorld for HolderWorld<'_> {
    fn tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|own| own.eq_ignore_ascii_case(tag))
    }

    fn marker(&self, _marker: &str) -> bool {
        false
    }

    fn input(&self, _input: &str) -> bool {
        false
    }

    fn status_effect(&self, effect: &str) -> bool {
        self.holder.has_effect(effect)
    }

    fn ability_active(&self, ability: &str) -> bool {
        self.holder.ability_active(ability)
    }

    fn item_in_slot(&self, slot: &str) -> bool {
        self.holder.item_in_slot(slot)
    }

    fn tag_in_slot(&self, tag: &str, slot: &str) -> bool {
        self.holder
            .tags_in_slot(slot)
            .iter()
            .any(|own| own.eq_ignore_ascii_case(tag))
    }

    fn config_var(&self, variable: &str) -> bool {
        CLIENT_SETTINGS_ON.contains(&variable)
    }

    fn required_equipment(&self, classes: &[String]) -> bool {
        self.holder.required_equipment(classes)
    }
}

impl CageWorld for RunWorld<'_> {
    fn tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|own| own.eq_ignore_ascii_case(tag))
    }

    /// Case blind: `IceMagic_IceStorm_Cast` tests `Magic_IsReady_IceStorm`, its fragments set
    /// `Magic_IsReady_Icestorm` (Inferred: the client compares lowercase CRCs).
    fn marker(&self, marker: &str) -> bool {
        self.all_running().any(|(running, list, _)| {
            running
                .fragment_in(list, &self.tags)
                .is_some_and(|fragment| {
                    fragment
                        .markers_at(self.now_ms.saturating_sub(running.started_ms))
                        .iter()
                        .any(|own| own.eq_ignore_ascii_case(marker))
                })
        })
    }

    fn input(&self, input: &str) -> bool {
        self.run
            .inputs_on
            .iter()
            .any(|own| own.eq_ignore_ascii_case(input))
    }

    fn action_status(&self, action: &str, installed: bool) -> bool {
        installed && self.all_running().any(|(_, _, own)| own.name == action)
    }

    /// Whether a running action plays the fragment: it holds its scopes until its action
    /// stops or another fragment takes them, also past its length (an aim fragment ends in a
    /// loop, and the cast that follows it tests that it plays).
    fn fragment_playing(&self, fragment: Option<&str>) -> bool {
        !self.playing(fragment).is_empty()
    }

    /// Whether a running action's fragment is done ([`FragmentRow::done_at`]): a fragment that
    /// ends in a loop never is, so its action plays until its other deactivation or a
    /// transition ends it; an action whose fragment the table does not hold is done at once.
    fn fragment_done(&self, fragment: Option<&str>, exit_offset_ms: u32) -> bool {
        self.playing(fragment)
            .into_iter()
            .any(|(row, elapsed)| row.is_none_or(|row| row.done_at(elapsed, exit_offset_ms)))
    }

    fn ability_move(&self, ability: &str, back_ticks: u32) -> bool {
        self.run.press.is_some_and(|press| {
            !press.cleared
                && press.ability == lowercase_crc32(ability)
                && press
                    .read_ms
                    .map_or(0, |read_ms| self.now_ms.saturating_sub(read_ms))
                    <= u64::from(back_ticks) * CLIENT_FRAME_MS
        })
    }

    fn cooldown(&self, ability: &str) -> bool {
        let crc = lowercase_crc32(ability);
        self.run
            .cooldowns
            .iter()
            .any(|cooldown| cooldown.ability == crc && cooldown.end_ms > self.now_ms)
    }

    fn charge_amount(&self, compare: ManaCompare, value: u32) -> bool {
        // A charge of some tens of points.
        #[allow(clippy::cast_precision_loss, reason = "charge points up to 100")]
        let value = value as f32;
        compare.holds(self.run.charge.points().floor(), value)
    }

    fn mana_cost(&self, cost: &str, compare: ManaCompare) -> bool {
        compare.holds(
            self.run.mana.current,
            self.list.mana_cost(cost).unwrap_or_default(),
        )
    }

    fn status_effect(&self, effect: &str) -> bool {
        self.holder.has_effect(effect)
    }

    fn item_in_slot(&self, slot: &str) -> bool {
        self.holder.item_in_slot(slot)
    }

    fn ability_active(&self, ability: &str) -> bool {
        self.holder.ability_active(ability)
    }

    fn tag_in_slot(&self, tag: &str, slot: &str) -> bool {
        self.holder
            .tags_in_slot(slot)
            .iter()
            .any(|own| own.eq_ignore_ascii_case(tag))
    }

    fn config_var(&self, variable: &str) -> bool {
        CLIENT_SETTINGS_ON.contains(&variable)
    }

    fn required_equipment(&self, classes: &[String]) -> bool {
        self.holder.required_equipment(classes)
    }

    fn other(&self, test: &str) -> bool {
        if test == SPELL_PLACED_TEST {
            // The raycast of the aim found the spell's place: a raycast cast of this chain.
            return self.run.chain_placed;
        }
        if test == ANALOG_INPUT_TEST {
            return self.run.moves_ahead_or_aside();
        }
        if test == DAMAGED_TEST {
            return self
                .run
                .damaged_ms
                .is_some_and(|at| self.now_ms.saturating_sub(at) <= DAMAGED_HOLD_MS);
        }
        if test == OWNERSHIP_TEST {
            return self.run.chain_owned;
        }
        PASSING_TESTS.contains(&test)
    }
}

impl AbilityRun {
    /// Undying (skillb): the inputs on hold the forward key, or a side key without the back key
    /// ([`ANALOG_INPUT_TEST`]).
    fn moves_ahead_or_aside(&self) -> bool {
        let on = |name: &str| self.inputs_on.iter().any(|own| own.eq_ignore_ascii_case(name));
        on(MOVE_FORWARD_INPUT)
            || (MOVE_SIDE_INPUTS.iter().any(|side| on(side)) && !on(MOVE_BACK_INPUT))
    }

    /// Undying (skillc): a hit that is not `NoReaction` landed on the player at `now_ms`.
    pub(super) const fn damaged(&mut self, now_ms: u64) {
        self.damaged_ms = Some(now_ms);
    }

    /// Undying: the mana and the heart rune charge as a sim border crossing carries them.
    pub(super) fn carried_mana(&self) -> nw_bus::CarriedMana {
        nw_bus::CarriedMana {
            current: self.mana.current,
            max: self.mana.max,
            sent: self.mana.sent,
            regen_per_s: self.mana.regen_per_s,
            rune_points: self.charge.points,
            rune_sent: self.charge.sent,
        }
    }

    /// Undying: the mana, the rune charge and the newest input frame read that a crossing
    /// carried, at `now_ms`: the frames the giver read are not read again here (a press in them
    /// started its ability twice).
    pub(super) fn continue_from(
        &mut self,
        carried: &nw_bus::CarriedMana,
        input_counter: Option<u16>,
        now_ms: u64,
    ) {
        self.mana.continue_from(carried, now_ms);
        self.charge.points = carried.rune_points;
        self.charge.sent = carried.rune_sent;
        self.last_frame = input_counter;
    }

    /// Undying: the action of a pressed ability plays: a crossing waits for its end.
    pub(super) const fn crossing_busy(&self) -> bool {
        self.owner.is_some()
    }

    /// Reads the presses of the ability keys in `records` (newest first, older frames repeated:
    /// each frame id once, oldest first); the newest names the ability that `mapped` maps to its
    /// key (CRC-32 of its lowercase id, 0 for an empty slot). The CAGE inputs on are those that
    /// `inputs_of` names in the new frames of this message and of the messages before it since
    /// the last tick: messages come between the ticks, and two can come before one tick. Live
    /// 2026-11-21 03:13:05.306 and 08.306: a click in the aim of Rain of Arrows (its
    /// `attack_shoot` only in the frame of the press) came 29 ms before the next message and
    /// both before a tick; the next message took the click's inputs away, and only the third
    /// click, whose next message came 40 ms later, after a tick, placed the rain.
    pub fn press(
        &mut self,
        records: &[InputRecord],
        mapped: impl Fn(usize) -> Option<u32>,
        inputs_of: impl Fn(&InputRecord) -> Vec<String>,
    ) {
        if std::mem::take(&mut self.inputs_ticked) {
            self.inputs_on.clear();
        }
        for record in records.iter().rev() {
            let frame = record.u16_after_mask;
            if self
                .last_frame
                .is_some_and(|last| !super::attack::counter_is_newer(frame, last))
            {
                continue;
            }
            self.last_frame = Some(frame);
            for input in inputs_of(record) {
                if !self.inputs_on.contains(&input) {
                    self.inputs_on.push(input);
                }
            }
            let Some(key) = record.ability_key() else {
                continue;
            };
            if let Some(ability) = mapped(key).filter(|ability| *ability != 0) {
                self.press = Some(Press {
                    key,
                    frame,
                    ability,
                    read_ms: None,
                    used: false,
                    cleared: false,
                });
            }
        }
    }

    /// A tick read the inputs on ([`AbilityRun::press`]): the next message's inputs take their
    /// place. A tick of a weapon without ability lists reads them too, so they do not pile up
    /// until the next weapon with lists comes in the hand.
    pub(super) fn inputs_read(&mut self) {
        self.inputs_ticked = true;
    }

    /// One tick of the lists `lists` of the weapon in the hand at `now_ms` (`server_ms`: the same
    /// time on the server clock, ms since 2000-01-01): the mana comes back, and in each list
    /// actions move on, stop and start, and the running ones cast; gives what the world must do.
    pub fn tick(
        &mut self,
        lists: &[&AbilityList],
        holder: &dyn Holder,
        now_ms: u64,
        server_ms: u64,
    ) -> Vec<AbilityEvent> {
        let stats = holder.stats();
        self.mana.set_stats(stats);
        self.mana.regen(now_ms);
        if let Some(press) = self.press.as_mut() {
            press.read_ms.get_or_insert(now_ms);
        }
        self.leave_lists_not_in(lists);
        let mut events = Vec::new();
        for list in lists {
            self.tick_list(lists, list, holder, (now_ms, server_ms), &mut events);
        }
        events.extend(
            std::mem::take(&mut self.ended)
                .into_iter()
                .map(|ability| AbilityEvent::Ended { ability }),
        );
        self.send_due_cooldowns(now_ms);
        self.inputs_read();
        let tags = holder.tags();
        self.aiming = lists.first().is_some_and(|list| {
            self.world(lists, list, holder, &tags, None, now_ms)
                .marker(ABILITY_AIM_MARKER)
        });
        events
    }

    /// Whether, after the last tick, the entry of a running action's fragment sets the
    /// [`ABILITY_AIM_MARKER`]: the client shows the ability's aim view, whose camera boom is
    /// shorter, and the boom's change is no body motion. Observed (client trace of a live run,
    /// 2026-11-19, `local-data/scratch-work/live-2026-11-19c/trace.log`): Penetrating Shot's
    /// press moved the camera in to a 1.03 m boom (17:35:31.27 to 31.64) until about 0.3 s after
    /// the shot (out to 7.0 m from 33.46 to 34.03); Rain of Arrows' press moved it from 7.0 m to
    /// 4.4 to 4.7 m (17:35:36.1 to 36.3) while its targeting ran; Splinter Shot did not move it.
    /// The bow's fragments set the marker so (`player_bow.adb`, build 25810808): from 0 s in the
    /// `PenetratingAim`, `HeavyAim` and `SmokeAim` entries of `Bow_ReadyWeapon_UpperBody` and
    /// `Bow_Aim_UpperBody`, in the `PenetratingAim` entry of `Bow_Shoot_UpperBody` and from 0 to
    /// 0.567 s of `Bow_Shoot_RainOfArrows`; never in `Ability_Bow_ExplosiveArrow` or the plain
    /// `Bow` aim.
    pub fn aims(&self) -> bool {
        self.aiming
    }

    /// The ability of the newest chain fires, once: its owner casts its first spell or moves on
    /// to its shot ([`AbilityEvent::Casting`]).
    fn fire_owner(&mut self, events: &mut Vec<AbilityEvent>) {
        if let Some(owner) = self.owner.as_mut().filter(|owner| !owner.cast) {
            owner.cast = true;
            events.push(AbilityEvent::Casting {
                ability: owner.ability,
            });
        }
    }

    /// The chain of the press just used starts with action `index` of list `list`: it owns the
    /// press's ability, whose animation starts.
    fn own_press(&mut self, list: &AbilityList, index: usize, events: &mut Vec<AbilityEvent>) {
        let Some(press) = self.press else {
            return;
        };
        self.owner = Some(AbilityOwner {
            list: list_key(list),
            action: index,
            ability: press.ability,
            cast: false,
        });
        events.push(AbilityEvent::Started {
            ability: press.ability,
            frame: press.frame,
            action: list.actions[index].name.clone(),
        });
    }

    /// The hit of fragment `fragment` of list `list`, which action `index` starts to play, goes in
    /// `events` ([`AbilityEvent::Strike`]) when the action plays the newest pressed ability
    /// ([`AbilityOwner`]): a passive action or a basic attack of the list strikes nothing here (the
    /// bow's `Bow_Shoot` fires through the attack key). A shot of an action that casts a spell is
    /// the spell's ([`AbilityEvent::Cast`]), so it fires only once (Inferred: the fragment's
    /// `CAGE-CastSpell` clip and the action's cast name the same spell). A shape whose clip has a
    /// run-time condition strikes only when its condition holds for `holder` at `now_ms`
    /// (Observed: the flail slam's standard sphere needs `Ability_Flail_Slam` on and no kite
    /// shield with its second upgrade, its stagger sphere the kite shield), and a hit of cases
    /// strikes as its first case that holds ([`BasicAttack::pick_case`]: Splinter Shot's base or
    /// upgraded spell).
    fn strike(
        &self,
        (lists, list): (&[&AbilityList], &AbilityList),
        index: usize,
        fragment: &str,
        (holder, now_ms): (&dyn Holder, u64),
        events: &mut Vec<AbilityEvent>,
    ) {
        let owned = self
            .owner
            .is_some_and(|owner| owner.list == list_key(list) && owner.action == index);
        let tags = holder.tags();
        let world = self.world(lists, list, holder, &tags, Some(index), now_ms);
        let Some(hit) = list
            .fragment_for(fragment, &world.tags)
            .and_then(|row| row.hit.as_ref())
            .filter(|_| owned)
        else {
            return;
        };
        let shot = !matches!(hit.hit, AttackHit::Melee { .. });
        if shot && !list.actions[index].casts.is_empty() {
            return;
        }
        let mut hit = hit.clone();
        hit.keep_held(|condition| condition.holds_in(&world));
        if hit.pick_case(|condition| condition.holds_in(&world)) {
            events.push(AbilityEvent::Strike(Box::new(hit)));
        }
    }

    /// One tick of list `list` of `lists` at `now_ms` (`server_ms` on the server clock): a
    /// running action whose fragment's transition clip holds now moves on to the clip's action,
    /// in its own list or else in another list of the weapon (the bow's ready step goes on to the
    /// archery list's aim), before the stops (a clip at the fragment's end still moves it on);
    /// then actions stop and start, and the running ones cast; what the world must do goes in
    /// `events`.
    fn tick_list(
        &mut self,
        lists: &[&AbilityList],
        list: &AbilityList,
        holder: &dyn Holder,
        (now_ms, server_ms): (u64, u64),
        events: &mut Vec<AbilityEvent>,
    ) {
        let stats = holder.stats();
        let key = list_key(list);
        let tags = holder.tags();
        let holds = |world: &RunWorld<'_>, transition: &FragmentTransition| {
            transition
                .input
                .as_ref()
                .is_none_or(|input| world.input(input))
                && transition
                    .condition
                    .as_ref()
                    .is_none_or(|condition| condition.holds_in(world))
        };
        let kept: Vec<(usize, usize)> = self
            .running_in(list)
            .filter_map(|running| {
                let world = self.world(lists, list, holder, &tags, Some(running.action), now_ms);
                let fragment = running.fragment_in(list, &world.tags)?;
                let since_ms = now_ms.saturating_sub(running.started_ms);
                Some(
                    fragment
                        .transitions
                        .iter()
                        .enumerate()
                        .filter(|(index, transition)| {
                            transition.buffer_start_ms.is_some_and(|buffer_start_ms| {
                                (buffer_start_ms..transition.start_ms).contains(&since_ms)
                            }) && !running.buffered.iter().any(|(own, _)| own == index)
                                && holds(&world, transition)
                        })
                        .map(|(index, _)| (running.action, index))
                        .collect::<Vec<_>>(),
                )
            })
            .flatten()
            .collect();
        for (action, index) in kept {
            if let Some(running) = self
                .running
                .iter_mut()
                .find(|running| running.list == key && running.action == action)
            {
                running.buffered.push((index, self.press));
            }
        }
        let steps: Vec<(usize, Step<'_>)> = self
            .running_in(list)
            .filter_map(|running| {
                let world = self.world(lists, list, holder, &tags, Some(running.action), now_ms);
                let fragment = running.fragment_in(list, &world.tags)?;
                let since_ms = now_ms.saturating_sub(running.started_ms);
                fragment
                    .transitions
                    .iter()
                    .enumerate()
                    .filter_map(|(index, transition)| {
                        let kept = running
                            .buffered
                            .iter()
                            .find(|(own, _)| *own == index)
                            .map(|(_, press)| *press);
                        (transition.on_at(since_ms)
                            && (kept.is_some() || holds(&world, transition)))
                        .then_some((transition, kept.flatten()))
                    })
                    .find_map(|(transition, kept)| match &transition.to {
                        TransitionTo::Action(name) => std::iter::once(list)
                            .chain(lists.iter().copied().filter(|other| list_key(other) != key))
                            .find_map(|target| {
                                let index = target
                                    .actions
                                    .iter()
                                    .position(|action| action.name == *name)?;
                                Some((target, index))
                            })
                            .filter(|(target, next)| {
                                !self.running_in(target).any(|other| other.action == *next)
                            })
                            .map(|(target, next)| Step::Action(target, next, kept)),
                        TransitionTo::Fragment(name) => list
                            .fragment(name)
                            .filter(|next| next.name != fragment.name)
                            .map(|next| Step::Fragment(next.name.as_str())),
                    })
                    .map(|step| (running.action, step))
            })
            .collect();
        for (from, step) in steps {
            match step {
                Step::Action(target, to, kept) => {
                    let hands_on = self
                        .owner
                        .is_some_and(|owner| owner.list == key && owner.action == from);
                    // A transition to the start of an ability (the flail's abilities chain from
                    // each other's windows) begins its chain and uses the press, as a start from
                    // the press does.
                    let move_name = target.actions[to]
                        .ability
                        .as_ref()
                        .and_then(|ability| ability.move_name.as_deref());
                    let starts_chain = move_name.is_some();
                    // A start of the ability the moving action plays is that ability's shot:
                    // Penetrating Shot's aim goes on to `Bow_Penetrating_Shoot` at the click.
                    // The ability plays on and fires (retail, 733 own shots: `18=36` at the
                    // click, the aim's end 834 ms later). Live 2026-11-21 03:12:51.174: the
                    // shot ended the ability and started it again, and the own state closed the
                    // second slot (`16=45 18=0 48=0`) with no shot.
                    let shoots = hands_on
                        && move_name.is_some_and(|name| {
                            self.owner
                                .is_some_and(|owner| owner.ability == lowercase_crc32(name))
                        });
                    if hands_on
                        && (!starts_chain || shoots)
                        && let Some(owner) = self.owner.as_mut()
                    {
                        owner.list = list_key(target);
                        owner.action = to;
                    }
                    self.leave(list, &[from]);
                    if starts_chain {
                        self.begin_chain(self.chain + 1);
                        if kept.is_some() {
                            self.press = kept;
                        }
                        if let Some(press) = self.press.as_mut() {
                            press.used = true;
                        }
                    }
                    self.start(
                        (lists, &tags),
                        target,
                        to,
                        self.chain,
                        stats,
                        (now_ms, server_ms),
                        events,
                    );
                    if shoots {
                        self.fire_owner(events);
                    } else if starts_chain {
                        self.own_press(target, to, events);
                    }
                    self.update_tags(lists, target, holder, &tags, now_ms);
                    self.strike(
                        (lists, target),
                        to,
                        &target.actions[to].fragment,
                        (holder, now_ms),
                        events,
                    );
                }
                Step::Fragment(fragment) => {
                    self.switch_fragment(key, from, fragment, now_ms);
                    self.strike((lists, list), from, fragment, (holder, now_ms), events);
                }
            }
        }
        let stops: Vec<usize> = self
            .running_in(list)
            .map(|running| running.action)
            .filter(|index| {
                let world = self.world(lists, list, holder, &tags, Some(*index), now_ms);
                match list.actions[*index].deactivation.as_ref() {
                    Some(condition) => condition.holds_in(&world),
                    None => world.fragment_done(None, 0),
                }
            })
            .collect();
        self.leave(list, &stops);
        for index in 0..list.actions.len() {
            let action = &list.actions[index];
            let Some(activation) = action.activation.as_ref() else {
                continue;
            };
            let starts_chain = action
                .ability
                .as_ref()
                .is_some_and(|ability| ability.move_name.is_some());
            let in_chain = starts_chain || action.ability.is_some() || !action.casts.is_empty();
            if !in_chain || self.running_in(list).any(|running| running.action == index) {
                continue;
            }
            if starts_chain && self.press.is_none_or(|press| press.used) {
                continue;
            }
            let chain = if starts_chain {
                self.chain + 1
            } else {
                self.chain
            };
            if self.started_in.get(&(key, index)) == Some(&chain)
                || (!starts_chain && self.chain == 0)
            {
                continue;
            }
            if !activation.holds_in(&self.world(lists, list, holder, &tags, Some(index), now_ms)) {
                self.report_refusal(action, now_ms, "its activation does not hold");
                continue;
            }
            let starts_cooldowns = action
                .ability
                .as_ref()
                .is_some_and(|ability| !ability.starts_cooldowns.is_empty());
            if starts_cooldowns && self.mana.current < chain_cost(list, index) {
                // Too little mana for the spells it starts: no cooldown and no spell.
                self.report_refusal(action, now_ms, "too little mana");
                continue;
            }
            if starts_chain {
                self.begin_chain(chain);
            }
            self.start(
                (lists, &tags),
                list,
                index,
                chain,
                stats,
                (now_ms, server_ms),
                events,
            );
            if starts_chain && let Some(press) = self.press.as_mut() {
                press.used = true;
                self.own_press(list, index, events);
            }
            self.update_tags(lists, list, holder, &tags, now_ms);
            self.strike(
                (lists, list),
                index,
                &action.fragment,
                (holder, now_ms),
                events,
            );
        }
        self.update_tags(lists, list, holder, &tags, now_ms);
        let mut casts = Vec::new();
        let mut charge_takes = Vec::new();
        for running in self.running_in(list) {
            let action = &list.actions[running.action];
            let world = self.world(lists, list, holder, &tags, Some(running.action), now_ms);
            if !running.charge_taken
                && let Some(take) = &action.charge_take
                && take.condition.holds_in(&world)
            {
                charge_takes.push((running.action, take.amount));
            }
            // An action that casts by raycast shows its aim first with a targeting cast of the
            // spell (Sacred Ground: `CastSpellTargeting` of the plain spell while the staff
            // readies, then `CastSpellRaycast` of the plain spell or of the upgrade the player
            // holds). The aim spawns nothing: retail spawned one spell per press, and with both
            // a player who held the upgrade got two areas (live 2026-11-10).
            let aims_first = action
                .casts
                .iter()
                .any(|cast| cast.kind == CastKind::Raycast);
            for (cast_index, cast) in action.casts.iter().enumerate() {
                if aims_first && cast.kind == CastKind::Targeting {
                    continue;
                }
                let spell = &cast.spell.id;
                let cast_before = self.chain_cast.contains(spell)
                    || casts.iter().any(|(own, index): &(usize, usize)| {
                        list.actions[*own].casts[*index].spell.id == *spell
                    });
                if !cast_before && cast.condition.holds_in(&world) {
                    casts.push((running.action, cast_index));
                }
            }
        }
        let key = list_key(list);
        for (action_index, amount) in charge_takes {
            self.charge.take(amount);
            if let Some(running) = self
                .running
                .iter_mut()
                .find(|running| running.list == key && running.action == action_index)
            {
                running.charge_taken = true;
            }
        }
        for (action_index, cast_index) in casts {
            let cast = &list.actions[action_index].casts[cast_index];
            self.chain_cast.push(cast.spell.id.clone());
            let cost = cast.spell.mana_cost.unwrap_or_default();
            if self.mana.current < cost {
                continue;
            }
            self.mana.current -= cost;
            self.chain_placed |= cast.kind == CastKind::Raycast;
            if self
                .owner
                .is_some_and(|owner| owner.list == key && owner.action == action_index)
            {
                self.fire_owner(events);
            }
            events.push(AbilityEvent::Cast {
                action: list.actions[action_index].name.clone(),
                spell: Box::new(cast.spell.clone()),
                kind: cast.kind,
            });
        }
        self.clip_casts(lists, list, holder, now_ms, events);
    }

    /// The `CAGE-CastSpell` clips of the running actions' fragments of list `list` that start by
    /// `now_ms` cast their spells, each once per play of its fragment, when its condition holds
    /// as it starts ([`FragmentRow::casts`]). Their mana is the ability's: the action's own cost
    /// (Inferred: Ice Shower's five clips cast one spell each, and its tooltip names one cost).
    fn clip_casts(
        &mut self,
        lists: &[&AbilityList],
        list: &AbilityList,
        holder: &dyn Holder,
        now_ms: u64,
        events: &mut Vec<AbilityEvent>,
    ) {
        let key = list_key(list);
        let tags = holder.tags();
        let mut due: Vec<(usize, usize, Option<SpellRow>)> = Vec::new();
        for running in self.running_in(list) {
            let world = self.world(lists, list, holder, &tags, Some(running.action), now_ms);
            let Some(fragment) = running.fragment_in(list, &world.tags) else {
                continue;
            };
            let since_ms = now_ms.saturating_sub(running.started_ms);
            for index in fragment.casts_due(since_ms) {
                if running.clip_casts.contains(&index) {
                    continue;
                }
                let cast = &fragment.casts[index];
                let holds = cast
                    .condition
                    .as_ref()
                    .is_none_or(|condition| condition.holds_in(&world));
                due.push((running.action, index, holds.then(|| cast.spell.clone())));
            }
        }
        for (action, index, spell) in due {
            if let Some(running) = self
                .running
                .iter_mut()
                .find(|running| running.list == key && running.action == action)
            {
                running.clip_casts.push(index);
            }
            // A spell the chain's actions cast already is not cast again (once per press).
            let Some(spell) = spell.filter(|spell| !self.chain_cast.contains(&spell.id)) else {
                continue;
            };
            self.chain_cast.push(spell.id.clone());
            self.chain_owned = true;
            if self
                .owner
                .is_some_and(|owner| owner.list == key && owner.action == action)
            {
                self.fire_owner(events);
            }
            events.push(AbilityEvent::Cast {
                action: list.actions[action].name.clone(),
                spell: Box::new(spell),
                kind: CastKind::Plain,
            });
        }
    }

    /// Logs that `action`, the start of the ability of the newest press, did not start at
    /// `now_ms` for `reason`: in each tick while the press still counts for the action's
    /// activation ([`press_window_ms`]). An action of another ability logs nothing, and a press
    /// past its window logs nothing: it can start nothing more (live 2026-11-12: a refused Trip
    /// press logged every tick for 13 minutes, because the client holds the inputs
    /// `Stop_Crafting` and `Test_AlwaysTrue` on in every frame).
    fn report_refusal(&self, action: &ListAction, now_ms: u64, reason: &str) {
        let Some(press) = self.press.filter(|press| !press.used) else {
            return;
        };
        let of_press = action
            .ability
            .as_ref()
            .and_then(|ability| ability.move_name.as_deref())
            .is_some_and(|name| lowercase_crc32(name) == press.ability);
        let age_ms = press
            .read_ms
            .map_or(0, |read_ms| now_ms.saturating_sub(read_ms));
        let counts = action
            .activation
            .as_ref()
            .and_then(|activation| press_window_ms(activation, press.ability))
            .is_some_and(|window_ms| age_ms <= window_ms);
        if !of_press || !counts {
            return;
        }
        let on_cooldown = self
            .cooldowns
            .iter()
            .any(|cooldown| cooldown.ability == press.ability && cooldown.end_ms > now_ms);
        tracing::debug!(
            action = %action.name,
            key = press.key,
            reason,
            inputs_on = ?self.inputs_on,
            tags_on = ?self.tags_on,
            mana = self.mana.current,
            on_cooldown,
            running = self.running.len(),
            "ability press starts no action"
        );
    }

    /// The running action `action` of the list of key `list` goes on with fragment `fragment`
    /// from `now_ms`.
    fn switch_fragment(&mut self, list: usize, action: usize, fragment: &str, now_ms: u64) {
        if let Some(running) = self
            .running
            .iter_mut()
            .find(|running| running.list == list && running.action == action)
        {
            running.fragment = Some(fragment.to_owned());
            running.started_ms = now_ms;
            running.buffered.clear();
            running.clip_casts.clear();
        }
    }

    /// Starts action `index` of list `list` ([`AbilityRun::enter`]) after the running actions
    /// of `lists` whose fragments play on a scope of its fragment stopped: a fragment that
    /// starts on a Mannequin scope takes it from the one that played there (the life staff's
    /// `Ability_Life_Staff_HealingWave_Loop` on `UpperBody+Weapon` ends the aim of
    /// `Ability_Life_Staff_HealingWave` on `UpperBody`, whose own end test is only the
    /// `Magic_AimExit` marker of a left aim; live 2026-11-10: that aim ran on after the cast, and
    /// no press cast again). A fragment without known scopes takes none.
    ///
    /// An action of the ability's own steps (it starts no chain, and performs the ability or
    /// starts its cooldown) that takes the scope of the action that plays the press's ability
    /// plays that ability on: the ability does not end there ([`AbilityOwner`]). Observed
    /// (`playeractions_ability_bow`, build 25810808): `Bow_RainOfArrows_Shoot` starts by its
    /// activation on the aim of `Bow_RainOfArrows_AimSubState`, performs
    /// `Ability_Bow_RainofArrows` and starts its cooldown. Inferred: the client's ability plays
    /// on through the shot, since the shot is a step of the ability. Before, live 2026-11-19
    /// 20:35:11.246: the shot's start ended the ability, and the own state closed the second
    /// slot (state 45, sequence 0, marker 0) as the shot began.
    #[allow(
        clippy::too_many_arguments,
        reason = "the arguments of `enter` and the lists"
    )]
    fn start(
        &mut self,
        (lists, tags): (&[&AbilityList], &[&str]),
        list: &AbilityList,
        index: usize,
        chain: u64,
        stats: AbilityStats,
        times: (u64, u64),
        events: &mut Vec<AbilityEvent>,
    ) {
        let state = self.tag_state(tags);
        let scopes: &[String] = list
            .fragment_for(&list.actions[index].fragment, &state)
            .map_or(&[], |fragment| &fragment.scopes);
        let taken: Vec<(&AbilityList, Vec<usize>)> = lists
            .iter()
            .map(|other| {
                let actions = self
                    .running_in(other)
                    .filter(|running| {
                        running.fragment_in(other, &state).is_some_and(|fragment| {
                            fragment.scopes.iter().any(|scope| scopes.contains(scope))
                        })
                    })
                    .map(|running| running.action)
                    .collect();
                (*other, actions)
            })
            .collect();
        let steps_of = |owner: &AbilityOwner| {
            list.actions[index].ability.as_ref().is_some_and(|ability| {
                ability.move_name.is_none()
                    && ability
                        .performs
                        .iter()
                        .chain(&ability.starts_cooldowns)
                        .any(|id| lowercase_crc32(id) == owner.ability)
            })
        };
        if let Some(owner) = self.owner.as_mut().filter(|owner| steps_of(owner))
            && taken.iter().any(|(other, actions)| {
                list_key(other) == owner.list && actions.contains(&owner.action)
            })
        {
            owner.list = list_key(list);
            owner.action = index;
        }
        for (other, actions) in taken {
            self.leave(other, &actions);
        }
        self.enter(list, index, chain, stats, times, events);
    }

    /// Starts action `index` of list `list` in chain `chain` at `now_ms` (`server_ms` on the
    /// server clock): it starts its ability's cooldowns, and its effects go in `events`.
    fn enter(
        &mut self,
        list: &AbilityList,
        index: usize,
        chain: u64,
        stats: AbilityStats,
        (now_ms, server_ms): (u64, u64),
        events: &mut Vec<AbilityEvent>,
    ) {
        let key = list_key(list);
        self.started_in.insert((key, index), chain);
        self.running.push(Running {
            list: key,
            action: index,
            fragment: None,
            started_ms: now_ms,
            tag_activities: vec![None; list.actions[index].tag_activities.len()],
            charge_taken: false,
            buffered: Vec::new(),
            clip_casts: Vec::new(),
        });
        self.clear_presses(&list.actions[index], |clear| clear.on_enter);
        self.clear_groups(list, &list.actions[index], |clear| clear.on_enter);
        if let Some(ability) = &list.actions[index].ability {
            let startup_ms = startup_ms(list, &list.actions[index]);
            // A fragmentless action does not start again a cooldown its chain started:
            // `IceMagic_IcePylon_Cooldown2` follows `_Cooldown` (retail: one per cast, n=5).
            let bookkeeping = list.actions[index].fragment.is_empty();
            for id in &ability.starts_cooldowns {
                let crc = lowercase_crc32(id);
                if bookkeeping && self.chain_cooldowns.contains(&crc) {
                    continue;
                }
                self.chain_cooldowns.push(crc);
                self.start_cooldown(list, id, stats, (now_ms, server_ms), startup_ms);
            }
            if !ability.applies_on_enter.is_empty() {
                events.push(AbilityEvent::Effects(ability.applies_on_enter.clone()));
            }
        }
    }

    /// Actions `actions` of list `list` stop: they clear the presses they clear as they stop,
    /// their tag activities that are on end, then they clear the tag groups they clear as they
    /// stop (the activities' file order in the bow's aims).
    fn leave(&mut self, list: &AbilityList, actions: &[usize]) {
        let key = list_key(list);
        let stopping: Vec<usize> = self
            .running_in(list)
            .map(|running| running.action)
            .filter(|action| actions.contains(action))
            .collect();
        for action in &stopping {
            self.clear_presses(&list.actions[*action], |clear| clear.on_exit);
        }
        self.leave_where(Some(list), |running| {
            running.list == key && actions.contains(&running.action)
        });
        for action in stopping {
            self.clear_groups(list, &list.actions[action], |clear| clear.on_exit);
        }
    }

    /// The tags of each group of list `list` that `action` clears at the step `at` picks (its
    /// start or its stop, [`GroupClear`]) go off.
    fn clear_groups(
        &mut self,
        list: &AbilityList,
        action: &ListAction,
        at: impl Fn(&GroupClear) -> bool,
    ) {
        for group in action
            .group_clears
            .iter()
            .filter(|clear| at(clear))
            .filter_map(|clear| list.tag_group(&clear.group))
        {
            self.tags_on
                .retain(|own| !group.tags.iter().any(|tag| tag.eq_ignore_ascii_case(own)));
        }
    }

    /// The current chain becomes `chain`: no spell of it is cast or placed yet.
    fn begin_chain(&mut self, chain: u64) {
        self.chain = chain;
        self.chain_cast.clear();
        self.chain_placed = false;
        self.chain_owned = false;
        self.chain_cooldowns.clear();
    }

    /// The newest press stops naming its ability to the tests when `action` clears that
    /// ability's presses at the step `at` picks (its start or its stop, [`MoveClear`]).
    fn clear_presses(&mut self, action: &ListAction, at: impl Fn(&MoveClear) -> bool) {
        if let Some(press) = self.press.as_mut()
            && action
                .move_clears
                .iter()
                .any(|clear| at(clear) && lowercase_crc32(&clear.ability) == press.ability)
        {
            press.cleared = true;
        }
    }

    /// The running actions of the lists not in `lists` stop: the weapon whose lists they are left
    /// the hand, and no tick tests their ends any more. Live 2026-11-14: a swap to the flail
    /// while the life staff's Sacred Ground aimed kept its two actions running and its `Aim` tag
    /// on; no flail press started a chain (no cooldown, no animation) until a swap back to the
    /// staff let the aim end.
    fn leave_lists_not_in(&mut self, lists: &[&AbilityList]) {
        let held: Vec<usize> = lists.iter().map(|list| list_key(list)).collect();
        self.leave_where(None, |running| !held.contains(&running.list));
    }

    /// The running actions that `stops` picks stop: the press owner among them ends its ability,
    /// and their tag activities that are on end (a tag set as one ends takes the place of the
    /// tags of its group in `list`, when given).
    fn leave_where(&mut self, list: Option<&AbilityList>, stops: impl Fn(&Running) -> bool) {
        let (left, kept): (Vec<Running>, Vec<Running>) = std::mem::take(&mut self.running)
            .into_iter()
            .partition(|running| stops(running));
        self.running = kept;
        if let Some(owner) = self.owner.filter(|owner| {
            left.iter()
                .any(|running| running.list == owner.list && running.action == owner.action)
        }) {
            self.owner = None;
            self.ended.push(owner.ability);
        }
        for case in left
            .into_iter()
            .flat_map(|running| running.tag_activities)
            .flatten()
            .flatten()
        {
            let group = list.and_then(|list| list.group_of_tag(&case.tag));
            self.change_tag(&case.tag, case.on_exit, group);
        }
    }

    /// The tag activities of the running actions of list `list` start when the conditions of
    /// their branches come to hold, with the case that holds then, and end when they stop
    /// holding.
    fn update_tags(
        &mut self,
        lists: &[&AbilityList],
        list: &AbilityList,
        holder: &dyn Holder,
        tags: &[&str],
        now_ms: u64,
    ) {
        let key = list_key(list);
        let mut changes = Vec::new();
        for (position, running) in self.running.iter().enumerate() {
            if running.list != key {
                continue;
            }
            let world = self.world(lists, list, holder, tags, Some(running.action), now_ms);
            let activities = &list.actions[running.action].tag_activities;
            for (index, (activity, state)) in
                activities.iter().zip(&running.tag_activities).enumerate()
            {
                let holds = activity.condition.holds_in(&world);
                match state {
                    None if holds => {
                        changes.push((position, index, Some(activity.case_in(&world).cloned())));
                    }
                    Some(_) if !holds => changes.push((position, index, None)),
                    _ => {}
                }
            }
        }
        for (position, index, now) in changes {
            let before = std::mem::replace(
                &mut self.running[position].tag_activities[index],
                now.clone(),
            );
            let change = match (before, now) {
                (None, Some(Some(case))) => Some((case.on_enter, case.tag)),
                (Some(Some(case)), None) => Some((case.on_exit, case.tag)),
                _ => None,
            };
            if let Some((change, tag)) = change {
                self.change_tag(&tag, change, list.group_of_tag(&tag));
            }
        }
    }

    /// Sets or unsets tag `tag` of group `group` (`None`: of no group) as `change` says: a tag
    /// set takes the place of the other tags of its group, as one value of the tag state holds
    /// the group (`playermaletags.xml`, build 25810808: `PenetratingAim`, `HeavyAim`,
    /// `SmokeAim`, `Aim`, `HipAim` and `ChargedAim` are the `Aiming` group).
    fn change_tag(&mut self, tag: &str, change: TagChange, group: Option<&TagGroup>) {
        if change == TagChange::Set
            && let Some(group) = group
        {
            self.tags_on.retain(|own| {
                own.eq_ignore_ascii_case(tag)
                    || !group
                        .tags
                        .iter()
                        .any(|other| other.eq_ignore_ascii_case(own))
            });
        }
        let on = self
            .tags_on
            .iter()
            .position(|own| own.eq_ignore_ascii_case(tag));
        match (change, on) {
            (TagChange::Set, None) => self.tags_on.push(tag.to_owned()),
            (TagChange::Unset, Some(at)) => {
                self.tags_on.remove(at);
            }
            _ => {}
        }
    }

    /// The running actions of list `list`.
    fn running_in<'a>(&'a self, list: &AbilityList) -> impl Iterator<Item = &'a Running> + use<'a> {
        let key = list_key(list);
        self.running
            .iter()
            .filter(move |running| running.list == key)
    }

    /// The tag state of a player whose weapon's stance has the tags `tags`: those and the tags
    /// its actions set ([`AbilityRun::tags_on`]).
    fn tag_state<'a>(&'a self, tags: &[&'a str]) -> Vec<&'a str> {
        let mut state = tags.to_vec();
        state.extend(self.tags_on.iter().map(String::as_str));
        state
    }

    fn world<'a>(
        &'a self,
        lists: &'a [&'a AbilityList],
        list: &'a AbilityList,
        holder: &'a dyn Holder,
        tags: &[&'a str],
        current: Option<usize>,
        now_ms: u64,
    ) -> RunWorld<'a> {
        RunWorld {
            run: self,
            lists,
            list,
            holder,
            tags: self.tag_state(tags),
            current,
            now_ms,
        }
    }

    /// Starts the cooldown of ability `id` (its `Cooldowns_Player` time times 1 plus the
    /// `CooldownTimer` share of `stats`) for the key of the newest press, `startup_ms` after
    /// `now_ms` and `server_ms`. Undying (skillb): it holds the ability from now on, and the
    /// client gets it when it starts ([`STARTUP_MARKER`]).
    fn start_cooldown(
        &mut self,
        list: &AbilityList,
        id: &str,
        stats: AbilityStats,
        (now_ms, server_ms): (u64, u64),
        startup_ms: u64,
    ) {
        let Some(table_ms) = list.cooldown_ms(id) else {
            return;
        };
        // A cooldown of some seconds; a share of a few tenths.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        // Undying (perks1): with the lasting cuts of the held weapon's abilities (a list for a
        // weapon class) and of this one.
        let share = stats.cooldown_share(id, !list.weapon_classes.is_empty());
        let time_ms = (table_ms as f64 * (1.0 + share).max(0.0)).round() as u64;
        let ability = lowercase_crc32(id);
        tracing::debug!(
            ability = id,
            table_ms,
            share,
            time_ms,
            "ability cooldown"
        );
        self.cooldowns
            .retain(|cooldown| cooldown.ability != ability && cooldown.end_ms > now_ms);
        let key = self.press.map_or(0, |press| press.key);
        let start_us = (server_ms + startup_ms).saturating_mul(US_PER_MS);
        let end_us = start_us + time_ms * US_PER_MS;
        self.cooldowns.push(Cooldown {
            ability,
            end_ms: now_ms + startup_ms + time_ms,
            key,
            start_us,
            end_us,
        });
        self.cooldowns_due.retain(|(_, due)| *due != ability);
        if startup_ms > 0 {
            self.cooldowns_due.push((now_ms + startup_ms, ability));
            return;
        }
        self.cooldown_changes.push((
            key,
            AbilityCooldown {
                ability,
                end_us,
                start_us,
            },
        ));
    }

    /// Undying (skillb): the client gets each cooldown whose startup ended by `now_ms`, as it
    /// runs now (a cut since its start included).
    fn send_due_cooldowns(&mut self, now_ms: u64) {
        let (due, waiting) = std::mem::take(&mut self.cooldowns_due)
            .into_iter()
            .partition(|(due_ms, _)| *due_ms <= now_ms);
        self.cooldowns_due = waiting;
        for (_, ability) in due {
            if let Some(cooldown) = self.cooldowns.iter().find(|own| own.ability == ability) {
                self.cooldown_changes.push((
                    cooldown.key,
                    AbilityCooldown {
                        ability,
                        end_us: cooldown.end_us,
                        start_us: cooldown.start_us,
                    },
                ));
            }
        }
    }

    /// Changes the time left of each running cooldown whose ability `cut` names by `share` of it
    /// (below 0: shorter; a passive's `CooldownTimer`, Inferred: a share of the time left, as the
    /// descriptions say "reduces its cooldown by 80%"), at `now_ms` and `server_ms`; the client
    /// gets each changed one with the key of its press.
    pub(super) fn cut_cooldowns(
        &mut self,
        cut: impl Fn(u32) -> bool,
        share: f64,
        (now_ms, server_ms): (u64, u64),
    ) {
        for cooldown in &mut self.cooldowns {
            if !cut(cooldown.ability) || cooldown.end_ms <= now_ms {
                continue;
            }
            // Some seconds left; a share of a few tenths.
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let left_ms =
                ((cooldown.end_ms - now_ms) as f64 * (1.0 + share).max(0.0)).round() as u64;
            cooldown.end_ms = now_ms + left_ms;
            let end_us = server_ms.saturating_add(left_ms).saturating_mul(US_PER_MS);
            cooldown.end_us = end_us;
            if self.cooldowns_due.iter().any(|(_, due)| *due == cooldown.ability) {
                continue;
            }
            self.cooldown_changes.push((
                cooldown.key,
                AbilityCooldown {
                    ability: cooldown.ability,
                    end_us,
                    start_us: cooldown.start_us,
                },
            ));
        }
    }

    /// The cooldowns to save: each one that was started, with its press key and its start and
    /// end on the client's clock. One that ended stays until its ability starts again; the load
    /// leaves it out.
    pub(super) fn carried_cooldowns(&self) -> Vec<PlayerAbilityCooldown> {
        self.cooldowns
            .iter()
            .map(|cooldown| PlayerAbilityCooldown {
                ability: cooldown.ability,
                key: u8::try_from(cooldown.key).unwrap_or(u8::MAX),
                start_us: cooldown.start_us,
                end_us: cooldown.end_us,
            })
            .collect()
    }

    /// Runs again the saved cooldowns `saved` that have not ended at sim ms `now_ms` (server
    /// ms `server_ms`): each goes on to its saved end, and the client gets it with the key of
    /// its press (retail sends a running cooldown as a 2932 change of that key).
    pub(super) fn restore_cooldowns(
        &mut self,
        saved: &[PlayerAbilityCooldown],
        (now_ms, server_ms): (u64, u64),
    ) {
        let server_us = server_ms.saturating_mul(US_PER_MS);
        for cooldown in saved.iter().filter(|cooldown| cooldown.end_us > server_us) {
            let key = usize::from(cooldown.key);
            self.cooldowns.push(Cooldown {
                ability: cooldown.ability,
                end_ms: now_ms + (cooldown.end_us - server_us) / US_PER_MS,
                key,
                start_us: cooldown.start_us,
                end_us: cooldown.end_us,
            });
            self.cooldown_changes.push((
                key,
                AbilityCooldown {
                    ability: cooldown.ability,
                    end_us: cooldown.end_us,
                    start_us: cooldown.start_us,
                },
            ));
        }
    }

    /// The cooldowns started since the last call, with the key (0, 1 or 2) of their press.
    pub fn take_cooldown_changes(&mut self) -> Vec<(usize, AbilityCooldown)> {
        std::mem::take(&mut self.cooldown_changes)
    }

    /// Each key's whole cooldown map for a first own state at `server_ms`: every ability of
    /// `abilities` (the `CooldownData` table) at [`NO_COOLDOWN_US`], and the cooldowns of that
    /// key that run on at their own times. The changes waiting go with them, so none is left.
    /// Observed (`general-other-01` 0.501, 169.824 and 458.665 s, each with a first own card):
    /// `cdmap1` to `cdmap3` each name the 98 abilities, all `(1, 1)`. Inferred: a cooldown that
    /// runs on keeps its end and start in its key's map (none ran at those cards). Ours sent no
    /// whole map: after a life staff cast and a swap the client showed cooldowns on the flail's
    /// keys that the server never started (live 2026-11-14).
    pub(super) fn whole_cooldown_maps(
        &mut self,
        abilities: &[u32],
        server_ms: u64,
    ) -> [Vec<AbilityCooldown>; nw_messages::MAX_MAPPED_SLOTS] {
        self.cooldown_changes.clear();
        let server_us = server_ms.saturating_mul(US_PER_MS);
        std::array::from_fn(|key| {
            abilities
                .iter()
                .map(|&ability| {
                    self.cooldowns
                        .iter()
                        .find(|cooldown| {
                            cooldown.key == key
                                && cooldown.ability == ability
                                && cooldown.end_us > server_us
                        })
                        .map_or(
                            AbilityCooldown {
                                ability,
                                end_us: NO_COOLDOWN_US,
                                start_us: NO_COOLDOWN_US,
                            },
                            |cooldown| AbilityCooldown {
                                ability,
                                end_us: cooldown.end_us,
                                start_us: cooldown.start_us,
                            },
                        )
                })
                .collect()
        })
    }

    /// Whether `condition` holds for the player now (for the world's own checks).
    #[cfg(test)]
    fn holds(
        &self,
        list: &AbilityList,
        holder: &dyn Holder,
        condition: &Condition,
        now_ms: u64,
    ) -> bool {
        let tags = holder.tags();
        condition.holds_in(&self.world(&[list], list, holder, &tags, None, now_ms))
    }
}

/// Undying (skillb): how long after its start action `action` of `list` starts its cooldowns: the
/// end of its fragment's [`STARTUP_MARKER`], 0 without one.
fn startup_ms(list: &AbilityList, action: &ListAction) -> u64 {
    list.fragment(&action.fragment)
        .into_iter()
        .flat_map(|fragment| &fragment.markers)
        .find(|marker| marker.name.eq_ignore_ascii_case(STARTUP_MARKER))
        .and_then(|marker| marker.end_ms)
        .unwrap_or(0)
}

/// The identity of ability list `list`: its place in memory. The lists live in the content for
/// as long as the server runs, so the key of a list never changes or names another list.
fn list_key(list: &AbilityList) -> usize {
    std::ptr::from_ref(list).addr()
}

/// How long after the tick that reads it a press of the ability `ability` (CRC-32 of the
/// lowercase id) still counts for `condition`: the longest `BackTicks` of its `AbilityMove`
/// tests of that ability, in client frames ([`RunWorld::ability_move`]); `None` when no test
/// names the ability.
fn press_window_ms(condition: &Condition, ability: u32) -> Option<u64> {
    match condition {
        Condition::All(parts) | Condition::Any(parts) => parts
            .iter()
            .filter_map(|part| press_window_ms(part, ability))
            .max(),
        Condition::Not(part) => press_window_ms(part, ability),
        Condition::AbilityMove {
            ability: name,
            back_ticks,
        } => (lowercase_crc32(name) == ability).then(|| u64::from(*back_ticks) * CLIENT_FRAME_MS),
        _ => None,
    }
}

/// The ability that a key whose mapped abilities are `mapped` (CRC-32 of lowercase ids) starts
/// in the lists `lists`: the first that one of their actions tests (`IfActiveAbilityMoveName`).
fn ability_of_key(lists: &[&AbilityList], mut mapped: impl Iterator<Item = u32>) -> Option<u32> {
    mapped.find(|crc| {
        lists
            .iter()
            .flat_map(|list| &list.actions)
            .filter_map(|action| action.ability.as_ref()?.move_name.as_deref())
            .any(|name| lowercase_crc32(name) == *crc)
    })
}

/// A player as its ability lists read it: the tags of the weapon stance in its hand, its status
/// effects, the abilities that are on (the progression points it spent, the `EquipAbility` of
/// the perks it wears, the threshold abilities of its attribute values) and their stats.
struct PlayerHolder<'a> {
    tags: Vec<String>,
    /// The stance tags of the weapon in each main-hand option slot that holds one, by alias.
    option_tags: Vec<(&'static str, Vec<String>)>,
    effects: &'a super::status_effects::StatusEffects,
    rules: &'a StatusEffectRules,
    /// The slot aliases that hold an item ([`filled_slots`]).
    filled_slots: Vec<&'static str>,
    abilities_on: Vec<&'a str>,
    /// The item classes of the weapon in the hand and of the off-hand item.
    hand_classes: Vec<&'a str>,
    stats: AbilityStats,
}

impl<'a> PlayerHolder<'a> {
    /// The player with `masteries`, `gear`, `attributes` and `effects` whose hand holds weapon
    /// item `item`, as its ability lists and its clips read it.
    pub(super) fn of(
        (data, content): (&'a CombatData, &'a PlayerContent),
        (masteries, gear, attributes, effects): (
            &'a Masteries,
            Option<&'a Gear>,
            &Attributes,
            &'a StatusEffects,
        ),
        item: &str,
    ) -> Self {
        let tags_of = |item: &str| weapon_tags(data, item);
        let option_tags = gear.map_or_else(Vec::new, |gear| {
            MAIN_HAND_OPTIONS
                .iter()
                .filter_map(|(alias, slot_id)| Some((*alias, tags_of(gear.worn_item(*slot_id)?)?)))
                .collect()
        });
        let mut scaled = held_abilities_scaled((masteries, gear, attributes, effects), content);
        // A worn heart rune grants its ability (`Ability_Rune_Detonate`): the rune list's
        // actions test it.
        scaled.extend(
            gear.and_then(|gear| gear.worn_item(slot::HEART_GEM))
                .and_then(|rune| data.equip_ability_of_item(rune))
                .map(|ability| (ability, 1.0)),
        );
        let hand_classes = std::iter::once(item)
            .chain(gear.and_then(Gear::off_hand_weapon))
            .flat_map(|item| data.weapon_item_classes(item))
            .map(String::as_str)
            .collect();
        let stats = content
            .attribute_bonuses
            .stats_of_scaled(scaled.iter().copied());
        let abilities_on = scaled.into_iter().map(|(ability, _)| ability).collect();
        Self {
            tags: tags_of(item).unwrap_or_default(),
            option_tags,
            effects,
            rules: &content.status_effects,
            filled_slots: gear.map_or_else(Vec::new, filled_slots),
            abilities_on,
            hand_classes,
            stats,
        }
    }
}

impl Holder for PlayerHolder<'_> {
    fn tags(&self) -> Vec<&str> {
        self.tags.iter().map(String::as_str).collect()
    }

    fn has_effect(&self, effect: &str) -> bool {
        self.rules
            .by_id(effect)
            .is_some_and(|rule| self.effects.holds(rule.crc))
    }

    fn item_in_slot(&self, slot: &str) -> bool {
        self.filled_slots.contains(&slot)
    }

    fn tags_in_slot(&self, slot: &str) -> Vec<&str> {
        if slot == ACTIVE_MAIN_HAND {
            return self.tags();
        }
        self.option_tags
            .iter()
            .find(|(alias, _)| *alias == slot)
            .map(|(_, tags)| tags.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    fn ability_active(&self, ability: &str) -> bool {
        self.abilities_on
            .iter()
            .any(|own| own.eq_ignore_ascii_case(ability))
    }

    fn required_equipment(&self, classes: &[String]) -> bool {
        classes.iter().any(|class| {
            self.hand_classes
                .iter()
                .any(|own| own.eq_ignore_ascii_case(class))
        })
    }

    fn stats(&self) -> AbilityStats {
        self.stats
    }
}

/// The mana action `index` of `list` needs to start: the highest of its activation's
/// `IfManaCost` cost, the spell costs of its own casts and those of the casts of the actions that
/// run while its fragment plays (`IfFragmentPlaying`: the follow-ups that cast its spells).
/// Inferred: retail's own check is the activation's `IfManaCost`, which 89 of the 111 actions
/// that start a cooldown lack; without this check such an action started its cooldown and its
/// cast was then refused for the mana.
fn chain_cost(list: &AbilityList, index: usize) -> f32 {
    let action = &list.actions[index];
    let own = action
        .ability
        .as_ref()
        .and_then(|ability| ability.mana_cost.as_deref())
        .and_then(|cost| list.mana_cost(cost));
    let follow_ups = list.actions.iter().filter(|other| {
        !action.fragment.is_empty()
            && other
                .activation
                .as_ref()
                .is_some_and(|activation| tests_fragment(activation, &action.fragment))
    });
    std::iter::once(action)
        .chain(follow_ups)
        .flat_map(|action| &action.casts)
        .filter_map(|cast| cast.spell.mana_cost)
        .chain(own)
        .fold(0.0, f32::max)
}

/// Whether `condition` tests that `fragment` plays (`IfFragmentPlaying`), outside a `Not`.
fn tests_fragment(condition: &Condition, fragment: &str) -> bool {
    match condition {
        Condition::All(parts) | Condition::Any(parts) => {
            parts.iter().any(|part| tests_fragment(part, fragment))
        }
        Condition::FragmentPlaying(Some(name)) => name.eq_ignore_ascii_case(fragment),
        _ => false,
    }
}

/// The slot aliases that `IfItemInSlot` tests (Observed in the player ability lists:
/// `MAIN_HAND_OPTION_1` and `_2` 762 times each, `ACTIVE_MAIN_HAND_WEAPON` 39,
/// `ACTIVE_OFF_HAND_WEAPON` 19) that hold an item of `gear`: the weapon in the hand, the off-hand
/// item worn with it, and each main-hand option slot with a weapon.
fn filled_slots(gear: &Gear) -> Vec<&'static str> {
    let mut filled = Vec::new();
    if gear.main_weapon().is_some() {
        filled.push(ACTIVE_MAIN_HAND);
    }
    if gear.off_hand_weapon().is_some() {
        filled.push(ACTIVE_OFF_HAND);
    }
    filled.extend(
        MAIN_HAND_OPTIONS
            .iter()
            .filter(|(_, slot_id)| gear.worn_item(*slot_id).is_some())
            .map(|(alias, _)| *alias),
    );
    filled
}

/// A player that casts a spell.
pub(super) struct Caster {
    pub(super) entity: Entity,
    pub(super) connection: ConnectionRef,
    pub(super) number: u64,
    from: Position,
    view: Option<LookDir>,
    camera: Option<Position>,
    /// The newest aim point of its input, and when it came.
    aim: Option<(Position, u64)>,
    lock_target: Option<u64>,
}

impl Caster {
    /// The yaw of its look; north without one.
    pub(super) fn yaw(&self) -> f32 {
        self.view.map_or(0.0, |view| view.yaw)
    }
}

/// The status effects of a friendly projectile spell on their way to the player it met.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct EffectFlight {
    target: Entity,
    effects: Vec<String>,
    /// The number of the caster.
    source: u64,
    /// The hit of their spell ([`SimWorld::spell_heal_base`]).
    hit_amount: f64,
    /// The radius around the player in which the other players take them too.
    splash_m: f32,
    /// When they get there.
    land_ms: u64,
}

/// The marker of a fragment entry that shows an ability's aim view ([`AbilityRun::aims`]).
const ABILITY_AIM_MARKER: &str = "AimDownSightsAbility";
/// The CAGE input names of the ability keys (`ability1` to `ability3`).
const ABILITY_INPUT_PREFIX: &str = "ability";

impl SimWorld {
    /// Reads the ability key presses in the input `records` of player `entity`: a key names the
    /// mapped ability that the lists of the weapon in its hand start.
    pub(super) fn ability_presses(&mut self, entity: Entity, records: &[InputRecord]) {
        // A silence or a stun keeps the ability keys from starting anything.
        if !self.player_control(entity).may_cast() {
            return;
        }
        let data = Arc::clone(&self.combat.data);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let player = &mut *player;
        let Some((item, _)) = player.gear.as_ref().and_then(Gear::main_weapon) else {
            return;
        };
        let lists = lists_on(&data, player.gear.as_ref(), item);
        let mapped: Vec<Option<u32>> = (0..nw_messages::MAX_MAPPED_SLOTS)
            .map(|key| ability_of_key(&lists, player.masteries.mapped_to(key)))
            .collect();
        if tracing::enabled!(tracing::Level::DEBUG) {
            let keys: Vec<String> = records
                .iter()
                .flat_map(|record| data.ability_inputs_on(|number| record.input_on(number)))
                .filter(|input| input.starts_with(ABILITY_INPUT_PREFIX))
                .collect();
            if !keys.is_empty() {
                tracing::debug!(
                    player = player.number,
                    item,
                    lists = lists.len(),
                    ?mapped,
                    ?keys,
                    "ability keys"
                );
            }
        }
        player.abilities.press(
            records,
            |key| mapped.get(key).copied().flatten(),
            |record| data.ability_inputs_on(|number| record.input_on(number)),
        );
    }

    /// Keeps the melee shapes of the basic attack `attack` of player `entity` that strike now: a
    /// shape whose clip has a run-time condition strikes while it holds for the player's
    /// abilities, effects and hands ([`MeleeShape::condition`]; Observed: the great axe's heavy
    /// attack has a plain sphere and a `ReaperPass1PullHeavy` pull sphere,
    /// `playermaleanims_2h_meleeattach.adb`). Its grit windows are kept the same way
    /// ([`GritWindow::condition`]: `GRIT_On_Basic_Attacks` is `IfAbilityActive`). The test reads
    /// no ability run: a basic attack is not an action of the ability lists. A player with no
    /// weapon item has no abilities of one: only the shapes and windows without a condition stay.
    ///
    /// [`MeleeShape::condition`]: nw_content::player_attacks::MeleeShape::condition
    /// [`GritWindow::condition`]: nw_content::player_attacks::GritWindow::condition
    pub(super) fn keep_held_shapes(&self, entity: Entity, attack: &mut BasicAttack) {
        if !attack.has_run_time_conditions() {
            return;
        }
        let Some((item, player)) = self.world.get::<Player>(entity).and_then(|player| {
            let (item, _) = player.gear.as_ref().and_then(Gear::main_weapon)?;
            Some((item, player))
        }) else {
            attack.keep_held(|_| false);
            return;
        };
        let holder = PlayerHolder::of(
            (&self.combat.data, &self.content),
            (
                &player.masteries,
                player.gear.as_ref(),
                &player.attributes,
                &player.status_effects,
            ),
            item,
        );
        let world = HolderWorld {
            tags: holder.tags(),
            holder: &holder,
        };
        attack.keep_held(|condition| condition.holds_in(&world));
    }

    /// Runs the ability lists of the weapon in each player's hand at `now_ms`: the status effects
    /// an ability applies go on its player; its casts go to [`SimWorld::cast_ability_spell`]; a
    /// started ability fires the `OnPerform` abilities of its player's curse effects
    /// ([`SimWorld::ability_performed`]).
    /// Gives the hits of the spells; lands the status effects of friendly projectiles due and
    /// runs the spell areas ([`super::spell_areas`]).
    pub(super) fn tick_abilities(
        &mut self,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let data = Arc::clone(&self.combat.data);
        let content = Arc::clone(&self.content);
        let rules = &content.status_effects;
        let server_ms = self.server_ms;
        let mut casts: Vec<(Entity, String, Box<SpellRow>, CastKind)> = Vec::new();
        let mut strikes: Vec<(Entity, Box<BasicAttack>)> = Vec::new();
        // The abilities used and ended this tick, by player (CRC-32 of the lowercase id).
        let mut performed: Vec<(Entity, u32)> = Vec::new();
        let mut ended: Vec<(Entity, u32)> = Vec::new();
        let mut query = self.world.query::<(Entity, &mut Player, Option<&Vitals>)>();
        for (entity, mut player, vitals) in query.iter_mut(&mut self.world) {
            let player = &mut *player;
            // No mana regen while dead (module notes: retail mana held still in 42 deaths).
            if vitals.is_some_and(|vitals| vitals.dead_since_ms.is_some()) {
                player.abilities.mana.hold(now_ms);
            }
            let held = player.gear.as_ref().and_then(Gear::main_weapon);
            let Some((item, _)) = held else {
                continue;
            };
            let lists = lists_on(&data, player.gear.as_ref(), item);
            if lists.is_empty() {
                player.abilities.inputs_read();
                continue;
            }
            let holder = PlayerHolder::of(
                (&data, &content),
                (
                    &player.masteries,
                    player.gear.as_ref(),
                    &player.attributes,
                    &player.status_effects,
                ),
                item,
            );
            let events = player.abilities.tick(&lists, &holder, now_ms, server_ms);
            let number = player.number;
            for event in events {
                match event {
                    AbilityEvent::Effects(effects) => {
                        for effect in effects {
                            player.status_effects.add_by_id(
                                rules,
                                &effect,
                                OWN_EFFECT_POTENCY,
                                number,
                                server_ms,
                            );
                        }
                    }
                    AbilityEvent::Cast {
                        action,
                        spell,
                        kind,
                    } => casts.push((entity, action, spell, kind)),
                    AbilityEvent::Started {
                        ability,
                        frame,
                        action,
                    } => {
                        performed.push((entity, ability));
                        if let Some(play) = data.player_sequences().ability(ability) {
                            let play = play.form(&action, player.slayer.stands());
                            player.slayer.ability_started(
                                ability,
                                &play,
                                super::members::own_state_counter(frame),
                            );
                        }
                    }
                    AbilityEvent::Casting { ability } => {
                        if let Some(play) = data.player_sequences().ability(ability) {
                            player.slayer.ability_cast(ability, play);
                        }
                    }
                    AbilityEvent::Ended { ability } => {
                        player.slayer.ability_ended(ability);
                        ended.push((entity, ability));
                    }
                    AbilityEvent::Strike(attack) => strikes.push((entity, attack)),
                }
            }
        }
        for (entity, attack) in strikes {
            self.start_ability_strike(entity, *attack, now_ms);
        }
        // The `OnPerform` abilities of the curse effects ([`super::afflictions`]) and the
        // held passives' `AbilityTrigger` rows ([`super::passives`]).
        for (entity, ability) in performed {
            self.ability_performed(entity);
            self.performed_passives(entity, (Trigger::Performed, ability), now_ms);
        }
        for (entity, ability) in ended {
            self.performed_passives(entity, (Trigger::AfterPerformed, ability), now_ms);
        }
        let mut results = Vec::new();
        for (entity, action, spell, kind) in casts {
            results.extend(self.cast_ability_spell(entity, &action, &spell, kind, now_ms));
        }
        self.effect_flights_due(now_ms);
        results.extend(self.tick_spell_areas(now_ms));
        results
    }

    /// Casts `spell` of ability action `action` for player `entity` at `now_ms`: a spell with a
    /// projectile flies ([`SimWorld::fire_ability_spell`]), any other opens its area at once
    /// ([`SimWorld::ability_spell_area`]).
    pub(super) fn cast_ability_spell(
        &mut self,
        entity: Entity,
        action: &str,
        spell: &SpellRow,
        kind: CastKind,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let Some(caster) = self.caster(entity) else {
            return Vec::new();
        };
        tracing::debug!(
            player = caster.number,
            action,
            spell = %spell.id,
            ?kind,
            projectile = spell.projectile.is_some(),
            "ability spell cast"
        );
        match spell.projectile {
            Some(projectile) => self.fire_ability_spell(&caster, spell, projectile, now_ms),
            None => {
                self.ability_spell_area(&caster, spell, now_ms);
                Vec::new()
            }
        }
    }

    /// Player `entity` as the caster of a spell.
    fn caster(&self, entity: Entity) -> Option<Caster> {
        let player = self.world.get::<Player>(entity)?;
        let body = self.world.get::<super::Body>(entity)?;
        Some(Caster {
            entity,
            connection: player.connection.clone(),
            number: player.number,
            from: body.motion.position(),
            view: player.view,
            camera: player.camera,
            aim: player.aim,
            lock_target: self
                .world
                .get::<super::Vitals>(entity)
                .and_then(|vitals| vitals.lock_target()),
        })
    }

    /// Fires the `projectile` of `spell` from `caster` along its view at `now_ms` (toward its
    /// locked mob, as a basic shot). The first mob on its line takes the damage row and the
    /// status effects when its targets take enemies; the first other player on it the status
    /// effects when they take friends; both splash over the spell's radius (Inferred: a flying
    /// spell's `Radius` is its impact's). Its secondary spell opens where it ends: on what it
    /// met first, else at its range or the end of its flight (Inferred: no ground under the
    /// line is known).
    fn fire_ability_spell(
        &mut self,
        caster: &Caster,
        spell: &SpellRow,
        projectile: SpellProjectile,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let places = self.attack_places(caster.entity);
        let facing = caster.view.map(|view| view.yaw);
        let splash_m = spell.radius_m.unwrap_or_default();
        let shot = projectile
            .flight
            .map_or(Shot::hit_scan(projectile.range_m), |flight| {
                Shot::projectile(projectile.range_m, projectile.radius_m, flight)
            })
            .with_splash(splash_m);
        let targets = spell.target_types.as_deref().unwrap_or_default();
        // Undying: an ability's shot leaves the aim joint of the body the client's camera shows
        // and flies to the point under the crosshair, as a basic shot does
        // ([`SimWorld::shot_from`], [`SimWorld::shot_aim`]). Before, without an aim point it flew
        // along the camera's angles from the middle of the server's body, under and beside the
        // crosshair (T116, T139).
        let from = self.shot_from(caster.entity, caster.from, facing);
        let mut sighted = places.clone();
        if FRIEND_TARGETS.contains(&targets) {
            sighted.extend(self.friend_places(caster.entity));
        }
        let look = Aim {
            facing,
            pitch: Some(caster.view.map_or(0.0, |view| view.pitch)),
            lock_target: caster.lock_target,
            point: fresh_aim(caster.aim, now_ms),
            camera: caster.camera,
        };
        // Undying (T116): along the camera ray, from its point abreast of the muzzle.
        let Some((from, aim)) = self.shot_aim(&shot, (from, look), &sighted) else {
            return vec![Err(AttackRefusal::NoAim)];
        };
        let takes_enemies = ENEMY_TARGETS.contains(&targets);
        let enemy_row = spell.damage_row.as_deref().filter(|_| takes_enemies);
        // A spell on enemies with status effects and no damage row puts its effects on them.
        let reaches_enemies =
            takes_enemies && (enemy_row.is_some() || !spell.status_effects.is_empty());
        let met_mob = reaches_enemies
            .then(|| first_on_line(&shot, from, aim, &places))
            .flatten();
        let met_friend = (!spell.status_effects.is_empty() && FRIEND_TARGETS.contains(&targets))
            .then(|| {
                let friends = self.friend_places(caster.entity);
                first_on_line(&shot, from, aim, &friends)
            })
            .flatten();
        let mut results = Vec::new();
        let entity = self.shot_entity_of(
            &caster.connection,
            &shot,
            &ShotHit::plain(spell.damage_row.as_deref().unwrap_or_default()),
            (from, aim),
            now_ms,
        );
        let end = reaches_enemies.then(|| self.shot_stop(&shot, (from, aim), met_mob, &places));
        let effects = (!spell.status_effects.is_empty())
            .then_some((spell.status_effects.as_slice(), caster.number));
        match end {
            Some(ShotEnd::Body {
                target: mob,
                flight_s,
            }) => {
                let hit = ShotHit {
                    damage_id: enemy_row,
                    effects,
                    headshot: meets_head(&shot, (from, aim), mob, &places),
                };
                self.launch(
                    &caster.connection,
                    (shot, hit),
                    (mob, entity),
                    (flight_s, (from, aim)),
                    now_ms,
                );
            }
            Some(ShotEnd::Level { stop, flight_s }) => {
                let hit = ShotHit {
                    damage_id: enemy_row,
                    effects,
                    headshot: false,
                };
                self.launch_to_level(
                    &caster.connection,
                    (shot, hit),
                    (stop, entity),
                    flight_s,
                    now_ms,
                );
                results.push(Ok(AttackOutcome::Missed));
            }
            Some(ShotEnd::Free) => results.push(Ok(AttackOutcome::Missed)),
            None => {}
        }
        if let Some((met, flight_s)) = met_friend {
            self.effect_flights.push(EffectFlight {
                target: Entity::from_bits(met),
                effects: spell.status_effects.clone(),
                source: caster.number,
                hit_amount: self.spell_heal_base(caster.entity),
                splash_m,
                land_ms: now_ms.saturating_add(flight_ms(flight_s)),
            });
        }
        if let Some(secondary) = &spell.secondary {
            let (at, flight_s) = self.shot_end(caster, &shot, aim, met_mob, met_friend);
            let area = SpellArea::new(
                caster,
                secondary,
                at,
                now_ms.saturating_add(flight_ms(flight_s)),
                self.spell_heal_base(caster.entity),
            );
            self.open_spell_area(area);
        }
        results
    }

    /// The living players but `caster` and its PvP foes ([`SimWorld::pvp_foes`]), with their
    /// bodies, as a shot meets them (by entity bits).
    fn friend_places(&mut self, caster: Entity) -> Vec<(u64, Position, Capsule)> {
        let mut query = self.world.query::<(Entity, &super::Body, &super::Vitals)>();
        let living: Vec<(Entity, Position)> = query
            .iter(&self.world)
            .filter(|(other, _, vitals)| *other != caster && !vitals.health.is_dead())
            .map(|(other, body, _)| (other, body.motion.position()))
            .collect();
        living
            .into_iter()
            .filter(|(other, _)| !self.pvp_foes(caster, *other))
            .map(|(other, at)| (other.to_bits(), at, PLAYER_CAPSULE))
            .collect()
    }

    /// Where `shot` of `caster` along `aim` ends, and after how long (seconds): at the mob or
    /// player it meets first, else at its end ([`Shot::end`]).
    fn shot_end(
        &mut self,
        caster: &Caster,
        shot: &Shot,
        aim: AimLine,
        met_mob: Option<(u64, f32)>,
        met_friend: Option<(u64, f32)>,
    ) -> (Position, f32) {
        let mob = met_mob.and_then(|(mob, flight_s)| Some((self.target_at(mob)?, flight_s)));
        let friend = met_friend.and_then(|(bits, flight_s)| {
            let at = self
                .world
                .get::<super::Body>(Entity::from_bits(bits))?
                .motion
                .position();
            Some((at, flight_s))
        });
        let first = match (mob, friend) {
            (Some(mob), Some(friend)) => Some(if friend.1 < mob.1 { friend } else { mob }),
            (one, other) => one.or(other),
        };
        first.unwrap_or_else(|| {
            let (distance_m, time_s) = shot.end();
            (ahead_of(caster.from, aim.yaw, distance_m), time_s)
        })
    }

    /// Opens the area `spell` of `caster` at `now_ms` where the caster aims ([`aimed_point`])
    /// ([`super::spell_areas`]), and its secondary spell's area at the same place. Observed in
    /// the data: the Slam upgrade `Spell_Flail_Slam_AOE_Upgrade` holds no status effect, and its
    /// damage over time is its secondary `Spell_Flail_Slam_AOE_DoT`'s `Status_Flail_HexDoT`
    /// (live 2026-11-12: without it the upgraded Slam left no damage over time). Inferred: an
    /// area that flies nowhere opens its secondary where it opens itself, as a projectile's
    /// opens where the projectile ends.
    fn ability_spell_area(&mut self, caster: &Caster, spell: &SpellRow, now_ms: u64) {
        let reach_m = spell.cast_distance_m.unwrap_or_default().max(0.0);
        let at = aimed_point(&*self.ground, caster, reach_m, now_ms);
        let heal_base = self.spell_heal_base(caster.entity);
        self.open_spell_area(SpellArea::new(caster, spell, at, now_ms, heal_base));
        if let Some(secondary) = &spell.secondary {
            self.open_spell_area(SpellArea::new(caster, secondary, at, now_ms, heal_base));
        }
    }

    /// The base of the `HealthModifierDamageBased` heals of the spell effects of player
    /// `caster`: the damage of the weapon in its hand at its gear score (else the config's
    /// weapon, as a hit: [`SimWorld::hit_paced`]). Inferred from the data: Sacred Ground's effect
    /// holds 0.16 and Light's Embrace's 0.8, the shares of the weapon damage their tooltips
    /// name. The spell's damage row is not in it: the heal rows hold a coefficient of 0
    /// (`LifeStaff_SacredGround`, `LifeStaff_LightsEmbrace`, `LifeStaff_DivineEmbrace`), and
    /// with it those heals gave nothing (live 2026-11-10). An effect with `UseHealScalingValue`
    /// takes it times its healer's scaling ([`SimWorld::healer_scaling`]).
    pub(super) fn spell_heal_base(&self, caster: Entity) -> f64 {
        self.held_weapon(caster).map_or_else(
            || self.combat.data.weapon().base_damage,
            |(weapon, gear_score)| weapon.base_damage * weapon_damage_scale(gear_score),
        )
    }

    /// The living players within `radius` of `centre`.
    pub(super) fn players_within(&mut self, centre: Position, radius: f32) -> Vec<Entity> {
        let mut query = self.world.query::<(Entity, &super::Body, &super::Vitals)>();
        query
            .iter(&self.world)
            .filter(|(_, body, vitals)| {
                !vitals.health.is_dead()
                    && body.motion.position().horizontal_distance(centre) <= radius
            })
            .map(|(entity, _, _)| entity)
            .collect()
    }

    /// Puts the spell `effects` of player `source`, whose spell hits for `hit_amount`, on player
    /// `entity`; with `keep_held`, an effect it holds stays as it is. An effect that scales with
    /// its healer (`UseHealScalingValue`) takes `hit_amount` times the healer's scaling
    /// ([`SimWorld::healer_scaling`]).
    pub(super) fn spell_effects_on_player(
        &mut self,
        entity: Entity,
        effects: &[String],
        (source, hit_amount): (u64, f64),
        keep_held: bool,
    ) {
        let content = Arc::clone(&self.content);
        let rules = &content.status_effects;
        let server_ms = self.server_ms;
        let scaled_amount = hit_amount * self.healer_scaling(source);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            for effect in effects {
                if keep_held && holds_effect(&player.status_effects, rules, effect) {
                    continue;
                }
                let amount = if rules
                    .by_id(effect)
                    .is_some_and(|rule| rule.scales_with_healer)
                {
                    scaled_amount
                } else {
                    hit_amount
                };
                player
                    .status_effects
                    .add_spell_effect(rules, effect, source, amount, server_ms);
            }
        }
    }

    /// The multiple of the heals of player `healer` whose effect scales with the healer
    /// (`UseHealScalingValue`): its level and Focus
    /// ([`nw_content::attribute_damage::AttributeDamage::heal_scaling`]) times its outgoing heal
    /// mods ([`StatusEffects::outgoing_heal_scale`]). A mob, or a player not here, heals by the
    /// plain base.
    pub(super) fn healer_scaling(&mut self, healer: u64) -> f64 {
        let Some(entity) = self.player_by_number(healer) else {
            return PLAIN_HEAL_SCALING;
        };
        let Some((level, values)) = self.level_and_attributes(entity) else {
            return PLAIN_HEAL_SCALING;
        };
        let focus = values
            .get(usize::try_from(FOCUS).unwrap_or(usize::MAX))
            .copied()
            .unwrap_or_default();
        let outgoing = self
            .world
            .get::<Player>(entity)
            .map_or(PLAIN_HEAL_SCALING, |player| {
                player
                    .status_effects
                    .outgoing_heal_scale(&self.content.status_effects)
            });
        self.content.attribute_damage.heal_scaling(level, focus) * outgoing
    }

    /// Puts the spell `effects` of player `source` on mob `mob` of this sim (a mob of another
    /// sim holds its effects there: Unknown how retail moves them, so they stay off); with
    /// `keep_held`, an effect it holds stays as it is.
    pub(super) fn spell_effects_on_mob(
        &mut self,
        mob: u64,
        effects: &[String],
        source: u64,
        keep_held: bool,
    ) {
        if effects.is_empty() || self.mobs.get(mob).is_none() {
            return;
        }
        let content = Arc::clone(&self.content);
        let rules = &content.status_effects;
        let server_ms = self.server_ms;
        // Undying (perks1): the caster's abilities lengthen or shorten what it puts on.
        let scales: Vec<f64> = effects
            .iter()
            .map(|effect| {
                rules.by_id(effect).map_or(1.0, |rule| {
                    self.outgoing_duration_scale(source, rule.crc)
                })
            })
            .collect();
        let held = self.mob_effects.entry(mob).or_default();
        for (effect, duration_scale) in effects.iter().zip(scales) {
            if keep_held && holds_effect(held, rules, effect) {
                continue;
            }
            let application = Application {
                potency: OWN_EFFECT_POTENCY,
                duration_scale,
                ..Application::plain(source)
            };
            held.add_named(rules, effect, application, server_ms);
        }
    }

    /// Takes the spell `effects` off player `entity`.
    pub(super) fn clear_spell_effects_on_player(&mut self, entity: Entity, effects: &[String]) {
        let content = Arc::clone(&self.content);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            for crc in effect_crcs(&content.status_effects, effects) {
                player.status_effects.remove(crc);
            }
        }
    }

    /// Takes the spell `effects` off mob `mob`.
    pub(super) fn clear_spell_effects_on_mob(&mut self, mob: u64, effects: &[String]) {
        let content = Arc::clone(&self.content);
        if let Some(held) = self.mob_effects.get_mut(&mob) {
            for crc in effect_crcs(&content.status_effects, effects) {
                held.remove(crc);
            }
        }
    }

    /// Lands the status effects of the friendly projectiles that got to their player at
    /// `now_ms`: on it and the living players within the splash of it.
    fn effect_flights_due(&mut self, now_ms: u64) {
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.effect_flights)
            .into_iter()
            .partition(|flight| now_ms >= flight.land_ms);
        self.effect_flights = later;
        for flight in due {
            let Some(at) = self
                .world
                .get::<super::Body>(flight.target)
                .map(|body| body.motion.position())
            else {
                continue;
            };
            let mut takers = self.players_within(at, flight.splash_m);
            if let Some(source) = self.player_by_number(flight.source) {
                takers.retain(|taker| !self.pvp_foes(source, *taker));
            }
            if !takers.contains(&flight.target) {
                takers.push(flight.target);
            }
            for taker in takers {
                self.spell_effects_on_player(
                    taker,
                    &flight.effects,
                    (flight.source, flight.hit_amount),
                    false,
                );
            }
        }
    }
}

/// An aim point of the input counts for a cast for this long (retail: the point came 1 to 34
/// ms before its spell spawned in 6 casts; a point 21.9 s old was not the spell's place).
/// Inferred: the tick and the cast point of an action add to the retail 34 ms.
const AIM_POINT_MS: u64 = 200;

/// The aim point of the input `aim` (the point, when it came) that counts at `now_ms`.
pub(super) fn fresh_aim(aim: Option<(Position, u64)>, now_ms: u64) -> Option<Position> {
    aim.filter(|(_, came_ms)| now_ms.saturating_sub(*came_ms) <= AIM_POINT_MS)
        .map(|(at, _)| at)
}
/// A look this flat or higher meets no floor within reach (Inferred).
const MIN_AIM_PITCH: f32 = 0.01;
/// The smallest share of a look's length that counts as ground-plane reach: a look almost
/// straight down still gets a line of bounded length (Inferred).
const MIN_LOOK_LEVEL: f32 = 0.1;
/// Halvings of the walk's last step that find where a look enters the terrain: 0.5 m over 2^8
/// is 2 mm (retail's rain opened 0.01 m from the look's meeting with the floor).
const TERRAIN_HALVINGS: u32 = 8;
/// Half of a length.
const HALF: f32 = 0.5;

/// Where the look of a camera at `camera` along `look` first meets the level within
/// `range_m` of the camera: a solid of its structures ([`Ground::first_solid`]) or the terrain
/// ([`super::turrets::ground_along`]), whichever is nearer; `None` when it meets neither.
fn look_meets_level(
    ground: &dyn Ground,
    camera: Position,
    look: AimLine,
    range_m: f32,
) -> Option<Position> {
    let end = point_on(camera, look, range_m);
    let solid = ground.first_solid(camera, end).map(|(at, _)| at);
    let under = |along_m: f32| {
        let at = point_on(camera, look, along_m);
        ground
            .height_at(at.x, at.y)
            .is_some_and(|height| at.z <= height)
    };
    let terrain =
        ground_along(camera, look, range_m, |x, y| ground.height_at(x, y)).map(|along_m| {
            // The walk's step under the terrain: halve the step before it to the entry point.
            let (mut above_m, mut below_m) = ((along_m - GROUND_STEP_M).max(0.0), along_m);
            for _ in 0..TERRAIN_HALVINGS {
                let middle_m = (above_m + below_m) * HALF;
                if under(middle_m) {
                    below_m = middle_m;
                } else {
                    above_m = middle_m;
                }
            }
            point_on(camera, look, below_m)
        });
    let from_camera = |at: &Position| {
        let (dx, dy, dz) = (at.x - camera.x, at.y - camera.y, at.z - camera.z);
        dx * dx + dy * dy + dz * dz
    };
    match (solid, terrain) {
        (Some(solid), Some(terrain)) => Some(if from_camera(&solid) <= from_camera(&terrain) {
            solid
        } else {
            terrain
        }),
        (one, other) => one.or(other),
    }
}

/// Where `caster` aims a spell of reach `reach_m` at `now_ms` on `ground`, never farther than
/// the reach from the caster (Inferred: `CastDistance` is the most a cast goes). Observed in
/// the retail `general-other-01` (11 Sacred Ground and Orb of Protection area spells, their
/// `strtpos`): the aim point of the client's input (row 3) when one came with the cast (0.1 to
/// 0.5 m from the spell in 6 casts); else the point where the look from the camera meets the
/// floor (0.08 to 0.27 m in 3 casts). Rain of Arrows sends no aim point (the retail
/// `Hive_firestaff_and_bow_skill_tree` ledger at 230.128 s: the camera 5.2 m over the
/// caster's floor, the look 0.693 down, the rain 0.01 m from where that look meets the floor):
/// the look meets the level's real ground, its terrain or a solid of its structures
/// ([`look_meets_level`]), not a flat floor at the caster's height (live 2026-11-21: rains on
/// a slope opened where a flat floor would be). A ground with no data under the look falls back
/// to the caster's floor. Before, the area opened the whole reach ahead (Sacred Ground 25 m)
/// and healed nobody (live 2026-11-10); retail's were 1.7 to 20 m from the caster. Without a
/// camera or with a look that meets no floor it is the reach ahead.
fn aimed_point(ground: &dyn Ground, caster: &Caster, reach_m: f32, now_ms: u64) -> Position {
    let within_reach = |at: Position| {
        let distance_m = at.horizontal_distance(caster.from);
        if distance_m <= reach_m || distance_m <= f32::EPSILON {
            return at;
        }
        let share = reach_m / distance_m;
        let (x, y) = (
            caster.from.x + (at.x - caster.from.x) * share,
            caster.from.y + (at.y - caster.from.y) * share,
        );
        Position {
            x,
            y,
            z: ground.floor_at(x, y, at.z).unwrap_or(at.z),
        }
    };
    let yaw = caster.view.map_or(0.0, |view| view.yaw);
    let on_level = |camera: Position, view: LookDir| {
        let look = AimLine {
            yaw: view.yaw,
            pitch: view.pitch,
        };
        let range_m = (reach_m + camera.horizontal_distance(caster.from))
            / view.pitch.cos().max(MIN_LOOK_LEVEL);
        look_meets_level(ground, camera, look, range_m)
    };
    let hit = caster
        .camera
        .zip(caster.view)
        .and_then(|(camera, view)| on_level(camera, view));
    let (at, source) = if let Some(at) = fresh_aim(caster.aim, now_ms) {
        (within_reach(at), "the input's aim point")
    } else if let Some(hit) = hit {
        (within_reach(hit), "the camera's look on the level")
    } else {
        match (caster.camera, caster.view) {
            (Some(camera), Some(view))
                if view.pitch >= MIN_AIM_PITCH && camera.z > caster.from.z =>
            {
                // The pitch is positive down: the look falls `sin(pitch)` per metre.
                let along_m = (camera.z - caster.from.z) / view.pitch.sin() * view.pitch.cos();
                let floor = ahead_of(camera, yaw, along_m);
                (
                    within_reach(Position {
                        z: caster.from.z,
                        ..floor
                    }),
                    "the camera's look on the caster's floor",
                )
            }
            _ => (ahead_of(caster.from, yaw, reach_m), "the reach ahead"),
        }
    };
    // Which source placed the spell, to check each one against retail's spell places (live
    // 2026-11-21: a Rain of Arrows opened 3.8 m from its caster, from a source the log did not
    // name).
    tracing::debug!(
        player = caster.number,
        source,
        distance_m = at.horizontal_distance(caster.from),
        aim_age_ms = ?caster.aim.map(|(_, came_ms)| now_ms.saturating_sub(came_ms)),
        camera = caster.camera.is_some(),
        "spell aimed"
    );
    at
}

/// The point `distance_m` ahead of `from` along `yaw`, at its height.
fn ahead_of(from: Position, yaw: f32, distance_m: f32) -> Position {
    Position {
        x: from.x - yaw.sin() * distance_m,
        y: from.y + yaw.cos() * distance_m,
        z: from.z,
    }
}

/// Whether `held` holds the status effect `effect` (any id `rules` knows).
fn holds_effect(
    held: &super::status_effects::StatusEffects,
    rules: &StatusEffectRules,
    effect: &str,
) -> bool {
    rules.by_id(effect).is_some_and(|rule| held.holds(rule.crc))
}

/// The CRCs of the status effects `effects` that `rules` knows.
fn effect_crcs(rules: &StatusEffectRules, effects: &[String]) -> Vec<u32> {
    effects
        .iter()
        .filter_map(|effect| rules.by_id(effect).map(|rule| rule.crc))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nw_content::player_abilities::{
        AbilityCast, FragmentMarker, FragmentRow, FragmentTransition,
    };
    use nw_content::player_attacks::Flight;
    use nw_content::status_effects::{EffectSourceRow, StatusEffectSource};
    use nw_formats::mannequin::{AbilityUse, TagActivity};
    use nw_messages::InputSlots;

    use super::*;
    use crate::combat::test_support::TEST_SWORD_DAMAGE;
    use crate::mobs::mob_entity;
    use crate::world::tests::{CELL_M, NOW, join, table, test_spawn, tick, world_with_spawns};

    #[test]
    fn a_first_own_state_gets_each_keys_whole_map_with_the_running_cooldowns() {
        const SERVER_MS: u64 = 1_000_000;
        const TRIP: u32 = 11;
        const SLAM: u32 = 12;
        const BLAST: u32 = 13;
        let end_us = (SERVER_MS + 5_000) * US_PER_MS;
        let start_us = (SERVER_MS - 1_000) * US_PER_MS;
        let mut run = AbilityRun::default();
        run.restore_cooldowns(
            &[
                PlayerAbilityCooldown {
                    ability: SLAM,
                    key: 1,
                    start_us,
                    end_us,
                },
                PlayerAbilityCooldown {
                    ability: BLAST,
                    key: 2,
                    start_us,
                    end_us: start_us + 1,
                },
            ],
            (0, SERVER_MS - 2_000),
        );
        let maps = run.whole_cooldown_maps(&[TRIP, SLAM, BLAST], SERVER_MS);
        let idle = |ability| AbilityCooldown {
            ability,
            end_us: NO_COOLDOWN_US,
            start_us: NO_COOLDOWN_US,
        };
        assert_eq!(maps[0], [idle(TRIP), idle(SLAM), idle(BLAST)]);
        assert_eq!(
            maps[1],
            [
                idle(TRIP),
                AbilityCooldown {
                    ability: SLAM,
                    end_us,
                    start_us,
                },
                idle(BLAST)
            ],
            "the running cooldown in its key's map"
        );
        assert_eq!(
            maps[2],
            [idle(TRIP), idle(SLAM), idle(BLAST)],
            "an ended one is idle"
        );
        assert!(
            run.take_cooldown_changes().is_empty(),
            "the maps carry the changes"
        );
    }

    const SMITE: &str = "Ability_Life_Staff_Smite";
    /// The upgrade the test staff holder has.
    const UPGRADE: &str = "Upgrade_LifeStaff_Smite";
    const FOLLOW_UP: &str = "Smite_Cast";
    const MARKER: &str = "Magic_IsReadying_Smite";
    const COOLDOWN_MS: u64 = 4_000;
    const COST: f32 = 16.0;
    const FRAGMENT_MS: u64 = 1_000;
    const MARKER_START_MS: u64 = 200;
    const SERVER_MS: u64 = 846_279_677_606;
    /// The input value and bit of ability key 1 (402 = 6 x 64 + 18).
    const KEY_1: (usize, u32) = (6, 18);
    /// Yaw toward -x.
    const FACING_WEST: f32 = std::f32::consts::FRAC_PI_2;
    const MOB_X: f32 = CELL_M / 2.0;
    const CASTER_X: f32 = MOB_X + 10.0;
    /// A row of the test combat data.
    const DAMAGE_ROW: &str = "1H_Sword_Attack1";
    const BOLT_RANGE_M: f32 = 40.0;
    const BOLT_RADIUS_M: f32 = 0.15;
    const BOLT_SPEED_MPS: f32 = 30.0;
    const BOLT_LIFETIME_S: f32 = 2.0;
    /// The second mob stands this far east of the first, nearer the caster.
    const SPLASH_GAP_M: f32 = 1.5;
    /// To the near mob (10 - 1.5 m) at 30 m/s, and a little.
    const BOLT_FLIGHT_MS: u64 = 300;
    const SPLASH_M: f32 = 3.0;
    const FAR_M: f32 = 6.0;
    /// After the hit interval of the first bolt.
    const LATER_MS: u64 = 5_000;
    const TICK_MS: u64 = 33;
    const FOCUS_MAX_MANA_SHARE: f64 = 0.1;
    const FOCUS_COOLDOWN_SHARE: f64 = -0.03;
    const FOCUS_MANA_MAX: f32 = 110.0;
    /// [`COOLDOWN_MS`] x 0.97.
    const FOCUS_COOLDOWN_MS: u64 = 3_880;
    const GROUND: &str = "Status_Ability_Lifestaff_SacredGround";
    const GROUND_EFFECT_S: f64 = 30.0;
    /// Sacred Ground's `Duration`.
    const GROUND_MS: i64 = 12_000;
    /// To the mob (10 m) at 30 m/s, and a little.
    const BOLT_TO_FAR_MS: u64 = 340;

    struct Staff;

    impl Holder for Staff {
        fn tags(&self) -> Vec<&str> {
            vec!["MagicStaff", "Heal"]
        }

        fn has_effect(&self, _: &str) -> bool {
            false
        }

        fn item_in_slot(&self, _: &str) -> bool {
            true
        }

        fn ability_active(&self, ability: &str) -> bool {
            ability == UPGRADE
        }

        fn stats(&self) -> AbilityStats {
            AbilityStats::default()
        }
    }

    fn spell() -> SpellRow {
        SpellRow {
            id: "LifeStaff_Smite".to_owned(),
            types: None,
            shape: Some("Sphere".to_owned()),
            radius_m: Some(3.0),
            cast_distance_m: Some(20.0),
            duration_ms: Some(500),
            damage_row: None,
            status_effects: Vec::new(),
            target_types: Some("Enemy".to_owned()),
            mana_cost: Some(COST),
            projectile: None,
            clear_on_exit: false,
            clear_on_end: false,
            secondary: None,
        }
    }

    /// Smite: a start action on its key (mana, no cooldown, the staff's tag) that starts the
    /// cooldown, and a follow-up while the start's fragment plays that casts at its marker.
    fn list() -> AbilityList {
        let start = ListAction {
            charge_take: None,
            move_clears: Vec::new(),
            group_clears: Vec::new(),
            name: SMITE.to_owned(),
            fragment: SMITE.to_owned(),
            activation: Some(Condition::All(vec![
                Condition::AbilityMove {
                    ability: SMITE.to_owned(),
                    back_ticks: 0,
                },
                Condition::ManaCost {
                    cost: "LifeStaff_Smite".to_owned(),
                    compare: ManaCompare::AtLeast,
                },
                Condition::Not(Box::new(Condition::Cooldown(SMITE.to_owned()))),
                Condition::Tag("Heal".to_owned()),
            ])),
            deactivation: None,
            tag_activities: vec![TagActivity {
                condition: Condition::True,
                cases: Vec::new(),
                default: Some(TagCase {
                    tag: "AttackAction".to_owned(),
                    on_enter: TagChange::Set,
                    on_exit: TagChange::Unset,
                    delay_ms: 0,
                }),
            }],
            ability: Some(AbilityUse {
                move_name: Some(SMITE.to_owned()),
                mana_cost: Some("LifeStaff_Smite".to_owned()),
                needs_ready: vec![SMITE.to_owned()],
                performs: vec![SMITE.to_owned()],
                starts_cooldowns: vec![SMITE.to_owned()],
                applies_on_enter: vec!["Smite_Self".to_owned()],
            }),
            casts: Vec::new(),
        };
        let follow_up = ListAction {
            charge_take: None,
            move_clears: Vec::new(),
            group_clears: Vec::new(),
            name: FOLLOW_UP.to_owned(),
            fragment: String::new(),
            activation: Some(Condition::All(vec![
                Condition::FragmentPlaying(Some(SMITE.to_owned())),
                Condition::Tag("AttackAction".to_owned()),
            ])),
            deactivation: Some(Condition::Not(Box::new(Condition::FragmentPlaying(Some(
                SMITE.to_owned(),
            ))))),
            tag_activities: Vec::new(),
            ability: None,
            casts: vec![AbilityCast {
                condition: Condition::Marker(MARKER.to_owned()),
                kind: CastKind::Raycast,
                spell: spell(),
            }],
        };
        AbilityList {
            weapon_classes: vec!["LifeStaff".to_owned()],
            actions: vec![start, follow_up],
            fragments: vec![FragmentRow {
                name: SMITE.to_owned(),
                tags: Vec::new(),
                scopes: Vec::new(),
                length_ms: FRAGMENT_MS,
                loops: false,
                markers: vec![FragmentMarker {
                    name: MARKER.to_owned(),
                    start_ms: MARKER_START_MS,
                    end_ms: Some(FRAGMENT_MS),
                }],
                transitions: Vec::new(),
                hit: None,
                casts: Vec::new(),
            }],
            cooldowns_ms: BTreeMap::from([(SMITE.to_owned(), COOLDOWN_MS)]),
            mana_costs: BTreeMap::from([("LifeStaff_Smite".to_owned(), COST)]),
            tag_groups: Vec::new(),
        }
    }

    pub(super) fn key_1(frame: u16) -> InputRecord {
        let mut values = vec![0_u64; KEY_1.0 + 1];
        values[KEY_1.0] = 1 << KEY_1.1;
        InputRecord {
            u16_after_mask: frame,
            slots: InputSlots {
                values,
                ..InputSlots::default()
            },
            ..InputRecord::default()
        }
    }

    pub(super) fn no_inputs(_: &InputRecord) -> Vec<String> {
        Vec::new()
    }

    fn mapped(key: usize) -> Option<u32> {
        (key == 0).then(|| lowercase_crc32(SMITE))
    }

    /// How many abilities `events` start.
    fn starts(events: &[AbilityEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, AbilityEvent::Started { .. }))
            .count()
    }

    /// A pressed ability's action ends: its animation ends with it, once.
    /// `playermaletags.xml` (build 25810808): one value of the tag state holds the `Aiming`
    /// group, so a tag of it that goes on takes the other's place; the bow's aims clear the
    /// group as they stop (`ClearMannequinTagGroup`), and a tag of no group stays.
    #[test]
    fn a_tag_takes_the_place_of_its_group_and_a_group_clear_takes_the_group_off() {
        const AIMING: &str = "Aiming";
        const AIM: &str = "Aim";
        const PENETRATING_AIM: &str = "PenetratingAim";
        const DOWN_SIGHTS: &str = "AimDownSights";
        let group = TagGroup {
            name: AIMING.to_owned(),
            tags: vec![AIM.to_owned(), PENETRATING_AIM.to_owned()],
        };
        let mut run = AbilityRun::default();
        run.change_tag(PENETRATING_AIM, TagChange::Set, Some(&group));
        run.change_tag(DOWN_SIGHTS, TagChange::Set, None);
        run.change_tag(AIM, TagChange::Set, Some(&group));
        assert_eq!(run.tags_on, [DOWN_SIGHTS, AIM]);
        let mut aiming = list();
        aiming.tag_groups = vec![group];
        let aim = ListAction {
            group_clears: vec![GroupClear {
                group: AIMING.to_owned(),
                on_enter: false,
                on_exit: true,
            }],
            ..aiming.actions[0].clone()
        };
        run.clear_groups(&aiming, &aim, |clear| clear.on_enter);
        assert_eq!(run.tags_on, [DOWN_SIGHTS, AIM], "no clear as it starts");
        run.clear_groups(&aiming, &aim, |clear| clear.on_exit);
        assert_eq!(run.tags_on, [DOWN_SIGHTS]);
    }

    /// Net Shot and Social Distancing start their upper-body action while the forward key, or a
    /// side key without the back key, is down (`IfAnalogInput`), else the full-body one.
    #[test]
    fn the_move_keys_pick_the_upper_body_action() {
        const UPPER: &str = "Smite_UB";
        let mut list = list();
        let mut upper = list.actions[0].clone();
        upper.name = UPPER.to_owned();
        upper.activation = Some(Condition::All(vec![
            upper.activation.take().expect("start"),
            Condition::Other(ANALOG_INPUT_TEST.to_owned()),
        ]));
        list.actions.insert(0, upper);
        let started = |keys: &[&str]| {
            let keys: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
            let mut run = AbilityRun::default();
            run.press(&[key_1(10)], mapped, |_| keys.clone());
            run.tick(&[&list], &Staff, 0, SERVER_MS)
                .into_iter()
                .find_map(|event| match event {
                    AbilityEvent::Started { action, .. } => Some(action),
                    _ => None,
                })
                .expect("started")
        };
        assert_eq!(started(&[MOVE_FORWARD_INPUT]), UPPER);
        assert_eq!(started(&[MOVE_FORWARD_INPUT, MOVE_BACK_INPUT]), UPPER);
        assert_eq!(started(&["moveleft"]), UPPER);
        assert_eq!(started(&["move_right", MOVE_BACK_INPUT]), SMITE);
        assert_eq!(started(&[MOVE_BACK_INPUT]), SMITE);
        assert_eq!(started(&[]), SMITE);
    }

    /// The client gets a cooldown at the end of its action's startup, starting then; the
    /// ability is held from the press on. An action without a startup sends it at once.
    #[test]
    fn a_cooldown_reaches_the_client_at_the_end_of_the_startup() {
        const STARTUP_MS: u64 = 300;
        let mut list = list();
        list.fragments[0].markers.push(FragmentMarker {
            name: STARTUP_MARKER.to_owned(),
            start_ms: 0,
            end_ms: Some(STARTUP_MS),
        });
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        assert_eq!(starts(&run.tick(&[&list], &Staff, 0, SERVER_MS)), 1);
        assert!(run.take_cooldown_changes().is_empty(), "not at the press");
        assert!(
            run.cooldowns
                .iter()
                .any(|cooldown| cooldown.ability == lowercase_crc32(SMITE)),
            "held from the press"
        );
        run.tick(&[&list], &Staff, STARTUP_MS - TICK_MS, SERVER_MS);
        assert!(run.take_cooldown_changes().is_empty());
        run.tick(&[&list], &Staff, STARTUP_MS, SERVER_MS);
        let changes = run.take_cooldown_changes();
        assert_eq!(changes.len(), 1);
        let (_, cooldown) = changes[0];
        assert_eq!(cooldown.start_us, (SERVER_MS + STARTUP_MS) * US_PER_MS);
        assert_eq!(cooldown.end_us, cooldown.start_us + COOLDOWN_MS * US_PER_MS);
        assert_eq!(startup_ms(&list, &list.actions[1]), 0, "no startup: at once");
    }

    #[test]
    fn an_ability_ends_when_its_action_stops() {
        let list = list();
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        run.tick(&[&list], &Staff, 0, SERVER_MS);
        let ended = |events: Vec<AbilityEvent>| {
            events
                .into_iter()
                .filter(|event| matches!(event, AbilityEvent::Ended { .. }))
                .collect::<Vec<_>>()
        };
        assert!(ended(run.tick(&[&list], &Staff, 100, SERVER_MS)).is_empty());
        assert_eq!(
            ended(run.tick(&[&list], &Staff, FRAGMENT_MS, SERVER_MS)),
            [AbilityEvent::Ended {
                ability: lowercase_crc32(SMITE)
            }]
        );
        assert!(ended(run.tick(&[&list], &Staff, FRAGMENT_MS + 100, SERVER_MS)).is_empty());
    }

    /// The spells `events` cast, by id.
    fn cast_ids(events: &[AbilityEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                AbilityEvent::Cast { spell, .. } => Some(spell.id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Ice Spikes' fragment casts its spell by a `CAGE-CastSpell` clip at 200 ms, one of two by
    /// condition: the clip whose condition holds casts once per play, at its start.
    #[test]
    fn a_cast_clip_casts_its_spell_once_at_its_start_when_its_condition_holds() {
        const CLIP_MS: u64 = 200;
        let mut list = list();
        let spell_of = |id: &str| SpellRow {
            id: id.to_owned(),
            mana_cost: None,
            ..spell()
        };
        list.fragments[0].casts = vec![
            nw_content::player_abilities::ClipCast {
                start_ms: CLIP_MS,
                condition: Some(Condition::Tag("Heal".to_owned())),
                spell: spell_of("Spikes"),
            },
            nw_content::player_abilities::ClipCast {
                start_ms: CLIP_MS,
                condition: Some(Condition::Tag("Reach".to_owned())),
                spell: spell_of("Spikes_Reach"),
            },
        ];
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        let mut cast = Vec::new();
        for now_ms in (0..FRAGMENT_MS / TICK_MS).map(|tick| tick * TICK_MS) {
            // The follow-up's own marker cast (Smite) is not a clip's.
            let mut ids = cast_ids(&run.tick(&[&list], &Staff, now_ms, SERVER_MS));
            ids.retain(|id| *id != spell().id);
            if !ids.is_empty() {
                cast.push((now_ms, ids));
            }
        }
        assert_eq!(cast, [(231, vec!["Spikes".to_owned()])]);
    }

    /// A Mannequin marker test is case blind: `IceMagic_IceStorm_Cast` tests
    /// `Magic_IsReady_IceStorm` and the storm's fragments set `Magic_IsReady_Icestorm`.
    #[test]
    fn a_marker_test_is_case_blind() {
        let mut list = list();
        list.actions[1].casts[0].condition = Condition::Marker(MARKER.to_uppercase());
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        let mut cast = Vec::new();
        for now_ms in (0..FRAGMENT_MS / TICK_MS).map(|tick| tick * TICK_MS) {
            cast.extend(cast_ids(&run.tick(&[&list], &Staff, now_ms, SERVER_MS)));
        }
        assert_eq!(cast, [spell().id]);
    }

    /// Ice Pylon: its cooldown action waits for `IfOwnershipMessageReceived`, which holds once
    /// a cast clip of the chain cast; the second cooldown action does not start it again.
    #[test]
    fn the_ownership_test_holds_after_a_cast_clip_and_the_cooldown_starts_once() {
        const CLIP_MS: u64 = 600;
        let mut list = list();
        list.actions[0].ability.as_mut().unwrap().starts_cooldowns.clear();
        list.fragments[0].casts = vec![nw_content::player_abilities::ClipCast {
            start_ms: CLIP_MS,
            condition: None,
            spell: SpellRow {
                id: "Pylon".to_owned(),
                mana_cost: None,
                ..spell()
            },
        }];
        let bookkeeping = |name: &str, activation: Condition| ListAction {
            charge_take: None,
            move_clears: Vec::new(),
            group_clears: Vec::new(),
            name: name.to_owned(),
            fragment: String::new(),
            activation: Some(activation),
            deactivation: Some(Condition::Not(Box::new(Condition::FragmentPlaying(Some(
                SMITE.to_owned(),
            ))))),
            tag_activities: Vec::new(),
            ability: Some(AbilityUse {
                move_name: None,
                mana_cost: None,
                needs_ready: Vec::new(),
                performs: Vec::new(),
                starts_cooldowns: vec![SMITE.to_owned()],
                applies_on_enter: Vec::new(),
            }),
            casts: Vec::new(),
        };
        list.actions.push(bookkeeping(
            "Pylon_Cooldown",
            Condition::All(vec![
                Condition::FragmentPlaying(Some(SMITE.to_owned())),
                Condition::Other(OWNERSHIP_TEST.to_owned()),
            ]),
        ));
        list.actions.push(bookkeeping(
            "Pylon_Cooldown2",
            Condition::Cooldown(SMITE.to_owned()),
        ));
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        let mut started = Vec::new();
        for now_ms in (0..FRAGMENT_MS / TICK_MS).map(|tick| tick * TICK_MS) {
            run.tick(&[&list], &Staff, now_ms, SERVER_MS);
            if !run.take_cooldown_changes().is_empty() {
                started.push(now_ms);
            }
        }
        // The clip casts at the end of the 627 ms tick; the test holds from the next one.
        assert_eq!(started, [660]);
    }

    /// A pressed ability whose fragment ends in a loop (the fire staff's
    /// `Ability_Fire_Staff_Speed_Loop`: `elm_fire_stf_dash_loop` loops from 0 s, and its action
    /// stops when the fragment is done) plays past any length; it goes on until its transition
    /// holds, here on the key's release, and the ability ends when the action it moved on to
    /// is done. Before, a loop was 0 ms long and its action stopped at its first tick.
    #[test]
    fn a_looping_fragment_plays_its_action_until_a_transition_moves_it_on() {
        const RELEASE: &str = "ability1_release";
        const STOP: &str = "Smite_Stop";
        const HELD_MS: u64 = 20_000;
        const RELEASE_FRAME: u16 = 600;
        let mut list = list();
        list.fragments[0].length_ms = 0;
        list.fragments[0].loops = true;
        list.fragments[0].transitions = vec![FragmentTransition {
            to: TransitionTo::Action(STOP.to_owned()),
            input: Some(RELEASE.to_owned()),
            condition: None,
            start_ms: 0,
            end_ms: None,
            buffer_start_ms: None,
        }];
        list.actions.push(ListAction {
            charge_take: None,
            move_clears: Vec::new(),
            group_clears: Vec::new(),
            name: STOP.to_owned(),
            fragment: STOP.to_owned(),
            activation: None,
            deactivation: None,
            tag_activities: Vec::new(),
            ability: None,
            casts: Vec::new(),
        });
        list.fragments.push(FragmentRow {
            name: STOP.to_owned(),
            tags: Vec::new(),
            scopes: Vec::new(),
            length_ms: FRAGMENT_MS,
            loops: false,
            markers: Vec::new(),
            transitions: Vec::new(),
            hit: None,
            casts: Vec::new(),
        });
        let ended = |events: &[AbilityEvent]| {
            events
                .iter()
                .any(|event| matches!(event, AbilityEvent::Ended { .. }))
        };
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        assert!(!ended(&run.tick(&[&list], &Staff, 0, SERVER_MS)));
        for now_ms in (1..=HELD_MS / TICK_MS).map(|tick| tick * TICK_MS) {
            assert!(
                !ended(&run.tick(&[&list], &Staff, now_ms, SERVER_MS)),
                "the loop still plays at {now_ms} ms"
            );
        }
        assert!(
            run.running.iter().any(|running| running.action == 0),
            "the loop's action runs"
        );
        let release = InputRecord {
            u16_after_mask: RELEASE_FRAME,
            ..InputRecord::default()
        };
        run.press(&[release], mapped, |_| vec![RELEASE.to_owned()]);
        let released_ms = HELD_MS + TICK_MS;
        assert!(!ended(&run.tick(&[&list], &Staff, released_ms, SERVER_MS)));
        let stop = list.actions.len() - 1;
        assert!(
            run.running.iter().any(|running| running.action == stop)
                && !run.running.iter().any(|running| running.action == 0),
            "the release moved the loop on: {:?}",
            run.running
        );
        assert!(
            ended(&run.tick(&[&list], &Staff, released_ms + FRAGMENT_MS, SERVER_MS)),
            "the ability ends with the action it moved on to"
        );
    }

    /// The Smite list whose start fragment has two entries, as the bow's ready fragment has
    /// (`player_bow.adb`, build 25810808: `Bow_ReadyWeapon_UpperBody` goes on to the plain aim in
    /// its `Bow` entry and to Penetrating Shot's aim in its `Bow+PenetratingAim` one): the
    /// default entry goes on to `PLAIN_AIM` at 100 ms, the `AttackAction` entry (the tag the
    /// start action sets) to `ABILITY_AIM` and shows the ability's aim view. The default entry is
    /// the first of the table.
    fn list_with_entries() -> (AbilityList, usize, usize) {
        const PLAIN_AIM: &str = "Smite_PlainAim";
        const ABILITY_AIM: &str = "Smite_AbilityAim";
        const TRANSITION_MS: u64 = 100;
        let mut list = list();
        let to = |action: &str| FragmentTransition {
            to: TransitionTo::Action(action.to_owned()),
            input: None,
            condition: None,
            start_ms: TRANSITION_MS,
            end_ms: None,
            buffer_start_ms: None,
        };
        list.fragments[0].transitions = vec![to(PLAIN_AIM)];
        let mut tagged = list.fragments[0].clone();
        tagged.tags = vec!["AttackAction".to_owned()];
        tagged.transitions = vec![to(ABILITY_AIM)];
        tagged.markers.push(FragmentMarker {
            name: ABILITY_AIM_MARKER.to_owned(),
            start_ms: 0,
            end_ms: None,
        });
        list.fragments.push(tagged);
        for name in [PLAIN_AIM, ABILITY_AIM] {
            list.actions.push(ListAction {
                charge_take: None,
                move_clears: Vec::new(),
                group_clears: Vec::new(),
                name: name.to_owned(),
                fragment: name.to_owned(),
                activation: None,
                deactivation: None,
                tag_activities: Vec::new(),
                ability: None,
                casts: Vec::new(),
            });
            list.fragments.push(FragmentRow {
                name: name.to_owned(),
                tags: Vec::new(),
                scopes: Vec::new(),
                length_ms: FRAGMENT_MS,
                loops: false,
                markers: Vec::new(),
                transitions: Vec::new(),
                hit: None,
                casts: Vec::new(),
            });
        }
        let plain = list.actions.len() - 2;
        (list, plain, plain + 1)
    }

    /// The running action of `run` moved on by the start fragment's entry: `plain` or `ability`.
    fn moved_on_to(run: &AbilityRun, (plain, ability): (usize, usize)) -> Option<usize> {
        run.running
            .iter()
            .map(|running| running.action)
            .find(|action| *action == plain || *action == ability)
    }

    /// A fragment plays the entry of the tag state: the start action sets `AttackAction`, so its
    /// fragment goes on as its `AttackAction` entry says, and without the tag as its default
    /// entry says. Before, the table held one entry per fragment and the server read the first,
    /// so the bow's ready step went on to the plain aim and no ability shot was fired (live
    /// 2026-11-19).
    #[test]
    fn a_fragment_plays_the_entry_of_the_tag_state() {
        let (list, plain, ability) = list_with_entries();
        let run_to = |list: &AbilityList| {
            let mut run = AbilityRun::default();
            run.press(&[key_1(10)], mapped, no_inputs);
            for now_ms in (0..=4).map(|tick| tick * TICK_MS) {
                run.tick(&[list], &Staff, now_ms, SERVER_MS);
            }
            moved_on_to(&run, (plain, ability))
        };
        assert_eq!(run_to(&list), Some(ability));
        let mut untagged = list.clone();
        untagged.actions[0].tag_activities.clear();
        assert_eq!(run_to(&untagged), Some(plain), "the default entry");
    }

    /// The run aims while the entry of a running action's fragment sets the ability's aim
    /// marker, and stops aiming when the action moves on to a fragment without it.
    #[test]
    fn the_run_aims_while_a_fragment_entry_shows_the_ability_aim() {
        let (list, plain, ability) = list_with_entries();
        let mut run = AbilityRun::default();
        assert!(!run.aims(), "no tick yet");
        run.press(&[key_1(10)], mapped, no_inputs);
        run.tick(&[&list], &Staff, 0, SERVER_MS);
        assert!(run.aims(), "the start's tagged entry shows the aim");
        for now_ms in (1..=4).map(|tick| tick * TICK_MS) {
            run.tick(&[&list], &Staff, now_ms, SERVER_MS);
        }
        assert_eq!(moved_on_to(&run, (plain, ability)), Some(ability));
        assert!(!run.aims(), "the aim action's fragment has no aim marker");
    }

    /// An action that clears its ability's press as it starts (`Bow_Penetrating_Ready`:
    /// `ClearActiveAbilityMoveInput` of `Ability_Bow_PenetratingShot`, `OnEnter="Clear"`) leaves
    /// the press naming its ability to no test, so the aim that follows waits for a click or a
    /// new press; a new press names it again. Before, the press that readied Penetrating Shot
    /// still held the aim's `IfActiveAbilityMoveName BackTicks="15"` when the aim started.
    #[test]
    fn a_cleared_press_names_its_ability_to_no_test() {
        const BACK_TICKS: u32 = 20;
        let pressed_after = |list: &AbilityList, frames: &[u16]| {
            let mut run = AbilityRun::default();
            for (step, frame) in frames.iter().enumerate() {
                run.press(&[key_1(*frame)], mapped, no_inputs);
                let now_ms = u64::try_from(step).expect("steps") * TICK_MS;
                run.tick(&[list], &Staff, now_ms, SERVER_MS);
            }
            let tags = Staff.tags();
            let lists = [list];
            let world = run.world(&lists, list, &Staff, &tags, None, TICK_MS);
            world.ability_move(SMITE, BACK_TICKS)
        };
        let plain = list();
        assert!(pressed_after(&plain, &[10]), "a press counts");
        let mut clearing = list();
        clearing.actions[0].move_clears = vec![MoveClear {
            ability: SMITE.to_owned(),
            on_enter: true,
            on_exit: false,
        }];
        assert!(!pressed_after(&clearing, &[10]), "the start cleared it");
        assert!(pressed_after(&clearing, &[10, 11]), "a new press counts");
    }

    /// The test sword's light attack, as the hit of an ability fragment.
    fn fragment_hit() -> BasicAttack {
        crate::combat::test_support::test_player_attacks()
            .stance(nw_content::player_attacks::stance_key(
                crate::combat::test_support::TEST_SWORD_STANCE,
            ))
            .and_then(|stance| stance.light.clone())
            .expect("light attack")
    }

    /// The damage rows of the hits that `events` strike.
    pub(super) fn strikes(events: &[AbilityEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                AbilityEvent::Strike(attack) => Some(attack.damage_row.clone()),
                _ => None,
            })
            .collect()
    }

    /// The pressed ability's action strikes the hit of its fragment once, as it starts; an
    /// action that plays no pressed ability (the follow-up) strikes nothing, though its fragment
    /// holds a hit too.
    #[test]
    fn the_pressed_ability_strikes_its_fragment_hit_once() {
        const FOLLOW_UP_FRAGMENT: &str = "Smite_FollowUp";
        let mut list = list();
        list.fragments[0].hit = Some(fragment_hit());
        list.actions[1].fragment = FOLLOW_UP_FRAGMENT.to_owned();
        list.fragments.push(FragmentRow {
            name: FOLLOW_UP_FRAGMENT.to_owned(),
            ..list.fragments[0].clone()
        });
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        let first = run.tick(&[&list], &Staff, 0, SERVER_MS);
        assert_eq!(strikes(&first), [fragment_hit().damage_row]);
        let later: Vec<String> = (1..=FRAGMENT_MS / TICK_MS)
            .flat_map(|tick| strikes(&run.tick(&[&list], &Staff, tick * TICK_MS, SERVER_MS)))
            .collect();
        assert!(later.is_empty(), "once, and not the follow-up's: {later:?}");
    }

    /// The flail's Arcane Smite (`Ability_Flail_Slam`, `playermaleanims_1h_meleeattach.adb`): a
    /// 2.75 m sphere of `1H_Flail_Ability_Slam` while `Slam_Upgrade_Standard_Damage` holds, a
    /// 2.75 m sphere of `1H_Flail_Ability_Slam_Stagger` while `Slam_Upgrade_KiteShield_Stagger`
    /// holds (the slam on, its second upgrade on and a kite shield in the hand). The strike keeps
    /// the shape whose condition holds for the holder.
    #[test]
    fn the_slam_strikes_its_standard_sphere_and_with_a_kite_shield_its_stagger_sphere() {
        use nw_content::player_attacks::{MeleeShape, ShapeKind};
        const SLAM: &str = "Ability_Flail_Slam";
        const UPGRADE_2: &str = "Upgrade_Flail_Slam_Upgrade2";
        const KITE_SHIELD: &str = "KiteShield";
        const STANDARD_ROW: &str = "1H_Flail_Ability_Slam";
        const STAGGER_ROW: &str = "1H_Flail_Ability_Slam_Stagger";
        const SLAM_RADIUS_M: f32 = 2.75;
        struct Flail {
            kite_shield: bool,
        }
        impl Holder for Flail {
            fn tags(&self) -> Vec<&str> {
                // "Heal": the tag that the activation of the test list's action needs.
                vec!["1H_Melee", "Flail", "Heal"]
            }
            fn has_effect(&self, _: &str) -> bool {
                false
            }
            fn item_in_slot(&self, _: &str) -> bool {
                true
            }
            fn ability_active(&self, ability: &str) -> bool {
                [SLAM, UPGRADE_2, UPGRADE].contains(&ability)
            }
            fn required_equipment(&self, classes: &[String]) -> bool {
                self.kite_shield && classes.iter().any(|class| class == KITE_SHIELD)
            }
            fn stats(&self) -> AbilityStats {
                AbilityStats::default()
            }
        }
        let kite = || Condition::RequiredEquipment(vec![KITE_SHIELD.to_owned()]);
        let active = |ability: &str| Condition::AbilityActive(ability.to_owned());
        let standard = Condition::All(vec![
            active(SLAM),
            Condition::Any(vec![
                Condition::Not(Box::new(Condition::All(vec![active(UPGRADE_2)]))),
                Condition::Not(Box::new(Condition::All(vec![kite()]))),
            ]),
        ]);
        let stagger = Condition::All(vec![active(SLAM), active(UPGRADE_2), kite()]);
        let sphere = |row: Option<&str>, condition: Condition| MeleeShape {
            window_ms: [0, FRAGMENT_MS],
            shape: ShapeKind::Sphere {
                radius_m: SLAM_RADIUS_M,
            },
            step_ms: 0.0,
            poses: vec![nw_formats::rigid::Rigid::translation([0.0; 3])],
            damage_row: row.map(str::to_owned),
            condition: Some(condition),
        };
        let mut list = list();
        list.fragments[0].hit = Some(BasicAttack {
            damage_row: STANDARD_ROW.to_owned(),
            hit: AttackHit::Melee {
                window_ms: [0, FRAGMENT_MS],
                homing: None,
                shapes: vec![sphere(None, standard), sphere(Some(STAGGER_ROW), stagger)],
            },
            ..fragment_hit()
        });
        let struck = |holder: &Flail| {
            let mut run = AbilityRun::default();
            run.press(&[key_1(10)], mapped, no_inputs);
            run.tick(&[&list], holder, 0, SERVER_MS)
                .into_iter()
                .find_map(|event| match event {
                    AbilityEvent::Strike(attack) => Some(*attack),
                    _ => None,
                })
                .expect("a strike")
        };
        let rows = |attack: &BasicAttack| match &attack.hit {
            AttackHit::Melee { shapes, .. } => shapes
                .iter()
                .map(|shape| {
                    assert_eq!(
                        shape.shape,
                        ShapeKind::Sphere {
                            radius_m: SLAM_RADIUS_M
                        }
                    );
                    shape
                        .damage_row
                        .clone()
                        .unwrap_or_else(|| attack.damage_row.clone())
                })
                .collect::<Vec<_>>(),
            other => panic!("a melee hit: {other:?}"),
        };
        assert_eq!(
            rows(&struck(&Flail { kite_shield: false })),
            [STANDARD_ROW],
            "without a kite shield: the standard sphere"
        );
        assert_eq!(
            rows(&struck(&Flail { kite_shield: true })),
            [STAGGER_ROW],
            "with a kite shield and the second upgrade: the stagger sphere"
        );
    }

    /// A shot in the fragment of an action that casts a spell is the spell's: the action strikes
    /// nothing more.
    #[test]
    fn a_shot_of_an_action_that_casts_is_left_to_its_spell() {
        let mut list = list();
        list.fragments[0].hit = Some(BasicAttack {
            hit: AttackHit::HitScan {
                fire_ms: MARKER_START_MS,
                range_m: BOLT_RANGE_M,
            },
            ..fragment_hit()
        });
        list.actions[0].casts = list.actions[1].casts.clone();
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        assert!(strikes(&run.tick(&[&list], &Staff, 0, SERVER_MS)).is_empty());
    }

    /// The window of a press is the longest `BackTicks` of its ability's tests, in client frames;
    /// a test of another ability gives none.
    #[test]
    fn a_press_counts_for_the_longest_back_ticks_of_its_ability() {
        const SHORT_TICKS: u32 = 15;
        const LONG_TICKS: u32 = 20;
        let test = |ticks: u32| Condition::AbilityMove {
            ability: SMITE.to_owned(),
            back_ticks: ticks,
        };
        let activation = Condition::All(vec![
            test(SHORT_TICKS),
            Condition::Not(Box::new(Condition::Any(vec![test(LONG_TICKS)]))),
        ]);
        assert_eq!(
            press_window_ms(&activation, lowercase_crc32(SMITE)),
            Some(u64::from(LONG_TICKS) * CLIENT_FRAME_MS)
        );
        assert_eq!(
            press_window_ms(&activation, lowercase_crc32(FOLLOW_UP)),
            None
        );
    }

    /// An area spell with a secondary spell opens both where it aims: the upgraded Slam's damage
    /// over time is its secondary's effect.
    #[test]
    fn an_area_spell_opens_its_secondary_spell_with_it() {
        let (mut world, caster) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        let hex = SpellRow {
            radius_m: Some(SPLASH_M),
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            ..spell()
        };
        let slam = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(CASTER_X - MOB_X),
            secondary: Some(Box::new(hex)),
            ..spell()
        };
        world.cast_ability_spell(caster, "Test", &slam, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        let held = world.mob_effects.get(&mob_entity(0)).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
    }

    /// The fire staff's Incinerate: the intro's fragment moves on to the loop by a transition
    /// clip, and the loop starts the cooldown. Here the loop is in the weapon's second list,
    /// whose one action is fewer than the first list's two running ones (the run once read the
    /// first list's action numbers in the second list and panicked).
    #[test]
    fn the_rune_charge_fills_to_full_sends_whole_percents_and_a_rune_takes_it() {
        let mut charge = RuneCharge::default();
        assert_eq!(charge.take_change(), Some(0), "the first send");
        charge.gain(1.3);
        charge.gain(0.1625);
        assert_eq!(charge.take_change(), Some(1));
        assert_eq!(charge.take_change(), None, "no change");
        charge.gain(500.0);
        assert!(
            (charge.points() - MAX_CHARGE).abs() < f32::EPSILON,
            "a full charge at most"
        );
        assert_eq!(charge.take_change(), Some(100));
        charge.take(100);
        assert_eq!(charge.points(), 0.0);
        charge.take(100);
        assert_eq!(charge.points(), 0.0, "not below 0");
    }

    #[test]
    fn a_transition_clip_moves_the_running_action_on_into_another_list() {
        const LOOP: &str = "Ability_Life_Staff_Smite_Loop";
        const LOOP_COOLDOWN_MS: u64 = 9_000;
        const TRANSITION_MS: u64 = 500;
        let mut first = list();
        first.fragments[0].transitions = vec![FragmentTransition {
            to: TransitionTo::Action(LOOP.to_owned()),
            input: None,
            condition: None,
            start_ms: TRANSITION_MS,
            end_ms: Some(FRAGMENT_MS),
            buffer_start_ms: None,
        }];
        let second = AbilityList {
            weapon_classes: vec!["LifeStaff".to_owned()],
            actions: vec![ListAction {
                charge_take: None,
                move_clears: Vec::new(),
                group_clears: Vec::new(),
                name: LOOP.to_owned(),
                fragment: LOOP.to_owned(),
                activation: None,
                deactivation: None,
                tag_activities: Vec::new(),
                ability: Some(AbilityUse {
                    starts_cooldowns: vec![LOOP.to_owned()],
                    ..AbilityUse::default()
                }),
                casts: Vec::new(),
            }],
            fragments: vec![FragmentRow {
                name: LOOP.to_owned(),
                tags: Vec::new(),
                scopes: Vec::new(),
                length_ms: FRAGMENT_MS,
                loops: false,
                markers: Vec::new(),
                transitions: Vec::new(),
                hit: None,
                casts: Vec::new(),
            }],
            cooldowns_ms: BTreeMap::from([(LOOP.to_owned(), LOOP_COOLDOWN_MS)]),
            mana_costs: BTreeMap::new(),
            tag_groups: Vec::new(),
        };
        let lists = [&first, &second];
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        run.tick(&lists, &Staff, 0, SERVER_MS);
        run.tick(&lists, &Staff, 100, SERVER_MS);
        assert_eq!(run.running.len(), 2, "the start and its follow-up");
        run.take_cooldown_changes();
        run.tick(&lists, &Staff, TRANSITION_MS, SERVER_MS);
        let loop_key = list_key(&second);
        assert!(
            run.running.iter().any(|running| running.list == loop_key),
            "the loop runs in the second list"
        );
        let changes = run.take_cooldown_changes();
        assert_eq!(
            changes
                .iter()
                .map(|(_, cooldown)| (cooldown.ability, cooldown.end_us - cooldown.start_us))
                .collect::<Vec<_>>(),
            [(lowercase_crc32(LOOP), LOOP_COOLDOWN_MS * US_PER_MS)]
        );
    }

    /// The list of [`list`] with a second ability that only a transition of the start's
    /// fragment starts (the flail's abilities: `CanAttack_Flail_*` from 1.4 s of each other's
    /// fragment, buffered from 0.1 s); `buffer_start_ms` is its buffered clip's start.
    fn chained_list(buffer_start_ms: Option<u64>) -> AbilityList {
        let mut chained = list();
        chained.fragments[0].transitions = vec![FragmentTransition {
            to: TransitionTo::Action(CHAINED.to_owned()),
            input: None,
            condition: Some(Condition::AbilityMove {
                ability: CHAINED.to_owned(),
                back_ticks: 0,
            }),
            start_ms: CHAIN_WINDOW_MS,
            end_ms: Some(FRAGMENT_MS),
            buffer_start_ms,
        }];
        chained.actions.push(ListAction {
            charge_take: None,
            move_clears: Vec::new(),
            group_clears: Vec::new(),
            name: CHAINED.to_owned(),
            fragment: CHAINED.to_owned(),
            activation: None,
            deactivation: None,
            tag_activities: Vec::new(),
            ability: Some(AbilityUse {
                move_name: Some(CHAINED.to_owned()),
                starts_cooldowns: vec![CHAINED.to_owned()],
                ..AbilityUse::default()
            }),
            casts: Vec::new(),
        });
        chained.fragments.push(FragmentRow {
            name: CHAINED.to_owned(),
            tags: Vec::new(),
            scopes: Vec::new(),
            length_ms: FRAGMENT_MS,
            loops: false,
            markers: Vec::new(),
            transitions: Vec::new(),
            hit: None,
            casts: Vec::new(),
        });
        chained
            .cooldowns_ms
            .insert(CHAINED.to_owned(), CHAINED_COOLDOWN_MS);
        chained
    }

    const CHAINED: &str = "Ability_Flail_Slam";
    const CHAINED_COOLDOWN_MS: u64 = 12_000;
    const CHAIN_WINDOW_MS: u64 = 500;

    fn mapped_chained(key: usize) -> Option<u32> {
        (key == 0).then(|| lowercase_crc32(CHAINED))
    }

    /// The running ability's start and how many cooldowns of the chained ability the client got.
    fn chained_run(list: &AbilityList, press_ms: u64) -> (bool, usize) {
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], mapped, no_inputs);
        run.tick(&[list], &Staff, 0, SERVER_MS);
        run.take_cooldown_changes();
        run.press(&[key_1(11)], mapped_chained, no_inputs);
        for now_ms in [
            press_ms,
            CHAIN_WINDOW_MS - 1,
            CHAIN_WINDOW_MS,
            CHAIN_WINDOW_MS + 50,
        ] {
            if now_ms >= press_ms {
                run.tick(&[list], &Staff, now_ms, SERVER_MS);
            }
        }
        let chained = list
            .actions
            .iter()
            .position(|action| action.name == CHAINED)
            .expect("chained action");
        let started = run.running.iter().any(|running| running.action == chained);
        let cooldowns = run
            .take_cooldown_changes()
            .iter()
            .filter(|(key, cooldown)| *key == 0 && cooldown.ability == lowercase_crc32(CHAINED))
            .count();
        (started, cooldowns)
    }

    #[test]
    fn a_press_in_a_transition_window_starts_the_chained_ability_and_its_cooldown() {
        assert_eq!(
            chained_run(&chained_list(None), CHAIN_WINDOW_MS + 50),
            (true, 1)
        );
    }

    #[test]
    fn a_buffered_press_starts_the_chained_ability_when_its_window_opens() {
        const BUFFER_START_MS: u64 = 100;
        const PRESS_MS: u64 = 300;
        assert_eq!(
            chained_run(&chained_list(Some(BUFFER_START_MS)), PRESS_MS),
            (true, 1),
            "kept by the buffer"
        );
        assert_eq!(
            chained_run(&chained_list(None), PRESS_MS),
            (false, 0),
            "without a buffer, a press before the window is lost"
        );
        assert_eq!(
            chained_run(&chained_list(Some(BUFFER_START_MS)), BUFFER_START_MS - 50),
            (false, 0),
            "before the buffer"
        );
    }

    #[test]
    fn a_key_press_runs_the_ability_chain_once_with_its_cooldown_mana_and_cast() {
        let list = list();
        let mut run = AbilityRun::default();
        assert!(
            run.tick(&[&list], &Staff, 0, SERVER_MS).is_empty(),
            "no press"
        );
        run.press(&[key_1(10)], mapped, no_inputs);
        let start = run.tick(&[&list], &Staff, 0, SERVER_MS);
        assert_eq!(
            start,
            [
                AbilityEvent::Effects(vec!["Smite_Self".to_owned()]),
                AbilityEvent::Started {
                    ability: lowercase_crc32(SMITE),
                    frame: 10,
                    action: SMITE.to_owned(),
                }
            ]
        );
        let changes = run.take_cooldown_changes();
        assert_eq!(changes.len(), 1);
        let (key, cooldown) = changes[0];
        assert_eq!((key, cooldown.ability), (0, lowercase_crc32(SMITE)));
        assert_eq!(cooldown.end_us - cooldown.start_us, COOLDOWN_MS * US_PER_MS);
        // The follow-up starts on the start's fragment and tag, and casts at the marker.
        assert!(
            run.tick(&[&list], &Staff, 100, SERVER_MS).is_empty(),
            "before the marker"
        );
        let cast = run.tick(&[&list], &Staff, MARKER_START_MS, SERVER_MS);
        assert!(
            matches!(&cast[..], [AbilityEvent::Cast { spell, kind: CastKind::Raycast, .. }] if spell.id == "LifeStaff_Smite"),
            "{cast:?}"
        );
        assert!(
            (run.mana.current - (MANA_MAX - COST)).abs() < 1.0,
            "spent, a little back"
        );
        assert!(
            run.tick(&[&list], &Staff, MARKER_START_MS + 50, SERVER_MS)
                .is_empty(),
            "one cast per run"
        );
        // A second press during the cooldown starts nothing.
        run.press(&[key_1(11)], mapped, no_inputs);
        assert_eq!(
            run.tick(&[&list], &Staff, 2_000, SERVER_MS),
            [AbilityEvent::Ended {
                ability: lowercase_crc32(SMITE)
            }],
            "the first press's ability ended; the second starts nothing"
        );
        assert!(run.take_cooldown_changes().is_empty());
        // After the cooldown it runs again.
        run.press(&[key_1(12)], mapped, no_inputs);
        assert_eq!(starts(&run.tick(&[&list], &Staff, 5_000, SERVER_MS)), 1);
    }

    /// A press comes with its input message, between two ticks. The start's test names the press
    /// only in its own frame (`BackTicks` 0): the first tick after the message is that frame, and
    /// the tick after it is not. Before, the press was timed by its message, so no tick was ever
    /// in its frame and no ability started on the live server.
    #[test]
    fn a_press_between_two_ticks_starts_its_ability_in_the_next_tick_only() {
        /// The server's tick.
        const TICK_MS: u64 = 33;
        let list = list();
        let mut run = AbilityRun::default();
        assert!(run.tick(&[&list], &Staff, 0, SERVER_MS).is_empty());
        run.press(&[key_1(10)], mapped, no_inputs);
        assert_eq!(starts(&run.tick(&[&list], &Staff, TICK_MS, SERVER_MS)), 1);
        let mut late = AbilityRun::default();
        late.mana.current = 0.0;
        late.press(&[key_1(10)], mapped, no_inputs);
        assert!(
            late.tick(&[&list], &Staff, 0, SERVER_MS).is_empty(),
            "no mana"
        );
        late.mana.current = MANA_MAX;
        assert!(
            late.tick(&[&list], &Staff, TICK_MS, SERVER_MS).is_empty(),
            "the press is one frame old"
        );
    }

    /// An ability whose start does not test the mana itself (89 of the 111 retail starts that set
    /// a cooldown lack `IfManaCost`) does not start with too little mana for the spell its
    /// follow-up casts: no cooldown, no effect; with the mana it starts.
    #[test]
    fn too_little_mana_starts_no_cooldown_and_no_spell() {
        let mut list = list();
        let start = &mut list.actions[0];
        if let Some(Condition::All(parts)) = start.activation.as_mut() {
            parts.retain(|part| !matches!(part, Condition::ManaCost { .. }));
        }
        if let Some(ability) = start.ability.as_mut() {
            ability.mana_cost = None;
        }
        assert!(
            (chain_cost(&list, 0) - COST).abs() < f32::EPSILON,
            "the follow-up's spell"
        );
        let mut run = AbilityRun::default();
        run.mana.current = COST - 1.0;
        run.press(&[key_1(10)], mapped, no_inputs);
        assert!(run.tick(&[&list], &Staff, 0, SERVER_MS).is_empty());
        assert!(run.take_cooldown_changes().is_empty(), "no cooldown");
        run.mana.current = MANA_MAX;
        run.press(&[key_1(11)], mapped, no_inputs);
        assert_eq!(starts(&run.tick(&[&list], &Staff, 100, SERVER_MS)), 1);
        assert_eq!(run.take_cooldown_changes().len(), 1);
    }

    /// `IfItemInSlot` holds for the slots of the gear that hold an item: the weapon in the hand
    /// and the main-hand options with a weapon, not an empty option.
    #[test]
    fn the_filled_slots_are_those_of_the_worn_weapons() {
        let gear = super::super::gear::tests::gear_with_staff();
        let filled = filled_slots(&gear);
        assert!(filled.contains(&ACTIVE_MAIN_HAND));
        assert!(filled.contains(&"MAIN_HAND_OPTION_1") && filled.contains(&"MAIN_HAND_OPTION_2"));
        assert!(!filled.contains(&"MAIN_HAND_OPTION_3"), "an empty option");
        assert_eq!(
            filled.contains(&ACTIVE_OFF_HAND),
            gear.off_hand_weapon().is_some()
        );
    }

    /// The test staff holder with the shares of Focus 250 (`Foc_Bonus_25_1`, `Foc_Bonus_100_1`).
    struct FocusedStaff;

    impl Holder for FocusedStaff {
        fn tags(&self) -> Vec<&str> {
            Staff.tags()
        }

        fn has_effect(&self, effect: &str) -> bool {
            Staff.has_effect(effect)
        }

        fn item_in_slot(&self, slot: &str) -> bool {
            Staff.item_in_slot(slot)
        }

        fn ability_active(&self, ability: &str) -> bool {
            Staff.ability_active(ability)
        }

        fn stats(&self) -> AbilityStats {
            AbilityStats {
                max_mana: FOCUS_MAX_MANA_SHARE,
                mana_rate: f64::from(RETAIL_MANA_RATE_SHARE),
                cooldown: FOCUS_COOLDOWN_SHARE,
                ..AbilityStats::default()
            }
        }
    }

    #[test]
    fn focus_shares_raise_the_mana_max_and_regen_and_shorten_the_cooldown() {
        let list = list();
        let mut run = AbilityRun::default();
        run.tick(&[&list], &FocusedStaff, 0, SERVER_MS);
        assert!((run.mana.max - FOCUS_MANA_MAX).abs() < 1e-3, "retail 110");
        run.mana.current = 0.0;
        run.tick(&[&list], &FocusedStaff, 1_000, SERVER_MS);
        assert!(
            (run.mana.current - RETAIL_MANA_REGEN_PER_S).abs() < 1e-3,
            "the retail rate at Focus 250"
        );
        run.mana.current = run.mana.max;
        run.press(&[key_1(10)], mapped, no_inputs);
        run.tick(&[&list], &FocusedStaff, 2_000, SERVER_MS);
        let changes = run.take_cooldown_changes();
        let (_, cooldown) = changes[0];
        assert_eq!(
            cooldown.end_us - cooldown.start_us,
            FOCUS_COOLDOWN_MS * US_PER_MS,
            "4 s less 3 %"
        );
    }

    #[test]
    fn a_repeated_frame_is_one_press_and_an_empty_slot_none() {
        let mut run = AbilityRun::default();
        run.press(&[key_1(10), key_1(10)], |_| Some(0), no_inputs);
        assert_eq!(run.press, None, "an empty slot names no ability");
        run.press(&[key_1(10)], mapped, no_inputs);
        assert_eq!(run.press, None, "frame 10 was read");
        run.press(&[key_1(11)], mapped, no_inputs);
        assert!(run.press.is_some());
    }

    /// Retail (42 deaths of 14 ledgers, `survival.md`): the mana stayed as it was while the
    /// player was dead (`20261002-184508-050` 4299 at record 517810: 73.56 until the 1938 at
    /// 518206, 4.05 s) and was 100 in the alive vitals of the respawn (record 518254).
    #[test]
    fn held_mana_does_not_regen_and_a_refill_fills_it() {
        let mut mana = Mana {
            current: 73.56,
            ..Mana::default()
        };
        mana.regen(0);
        mana.hold(4_050);
        mana.regen(4_050);
        assert!((mana.current - 73.56).abs() < 1e-3, "no regen while dead");
        mana.refill();
        assert!((mana.current - MANA_MAX).abs() < f32::EPSILON);
        assert_eq!(mana.take_change(), Some(MANA_MAX));
    }

    #[test]
    fn mana_comes_back_in_steps_up_to_its_max() {
        let mut mana = Mana {
            current: 50.0,
            ..Mana::default()
        };
        mana.regen(0);
        mana.regen(1_000);
        assert!((mana.current - (50.0 + MANA_REGEN_PER_S)).abs() < 1e-3);
        assert_eq!(mana.take_change(), Some(mana.current));
        assert_eq!(mana.take_change(), None, "sent");
        mana.regen(100_000);
        assert!((mana.current - MANA_MAX).abs() < f32::EPSILON);
    }

    /// A world with mobs at `xs` (the test spawns' line) and player 1 at [`CASTER_X`] looking
    /// west at them, after a tick that wakes them.
    fn spell_fight(xs: &[f32]) -> (SimWorld, Entity) {
        let mut world = world_with_spawns(xs.iter().map(|x| test_spawn(*x)).collect());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, CASTER_X);
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        tick(&mut world, NOW);
        (world, entity)
    }

    /// A bolt of [`BOLT_SPEED_MPS`] that hurts enemies by the sword row, splashing `splash_m`.
    fn bolt(splash_m: Option<f32>) -> SpellRow {
        SpellRow {
            id: "Spell_Test_Bolt".to_owned(),
            shape: None,
            radius_m: splash_m,
            cast_distance_m: None,
            damage_row: Some(DAMAGE_ROW.to_owned()),
            projectile: Some(SpellProjectile {
                range_m: BOLT_RANGE_M,
                radius_m: BOLT_RADIUS_M,
                flight: Some(Flight {
                    base_speed_mps: BOLT_SPEED_MPS,
                    extra_speed_mps: 0.0,
                    time_for_max_speed_s: 0.0,
                    gravity_mps2: 0.0,
                    lifetime_s: BOLT_LIFETIME_S,
                }),
            }),
            ..spell()
        }
    }

    /// The mobs hit in `results`.
    fn hit_mobs(results: Vec<Result<AttackOutcome, AttackRefusal>>) -> Vec<u64> {
        let mut mobs: Vec<u64> = results
            .into_iter()
            .filter_map(|result| match result {
                Ok(AttackOutcome::Hit { target, .. }) => Some(target),
                _ => None,
            })
            .collect();
        mobs.sort_unstable();
        mobs
    }

    #[test]
    fn a_projectile_spell_flies_to_the_first_mob_on_its_line_and_splashes() {
        let near = MOB_X + SPLASH_GAP_M;
        let (mut world, caster) = spell_fight(&[MOB_X, near]);
        let fired = world.cast_ability_spell(caster, "Test", &bolt(None), CastKind::Plain, NOW);
        assert!(fired.is_empty(), "on its way: {fired:?}");
        // 10 m less the near mob's gap at 30 m/s.
        let flight_ms = BOLT_FLIGHT_MS;
        assert!(
            hit_mobs(world.player_swings_due(NOW + flight_ms / 2)).is_empty(),
            "still flying"
        );
        assert_eq!(
            hit_mobs(world.player_swings_due(NOW + flight_ms)),
            vec![mob_entity(1)],
            "the nearer mob only"
        );
        let splash = bolt(Some(SPLASH_M));
        world.cast_ability_spell(caster, "Test", &splash, CastKind::Plain, NOW + LATER_MS);
        assert_eq!(
            hit_mobs(world.player_swings_due(NOW + LATER_MS + flight_ms)),
            vec![mob_entity(0), mob_entity(1)],
            "the splash takes the one behind"
        );
    }

    /// A projectile spell on enemies with status effects and no damage row puts its effects on
    /// the mob it meets and hurts it not.
    #[test]
    fn an_effect_spell_without_a_damage_row_puts_its_effects_on_the_mob() {
        let (mut world, caster) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        let curse = SpellRow {
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            ..bolt(None)
        };
        let fired = world.cast_ability_spell(caster, "Test", &curse, CastKind::Plain, NOW);
        assert!(fired.is_empty(), "on its way: {fired:?}");
        assert!(
            hit_mobs(world.player_swings_due(NOW + LATER_MS)).is_empty(),
            "no hit"
        );
        let held = world.mob_effects.get(&mob_entity(0)).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
    }

    #[test]
    fn an_area_spell_hits_the_mobs_in_its_radius_ahead() {
        let (mut world, caster) = spell_fight(&[MOB_X, MOB_X - FAR_M]);
        let area = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(CASTER_X - MOB_X),
            damage_row: Some(DAMAGE_ROW.to_owned()),
            ..spell()
        };
        let cast = world.cast_ability_spell(caster, "Test", &area, CastKind::Raycast, NOW);
        assert!(cast.is_empty(), "the area opens at the next pass");
        assert_eq!(
            hit_mobs(world.tick_spell_areas(NOW)),
            vec![mob_entity(0)],
            "not the far one"
        );
        assert!(
            hit_mobs(world.tick_spell_areas(NOW + TICK_MS)).is_empty(),
            "its row hits a mob once"
        );
    }

    /// The test world with the one status effect [`GROUND`] (30 s).
    fn with_ground_effect(world: &mut SimWorld) {
        Arc::make_mut(&mut world.content).status_effects =
            StatusEffectRules::build(StatusEffectSource {
                effects: vec![EffectSourceRow {
                    status_id: GROUND.to_owned(),
                    base_duration_s: Some(GROUND_EFFECT_S),
                    ..EffectSourceRow::default()
                }],
                ..StatusEffectSource::default()
            });
    }

    fn holds_ground(world: &mut SimWorld, number: u64) -> bool {
        let entity = world.player_by_number(number).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        holds_effect(
            &player.status_effects,
            &world.content.status_effects,
            GROUND,
        )
    }

    #[test]
    fn a_lasting_area_holds_its_effects_on_the_players_in_it_until_they_leave_or_it_ends() {
        let (mut world, caster) = spell_fight(&[]);
        with_ground_effect(&mut world);
        join(&mut world, 2, CASTER_X + 1.0);
        let ground = SpellRow {
            radius_m: Some(SPLASH_M),
            cast_distance_m: Some(0.0),
            duration_ms: Some(GROUND_MS),
            status_effects: vec![GROUND.to_owned()],
            target_types: Some("Friend".to_owned()),
            clear_on_exit: true,
            clear_on_end: true,
            ..spell()
        };
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW);
        world.tick_spell_areas(NOW);
        assert!(holds_ground(&mut world, 1) && holds_ground(&mut world, 2));
        let away = nw_bus::Point {
            x: CASTER_X + FAR_M,
            y: 10.0,
            z: 50.0,
        };
        world.teleport_player(2, away, NOW + TICK_MS);
        world.tick_spell_areas(NOW + TICK_MS);
        assert!(!holds_ground(&mut world, 2), "it left");
        assert!(holds_ground(&mut world, 1), "still in it");
        world.tick_spell_areas(NOW + GROUND_MS as u64);
        assert!(!holds_ground(&mut world, 1), "the area ended");
        assert!(world.spell_areas.is_empty());
    }

    /// A mob's spell area hits each player in it once by its row of the mob's damage table,
    /// and its self buff holds on the mob that cast it.
    #[test]
    fn a_mob_spell_area_hits_the_players_in_it_once_and_its_self_buff_holds_on_the_mob() {
        use crate::mob_ai::test_support::{TEST_MOB_ROW, TEST_MOB_TABLE};
        let (mut world, _) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        join(&mut world, 2, MOB_X + 1.0);
        let mob = mob_entity(0);
        let at = world.mobs.get(mob).expect("mob").position;
        let blast = SpellRow {
            radius_m: Some(SPLASH_M),
            damage_row: Some(TEST_MOB_ROW.to_owned()),
            ..spell()
        };
        let area = |spell: &SpellRow| {
            SpellArea::of_mob(
                mob,
                Some(TEST_MOB_TABLE.to_owned()),
                spell,
                (at, 0.0),
                NOW,
                1.0,
            )
        };
        world.open_spell_area(area(&blast));
        assert!(world.tick_spell_areas(NOW).is_empty(), "no player attack");
        let hits = world.take_spell_area_mob_hits();
        assert!(
            matches!(hits.as_slice(), [AttackOutcome::Hit { target: 2, .. }]),
            "the near player only: {hits:?}"
        );
        world.tick_spell_areas(NOW + TICK_MS);
        assert!(world.take_spell_area_mob_hits().is_empty(), "once");
        let buff = SpellRow {
            status_effects: vec![GROUND.to_owned()],
            target_types: Some(SELF_TARGET.to_owned()),
            ..spell()
        };
        world.open_spell_area(area(&buff));
        world.tick_spell_areas(NOW + TICK_MS);
        let held = world.mob_effects.get(&mob).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
        assert!(!holds_ground(&mut world, 2), "not on the player");
    }

    /// Before, a spell's effects came without a heal base, so the life staff's heals
    /// (`HealthModifierDamageBased`) changed no health.
    #[test]
    fn the_heal_base_of_a_spell_is_the_casters_weapon_damage() {
        let (world, caster) = spell_fight(&[]);
        assert!((world.spell_heal_base(caster) - TEST_SWORD_DAMAGE).abs() < f64::EPSILON);
    }

    /// The healer and the healed of [`healed_in_a_second`].
    const HEALER: u64 = 1;
    /// `Status_Ability_Lifestaff_SacredGround`: `HealthModifierDamageBased` 0.16, `TickRate` 1,
    /// `UseHealScalingValue`.
    const SACRED_GROUND: &str = "Status_Ability_Lifestaff_SacredGround";
    const SACRED_GROUND_SHARE: f64 = 0.16;
    /// `Celestial_Heal_Self`: a heal without `UseHealScalingValue` (share 0.24).
    const PLAIN_HEAL: &str = "Celestial_Heal_Self";
    const PLAIN_HEAL_SHARE: f64 = 0.24;
    /// `Status_Ability_Lifestaff_SacredGround_Upgrade2`: `NonConsumableHealMod` 0.5.
    const UPGRADE_2: &str = "Status_Ability_Lifestaff_SacredGround_Upgrade2";
    /// `LifeStaff_IncreasedHealing_Passive`: `NonConsumableHealMod` 0.1.
    const STAFF_PASSIVE: &str = "LifeStaff_IncreasedHealing_Passive";
    /// `ATB_Foc_Bonus_250_1_Effect`: `HealScalingValueMultiplier` 0.01, `StackMax` 15; retail
    /// held 3 stacks from 717.507 s.
    const FOCUS_250_BONUS: &str = "ATB_Foc_Bonus_250_1_Effect";
    const FOCUS_250_STACKS: usize = 3;
    /// `Status_StatSwap_OutgoingHealing`: `HealScalingValueMultiplier` 0.01; the perk's
    /// `ScalingPerGearScore` `0,600:0.008,726:0.00` gives potency 1.2 at gear score 625.
    const OUTGOING_HEALING: &str = "Status_StatSwap_OutgoingHealing";
    const OUTGOING_HEALING_POTENCY: f64 = 1.2;
    /// `LifeStaffT5`: `BaseDamage`.
    const LIFE_STAFF_DAMAGE: f64 = 55.0;
    /// The gear score of retail's `2hStaffLife_ConquerorsMercyT5_V2` (`general-other-01`, the
    /// own paperdoll at 1792964398337).
    const RETAIL_STAFF_GEAR_SCORE: u32 = 625;
    /// `javelindata_attributefocus`: `ScalingValue` at Focus 5 and 250.
    const FOCUS_HEAL_AT_5: f64 = 0.0;
    const FOCUS_HEAL_AT_250: f64 = 5.619;
    const BASE_ATTRIBUTE: i64 = 5;
    const MAX_ATTRIBUTE: i64 = 500;
    /// The experience between two levels of the test progression.
    const LEVEL_STEP: u32 = 10;
    const LEVELS: u32 = 65;
    /// The health the player starts the heal with: two ticks fit below its max.
    const LEFT_HEALTH: u32 = 1;
    /// The heal's ticks run one a second (`TickRate` 1).
    const HEAL_TICK_MS: u64 = 1_000;
    const HEAL_TICK_S: f64 = 1.0;
    /// The server time of the cast.
    const HEAL_START_MS: u64 = 1_000;
    /// `NonConsumableHealMod` of [`UPGRADE_2`] and of [`STAFF_PASSIVE`].
    const UPGRADE_2_HEAL_MOD: f64 = 0.5;
    const STAFF_PASSIVE_HEAL_MOD: f64 = 0.1;
    /// `HealScalingValueMultiplier` of [`FOCUS_250_BONUS`] and of [`OUTGOING_HEALING`].
    const OUTGOING_HEAL_MOD: f64 = 0.01;
    /// `StackMax` of [`FOCUS_250_BONUS`].
    const FOCUS_250_STACK_MAX: i64 = 15;
    /// The Focus values of the `ScalingValue` rows.
    const BASE_FOCUS: u32 = 5;
    const RETAIL_FOCUS: u32 = 250;
    /// The VM player of 2026-11-26 01:46: level 22, its staff at gear score 800 (heal base
    /// 209.497 in the sim log).
    const VM_LEVEL: u32 = 22;
    const VM_STAFF_GEAR_SCORE: u32 = 800;

    /// The health player [`HEALER`] at `level` with `focus` Focus gets in one second from the
    /// spell `effect` it cast on itself with the heal base `heal_base`, while it holds `held`
    /// (id, potency, applications).
    fn healed_in_a_second(
        level: u32,
        focus: u32,
        heal_base: f64,
        effect: &str,
        held: &[(&str, f64, usize)],
    ) -> u32 {
        use nw_content::attribute_damage::AttributeDamage;
        use nw_content::character_points::{ATTRIBUTE_NAMES, CharacterPoints, PointRow};
        use nw_content::progression::Progression;

        use crate::world::Vitals;
        use crate::world::tests::world;

        let row = |id: &str| EffectSourceRow {
            status_id: id.to_owned(),
            ..EffectSourceRow::default()
        };
        let heal = |id: &str, share: f64, scales_with_healer: bool| EffectSourceRow {
            base_duration_s: Some(GROUND_EFFECT_S),
            tick_s: Some(HEAL_TICK_S),
            hit_share: Some(share),
            scales_with_healer,
            ..row(id)
        };
        let mut world = world();
        {
            let content = Arc::make_mut(&mut world.content);
            content.status_effects = StatusEffectRules::build(StatusEffectSource {
                effects: vec![
                    heal(SACRED_GROUND, SACRED_GROUND_SHARE, true),
                    heal(PLAIN_HEAL, PLAIN_HEAL_SHARE, false),
                    EffectSourceRow {
                        non_consumable_heal_mod: Some(UPGRADE_2_HEAL_MOD),
                        ..row(UPGRADE_2)
                    },
                    EffectSourceRow {
                        non_consumable_heal_mod: Some(STAFF_PASSIVE_HEAL_MOD),
                        ..row(STAFF_PASSIVE)
                    },
                    EffectSourceRow {
                        outgoing_heal_mod: Some(OUTGOING_HEAL_MOD),
                        stack_max: Some(FOCUS_250_STACK_MAX),
                        ..row(FOCUS_250_BONUS)
                    },
                    EffectSourceRow {
                        outgoing_heal_mod: Some(OUTGOING_HEAL_MOD),
                        ..row(OUTGOING_HEALING)
                    },
                ],
                ..StatusEffectSource::default()
            });
            let focus = usize::try_from(FOCUS).expect("index");
            content.attribute_damage = AttributeDamage::new([]).with_heal_values([
                (focus, BASE_FOCUS, FOCUS_HEAL_AT_5),
                (focus, RETAIL_FOCUS, FOCUS_HEAL_AT_250),
            ]);
            content.progression = Progression::build(
                (0..LEVELS).map(|level| (i64::from(level), i64::from(level * LEVEL_STEP))),
                [],
                [],
            );
            content.progression.points = CharacterPoints::build(
                Vec::new(),
                ATTRIBUTE_NAMES
                    .iter()
                    .flat_map(|name| [(*name, BASE_ATTRIBUTE), (*name, MAX_ATTRIBUTE)])
                    .collect::<Vec<_>>(),
                [],
                [],
                [],
                std::iter::empty::<PointRow<'_>>(),
            );
        }
        join(&mut world, HEALER, 0.0);
        let entity = world.player_by_number(HEALER).expect("player");
        let base = u32::try_from(BASE_ATTRIBUTE).expect("base");
        {
            let rules = Arc::clone(&world.content);
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.experience = (level - 1) * LEVEL_STEP;
            player.attributes = Attributes::of(&[(FOCUS, focus - base)], 0);
            for (id, potency, applications) in held {
                for _ in 0..*applications {
                    assert!(player.status_effects.add_by_id(
                        &rules.status_effects,
                        id,
                        *potency,
                        HEALER,
                        HEAL_START_MS
                    ));
                }
            }
        }
        let start = {
            let mut vitals = world.world.get_mut::<Vitals>(entity).expect("vitals");
            let hurt = vitals.health.max() - LEFT_HEALTH;
            vitals.health.take(hurt);
            vitals.health.current()
        };
        world.server_ms = HEAL_START_MS;
        world.spell_effects_on_player(entity, &[effect.to_owned()], (HEALER, heal_base), false);
        let health = |world: &mut SimWorld, at_ms: u64| {
            world.server_ms = at_ms;
            world.tick_status_effects(NOW);
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .health
                .current()
        };
        let first = health(&mut world, HEAL_START_MS);
        assert!(first > start, "the first tick heals at once");
        health(&mut world, HEAL_START_MS + HEAL_TICK_MS) - first
    }

    /// Retail `general-other-01` from 727.537 s: the own player (level 65, Focus 250, the
    /// gear score 625 life staff, Sacred Ground's `Upgrade2` and the staff passive held, 3
    /// stacks of the Focus 250 bonus and the staff's outgoing healing perk) healed 356.69 a
    /// second in its own Sacred Ground (727.203 to 728.172 s and 729.205 to 730.188 s). The rule
    /// gives 354.0, 0.75 % short (Unknown: the rest); before, the heal took the weapon damage
    /// alone and gave 33.5 a second to a level 22 player.
    #[test]
    fn a_heal_that_scales_with_its_healer_takes_its_level_focus_and_heal_mods() {
        /// Retail's heal a second.
        const RETAIL_HEAL: f64 = 356.69;
        /// What the rule gives for it, and how far from retail the test lets it be.
        const RULE_HEAL: u32 = 354;
        const RETAIL_GAP: f64 = 0.01;
        let staff = LIFE_STAFF_DAMAGE * weapon_damage_scale(RETAIL_STAFF_GEAR_SCORE);
        let retail = healed_in_a_second(
            LEVELS,
            RETAIL_FOCUS,
            staff,
            SACRED_GROUND,
            &[
                (UPGRADE_2, OWN_EFFECT_POTENCY, 1),
                (STAFF_PASSIVE, OWN_EFFECT_POTENCY, 1),
                (FOCUS_250_BONUS, OWN_EFFECT_POTENCY, FOCUS_250_STACKS),
                (OUTGOING_HEALING, OUTGOING_HEALING_POTENCY, 1),
            ],
        );
        assert!(retail.abs_diff(RULE_HEAL) <= 1, "{retail}");
        assert!((f64::from(retail) / RETAIL_HEAL - 1.0).abs() < RETAIL_GAP);
        // The VM player at Focus 5: 0.16 x 209.5 x 1.525.
        const LEVEL_22_HEAL: u32 = 51;
        let staff_800 = LIFE_STAFF_DAMAGE * weapon_damage_scale(VM_STAFF_GEAR_SCORE);
        assert_eq!(
            healed_in_a_second(VM_LEVEL, BASE_FOCUS, staff_800, SACRED_GROUND, &[]),
            LEVEL_22_HEAL
        );
        // A heal without `UseHealScalingValue` keeps the plain base: 0.24 x 209.5.
        const PLAIN_HEAL_AMOUNT: u32 = 50;
        assert_eq!(
            healed_in_a_second(VM_LEVEL, BASE_FOCUS, staff_800, PLAIN_HEAL, &[]),
            PLAIN_HEAL_AMOUNT
        );
    }

    /// `general-other-01` at 79.810 s: no aim point, the camera 4.70 m over the floor, the
    /// look 0.6977 down; retail's Sacred Ground opened 0.15 m from where that look meets the
    /// floor. At 663.957 s the input carried the aim point, 0.11 m from the spell.
    #[test]
    fn an_area_spell_opens_at_the_aim_point_or_where_the_look_meets_the_floor() {
        const REACH_M: f32 = 25.0;
        const CAMERA_HEIGHT_M: f32 = 4.70;
        const PITCH: f32 = 0.697_677_43;
        let (world, entity) = spell_fight(&[]);
        let caster = world.caster(entity).expect("caster");
        let from = caster.from;
        let looking = Caster {
            view: Some(LookDir {
                yaw: 0.0,
                pitch: PITCH,
            }),
            camera: Some(Position {
                z: from.z + CAMERA_HEIGHT_M,
                ..from
            }),
            aim: None,
            ..world.caster(entity).expect("caster")
        };
        let floor = aimed_point(&*world.ground, &looking, REACH_M, NOW);
        let along_m = CAMERA_HEIGHT_M / PITCH.tan();
        assert!((floor.y - (from.y + along_m)).abs() < 0.01 && (floor.x - from.x).abs() < 0.01);
        assert!((floor.z - from.z).abs() < f32::EPSILON);
        let aim = Position {
            x: from.x + 3.0,
            y: from.y + 4.0,
            z: from.z,
        };
        let aiming = Caster {
            aim: Some((aim, NOW)),
            ..world.caster(entity).expect("caster")
        };
        assert_eq!(
            aimed_point(&*world.ground, &aiming, REACH_M, NOW + AIM_POINT_MS),
            aim
        );
        let stale = aimed_point(&*world.ground, &aiming, REACH_M, NOW + AIM_POINT_MS + 1);
        assert_ne!(stale, aim, "an old aim point is not the cast's");
        let far = Caster {
            aim: Some((
                Position {
                    x: from.x + 2.0 * REACH_M,
                    ..from
                },
                NOW,
            )),
            ..world.caster(entity).expect("caster")
        };
        let clamped = aimed_point(&*world.ground, &far, REACH_M, NOW);
        assert!((clamped.horizontal_distance(from) - REACH_M).abs() < 0.01);
    }

    /// Ground that rises northward from the caster: `RISE` metres per metre.
    struct Slope {
        base_m: f32,
        from_y: f32,
    }

    /// The slope's rise per metre north.
    const RISE: f32 = 0.25;

    impl Ground for Slope {
        fn height_at(&self, _x: f32, y: f32) -> Option<f32> {
            Some(self.base_m + (y - self.from_y).max(0.0) * RISE)
        }
    }

    /// A look down a slope that rises ahead meets the slope, nearer than a flat floor at the
    /// caster's height would be (Rain of Arrows sends no aim point: the look on the level's real
    /// ground places it, [`look_meets_level`]). Live 2026-11-21: the server placed every rain on
    /// a flat floor at its caster's height.
    #[test]
    fn a_spell_without_an_aim_point_opens_where_the_look_meets_a_rising_ground() {
        const REACH_M: f32 = 50.0;
        const CAMERA_HEIGHT_M: f32 = 5.0;
        const PITCH: f32 = 0.3;
        /// The terrain walk finds the entry within its halvings.
        const NEAR_M: f32 = 0.01;
        let (world, entity) = spell_fight(&[]);
        let caster = world.caster(entity).expect("caster");
        let from = caster.from;
        let looking = Caster {
            view: Some(LookDir {
                yaw: 0.0,
                pitch: PITCH,
            }),
            camera: Some(Position {
                z: from.z + CAMERA_HEIGHT_M,
                ..from
            }),
            aim: None,
            ..caster
        };
        let slope = Slope {
            base_m: from.z,
            from_y: from.y,
        };
        let at = aimed_point(&slope, &looking, REACH_M, NOW);
        // The look falls `sin` per metre while the slope rises `RISE * cos`: they meet at `t`.
        let along_m = CAMERA_HEIGHT_M / (PITCH.sin() + RISE * PITCH.cos());
        let expected_y = from.y + along_m * PITCH.cos();
        assert!(
            (at.y - expected_y).abs() < NEAR_M && (at.x - from.x).abs() < NEAR_M,
            "on the slope: {at:?}, expected y {expected_y}"
        );
        let flat_y = from.y + CAMERA_HEIGHT_M / PITCH.tan();
        assert!(at.y < flat_y, "nearer than the flat floor at {flat_y}");
        assert!(
            (at.z - slope.height_at(at.x, at.y).expect("height")).abs() < NEAR_M,
            "on the ground's height"
        );
    }

    /// The retail Rain of Arrows of the `Hive_firestaff_and_bow_skill_tree` ledger at
    /// 230.128 s (`spellplace`, 2026-11-21): the camera at (4345.212, 6451.484, 133.646), the
    /// look yaw -0.9535 and pitch 0.6935, no aim point; the rain opened at (4350.21, 6455.00).
    /// The look on the real ground of the open world, its terrain and its solids, gives that
    /// place.
    #[cfg(feature = "local-data")]
    #[test]
    fn the_retail_rain_of_arrows_opens_where_the_look_meets_the_real_ground() {
        const OPEN_WORLD_LEVEL: &str = "newworld_vitaeeterna";
        const REACH_M: f32 = 50.0;
        const CASTER: Position = Position {
            x: 4347.75,
            y: 6453.90,
            z: 128.422_74,
        };
        const CAMERA: Position = Position {
            x: 4345.212,
            y: 6451.484,
            z: 133.646_15,
        };
        const LOOK: LookDir = LookDir {
            yaw: -0.953_475_8,
            pitch: 0.693_490_1,
        };
        const RETAIL_RAIN: [f32; 2] = [4350.21, 6455.00];
        /// Within this of retail's place: the look and the camera of the input came 33 ms
        /// before the spell, and the look on the floor gave retail's places to 0.08 to 0.27 m in
        /// `general-other-01` (live 2026-11-21 study: 0.23 m here; on the terrain alone, under
        /// the structure the caster stood on, 2.06 m).
        const NEAR_M: f32 = 0.3;
        let layout = nw_content::layout::repo_layout();
        let terrain = nw_world::WorldFile::load(&layout, OPEN_WORLD_LEVEL).expect("world file");
        // The live sim's ground (`run::load_level`): the terrain and the level's solids. The
        // caster stood 1.6 m over the terrain, on a structure, and the rain opened on it.
        let collision = nw_world::collision::LevelCollision::load(&layout, OPEN_WORLD_LEVEL)
            .expect("collision file");
        let solids =
            nw_world::collision_index::CollisionIndex::new(nw_world::collision::LevelCollision {
                deferred: Vec::new(),
                ..collision
            });
        let level = nw_sim_core::LevelGround::new(Arc::new(terrain), Arc::new(solids));
        let (world, entity) = spell_fight(&[]);
        let caster = Caster {
            from: CASTER,
            view: Some(LOOK),
            camera: Some(CAMERA),
            aim: None,
            ..world.caster(entity).expect("caster")
        };
        let at = aimed_point(&level, &caster, REACH_M, NOW);
        let off_m = (at.x - RETAIL_RAIN[0]).hypot(at.y - RETAIL_RAIN[1]);
        assert!(off_m < NEAR_M, "{off_m} m from retail's rain: {at:?}");
    }

    /// Retail spawns a projectile entity per shot (projectile study 2026-11-11): a card of the
    /// slice and its projectile state, the time anchor two ticks later, the hit on the state,
    /// and the entity gone its stuck lifetime and one second after the hit.
    #[test]
    fn a_shot_spawns_its_projectile_entity_and_shows_its_hit() {
        const SHOTS: &str = r#"{"source": "test", "shots": [
            {"damage_row": "BowAttack_Hipshot", "row_index": 178,
             "asset": "62020140260a501ba88c5f0f781b76e4", "component": 1,
             "position_component": null, "ranged_attack": 250, "weapon_effect": true,
             "base_speed_mps": 100.0, "flying_lifetime_s": 10.0, "stuck_lifetime_s": 8.0,
             "seen": 1}]}"#;
        const ROW: &str = "BowAttack_Hipshot";
        const NEAR_M: f32 = 1.0;
        const ANCHOR_MS: u64 = 66;
        const FLIGHT_MS: u64 = 300;
        const STUCK_MS: u64 = 8_000;
        const AFTER_END_MS: u64 = 1_000;
        const MOB_NUMBER: u64 = 7;
        let (mut world, caster) = spell_fight(&[]);
        Arc::make_mut(&mut world.content).shot_entities =
            nw_content::shot_entities::ShotEntities::parse(SHOTS).expect("shots");
        let from = world.caster(caster).expect("caster").from;
        let north = AimLine {
            yaw: 0.0,
            pitch: 0.0,
        };
        assert_eq!(
            world.spawn_shot_entity(caster, "No_Such_Row", (from, north), NOW),
            None,
            "a row without an entity"
        );
        let number = world
            .spawn_shot_entity(caster, ROW, (from, north), NOW)
            .expect("the arrow");
        assert_eq!(
            world
                .stations
                .numbers_near(from, NEAR_M)
                .collect::<Vec<_>>(),
            [number]
        );
        let state = |world: &SimWorld| {
            let slot = crate::world::slots::Slot {
                interest: 1,
                new: true,
            };
            let group = world.stations.group(number, slot).expect("its card");
            assert!(matches!(
                group.members[0].state,
                MemberState::GdeMetadata(_)
            ));
            group
                .members
                .iter()
                .find_map(|member| match member.state {
                    MemberState::Projectile(state) => Some((member.component, state)),
                    _ => None,
                })
                .expect("its projectile state")
        };
        let (component, card) = state(&world);
        assert_eq!(component, 1, "the slice's component");
        assert_eq!(
            (card.ranged_attack, card.damage_row),
            (Some(250), Some(178))
        );
        let velocity = card.velocity.expect("velocity");
        assert!(velocity[0].abs() < 0.01 && (velocity[1] - 100.0).abs() < 0.01);
        assert!(card.owner.is_some() && card.weapon_effect.is_some());
        assert_eq!(card.time_anchor_us, None, "the anchor comes later");
        let known = crate::world::slots::Slot {
            interest: 1,
            new: false,
        };
        assert_eq!(world.stations.group(number, known), None, "no change yet");
        world.tick_shot_entities(NOW + ANCHOR_MS);
        assert!(state(&world).1.time_anchor_us.is_some());
        let change = world.stations.group(number, known).expect("the anchor");
        assert_eq!(change.members.len(), 1, "the changed state alone");
        world.shot_entity_hit(number, MOB_NUMBER, from, NOW + FLIGHT_MS);
        let hit = state(&world).1;
        assert!(hit.collided_with.is_some() && hit.flags.is_some());
        world.tick_shot_entities(NOW + FLIGHT_MS + STUCK_MS + AFTER_END_MS - 1);
        assert_eq!(world.stations.numbers_near(from, NEAR_M).count(), 1);
        world.tick_shot_entities(NOW + FLIGHT_MS + STUCK_MS + AFTER_END_MS);
        assert_eq!(
            world.stations.numbers_near(from, NEAR_M).count(),
            0,
            "gone after its stuck lifetime"
        );
    }

    /// Retail spawns a spell entity per cast (Sacred Ground's circle: slice
    /// `spell_aoe_heal_foe`, 8,253 cards). Before, the server spawned none and the spell did
    /// not show (live 2026-11-10).
    #[test]
    fn an_area_spell_with_a_slice_spawns_its_entity_until_it_ends() {
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "094588f7778354589543449b79e2a386",
            "spell_component": 1,
            "ownership_component": 2,
            "position_component": null,
            "members": ["0483310103420000"],
            "unfilled": [],
            "cards": 1
        }]}"#;
        const NEAR_M: f32 = 1.0;
        let (mut world, caster) = spell_fight(&[]);
        let ground = SpellRow {
            cast_distance_m: Some(0.0),
            duration_ms: Some(GROUND_MS),
            target_types: Some("Friend".to_owned()),
            ..spell()
        };
        assert_eq!(
            lowercase_crc32(&ground.id),
            2_055_668_591,
            "the table's spell"
        );
        Arc::make_mut(&mut world.content).spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        let at = world.caster(caster).expect("caster").from;
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW);
        assert_eq!(
            world.stations.numbers_near(at, NEAR_M).count(),
            0,
            "not open yet"
        );
        world.tick_spell_areas(NOW);
        let numbers: Vec<u64> = world.stations.numbers_near(at, NEAR_M).collect();
        assert_eq!(numbers.len(), 1, "its entity");
        assert_eq!(world.spell_entities, [(numbers[0], NOW + GROUND_MS as u64)]);
        world.tick_spell_areas(NOW + TICK_MS);
        assert_eq!(
            world.stations.numbers_near(at, NEAR_M).count(),
            1,
            "one per area"
        );
        world.tick_spell_areas(NOW + GROUND_MS as u64);
        assert_eq!(
            world.stations.numbers_near(at, NEAR_M).count(),
            0,
            "gone with the area"
        );
        // A spell without a slice spawns nothing.
        let other = SpellRow {
            id: "Spell_Test_No_Slice".to_owned(),
            ..ground
        };
        world.cast_ability_spell(caster, "Test", &other, CastKind::Raycast, NOW);
        world.tick_spell_areas(NOW);
        assert!(world.spell_entities.is_empty());
    }

    /// A Sacred Ground entity (slice `spell_aoe_heal_foe`, `AbilityInstanceType` 3, limit 1 in
    /// the player slice) fills child 15 of the caster's state 2267 with its raw id while it is
    /// in the world (retail `20260927-223955-324` 234.425 to 246.422 s); a second one puts the
    /// first out.
    #[test]
    fn a_typed_spell_entity_is_tracked_as_an_ability_instance_of_its_caster() {
        use nw_messages::ability_instances::{AbilityInstance, AbilityInstanceTrackingState};
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "094588f7778354589543449b79e2a386",
            "spell_component": 1,
            "ownership_component": 2,
            "position_component": null,
            "members": ["0483310103420000"],
            "unfilled": [],
            "cards": 1
        }]}"#;
        const INSTANCES: &str = r#"{"limits": {"3": 1}, "slices": {
            "094588f7778354589543449b79e2a386": {
                "path": "slices/items/weapons/spell_aoe_heal_foe.dynamicslice",
                "instance_type": 3
            }}}"#;
        const SACRED_GROUND_CHILD: u8 = 15;
        let (mut world, caster) = spell_fight(&[]);
        let ground = SpellRow {
            cast_distance_m: Some(0.0),
            duration_ms: Some(GROUND_MS),
            target_types: Some("Friend".to_owned()),
            ..spell()
        };
        let content = Arc::make_mut(&mut world.content);
        content.spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        content.ability_instances = serde_json::from_str(INSTANCES).expect("instances");
        let sent = |world: &mut SimWorld| {
            let member = world
                .world
                .get_mut::<Player>(caster)
                .expect("caster")
                .abilities
                .instances
                .take_member(false)?;
            let MemberState::Recorded { body, .. } = member.state else {
                panic!("a recorded body");
            };
            let mut reader = nw_messages::wire::Reader::new(&body);
            AbilityInstanceTrackingState::read(&mut reader).ok()
        };
        // The raw id on the card of the spell entity of slot key `number`, while it is placed.
        let card_ref = |world: &SimWorld, number: u64| {
            world.stations.members(number)?.iter().find_map(|member| {
                match (&member.state, member.component) {
                    (MemberState::GdeMetadata(card), super::super::crafting::CARD_COMPONENT) => {
                        card.gde_ref
                    }
                    _ => None,
                }
            })
        };
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW);
        world.tick_spell_areas(NOW);
        let first = world.spell_entities[0].0;
        let made = sent(&mut world).expect("made");
        let [(child, slot)] = made.slots[..] else {
            panic!("one slot: {made:?}");
        };
        assert_eq!(child, SACRED_GROUND_CHILD);
        assert_eq!(card_ref(&world, first), Some(slot.raw_id));
        assert_eq!(
            slot,
            AbilityInstance::of_entity(slot.created_ns, slot.raw_id)
        );
        world.cast_ability_spell(caster, "Test", &ground, CastKind::Raycast, NOW + TICK_MS);
        world.tick_spell_areas(NOW + TICK_MS);
        let second = sent(&mut world).expect("the second");
        assert_eq!(second.slots[0].0, SACRED_GROUND_CHILD);
        assert_ne!(second.slots[0].1.raw_id, slot.raw_id, "the second entity");
        assert_eq!(card_ref(&world, first), None, "the first went");
        assert_eq!(world.spell_entities.len(), 1);
        world.tick_spell_areas(NOW + TICK_MS + GROUND_MS as u64);
        let gone = sent(&mut world).expect("emptied");
        assert_eq!(gone.slots, [(SACRED_GROUND_CHILD, AbilityInstance::EMPTY)]);
    }

    /// The upgraded Flail Slam's slice numbers its components its own way (retail, 59 of 59
    /// groups of the survey: position 2, spell state 4, delayed events 5 to 10). The spell
    /// state on component 1 crashed the client (live 2026-11-10 and 2026-11-11).
    #[test]
    fn a_spell_entity_sends_each_state_on_its_slice_s_component() {
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "3e1b0819440a5b919418bd82cf136b90",
            "spell_component": 4,
            "ownership_component": null,
            "position_component": 2,
            "members": ["0583310103450000"],
            "unfilled": [],
            "cards": 1
        }]}"#;
        const NEAR_M: f32 = 1.0;
        const INTEREST: u16 = 5;
        let (mut world, caster) = spell_fight(&[]);
        let slam = SpellRow {
            cast_distance_m: Some(0.0),
            ..spell()
        };
        Arc::make_mut(&mut world.content).spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        let at = world.caster(caster).expect("caster").from;
        world.cast_ability_spell(caster, "Test", &slam, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        let number = world
            .stations
            .numbers_near(at, NEAR_M)
            .next()
            .expect("its entity");
        let slot = super::super::slots::Slot {
            interest: INTEREST,
            new: true,
        };
        let group = world.stations.group(number, slot).expect("group");
        let component_of = |wanted: fn(&MemberState) -> bool| {
            group
                .members
                .iter()
                .find(|member| wanted(&member.state))
                .map(|member| member.component)
        };
        assert_eq!(
            component_of(|state| matches!(state, MemberState::Spell(_))),
            Some(4)
        );
        assert_eq!(
            component_of(|state| matches!(state, MemberState::Ownership(_))),
            None
        );
        let position = group
            .members
            .iter()
            .find_map(|member| match &member.state {
                MemberState::Position(position) => Some((member.component, *position)),
                _ => None,
            })
            .expect("its position");
        let spell_state = group
            .members
            .iter()
            .find_map(|member| match &member.state {
                MemberState::Spell(state) => Some(*state),
                _ => None,
            })
            .expect("its spell state");
        assert_eq!(position.0, 2);
        assert_eq!(position.1.position, spell_state.start, "the spell's start");
        assert_eq!(position.1.rotation, spell_state.start_rotation);
    }

    /// A slice with a state the captures give no bytes for (a vitals state) spawns no entity.
    #[test]
    fn a_slice_with_an_unfilled_state_spawns_no_entity() {
        const SLICES: &str = r#"{"spells": [{
            "spell": 2055668591,
            "asset": "212b61e7576556b1b5604f5aaaccbb54",
            "spell_component": 3,
            "ownership_component": 4,
            "position_component": null,
            "members": [],
            "unfilled": ["1:15"],
            "cards": 1
        }]}"#;
        let (mut world, caster) = spell_fight(&[]);
        let area = SpellRow {
            cast_distance_m: Some(0.0),
            ..spell()
        };
        Arc::make_mut(&mut world.content).spell_slices =
            nw_content::spell_slices::SpellSlices::parse(SLICES).expect("slices");
        world.cast_ability_spell(caster, "Test", &area, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        assert!(world.spell_entities.is_empty());
    }

    #[test]
    fn a_projectile_opens_its_secondary_spell_where_it_hits() {
        let (mut world, caster) = spell_fight(&[MOB_X]);
        with_ground_effect(&mut world);
        let vortex = SpellRow {
            radius_m: Some(SPLASH_M),
            damage_row: None,
            status_effects: vec![GROUND.to_owned()],
            ..spell()
        };
        let well = SpellRow {
            secondary: Some(Box::new(vortex)),
            ..bolt(None)
        };
        world.cast_ability_spell(caster, "Test", &well, CastKind::Plain, NOW);
        world.tick_spell_areas(NOW);
        assert!(world.mob_effects.is_empty(), "not there yet");
        let landed = NOW + BOLT_TO_FAR_MS;
        world.player_swings_due(landed);
        world.tick_spell_areas(landed);
        let held = world.mob_effects.get(&mob_entity(0)).expect("effects");
        assert!(holds_effect(held, &world.content.status_effects, GROUND));
    }

    #[test]
    fn the_run_answers_the_tests_of_the_list() {
        let list = list();
        let mut run = AbilityRun::default();
        let staff = Staff;
        let ready = Condition::Not(Box::new(Condition::Cooldown(SMITE.to_owned())));
        assert!(run.holds(&list, &staff, &ready, 0));
        run.press(&[key_1(10)], mapped, no_inputs);
        run.tick(&[&list], &staff, 0, SERVER_MS);
        assert!(!run.holds(&list, &staff, &ready, 1), "on cooldown");
        let resize = Condition::Other("IfCanResizeCharacterController".to_owned());
        assert!(run.holds(&list, &staff, &resize, 0), "a passing guard");
        let installed = Condition::ActionStatus {
            action: SMITE.to_owned(),
            installed: true,
        };
        assert!(run.holds(&list, &staff, &installed, 1));
        let upgraded = Condition::AbilityActive(UPGRADE.to_owned());
        assert!(run.holds(&list, &staff, &upgraded, 0), "the upgrade is on");
        let other = Condition::AbilityActive("Upgrade_LifeStaff_Other".to_owned());
        assert!(!run.holds(&list, &staff, &other, 0));
        let shoot = Condition::Input("attack_shoot".to_owned());
        assert!(!run.holds(&list, &staff, &shoot, 0), "not pressed");
        run.press(&[key_1(11)], mapped, |_| vec!["attack_shoot".to_owned()]);
        assert!(run.holds(&list, &staff, &shoot, 0), "named by the record");
        run.press(&[key_1(12)], mapped, no_inputs);
        assert!(
            run.holds(&list, &staff, &shoot, 0),
            "a message before the tick keeps it"
        );
        run.tick(&[&list], &staff, 0, SERVER_MS);
        run.press(&[key_1(13)], mapped, no_inputs);
        assert!(
            !run.holds(&list, &staff, &shoot, 0),
            "the first message after the tick lets it go"
        );
    }
}

/// The life staff list of the ability table of `local-data/content` (run `content-tool
/// player-abilities` first).
#[cfg(all(test, feature = "local-data"))]
mod retail_tests {
    use std::collections::BTreeSet;

    use nw_content::player_abilities::PlayerAbilities;

    use super::tests::{key_1, no_inputs, strikes};
    use super::*;

    const SACRED_GROUND: &str = "Ability_Lifestaff_SacredGround";
    const SACRED_GROUND_SPELL: &str = "Spell_LifeStaff_SacredGround";
    const SACRED_GROUND_UPGRADE: &str = "Upgrade_Lifestaff_SacredGround_Dmg";
    const SACRED_GROUND_UPGRADE_SPELL: &str = "Spell_LifeStaff_SacredGround_Upgrade";
    /// `Cooldowns_Player` `Ability_Lifestaff_SacredGround`: 20 s.
    const SACRED_GROUND_COOLDOWN_MS: u64 = 20_000;
    const SERVER_MS: u64 = 846_279_677_606;
    const TICK_MS: u64 = 33;
    /// Longer than the start's fragment.
    const RUN_MS: u64 = 3_000;

    /// A player with a life staff (`MagicStaff,Heal`), no inputs, effects or upgrades.
    struct LifeStaff;

    impl Holder for LifeStaff {
        fn tags(&self) -> Vec<&str> {
            vec!["MagicStaff", "Heal"]
        }

        fn has_effect(&self, _: &str) -> bool {
            false
        }

        fn item_in_slot(&self, _: &str) -> bool {
            true
        }

        fn ability_active(&self, _: &str) -> bool {
            false
        }

        fn stats(&self) -> AbilityStats {
            AbilityStats::default()
        }
    }

    /// A player with a weapon of stance `tags`, the abilities `active` (the mastery abilities
    /// it spent points in) and the status effects its abilities gave it.
    struct Armed {
        tags: &'static [&'static str],
        active: Vec<String>,
        effects: Vec<String>,
    }

    impl Holder for Armed {
        fn tags(&self) -> Vec<&str> {
            self.tags.to_vec()
        }

        fn has_effect(&self, effect: &str) -> bool {
            self.effects
                .iter()
                .any(|own| own.eq_ignore_ascii_case(effect))
        }

        fn item_in_slot(&self, _: &str) -> bool {
            true
        }

        fn ability_active(&self, ability: &str) -> bool {
            self.active
                .iter()
                .any(|own| own.eq_ignore_ascii_case(ability))
        }

        fn stats(&self) -> AbilityStats {
            AbilityStats::default()
        }
    }

    /// The stance tags of the player bows (`WeaponItemDefinitions` of build 25810808:
    /// `MannequinTag` `Bow,LongBow` for `BowT1` to `BowT5`).
    const BOW_TAGS: &[&str] = &["Bow", "LongBow"];

    /// Each weapon's ability list class and the stance tags of its weapons (the
    /// `MannequinTag` cells of the player attack table).
    const WEAPONS: [(&str, &[&str]); 15] = [
        ("Sword", &["1H_Melee", "Sword"]),
        ("Rapier", &["1H_Melee", "Rapier"]),
        ("Hatchet", &["1H_Melee", "Axe", "Throwable"]),
        ("Flail", &["1H_Melee", "Flail"]),
        ("Spear", &["2H_Melee", "Spear", "Throwable"]),
        ("2HAxe", &["2H_Melee", "GreatAxe"]),
        ("2hhammer", &["2H_Melee", "Warhammer"]),
        ("GreatSword", &["2H_Melee", "GreatSword"]),
        ("Bow", BOW_TAGS),
        ("Musket", &["2H_Ranged", "Rifle"]),
        ("Blunderbuss", &["2H_Ranged", "Blunderbuss"]),
        ("FireStaff", &["MagicStaff", "Fire"]),
        ("LifeStaff", &["MagicStaff", "Heal"]),
        ("IceMagic", &["MagicGauntlet", "Ice"]),
        ("VoidGauntlet", &["MagicGauntlet", "VoidGauntlet"]),
    ];

    /// The table of the content folder, or of `ABILITY_TABLE_CONTENT_DIR` when set (a table the
    /// content tool wrote elsewhere, before it replaces the live one).
    fn table() -> PlayerAbilities {
        let repo = nw_content::layout::repo_layout();
        let layout = match std::env::var_os("ABILITY_TABLE_CONTENT_DIR") {
            Some(dir) => nw_content::layout::ContentLayout::new(dir, repo.client_build()),
            None => repo,
        };
        PlayerAbilities::load(&layout).expect("ability table")
    }

    #[test]
    fn the_table_numbers_the_ability_keys_as_retail() {
        let table = table();
        let names: Vec<&str> = nw_messages::ABILITY_KEYS
            .iter()
            .map(|number| table.inputs[*number as usize].as_str())
            .collect();
        assert_eq!(names, ["ability1", "ability2", "ability3"]);
    }

    /// A player's steps for one ability, each in one input message, by tick: the key, a click
    /// about 0.5 s later (the spear's ready step throws on a click from 433 to 600 ms, and clears
    /// the press on its start: `ClearActiveAbilityMoveInput`), a click that fires an aimed
    /// ability (the shoot and attack inputs) about 0.7 s after the key, then the key again (a
    /// second press fires some aimed abilities) about 1.2 s after the first. Each step's message
    /// [`STEP_TICKS`] later holds no key and no input.
    const STEPS: [(u64, bool, bool); 4] = [
        (0, true, false),
        (15, false, true),
        (21, false, true),
        (36, true, false),
    ];
    /// The inputs of a click.
    const CLICK_INPUTS: [&str; 3] = ["attack_shoot", "attack_primary", "aim_shoot_release"];
    /// How many ticks after a step its key or click ends.
    const STEP_TICKS: u64 = 3;

    /// The input record of frame `frame`, with the first ability key down or not.
    fn record(frame: u16, key: bool) -> InputRecord {
        if key {
            key_1(frame)
        } else {
            InputRecord {
                u16_after_mask: frame,
                ..InputRecord::default()
            }
        }
    }

    /// What the [`STEPS`] of one ability did.
    struct Stepped {
        /// The events of every tick, in order.
        events: Vec<AbilityEvent>,
        /// Whether the run aimed after each tick ([`AbilityRun::aims`]).
        aims: Vec<bool>,
        /// The ability's cooldown started.
        cooldown: bool,
    }

    /// The [`STEPS`] of ability `ability` (its id, mapped to the first key) on the lists `lists`,
    /// for a player with a weapon of stance `tags` that holds the ability (it spent the mastery
    /// point) and takes the status effects its abilities give it, over [`RUN_MS`].
    fn stepped(lists: &[&AbilityList], tags: &'static [&'static str], ability: &str) -> Stepped {
        let crc = lowercase_crc32(ability);
        let mapped = |key: usize| (key == 0).then_some(crc);
        let mut run = AbilityRun::default();
        let mut holder = Armed {
            tags,
            active: vec![ability.to_owned()],
            effects: Vec::new(),
        };
        let mut done = Stepped {
            events: Vec::new(),
            aims: Vec::new(),
            cooldown: false,
        };
        let mut frame = 10;
        for tick in 0..=RUN_MS / TICK_MS {
            let now = tick * TICK_MS;
            for (at, key, click) in STEPS {
                if tick != at && tick != at + STEP_TICKS {
                    continue;
                }
                let down = tick == at;
                let inputs = |_: &InputRecord| {
                    CLICK_INPUTS
                        .iter()
                        .filter(|_| click && down)
                        .map(|input| (*input).to_owned())
                        .collect()
                };
                frame += 1;
                run.press(&[record(frame, key && down)], mapped, inputs);
            }
            for event in run.tick(lists, &holder, now, SERVER_MS) {
                if let AbilityEvent::Effects(effects) = &event {
                    holder.effects.extend(effects.iter().cloned());
                }
                done.events.push(event);
            }
            done.aims.push(run.aims());
        }
        done.cooldown = run
            .take_cooldown_changes()
            .iter()
            .any(|(_, cooldown)| cooldown.ability == crc);
        done
    }

    /// Undying (skilla): the throws strike a projectile (Rending Throw, Social Distancing,
    /// Javelin), the cast clips cast their spells (Ice Spikes, Ice Pylon, Ice Shower,
    /// Incinerate, Oblivion), and the held or placed abilities start their cooldowns. Not yet:
    /// the javelin (needs a table built with the thrown slices) and Ice Storm's cooldown.
    #[test]
    fn throws_strike_and_cast_clips_cast() {
        let table = table();
        let cases: [(&str, &'static [&'static str], &str); 11] = [
            ("Hatchet", &["1H_Melee", "Axe", "Throwable"], "Ability_Hatchet_RendingThrow"),
            ("Hatchet", &["1H_Melee", "Axe", "Throwable"], "Ability_Hatchet_SocialDistancing"),
            ("Spear", &["2H_Melee", "Spear", "Throwable"], "Ability_Spear_Javelin"),
            ("IceMagic", &["MagicGauntlet", "Ice"], "IceMagic_Spikes"),
            ("IceMagic", &["MagicGauntlet", "Ice"], "IceMagic_IcePylon"),
            ("IceMagic", &["MagicGauntlet", "Ice"], "IceMagic_IceShower"),
            ("IceMagic", &["MagicGauntlet", "Ice"], "IceMagic_IceStorm"),
            ("FireStaff", &["MagicStaff", "Fire"], "Ability_Firestaff_Incinerate"),
            ("FireStaff", &["MagicStaff", "Fire"], "Ability_Firestaff_MeteorShower"),
            ("VoidGauntlet", &["MagicGauntlet", "VoidGauntlet"], "Ability_VoidGauntlet_NullChamber"),
            ("VoidGauntlet", &["MagicGauntlet", "VoidGauntlet"], "Ability_VoidGauntlet_EssenceRupture"),
        ];
        let mut seen = Vec::new();
        for (class, tags, ability) in cases {
            let lists = table.lists_for(&[class]);
            let done = stepped(&lists, tags, ability);
            let casts: Vec<String> = done
                .events
                .iter()
                .filter_map(|event| match event {
                    AbilityEvent::Cast { spell, .. } => Some(spell.id.clone()),
                    _ => None,
                })
                .collect();
            seen.push(format!(
                "{ability} cooldown={} strikes={:?} casts={casts:?}",
                done.cooldown,
                strikes(&done.events)
            ));
        }
        let seen = seen.join("\n");
        println!("{seen}");
        for want in [
            "Ability_Hatchet_RendingThrow cooldown=true strikes=[\"Hatchet_Damage_RendingThrow\"]",
            "Ability_Hatchet_SocialDistancing cooldown=true strikes=[\"Hatchet_Damage_SocialDistancing\"]",
            "IceMagic_Spikes cooldown=true strikes=[] casts=[\"IceMagic_Spell_Spikes\"",
            "IceMagic_IcePylon cooldown=true strikes=[] casts=[\"IceMagic_Spell_Pylon\"]",
            "IceMagic_IceShower cooldown=true strikes=[] casts=[\"IceMagic_Spell_Shower1\", \"IceMagic_Spell_Shower2\", \"IceMagic_Spell_Shower3\", \"IceMagic_Spell_Shower4\", \"IceMagic_Spell_Shower5\"]",
            "Ability_Firestaff_Incinerate cooldown=true strikes=[] casts=[\"Spell_Ability_FireStaff_Incinerate\"",
            "Ability_Firestaff_MeteorShower cooldown=true",
            "Ability_VoidGauntlet_NullChamber cooldown=true strikes=[] casts=[\"VoidGauntlet_NullChamber_AoE\"]",
        ] {
            assert!(seen.contains(want), "{want}\nin\n{seen}");
        }
    }

    /// The abilities whose fire step the [`STEPS`] do not make: the two storms fire through an
    /// action that no transition of the parsed fragments leads to
    /// (`Ability_Fire_Staff_Storm_Loop`, `IceMagic_IceStorm_Cast`; Unknown: the cause), and the
    /// ice pylon starts its cooldown when its placed pylon's ownership message comes
    /// (`IfOwnershipMessageReceived`; the server places no pylon). The bow's aimed shots start
    /// since the table keeps every fragment entry of the tag states: their ready actions set
    /// `PenetratingAim`, `HeavyAim` and `SmokeAim`, whose entries go on to their aims.
    const HELD_AIM_OR_PLACED: [&str; 3] = [
        "Ability_Firestaff_MeteorShower",
        "IceMagic_IcePylon",
        "IceMagic_IceStorm",
    ];

    /// Every active ability of every weapon (an ability with a `Cooldowns_Player` row) but the
    /// [`HELD_AIM_OR_PLACED`] ones starts from the [`STEPS`] of a player with full mana and no
    /// cooldown running: it starts its cooldown.
    #[test]
    fn every_weapon_ability_starts_from_its_key() {
        let table = table();
        let mut refused = Vec::new();
        let mut started = 0;
        for (class, tags) in WEAPONS {
            let lists = table.lists_for(&[class]);
            // The abilities a key of this weapon starts: the shared musket and blunderbuss list
            // names Stopping Power's cooldown, whose key action is in the musket's own list.
            let keyed: BTreeSet<&String> = lists
                .iter()
                .flat_map(|list| &list.actions)
                .filter_map(|action| action.ability.as_ref()?.move_name.as_ref())
                .collect();
            let abilities: BTreeSet<&String> = lists
                .iter()
                .flat_map(|list| list.cooldowns_ms.keys())
                .filter(|ability| keyed.contains(ability))
                .collect();
            assert!(!abilities.is_empty(), "{class} has abilities");
            for ability in abilities {
                if stepped(&lists, tags, ability).cooldown {
                    started += 1;
                } else if !HELD_AIM_OR_PLACED.contains(&ability.as_str()) {
                    refused.push(format!("{class} {ability}"));
                }
            }
        }
        assert!(
            refused.is_empty(),
            "{started} started; refused: {refused:#?}"
        );
    }

    /// The bow's ability lists for a player bow.
    fn bow_run(ability: &str) -> Stepped {
        let table = table();
        let lists = table.lists_for(&["Bow"]);
        stepped(&lists, BOW_TAGS, ability)
    }

    /// The spells `events` cast, with how they aim.
    fn casts(events: &[AbilityEvent]) -> Vec<(String, CastKind)> {
        events
            .iter()
            .filter_map(|event| match event {
                AbilityEvent::Cast { spell, kind, .. } => Some((spell.id.clone(), *kind)),
                _ => None,
            })
            .collect()
    }

    /// The bow's ability shots fire from their key and a click, as the client data says
    /// (`player_bow.adb` and `playeractions_ability_bow.actionlist`, build 25810808):
    /// Penetrating Shot readies (`Bow+PenetratingAim` entry), aims and shoots its
    /// `PenetratingShot` arrow of `Bow_Penetrating_Attack`; Splinter Shot shoots the
    /// `Spell_Ability_Bow_Explosive_Base` arrow of `Bow_ExplosionShot_Projectile` from its
    /// `Bow+LongBow` entry; Rain of Arrows readies (`Bow+HeavyAim`), aims and on the click places
    /// `Spell_Bow_Spell_RainOfArrows` where the aim ray meets the ground; Poison Shot readies
    /// (`Bow+SmokeAim`), aims and shoots `Spell_Ability_Bow_PoisonShot_Projectile`. Each starts
    /// its cooldown. Before, live 2026-11-19: Penetrating Shot and Rain of Arrows started no
    /// cooldown, Splinter Shot fired no shot.
    #[test]
    fn the_bow_ability_shots_fire_from_their_key_and_click() {
        let penetrating = bow_run("Ability_Bow_PenetratingShot");
        assert!(penetrating.cooldown);
        assert_eq!(strikes(&penetrating.events), ["Bow_Penetrating_Attack"]);
        let splinter = bow_run("Ability_Bow_SplinterShot");
        assert!(splinter.cooldown);
        assert_eq!(strikes(&splinter.events), ["Bow_ExplosionShot_Projectile"]);
        let rain = bow_run("Ability_Bow_RainofArrows");
        assert!(rain.cooldown);
        assert_eq!(
            casts(&rain.events),
            [("Spell_Bow_Spell_RainOfArrows".to_owned(), CastKind::Raycast)]
        );
        let poison = bow_run("Ability_Bow_PoisonShot");
        assert!(poison.cooldown);
        assert_eq!(
            casts(&poison.events),
            [(
                "Spell_Ability_Bow_PoisonShot_Projectile".to_owned(),
                CastKind::Plain
            )]
        );
    }

    /// Penetrating Shot and Rain of Arrows show the ability's aim view ([`AbilityRun::aims`]),
    /// Splinter Shot does not (client trace of the live run of 2026-11-19: the boom moved in
    /// for the first two only).
    #[test]
    fn the_bow_ability_aims_show_the_aim_view() {
        assert!(bow_run("Ability_Bow_PenetratingShot").aims.contains(&true));
        assert!(bow_run("Ability_Bow_RainofArrows").aims.contains(&true));
        assert!(!bow_run("Ability_Bow_SplinterShot").aims.contains(&true));
    }

    /// The flail's abilities strike their fragments' hits (`player_flail.adb`: the `CAGE-Damage`
    /// clips of `Ability_Flail_Trip`, `Ability_Flail_Blast`, `Ability_Flail_Burst` and its
    /// follow-up, `Ability_Flail_DefensiveStrike`, and `Ability_Flail_Slam`, whose fragment holds
    /// its standard sphere while Slam is active and its stagger sphere only with
    /// `Upgrade_Flail_Slam_Upgrade2` and a kite shield, which a plain flail holder does not
    /// hold: Observed, the content table since the conditioned clips were kept, 2026-11-12).
    #[test]
    fn the_flail_abilities_strike_their_damage_rows() {
        const FLAIL_TAGS: &[&str] = &["1H_Melee", "Flail"];
        let table = table();
        let lists = table.lists_for(&["Flail"]);
        let struck = |ability: &str| {
            let crc = lowercase_crc32(ability);
            let mapped = |key: usize| (key == 0).then_some(crc);
            let mut run = AbilityRun::default();
            let holder = Armed {
                tags: FLAIL_TAGS,
                active: Vec::new(),
                effects: Vec::new(),
            };
            run.press(&[key_1(10)], mapped, no_inputs);
            (0..=RUN_MS / TICK_MS)
                .flat_map(|tick| strikes(&run.tick(&lists, &holder, tick * TICK_MS, SERVER_MS)))
                .collect::<Vec<_>>()
        };
        assert_eq!(struck("Ability_Flail_Trip"), ["1h_Flail_Ability_Trip"]);
        assert_eq!(struck("Ability_Flail_Blast"), ["1H_Flail_Ability_Blast"]);
        // Burst goes on to its follow-up by a transition clip that needs no second press.
        assert_eq!(
            struck("Ability_Flail_Burst"),
            ["1h_Flail_Ability_Burst", "1H_Flail_Ability_Burst_FollowUp"]
        );
        assert_eq!(
            struck("Ability_Flail_DefensiveStrike"),
            ["1H_Flail_Ability_DefensiveStrike"]
        );
        assert_eq!(struck("Ability_Flail_Slam"), ["1H_Flail_Ability_Slam"]);
    }

    /// `playeractions_ability_musket.actionlist`: Shooter's Stance readies, aims, and a click in
    /// the aim shoots and starts its cooldown; then the musket reloads. Before, the aim ended at
    /// once (its exit test on a key press of this frame read the press as 20 frames long) and the
    /// click reloaded (`ReloadRequired`, set by a branch only after a shot, counted as always
    /// set).
    #[test]
    fn shooters_stance_aims_and_a_click_shoots_and_starts_its_cooldown() {
        const STANCE: &str = "Ability_Musket_ShootersStance";
        /// `Cooldowns_Player` `Ability_Musket_ShootersStance`: 18 s.
        const STANCE_COOLDOWN_MS: u64 = 18_000;
        /// The key, then a click 0.7 s later (in the aim, which starts at 333 ms).
        const STANCE_STEPS: [(u64, bool, bool); 2] = [(0, true, false), (21, false, true)];
        let table = table();
        let lists = table.lists_for(&["Musket"]);
        let crc = lowercase_crc32(STANCE);
        let mapped = |key: usize| (key == 0).then_some(crc);
        let mut run = AbilityRun::default();
        let holder = Armed {
            tags: &["2H_Ranged", "Rifle"],
            active: Vec::new(),
            effects: Vec::new(),
        };
        let mut frame = 10;
        let mut actions: Vec<String> = Vec::new();
        for tick in 0..=RUN_MS / TICK_MS {
            let now = tick * TICK_MS;
            for (at, key, click) in STANCE_STEPS {
                if tick != at && tick != at + STEP_TICKS {
                    continue;
                }
                let down = tick == at;
                let inputs = |_: &InputRecord| {
                    CLICK_INPUTS
                        .iter()
                        .filter(|_| click && down)
                        .map(|input| (*input).to_owned())
                        .collect()
                };
                frame += 1;
                run.press(&[record(frame, key && down)], mapped, inputs);
            }
            run.tick(&lists, &holder, now, SERVER_MS);
            for running in &run.running {
                let list = lists
                    .iter()
                    .find(|list| list_key(list) == running.list)
                    .expect("its list");
                let name = &list.actions[running.action].name;
                if actions.last() != Some(name) {
                    actions.push(name.clone());
                }
            }
        }
        assert_eq!(
            actions,
            [
                "Musket_ShootersStance_Ready",
                "Musket_ShootersStance_Aim_SubState",
                "Musket_ShootersStance_Shoot",
                "Firearm_Reload_SubState",
            ]
        );
        let changes = run.take_cooldown_changes();
        assert_eq!(changes.len(), 1, "{changes:?}");
        let (key, cooldown) = changes[0];
        assert_eq!((key, cooldown.ability), (0, crc));
        assert_eq!(
            cooldown.end_us - cooldown.start_us,
            STANCE_COOLDOWN_MS * US_PER_MS
        );
    }

    /// A life staff player who holds Sacred Ground's first upgrade.
    struct UpgradedLifeStaff;

    impl Holder for UpgradedLifeStaff {
        fn tags(&self) -> Vec<&str> {
            LifeStaff.tags()
        }

        fn has_effect(&self, effect: &str) -> bool {
            LifeStaff.has_effect(effect)
        }

        fn item_in_slot(&self, slot: &str) -> bool {
            LifeStaff.item_in_slot(slot)
        }

        fn ability_active(&self, ability: &str) -> bool {
            ability == SACRED_GROUND_UPGRADE
        }

        fn stats(&self) -> AbilityStats {
            LifeStaff.stats()
        }
    }

    /// The key of an aimed ability, then the click that casts it [`CLICK_TICK`] ticks later
    /// (retail `general-other-01`: Sacred Ground's key at 78.857 s, the click at 79.458 s, the
    /// spell at 79.792 s): the run after [`RUN_MS`] and the spells it cast.
    fn press_then_click(
        lists: &[&AbilityList],
        holder: &dyn Holder,
        mapped: impl Fn(usize) -> Option<u32>,
    ) -> (AbilityRun, Vec<String>) {
        /// The tick of the click: about 0.6 s after the key.
        const CLICK_TICK: u64 = 18;
        let click = |_: &InputRecord| {
            CLICK_INPUTS
                .iter()
                .map(|input| (*input).to_owned())
                .collect()
        };
        let mut run = AbilityRun::default();
        run.press(&[key_1(10)], &mapped, no_inputs);
        let mut casts = Vec::new();
        for tick in 0..=RUN_MS / TICK_MS {
            if tick == CLICK_TICK {
                run.press(&[record(11, false)], &mapped, click);
            } else if tick == CLICK_TICK + STEP_TICKS {
                run.press(&[record(12, false)], &mapped, no_inputs);
            }
            for event in run.tick(lists, holder, tick * TICK_MS, SERVER_MS) {
                if let AbilityEvent::Cast { spell, .. } = event {
                    casts.push(spell.id.clone());
                }
            }
        }
        (run, casts)
    }

    /// Live 2026-11-10: a player with the upgrade got two areas for one press, the plain spell
    /// of the aim and the upgrade of the raycast.
    #[test]
    fn a_sacred_ground_press_with_the_upgrade_casts_the_upgrade_only() {
        let table = table();
        let lists = table.lists_for(&["LifeStaff"]);
        let mapped = |key: usize| (key == 0).then(|| lowercase_crc32(SACRED_GROUND));
        let (_, casts) = press_then_click(&lists, &UpgradedLifeStaff, mapped);
        assert_eq!(casts, [SACRED_GROUND_UPGRADE_SPELL]);
    }

    /// Live 2026-11-14: a swap to the flail in the middle of Sacred Ground's aim left the staff's
    /// actions running with their `Aim` tag; the flail's Trip did not start.
    #[test]
    fn a_weapon_swap_ends_the_old_weapons_actions_and_the_new_ones_start() {
        const AIM_TICKS: u64 = 10;
        const TRIP: &str = "Ability_Flail_Trip";
        let table = table();
        let staff = table.lists_for(&["LifeStaff"]);
        let flail = table.lists_for(&["Flail"]);
        let ground = |key: usize| (key == 0).then(|| lowercase_crc32(SACRED_GROUND));
        let trip = |key: usize| (key == 0).then(|| lowercase_crc32(TRIP));
        let flail_holder = Armed {
            tags: &["1H_Melee", "Flail"],
            active: Vec::new(),
            effects: Vec::new(),
        };
        let mut run = AbilityRun::default();
        run.press(&[key_1(1)], ground, no_inputs);
        for tick in 0..AIM_TICKS {
            run.tick(&staff, &LifeStaff, tick * TICK_MS, SERVER_MS);
        }
        assert!(!run.running.is_empty(), "Sacred Ground aims");
        let swap = run.tick(&flail, &flail_holder, AIM_TICKS * TICK_MS, SERVER_MS);
        assert!(
            run.running.is_empty(),
            "the staff's actions end with the swap"
        );
        assert!(
            !run.tags_on
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case("Aim")),
            "{:?}",
            run.tags_on
        );
        assert!(swap.iter().any(|event| matches!(
            event,
            AbilityEvent::Ended { ability } if *ability == lowercase_crc32(SACRED_GROUND)
        )));
        run.press(&[key_1(2)], trip, no_inputs);
        let started = (AIM_TICKS + 1..AIM_TICKS + 5)
            .flat_map(|tick| run.tick(&flail, &flail_holder, tick * TICK_MS, SERVER_MS));
        assert!(
            started.into_iter().any(|event| matches!(
                event,
                AbilityEvent::Started { ability, .. } if ability == lowercase_crc32(TRIP)
            )),
            "the Trip starts after the swap"
        );
    }

    /// Live 2026-11-10: Sacred Ground cast once, then no press cast again (its aim action ran on
    /// after the cast), and a click later than the 0.67 s of the ready fragment cast nothing
    /// (the aim loop it goes on with was not in the table).
    #[test]
    fn sacred_ground_casts_after_a_long_aim_and_again_after_its_cooldown() {
        /// The click of the first press: 2 s after the key, in the aim loop.
        const LONG_AIM_TICK: u64 = 60;
        /// The second key, after the 20 s cooldown, and its click 0.6 s later.
        const SECOND_KEY_TICK: u64 = 700;
        const SECOND_CLICK_TICK: u64 = SECOND_KEY_TICK + 18;
        const LAST_TICK: u64 = SECOND_CLICK_TICK + 30;
        const FIRST_FRAME: u16 = 10;
        let table = table();
        let lists = table.lists_for(&["LifeStaff"]);
        let mapped = |key: usize| (key == 0).then(|| lowercase_crc32(SACRED_GROUND));
        let click = |_: &InputRecord| {
            CLICK_INPUTS
                .iter()
                .map(|input| (*input).to_owned())
                .collect()
        };
        let mut run = AbilityRun::default();
        let mut frame = FIRST_FRAME;
        let mut cast_ticks = Vec::new();
        for tick in 0..=LAST_TICK {
            let is_key = tick == 0 || tick == SECOND_KEY_TICK;
            let is_click = tick == LONG_AIM_TICK || tick == SECOND_CLICK_TICK;
            let click_ends =
                tick == LONG_AIM_TICK + STEP_TICKS || tick == SECOND_CLICK_TICK + STEP_TICKS;
            if is_key || is_click || click_ends {
                frame += 1;
            }
            if is_key {
                run.press(&[key_1(frame)], mapped, no_inputs);
            } else if is_click {
                run.press(&[record(frame, false)], mapped, click);
            } else if click_ends {
                run.press(&[record(frame, false)], mapped, no_inputs);
            }
            for event in run.tick(&lists, &LifeStaff, tick * TICK_MS, SERVER_MS) {
                if let AbilityEvent::Cast { spell, .. } = event {
                    assert_eq!(spell.id, SACRED_GROUND_SPELL);
                    cast_ticks.push(tick);
                }
            }
        }
        assert_eq!(cast_ticks.len(), 2, "one cast per press: {cast_ticks:?}");
        assert!(
            cast_ticks[0] >= LONG_AIM_TICK,
            "the first at its late click"
        );
        assert!(
            cast_ticks[1] >= SECOND_CLICK_TICK,
            "the second at its click"
        );
    }

    #[test]
    fn a_sacred_ground_press_casts_its_spell_once_with_its_cooldown_and_mana() {
        let table = table();
        let lists = table.lists_for(&["LifeStaff"]);
        let mapped = |key: usize| (key == 0).then(|| lowercase_crc32(SACRED_GROUND));
        let (mut run, casts) = press_then_click(&lists, &LifeStaff, mapped);
        assert_eq!(casts, [SACRED_GROUND_SPELL], "one cast, no upgrade");
        let changes = run.take_cooldown_changes();
        assert_eq!(changes.len(), 1, "{changes:?}");
        let (key, cooldown) = changes[0];
        assert_eq!(key, 0);
        assert_eq!(cooldown.ability, lowercase_crc32(SACRED_GROUND));
        assert_eq!(
            cooldown.end_us - cooldown.start_us,
            SACRED_GROUND_COOLDOWN_MS * US_PER_MS
        );
        assert!(run.mana.current < MANA_MAX, "the cast spent mana");
    }

    /// The player's input messages of the live bow test (VM, 2026-11-19), in sections.
    const LIVE_BOW_KEYS: &str = include_str!("testdata/bow-live-keys-2026-11-19.txt");
    /// The player's input messages of the live bow test of 2026-11-21 (VM), in sections.
    const LIVE_BOW_KEYS_NOV_21: &str = include_str!("testdata/bow-live-keys-2026-11-21.txt");
    /// The ids of the abilities on the keys Q, R and F in the live test (its `ability keys`
    /// lines: `mapped=[Some(3511089424), Some(1088631440), Some(813723660)]`).
    const LIVE_MAPPED: [&str; 3] = [PENETRATING_SHOT, SPLINTER_SHOT, RAIN_OF_ARROWS];
    const PENETRATING_SHOT: &str = "Ability_Bow_PenetratingShot";
    const SPLINTER_SHOT: &str = "Ability_Bow_SplinterShot";
    const RAIN_OF_ARROWS: &str = "Ability_Bow_RainofArrows";
    const RAIN_SPELL: &str = "Spell_Bow_Spell_RainOfArrows";
    const RAIN_SHOT_FRAGMENT: &str = "Bow_Shoot_RainOfArrows";
    /// The passive the live player held: its action ran all the time and cast its spell in each
    /// chain (live log: `ability spell cast ... Passive_Bow_Skirmish_HasteWhenFoesNear` 13 ms
    /// after each press).
    const HASTE_PASSIVE: &str = "Passive_Bow_Skirmish_HasteWhenFoesNear";
    /// The input words of a record: the input numbers 0 to 595 of build 25810808.
    const INPUT_VALUES: usize = 10;
    /// Ticks run after a section's last message.
    const TAIL_MS: u64 = 3_000;

    /// What the live messages of a section did, each with the time (ms after the section's first
    /// message) of the tick that gave it.
    struct LiveRun {
        events: Vec<(u64, AbilityEvent)>,
        /// The started cooldowns: when, and the ability's CRC-32.
        cooldowns: Vec<(u64, u32)>,
        /// The length of the rain's shot fragment ([`RAIN_SHOT_FRAGMENT`]), ms.
        rain_shot_ms: u64,
    }

    impl LiveRun {
        fn strikes(&self) -> Vec<(u64, String)> {
            self.events
                .iter()
                .filter_map(|(at, event)| match event {
                    AbilityEvent::Strike(attack) => Some((*at, attack.damage_row.clone())),
                    _ => None,
                })
                .collect()
        }

        fn casts_of(&self, spell: &str) -> Vec<(u64, CastKind)> {
            self.events
                .iter()
                .filter_map(|(at, event)| match event {
                    AbilityEvent::Cast {
                        spell: own, kind, ..
                    } if own.id == spell => Some((*at, *kind)),
                    _ => None,
                })
                .collect()
        }

        fn cooldowns_of(&self, ability: &str) -> Vec<u64> {
            let crc = lowercase_crc32(ability);
            self.cooldowns
                .iter()
                .filter(|(_, own)| *own == crc)
                .map(|(at, _)| *at)
                .collect()
        }

        fn ends_of(&self, ability: &str) -> Vec<u64> {
            let crc = lowercase_crc32(ability);
            self.events
                .iter()
                .filter_map(|(at, event)| {
                    matches!(event, AbilityEvent::Ended { ability } if *ability == crc)
                        .then_some(*at)
                })
                .collect()
        }
    }

    /// Runs the messages of section `name` of the live keys file `keys` ([`LIVE_BOW_KEYS`],
    /// [`LIVE_BOW_KEYS_NOV_21`]) through the bow's lists for the live player (a bow, the
    /// [`LIVE_MAPPED`] abilities and the [`HASTE_PASSIVE`]): the ticks come every [`TICK_MS`]
    /// from `tick_phase_ms`, and each message is read before the first tick at or after its time.
    fn live_run(keys: &str, name: &str, tick_phase_ms: u64) -> LiveRun {
        let table = table();
        let lists = table.lists_for(&["Bow"]);
        let number = |input: &str| {
            let at = table.inputs.iter().position(|own| own == input);
            u32::try_from(at.expect(input)).expect("input number")
        };
        let header = format!("@ {name} ");
        let messages: Vec<(u64, Vec<InputRecord>)> = keys
            .lines()
            .skip_while(|line| !line.starts_with(&header))
            .skip(1)
            .take_while(|line| !line.starts_with('@'))
            .filter(|line| !line.starts_with('#'))
            .map(|line| {
                let mut fields = line.split(' ');
                let at_ms = fields.next().and_then(|ms| ms.parse().ok()).expect("time");
                let records = fields
                    .map(|record| {
                        let (counter, inputs) = record.split_once(':').expect("counter:inputs");
                        let mut values = vec![0_u64; INPUT_VALUES];
                        for input in inputs.split(',').filter(|input| !input.is_empty()) {
                            let bit = number(input);
                            values[(bit / u64::BITS) as usize] |= 1 << (bit % u64::BITS);
                        }
                        InputRecord {
                            u16_after_mask: counter.parse().expect("counter"),
                            slots: nw_messages::InputSlots {
                                values,
                                ..nw_messages::InputSlots::default()
                            },
                            ..InputRecord::default()
                        }
                    })
                    .collect();
                (at_ms, records)
            })
            .collect();
        assert!(!messages.is_empty(), "section {name}");
        let crcs = LIVE_MAPPED.map(lowercase_crc32);
        let mapped = |key: usize| crcs.get(key).copied();
        let inputs_of = |record: &InputRecord| {
            (0_u32..)
                .zip(&table.inputs)
                .filter(|(at, _)| record.input_on(*at))
                .map(|(_, input)| input.clone())
                .collect()
        };
        let mut holder = Armed {
            tags: BOW_TAGS,
            active: LIVE_MAPPED
                .iter()
                .chain(&[HASTE_PASSIVE])
                .map(|ability| (*ability).to_owned())
                .collect(),
            effects: Vec::new(),
        };
        let mut run = AbilityRun::default();
        let mut done = LiveRun {
            events: Vec::new(),
            cooldowns: Vec::new(),
            rain_shot_ms: lists
                .iter()
                .find_map(|list| list.fragment(RAIN_SHOT_FRAGMENT))
                .expect("the rain shot")
                .length_ms,
        };
        let last_ms = messages.last().map_or(0, |(at_ms, _)| *at_ms) + TAIL_MS;
        let mut next = messages.iter().peekable();
        for now in (tick_phase_ms..=last_ms).step_by(usize::try_from(TICK_MS).expect("tick")) {
            while let Some((_, records)) = next.next_if(|(at_ms, _)| *at_ms <= now) {
                run.press(records, mapped, inputs_of);
            }
            for event in run.tick(&lists, &holder, now, SERVER_MS) {
                if let AbilityEvent::Effects(effects) = &event {
                    holder.effects.extend(effects.iter().cloned());
                }
                done.events.push((now, event));
            }
            done.cooldowns.extend(
                run.take_cooldown_changes()
                    .into_iter()
                    .map(|(_, cooldown)| (now, cooldown.ability)),
            );
        }
        done
    }

    /// Live 2026-11-19 20:35:01 to 20:35:15, the player's own messages (ms after 20:35:01.004):
    /// Q at 1,100 readied Penetrating Shot, R at 3,270 shot Splinter Shot from its aim; Q at
    /// 6,660 and the click at 7,200 must shoot Penetrating Shot with its 18 s cooldown, and F at
    /// 9,810 must aim Rain of Arrows until the click at 10,640 places it, its shot playing the
    /// ability to its end. Before: Splinter Shot left the aim's `PenetratingAim` tag on (the aim's
    /// `ClearMannequinTagGroup Aiming` and the tag group were not in the table), so every later Q
    /// was refused (`its activation does not hold`, `tags_on=["PenetratingAim"]`) and the click
    /// shot a plain `BowAttack1`; the passive's spell counted as Rain of Arrows' placed spell, so
    /// its shot fired 400 ms after F with no click (cooldown 20:35:11.246, area 11.516), and the
    /// shot's start ended the ability.
    #[test]
    fn the_live_bow_keys_shoot_penetrating_shot_after_splinter_shot_and_place_the_rain() {
        const SECOND_Q_MS: u64 = 6_660;
        const Q_CLICK_MS: u64 = 7_200;
        const F_CLICK_MS: u64 = 10_640;
        /// A click is read in the tick after its message, and a transition takes one more.
        const CLICK_TICKS_MS: u64 = 3 * TICK_MS;
        let live = live_run(LIVE_BOW_KEYS, "q-r-q-f", 0);
        let strikes = live.strikes();
        let splinter: Vec<&(u64, String)> = strikes
            .iter()
            .filter(|(_, row)| row == "Bow_ExplosionShot_Projectile")
            .collect();
        assert_eq!(splinter.len(), 1, "{strikes:?}");
        assert_eq!(live.cooldowns_of(SPLINTER_SHOT).len(), 1);
        let penetrating: Vec<u64> = strikes
            .iter()
            .filter(|(_, row)| row == "Bow_Penetrating_Attack")
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(penetrating.len(), 1, "{strikes:?}");
        assert!(
            (Q_CLICK_MS..=Q_CLICK_MS + CLICK_TICKS_MS).contains(&penetrating[0]),
            "shot at the click: {penetrating:?}"
        );
        let cooldowns = live.cooldowns_of(PENETRATING_SHOT);
        assert_eq!(
            cooldowns,
            [penetrating[0]],
            "its cooldown starts with the shot"
        );
        assert!(cooldowns[0] > SECOND_Q_MS);
        let rain = live.casts_of(RAIN_SPELL);
        assert_eq!(rain.len(), 1, "one rain: {rain:?}");
        let (placed_ms, kind) = rain[0];
        assert_eq!(
            kind,
            CastKind::Raycast,
            "placed where the aim meets the ground"
        );
        assert!(
            (F_CLICK_MS..=F_CLICK_MS + CLICK_TICKS_MS).contains(&placed_ms),
            "placed at the click: {placed_ms}"
        );
        let rain_cooldowns = live.cooldowns_of(RAIN_OF_ARROWS);
        assert_eq!(rain_cooldowns.len(), 1);
        assert!(
            rain_cooldowns[0] >= placed_ms,
            "the shot starts after the place"
        );
        let ends = live.ends_of(RAIN_OF_ARROWS);
        assert_eq!(ends.len(), 1, "{ends:?}");
        assert!(
            ends[0] + TICK_MS >= rain_cooldowns[0] + live.rain_shot_ms,
            "the ability plays to the shot's end: {ends:?}"
        );
    }

    /// Live 2026-11-19 20:36:50 to 20:37:15 (ms after 20:36:50.044): F at 959 and again at
    /// 1,229, then F at 22,690 and again at 23,190; each pair places one Rain of Arrows by a
    /// raycast within 15 frames of its second press, as the aim starts or in it
    /// (`Bow_RainOfArrows_AimSubState`'s `CastSpellRaycast`: `HeavyAim` and the key again within
    /// 15 frames, or a click; live: 20:36:51.417, 143 ms after the second press). Before, the
    /// second pair's shot fired at 23,137 from the passive's spell, before the second press
    /// (live cooldown 20:37:13.181, a plain cast).
    #[test]
    fn each_live_rain_of_arrows_press_pair_places_one_rain_at_its_second_press() {
        const SECOND_PRESSES_MS: [u64; 2] = [1_229, 23_190];
        /// The aim's raycast test counts a press for 15 client frames (`BackTicks="15"`); the aim
        /// starts 400 ms after the first press, inside that.
        const PRESS_COUNTS_MS: u64 = 15 * CLIENT_FRAME_MS;
        let live = live_run(LIVE_BOW_KEYS, "f-twice", 0);
        let rain = live.casts_of(RAIN_SPELL);
        assert_eq!(rain.len(), SECOND_PRESSES_MS.len(), "{rain:?}");
        for ((placed_ms, kind), press_ms) in rain.into_iter().zip(SECOND_PRESSES_MS) {
            assert_eq!(kind, CastKind::Raycast);
            assert!(
                (press_ms..=press_ms + PRESS_COUNTS_MS).contains(&placed_ms),
                "placed at {placed_ms}, the press at {press_ms}"
            );
        }
        assert_eq!(
            live.cooldowns_of(RAIN_OF_ARROWS).len(),
            SECOND_PRESSES_MS.len()
        );
    }

    /// Live 2026-11-21 03:13:00.900 to 03:13:12 (ms after 03:13:00.900): F at 361 aimed Rain of
    /// Arrows; the click at 4,401 (`attack_shoot`, on in the frame of the press only, from the
    /// left mouse button and from a pad's right trigger alike: `defaultprofile.xml` binds the
    /// action to `mouse1` and `az_triggerr_btn`) must place the rain. Live, the ticks came just
    /// before the messages (the cast at 03:13:09.009, one tick after the click at 08.976), the
    /// next message came 29 ms after the click and before the next tick, and its inputs took the
    /// click's place: the clicks at 4,401 and 7,400 placed nothing, the one at 8,070 did. The run
    /// ticks so: 11 ms into each section of [`TICK_MS`], one tick at 4,400.
    #[test]
    fn a_click_in_the_rain_aim_places_the_rain_when_the_next_message_comes_before_the_tick() {
        const FIRST_CLICK_MS: u64 = 4_401;
        /// The live phase: a tick 1 ms before the click's message.
        const LIVE_TICK_PHASE_MS: u64 = 11;
        let live = live_run(LIVE_BOW_KEYS_NOV_21, "f-clicks", LIVE_TICK_PHASE_MS);
        let rain = live.casts_of(RAIN_SPELL);
        assert_eq!(rain.len(), 1, "one rain: {rain:?}");
        let (placed_ms, kind) = rain[0];
        assert_eq!(kind, CastKind::Raycast);
        assert!(
            (FIRST_CLICK_MS..=FIRST_CLICK_MS + TICK_MS).contains(&placed_ms),
            "placed at the first click's tick: {placed_ms}"
        );
    }

    /// The live Penetrating Shot of 2026-11-19 (section `q-r-q-f`: Q at 6,660, the click at
    /// 7,200) fires its ability at the shot and plays it on: one start for each press, the fire
    /// ([`AbilityEvent::Casting`]) at the shot, and the end after the shot, not at it. Before,
    /// live 2026-11-21 03:12:51.174: the shot ended the ability and started it again in one tick,
    /// and the own state closed the aim with no shot.
    #[test]
    fn the_live_penetrating_shot_fires_its_ability_at_the_click_and_plays_on() {
        const PRESSES: usize = 2;
        let live = live_run(LIVE_BOW_KEYS, "q-r-q-f", 0);
        let crc = lowercase_crc32(PENETRATING_SHOT);
        let shot_ms = live
            .strikes()
            .into_iter()
            .find(|(_, row)| row == "Bow_Penetrating_Attack")
            .map(|(at, _)| at)
            .expect("the shot");
        let of = |wanted: fn(&AbilityEvent) -> Option<u32>| -> Vec<u64> {
            live.events
                .iter()
                .filter(|(_, event)| wanted(event) == Some(crc))
                .map(|(at, _)| *at)
                .collect()
        };
        let starts = of(|event| match event {
            AbilityEvent::Started { ability, .. } => Some(*ability),
            _ => None,
        });
        assert_eq!(starts.len(), PRESSES, "{starts:?}");
        assert!(starts.iter().all(|at| *at < shot_ms), "{starts:?}");
        let fires = of(|event| match event {
            AbilityEvent::Casting { ability } => Some(*ability),
            _ => None,
        });
        assert_eq!(fires, [shot_ms]);
        let ends = live.ends_of(PENETRATING_SHOT);
        assert!(ends.iter().all(|at| *at != shot_ms), "{ends:?}");
        assert!(ends.iter().any(|at| *at > shot_ms), "{ends:?}");
    }

    /// Undying: a sim border carries the mana, its regen, the rune charge and the frames read:
    /// a press the giver read starts no ability again on the taker.
    #[test]
    fn a_crossing_keeps_the_mana_rune_and_frames_read() {
        let mut old = AbilityRun::default();
        old.mana.max = 150.0;
        old.mana.current = 42.5;
        old.mana.sent = Some(40.0);
        old.mana.regen_per_s = 6.0;
        old.charge.points = 30.0;
        old.charge.sent = Some(3);
        let mut new = AbilityRun::default();
        new.continue_from(&old.carried_mana(), Some(99), 7_000);
        assert_eq!(new.carried_mana(), old.carried_mana());
        assert_eq!(new.last_frame, Some(99));
        assert!(!new.crossing_busy());
    }
}

/// Undying (skillc): the skill audit's cast harness with an incoming hit.
#[cfg(all(test, feature = "local-data"))]
mod riposte_tests {
    use nw_content::player_abilities::PlayerAbilities;

    use super::tests::{key_1, strikes};
    use super::*;

    const SERVER_MS: u64 = 846_279_677_606;
    const TICK_MS: u64 = 33;
    const RIPOSTE: &str = "Ability_Rapier_Riposte";
    const RAPIER_TAGS: &[&str] = &["1H_Melee", "Rapier"];

    /// A rapier player that holds Riposte and takes the effects its abilities give it.
    struct Rapier {
        effects: Vec<String>,
    }

    impl Holder for Rapier {
        fn tags(&self) -> Vec<&str> {
            RAPIER_TAGS.to_vec()
        }

        fn has_effect(&self, effect: &str) -> bool {
            self.effects
                .iter()
                .any(|own| own.eq_ignore_ascii_case(effect))
        }

        fn item_in_slot(&self, _: &str) -> bool {
            true
        }

        fn ability_active(&self, ability: &str) -> bool {
            ability.eq_ignore_ascii_case(RIPOSTE)
        }

        fn stats(&self) -> AbilityStats {
            AbilityStats::default()
        }
    }

    /// The events of a Riposte press at 0 and a hit landing at `hit_ms`, over 2 s.
    fn riposte(hit_ms: Option<u64>) -> Vec<AbilityEvent> {
        let table = PlayerAbilities::load(&nw_content::layout::repo_layout()).expect("table");
        let lists = table.lists_for(&["Rapier"]);
        let crc = lowercase_crc32(RIPOSTE);
        let mapped = |key: usize| (key == 0).then_some(crc);
        let mut run = AbilityRun::default();
        let mut holder = Rapier {
            effects: Vec::new(),
        };
        let mut events = Vec::new();
        for tick in 0..=2_000 / TICK_MS {
            let now = tick * TICK_MS;
            if tick < 4 {
                // A record of frame 11 to 14: the key is down in the first.
                #[allow(clippy::cast_possible_truncation, reason = "four frames")]
                let frame = 11 + tick as u16;
                let record = if tick == 0 {
                    key_1(frame)
                } else {
                    InputRecord {
                        u16_after_mask: frame,
                        ..InputRecord::default()
                    }
                };
                run.press(&[record], mapped, |_: &InputRecord| Vec::new());
            }
            if hit_ms.is_some_and(|at| (now..now + TICK_MS).contains(&at)) {
                run.damaged(now);
            }
            for event in run.tick(&lists, &holder, now, SERVER_MS) {
                if let AbilityEvent::Effects(effects) = &event {
                    holder.effects.extend(effects.iter().cloned());
                }
                events.push(event);
            }
        }
        events
    }

    #[test]
    fn riposte_counters_a_hit_in_its_window_and_only_then() {
        let quiet = riposte(None);
        assert!(
            strikes(&quiet).is_empty(),
            "no hit: no counter ({:?})",
            strikes(&quiet)
        );
        let countered = riposte(Some(400));
        let rows = strikes(&countered);
        assert!(
            rows.iter().any(|row| row.starts_with("1H_Rapier_Riposte_Stun")),
            "a hit at 400 ms starts the counter's stun strike ({rows:?})"
        );
        let late = riposte(Some(1_900));
        assert!(
            strikes(&late).is_empty(),
            "a hit after the loop's 1 s window: no counter"
        );
    }
}
