// SPDX-License-Identifier: AGPL-3.0-or-later
//! Attacks, hits and player health (M6-A spec sections 7 and 8).
//!
//! [`SimWorld::attack`] is the one attack of a player: it checks the attack (parent spec section
//! 9: range and attack rate), rolls the hit, and applies it with [`SimWorld::apply_hit`], which
//! mob attacks and hits from other sims use too. A player at 0 health is dead: it cannot move or
//! attack, every mob forgets it, its character is saved at once, and it lives again with full
//! health where it died when its client asks (M6-B spec section 8).
//!
//! Hits and deaths send messages (M6-B spec section 7): a hit made sends the attacker a 2071, a
//! hit applied on a player sends it a 3601, and a death a 4299. A mob's melee hit on a player
//! sends it a 2218; while the player holds block, the hit does no damage and the 2218 says so
//! (live-tutorial note, section 7). They wait in the world until
//! [`SimWorld::take_messages`] or the tick takes them.
//!
//! [`SimWorld::attack_input`] turns the attack bits of a client's input records into the basic
//! attacks of the weapon's stance ([`nw_content::player_attacks`]): a press during an attack's
//! combo link starts the link's step, else the stance's first; the hold picks the step's light,
//! heavy or charged attack. A melee attack sweeps its `CAGE-Damage` shapes through their windows
//! against every target ([`SimWorld::sweep`]); a projectile or a hit scan fires
//! ([`SimWorld::player_swings_due`]). A stance effect the player holds gives the stance's variant
//! ([`nw_content::player_attacks::Stance::with_effects`]).

use bevy_ecs::component::Component;
use bevy_ecs::entity::Entity;
use nw_bus::{BusId, ConnectionRef, Hit};
use std::sync::Arc;

use nw_content::character_points::ATTRIBUTE_COUNT;
use nw_content::combat::{
    AffixDamage, AttackRow, CombatData, DamageCategory, IncomingHit, LevelRow, MobGuard,
    RangedBlock, RowImpacts, WeaponRow,
};
use nw_content::passive_abilities::Trigger;
use nw_content::player_attacks::{
    AttackHit, AttackKind, AttackMotion, BasicAttack, GritWindow, Homing, MeleeShape, Stance,
};
use nw_content::player_sequences::StanceSequences;
use nw_content::respawn_points::{nearest_respawn_point, respawn_point};
use nw_content::status_effects::{Control, RowKey};
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::paperdoll::slot;
use nw_messages::{
    AdjustFxScriptsMsg, DamageDealtMsg, DamageItem, DeathRecapMsg, HIT_TAG, InputRecord,
    MeleeDamage, MeleeHitMsg, OnDamageMsg, ServerMessage, SpreadshotProcessedMsg,
    SpreadshotRequestMsg,
};
use nw_sim_core::character::swim_floor;
use nw_sim_core::tracking::DODGE_BUFFER_MS;
use nw_sim_core::{
    AmongCharacters, CharacterBody, Damage, Ground, Health, LevelGround, PlayerAttack,
    TUTORIAL_START, TrackedBody, armor_rating, armor_share, mob_hit, player_hit,
    weapon_damage_scale,
};

use super::abilities::fresh_aim;
use super::anti_cheat::Suspect;
use super::encounter::Tutorial;
use super::encounter_roots::EncounterObjects;
use super::gear::{Gear, ItemReason, unix_ns};
use super::hit_reaction::{Grit, PlayerReaction, ReactionCount};
use super::hit_shape::{
    MOB_SWING_HALF_ARC_RAD, PLAYER_CAPSULE, SweptShape, Wedge, bodies_overlap, body_frame,
    homing_score, turn,
};
use super::members::OWN_STATE_LEAD;
use super::mob_timeline::{HitSide, limiter_chain_count, yaw_toward};
use super::passives::{EventCause, HitAim, HitMods};
use super::projectile::{Shot, ShotHit};
use super::stamina::{Dodge, Guard};
use super::{Body, MESSAGE_CHANNEL, Outgoing, Placement, Player, Position, SimWorld};
use crate::combat::{AttackOutcome, AttackRefusal, RemoteHit, RespawnRefusal};
use crate::mob_ai::GuardHit;
use crate::mobs::{
    Capsule, DEFAULT_BLOCK_STAMINA, DEFAULT_HIT_TAG, MobAttackIntent, MobReach, MoveHit,
    spawn_index,
};
use crate::objectives::Event;

/// The game event a player's kill of another player fires for the killer.
pub(super) const PLAYER_KILL_EVENT: &str = "PlayerKill";
/// How high above the sea a player still swims (Inferred: retail swam at 0.0 to 1.55 m above the
/// tutorial's sea and walked onto the beach at 3.5 m).
const SWIM_HEIGHT_M: f32 = 1.6;
/// How far from its death place an open-world player may come back at a public respawn point (a
/// shrine, a settlement or outpost, a permanent camp, a war camp), across the ground. Observed
/// (probe `respawnstore` of the tools repository, 2026-11-28): 108 retail requests (1938) of 137
/// ledgers that named a capital of the open world moved the player 1.2 to 1,420.8 m from its
/// death place (the farthest: `NH-MSQ-3` 579.012 s, the eighth-nearest shrine; `MSQ20-lv65`
/// 856.202 s, 1,218.0 m), so retail offers more than the nearest point. The one longer move,
/// 6,802.8 m (`soultrialhealervg` 411.772 s), left a soul trial for the open world. Inferred: a
/// margin over the farthest; a point farther away is a client that names a point it was not
/// offered, and it comes back at the known point nearest its death.
const RESPAWN_REACH_M: f32 = 2_000.0;

/// The armor slots whose items rate a player's armor (`ArmorItemDefinitions`).
const ARMOR_SLOTS: [u32; 5] = [slot::HEAD, slot::CHEST, slot::HANDS, slot::LEGS, slot::FEET];

/// The armor rating of a mob of level row `level` against a hit of `category`.
fn mob_armor(level: &LevelRow, category: DamageCategory) -> f64 {
    if category == DamageCategory::Elemental {
        level.elemental_armor_rating
    } else {
        level.physical_armor_rating
    }
}

/// The share of a hit that armor taking off `share` takes off once the armor is `scale` times
/// as much (a rend effect: `PhysicalArmor` -0.1 is 0.9): `armor / (armor + k)` with the armor
/// scaled, from the share alone. A hit of the `True` category takes no armor.
fn rent_share(share: f64, scale: f64, category: DamageCategory) -> f64 {
    if category == DamageCategory::True || share <= 0.0 {
        return 0.0;
    }
    if share >= 1.0 {
        return share;
    }
    let armor = share / (1.0 - share) * scale;
    armor / (armor + 1.0)
}

/// Undying (perks1): `threat` times `scale`, rounded (a few thousand points).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "threat of a few thousand points, scale above 0"
)]
fn scaled_threat(threat: u64, scale: f64) -> u64 {
    if (scale - 1.0).abs() < f64::EPSILON {
        return threat;
    }
    (threat as f64 * scale).round() as u64
}

/// The visual script of a heal: crc32 of `potionheal` (retail 608 after the potion).
const HEAL_SCRIPT: u32 = 0xf7e1_e0d6;
/// Microseconds per millisecond.
const US_PER_MS: u64 = 1000;
/// When a mount food takes effect after its quick slot press (its `MannequinTag` `MountItem` is
/// no use of a weapon stance). Observed: retail's press record of
/// `9401_tutorialfood-Hungry-as-a-horse` at 67.12 s, the emptied quick slot and the done quest
/// step at 67.81 s.
pub(super) const MOUNT_FOOD_USE_MS: u64 = 690;
/// A blocked hit that breaks the guard takes half its health (newchar-retail 422387: 17.025 of
/// the same attack's 34.05 unblocked).
const BROKEN_GUARD_DAMAGE_DIVISOR: u32 = 2;
/// The `BlockStability` of a mob's guard in the blocked hit's stamina (`AttackRow::block_stamina`):
/// none: its guard takes its own share of the hit's block stamina
/// ([`nw_content::combat::MOB_GUARD_STAMINA_SHARE`]; Observed: the share was the same for
/// guards whose main hands have a `BlockStability` of 15, such as `Undead_Navigator_Pistol`,
/// `1hSwordT1Damned` and `Lost_Knight_Axe`).
const NO_BLOCK_STABILITY: f64 = 0.0;
/// How far from a player's body the mobs whose capsules stop it are looked for, m (Inferred: an
/// input message moves the body by at most eight records, under 2 m at a sprint, and the widest
/// mob capsules are a few metres; our choice with room to spare).
const CHARACTER_SEARCH_M: f32 = 10.0;

/// A basic attack a player's client plays: when it started and its dodge cancel windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PlayingAttack {
    started_ms: u64,
    length_ms: u64,
    /// [`BasicAttack::dodge_cancel_ms`].
    dodge_cancel_ms: Option<Vec<[u64; 2]>>,
    /// [`BasicAttack::block_disabled_ms`].
    block_disabled_ms: Vec<[u64; 2]>,
    /// [`BasicAttack::grit`].
    grit: Vec<GritWindow>,
}

impl PlayingAttack {
    /// The attack `attack` started at `started_ms`.
    pub(super) fn of(attack: &BasicAttack, started_ms: u64) -> Self {
        Self {
            started_ms,
            length_ms: attack.length_ms,
            dodge_cancel_ms: attack.dodge_cancel_ms.clone(),
            block_disabled_ms: attack.block_disabled_ms.clone(),
            grit: attack.grit.clone(),
        }
    }

    /// Whether its grit is on at `now_ms` ([`BasicAttack::grit`], its conditions read at its
    /// start).
    pub(super) fn grit_on(&self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        self.grit.iter().any(|grit| grit.on(elapsed))
    }

    /// Whether the attack holds the block down at `now_ms` (`BlockDisabled`).
    pub(super) fn block_disabled(&self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        self.block_disabled_ms
            .iter()
            .any(|[from, until]| (*from..*until).contains(&elapsed))
    }

    /// Whether a dodge may start at `now_ms` (`IfCanDodge`): after the attack, or in one of its
    /// cancel windows, or always for an attack without them.
    pub(super) fn dodge_free(&self, now_ms: u64) -> bool {
        let elapsed = now_ms.saturating_sub(self.started_ms);
        elapsed >= self.length_ms
            || self.dodge_cancel_ms.as_ref().is_none_or(|windows| {
                windows
                    .iter()
                    .any(|[from, until]| (*from..*until).contains(&elapsed))
            })
    }
}

/// A player's health and attack times.
#[derive(Component, Debug, Clone, Copy)]
pub(super) struct Vitals {
    pub(super) health: Health,
    pub(super) dead_since_ms: Option<u64>,
    /// Spawn protection: `false` until the player's client is in the world. A fresh login starts
    /// `false`; the first movement the client sends ([`SimWorld::move_to`]) sets it `true`. While
    /// it is `false`, mobs cannot hit the player ([`SimWorld::mob_hits`]), so an idle character
    /// waiting at the loading screen is not killed before it spawns. A handed-off player keeps
    /// `true`.
    pub(super) spawned: bool,
    last_attack_ms: Option<u64>,
    /// The attack key as the server reads it.
    keys: AttackKeys,
    /// The counter (`u16` after the mask) of the newest input record read.
    input_counter: Option<u16>,
    /// The counter of the newest input record read for its weapon keys
    /// ([`Vitals::take_weapon_keys`]).
    weapon_key_counter: Option<u16>,
    /// Undying: a weapon key pressed while an attack runs, held to its end
    /// ([`SimWorld::hold_weapon_keys`]).
    held_weapon_keys: Option<(Option<u32>, bool)>,
    /// The mob the player locked on in its newest input.
    lock_target: Option<u64>,
    /// Undying (T383): when the server took the player's last spread shot (server time, not
    /// the client's frame counter).
    last_shot_ms: Option<u64>,
    /// When the client last asked to fire a spread shot, fired or refused.
    shot_requested_ms: Option<u64>,
    /// The player holds the block key (the newest input record, [`ClientInputMsg::blocking`]).
    ///
    /// [`ClientInputMsg::blocking`]: nw_messages::ClientInputMsg::blocking
    pub(super) block_key: bool,
    /// A blocked hit took the last stamina: the block stays down until the key is let go.
    guard_broken: bool,
    /// The player held the dodge key in the newest input record.
    dodge_held: bool,
    /// When the dodge press that waits for a cancel window of the playing attack or reaction
    /// was pressed: it waits while the key stays held, and up to [`DODGE_BUFFER_MS`] after the
    /// press once the key is let go.
    dodge_waiting: Option<u64>,
    /// The quick slot key (0 to 3) the player pressed in the newest input record.
    quick_slot_held: Option<usize>,
    /// The invulnerability of its dodge roll, from and until: mob hits miss.
    invulnerable_ms: Option<(u64, u64)>,
    /// It went down to death's door then ([`nw_content::deaths_door`]): at 0 health, not dead
    /// yet.
    pub(super) deaths_door_since_ms: Option<u64>,
    /// How long its last death's door lasted, for its dead block.
    pub(super) deaths_door_ms: Option<u64>,
    /// The hit reaction that holds it ([`super::hit_reaction`]).
    pub(super) reaction: Option<PlayerReaction>,
    /// Its grit ([`super::hit_reaction::Grit`]).
    pub(super) grit: Grit,
    /// Its reaction count: the `StunBreakoutIncrement` of the hits that shook it since its last
    /// dodge ([`super::hit_reaction::ReactionCount`]).
    pub(super) reaction_count: ReactionCount,
}

impl Vitals {
    /// Whether the player's block is up: it holds the key (its newest input) and its guard did
    /// not break since it pressed it.
    pub(super) const fn blocking(&self) -> bool {
        self.block_key && !self.guard_broken
    }

    /// Undying: its block key and broken guard, for a handoff ([`nw_bus::HandoffOffer`]).
    pub(super) const fn held_block(&self) -> (bool, bool) {
        (self.block_key, self.guard_broken)
    }

    /// Undying: the block key and broken guard a handoff carried.
    pub(super) const fn hold_block(&mut self, block_key: bool, guard_broken: bool) {
        self.block_key = block_key;
        self.guard_broken = guard_broken;
    }

    /// Undying: something of its fight runs at `now_ms` that a crossing does not carry: a
    /// charge, a combo or a buffered step, a dodge that waits or its invulnerability, a weapon
    /// key held to an attack's end, a hit reaction, death's door ([`super::crossing`]).
    pub(super) fn crossing_busy(&self, now_ms: u64) -> bool {
        self.keys.charge.is_some()
            || self.keys.queued.is_some()
            || self.dodge_waiting.is_some()
            || self.held_weapon_keys.is_some()
            || self.reaction.is_some()
            || self.deaths_door_since_ms.is_some()
            || self
                .invulnerable_ms
                .is_some_and(|(_, until)| now_ms < until)
    }

    /// Undying: its keys, grit and reaction count as a sim border crossing carries them at
    /// `now_ms` ([`nw_bus::CarriedKeys`]). The crossing waits while an attack, a charge, a
    /// dodge or a reaction runs ([`super::crossing`]), so none of those is carried.
    pub(super) fn carried_keys(&self, now_ms: u64) -> nw_bus::CarriedKeys {
        let ago = |at: Option<u64>| at.map(|at| now_ms.saturating_sub(at));
        let (grit, grit_hit_ms) = self.grit.parts();
        nw_bus::CarriedKeys {
            attack_down: self.keys.down,
            blocking: self.keys.blocking,
            dodge_held: self.dodge_held,
            quick_slot_held: self
                .quick_slot_held
                .and_then(|slot| u8::try_from(slot).ok()),
            lock_target: self.lock_target,
            last_attack_ago_ms: ago(self.last_attack_ms),
            last_shot_ago_ms: ago(self.last_shot_ms),
            grit,
            grit_hit_ago_ms: ago(grit_hit_ms),
            reaction_count: self.reaction_count.count(),
            combo: self.keys.combo.map(|combo| {
                let kind = match combo.kind {
                    AttackKind::Light => 0,
                    AttackKind::Heavy => 1,
                    AttackKind::Charged => 2,
                };
                (
                    u8::try_from(combo.step).unwrap_or(u8::MAX),
                    kind,
                    now_ms.saturating_sub(combo.started_ms),
                )
            }),
        }
    }

    /// Undying: the keys a crossing carried, at `now_ms`, with the newest input record the giver
    /// read (`input_counter`): a key held over the border is no new press here, and no record
    /// is read twice (a replayed dodge spent its stamina again, a replayed swap put the weapon
    /// back).
    pub(super) fn continue_keys(
        &mut self,
        carried: &nw_bus::CarriedKeys,
        input_counter: Option<u16>,
        now_ms: u64,
    ) {
        let at = |ago: Option<u64>| ago.map(|ago| now_ms.saturating_sub(ago));
        self.keys = AttackKeys {
            down: carried.attack_down,
            blocking: carried.blocking,
            combo: carried.combo.map(|(step, kind, ago)| ComboState {
                step: usize::from(step),
                kind: match kind {
                    0 => AttackKind::Light,
                    1 => AttackKind::Heavy,
                    _ => AttackKind::Charged,
                },
                started_ms: now_ms.saturating_sub(ago),
            }),
            ..AttackKeys::NONE
        };
        self.dodge_held = carried.dodge_held;
        self.quick_slot_held = carried.quick_slot_held.map(usize::from);
        self.lock_target = carried.lock_target;
        self.last_attack_ms = at(carried.last_attack_ago_ms);
        self.last_shot_ms = at(carried.last_shot_ago_ms);
        self.grit = Grit::of_parts(carried.grit, at(carried.grit_hit_ago_ms));
        self.reaction_count = ReactionCount::of_count(carried.reaction_count);
        self.input_counter = input_counter;
        self.weapon_key_counter = input_counter;
    }

    /// The entity the player locks on or homes to in its newest input.
    pub(super) const fn lock_target(&self) -> Option<u64> {
        self.lock_target
    }

    /// Stores the lock from the newest input record. `None` clears it: retail omits row 3 when
    /// the player is not locked on.
    pub(super) const fn set_lock_target(&mut self, target: Option<u64>) {
        self.lock_target = target;
    }

    pub(super) const fn new(health: Health, spawned: bool) -> Self {
        Self {
            health,
            dead_since_ms: None,
            spawned,
            last_attack_ms: None,
            keys: AttackKeys::NONE,
            input_counter: None,
            weapon_key_counter: None,
            held_weapon_keys: None,
            lock_target: None,
            last_shot_ms: None,
            shot_requested_ms: None,
            block_key: false,
            guard_broken: false,
            dodge_held: false,
            dodge_waiting: None,
            quick_slot_held: None,
            invulnerable_ms: None,
            deaths_door_since_ms: None,
            deaths_door_ms: None,
            reaction: None,
            grit: Grit::FULL,
            reaction_count: ReactionCount::NONE,
        }
    }

    /// A hit reaction cleared its inputs (`ClearInput`): the attack key's charge, its combo and
    /// its buffered step are dropped, a waiting dodge too; whether the key is down stays, so a key
    /// held through the reaction is no new press after it.
    pub(super) const fn drop_attack_keys(&mut self) {
        self.keys = AttackKeys {
            down: self.keys.down,
            blocking: self.keys.blocking,
            ..AttackKeys::NONE
        };
        self.dodge_waiting = None;
    }

    /// It is down at death's door.
    pub(super) const fn downed(&self) -> bool {
        self.deaths_door_since_ms.is_some()
    }

    /// Undying (T390): why a hit on it lands nowhere, for the log: `dead`, or `death's door
    /// delay` while it is down at death's door within the door's `delay_ms` (a downed player
    /// takes no hit then, [`SimWorld::apply_hit_with`]); `None`: the hit can land.
    pub(super) fn hit_refusal(&self, delay_ms: u64, now_ms: u64) -> Option<&'static str> {
        match self.deaths_door_since_ms {
            Some(since) => {
                (now_ms < since.saturating_add(delay_ms)).then_some("death's door delay")
            }
            None => self.health.is_dead().then_some("dead"),
        }
    }

    /// Its death's door ends in death at `now_ms`, after `door_ms` there.
    pub(super) const fn close_deaths_door(&mut self, door_ms: u64, now_ms: u64) {
        self.deaths_door_since_ms = None;
        self.deaths_door_ms = Some(door_ms);
        self.dead_since_ms = Some(now_ms);
    }
}

/// A combo step whose charge runs ([`nw_content::player_attacks::Schedule`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Charge {
    /// The step: 0 for the stance's own.
    step: usize,
    /// The counter of the last record read since the press (at first the press record's).
    counter: u16,
    /// The frame time of the records since the press, in [`record_share`] units.
    since_press: u64,
    /// How long after the press the step's charge starts: 0, or until the instant clip after a
    /// buffered press.
    from_ms: u64,
    /// The key held to the charge started the charged attack; the release starts nothing more.
    charged: bool,
    /// Undying (T390): [`Charge::since_press`] at the last record that pressed or held the key:
    /// the hold that a release after records without the held bit counts.
    held_to: u64,
    /// Undying (T390): the last record read pressed or held the key.
    held_open: bool,
}

impl Charge {
    /// The charge of a press in the record `counter`.
    const fn pressed(step: usize, counter: u16, from_ms: u64) -> Self {
        Self {
            step,
            counter,
            since_press: 0,
            from_ms,
            charged: false,
            held_to: 0,
            held_open: true,
        }
    }

    /// The charge after the record `counter` of frame time `share` ([`record_share`]): each
    /// record since the last one read counts that frame time.
    fn after_record(self, counter: u16, share: u32) -> Self {
        let records = u64::from(counter.wrapping_sub(self.counter));
        Self {
            counter,
            since_press: self
                .since_press
                .saturating_add(records.saturating_mul(u64::from(share))),
            ..self
        }
    }

    /// How long ago the press was, ms ([`share_ms`]).
    fn since_press_ms(self) -> u64 {
        share_ms(self.since_press)
    }

    /// Undying (T390): how long the key was held at a release after this charge, ms: to the
    /// release when the record before it held the key, else to the last record that did.
    fn hold_ms(self) -> u64 {
        share_ms(if self.held_open {
            self.since_press
        } else {
            self.held_to
        })
    }
}

/// The last basic attack of a player: its step, kind and start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ComboState {
    step: usize,
    kind: AttackKind,
    started_ms: u64,
}

/// One attack the attack key starts: its combo step and kind, its start, and the press it came
/// from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyAttack {
    /// The combo step: 0 for the stance's own.
    pub step: usize,
    /// Light, heavy or charged.
    pub kind: AttackKind,
    /// When it starts.
    pub started_ms: u64,
    /// When its attack key was pressed.
    pub pressed_ms: u64,
}

/// One player's attack key as the server reads it: the combo step whose charge waits for the
/// key's release, and the last basic attack, for the press that continues its combo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttackKeys {
    charge: Option<Charge>,
    combo: Option<ComboState>,
    /// A buffered step whose press was let go before its start, and whether it continues the
    /// combo: it starts at its start, or at the key's next release when a new press holds the
    /// key down then ([`AttackKeys::queued_due`]).
    queued: Option<(KeyAttack, bool)>,
    /// The attack key is down: pressed or held since its last release.
    down: bool,
    /// The last record held block.
    blocking: bool,
}

impl AttackKeys {
    /// No press read yet.
    pub const NONE: Self = Self {
        charge: None,
        combo: None,
        queued: None,
        down: false,
        blocking: false,
    };

    /// Whether `record` presses the attack key ([`nw_messages::AttackKeyBits::goes_down`]; a
    /// block start presses none, [`InputRecord::attack_key_after`]).
    pub fn pressed_in(&self, record: &InputRecord) -> bool {
        record.attack_key_after(self.blocking).goes_down(self.down)
    }

    /// Reads `record` at `record_ms`, of frame time `share` ([`record_share`]), as the sim does
    /// for a player whose key fires as `fire` says, with `stance`: a key that fires seen shots
    /// ([`KeyFire::SeenShots`]) starts no attack, and only its state is noted; else
    /// [`AttackKeys::record`].
    pub fn read(
        &mut self,
        fire: KeyFire,
        stance: Option<&Stance>,
        record: &InputRecord,
        (record_ms, share): (u64, u32),
        continues_combo: bool,
    ) -> Option<KeyAttack> {
        if fire == KeyFire::SeenShots {
            self.note_down(record);
            return None;
        }
        self.record(stance, record, (record_ms, share), continues_combo)
    }

    /// Notes the key's state after `record` ([`nw_messages::AttackKeyBits::down_after`]): down
    /// from its press to its release, as the slayer reads it (`SlayerTrack::record`).
    /// Undying (T390): a record with none of the three bits does not let the key go. The
    /// tutorial client set the held bit in every record from the one after the press to the
    /// release (Observed, tutorial run 2026-12-02: 133 of 134 presses), but the owner's client
    /// sent none in 66 of 166 presses (live 2026-12-03 13:12 to 13:14, build 0019: `P...R`
    /// while a fire staff cast ran, `PH.HR` at its first press): read as let go, those presses
    /// started nothing at their release, 28 fire staff clicks shot nothing while the slayer
    /// showed the casts. A hold counts the records that press or hold the key
    /// ([`Charge::hold_ms`]), and only a record that holds it starts the charged attack: a click
    /// after `UiScreenOpened` with 60 s of records without a bit after it (the one press of the
    /// tutorial run without the bit) charges nothing.
    fn note_down(&mut self, record: &InputRecord) {
        let bits = record.attack_key_after(self.blocking);
        self.down = bits.down_after(self.down);
        self.blocking = record.blocking();
    }

    /// The buffered step that starts in `record` at `record_ms`: at its start when the key is
    /// up, else at the release of the press that holds it down (Observed, retail newchar
    /// 2026-09-18, the tutorial sword: the second step buffered by the press of record 2156 was
    /// due in record 2163, where a new press (2162) held the key; the client named its charge
    /// start `5051` in 2163 and the server started its light `484` at the release in 2165; the
    /// third step's link counted from that light). `None` while it waits.
    fn queued_due(&mut self, record: &InputRecord, record_ms: u64) -> Option<KeyAttack> {
        let (attack, continues_combo) = self.queued?;
        if record_ms < attack.started_ms {
            return None;
        }
        let held = record.attack_held() || record.attack_pressed();
        if held && !record.attack_released() {
            return None;
        }
        self.queued = None;
        let attack = KeyAttack {
            started_ms: if record.attack_released() {
                record_ms.max(attack.started_ms)
            } else {
                attack.started_ms
            },
            ..attack
        };
        if continues_combo {
            self.combo = Some(ComboState {
                step: attack.step,
                kind: attack.kind,
                started_ms: attack.started_ms,
            });
        }
        Some(attack)
    }

    /// Reads `record` at `record_ms`, of frame time `share` ([`record_share`]), with `stance`,
    /// the stance of the weapon the attack key uses (`None`: no attack): a press starts its
    /// step's charge ([`next_charge`]), a release picks the light or heavy attack by the hold, a
    /// hold to the charge starts the charged attack ([`Stance::released`]); the hold is the frame
    /// time of the records since the press. A buffered light whose press was let go waits for
    /// the record of its start ([`AttackKeys::queued_due`]); a stance that aims, aimed in
    /// `record`, draws and shoots ([`AttackKeys::aimed_record`]). Gives the attack it starts;
    /// that attack continues the combo when `continues_combo` (the first attack of an input
    /// message: the others of it cannot hit).
    pub fn record(
        &mut self,
        stance: Option<&Stance>,
        record: &InputRecord,
        (record_ms, share): (u64, u32),
        continues_combo: bool,
    ) -> Option<KeyAttack> {
        let pressed = self.pressed_in(record);
        // Undying (T390): this record presses or holds the key ([`AttackKeys::note_down`]).
        let holding = {
            let bits = record.attack_key_after(self.blocking);
            bits.pressed || bits.held
        };
        self.note_down(record);
        let counter = record.u16_after_mask;
        let Some(stance) = stance else {
            if record.attack_released() {
                self.charge = None;
            }
            self.queued = None;
            return None;
        };
        if stance.aimed.is_some() && record.blocking() {
            return self.aimed_record(pressed, record, (record_ms, share), continues_combo);
        }
        if self.queued.is_some() {
            // A press while a buffered step waits for its start joins that step.
            return self.queued_due(record, record_ms);
        }
        // A key held down since its charged attack started presses again in that attack's
        // first combo link: the next step charges as a buffered press's would, and its own hold
        // starts its charged attack (Observed, held key study 2026-11-29, retail own slayer
        // states: a great sword held 6.1 s from `mb-brigands` 67.809 s started the charges and
        // charged attacks 4120, 57, 1659, 3995, 3047, 3492 and again 4120, 57, 1659, 3995, each
        // charge at its charged attack's link start plus the buffered step's delay, 1416 ms
        // after the press for 683 + 700 + 33, each charged attack 633 ms after its charge).
        let held_on = !pressed
            && self.down
            && holding
            && self.charge.is_some_and(|charge| charge.charged)
            && self
                .combo
                .is_some_and(|combo| combo.kind == AttackKind::Charged);
        let next = if pressed || held_on {
            next_charge(stance, self.combo, counter, record_ms)
        } else {
            None
        };
        self.charge = match next {
            Some(next) => Some(next),
            None if pressed => None,
            None => self
                .charge
                .map(|charge| charge.after_record(counter, share)),
        };
        // Undying (T390): the records that hold the key ([`Charge::hold_ms`]); a release reads
        // the record before it.
        if !record.attack_released()
            && let Some(charge) = self.charge.as_mut()
        {
            if holding {
                charge.held_to = charge.since_press;
            }
            charge.held_open = holding;
        }
        let charge = self.charge?;
        let Some(schedule) = stance.schedule(charge.step) else {
            self.charge = None;
            return None;
        };
        // The hold counts from the step's start, in the frame time of the records since the
        // press.
        let since_press_ms = charge.since_press_ms();
        let held_ms = since_press_ms.saturating_sub(charge.from_ms);
        let pressed_ms = record_ms.saturating_sub(since_press_ms);
        // Undying (T390): a release picks its attack by the records that held the key.
        let released_hold_ms = charge.hold_ms().saturating_sub(charge.from_ms);
        // A buffered step starts after the press, maybe after this record.
        let step_ms = pressed_ms.saturating_add(charge.from_ms);
        let (kind, after_ms) = if record.attack_released() {
            self.charge = None;
            if charge.charged {
                return None;
            }
            // Undying (T390): the attack of the hold; a light or heavy one starts at the release.
            match schedule.released(released_hold_ms)? {
                (AttackKind::Charged, after_ms) => (AttackKind::Charged, after_ms),
                (kind, _) => (kind, held_ms.max(schedule.light_from_ms)),
            }
        } else if let Some(charged_at_ms) = schedule.charged_at_ms
            && !charge.charged
            && holding
            && since_press_ms >= charge.from_ms
            && held_ms >= charged_at_ms
            && schedule.charged.is_some()
        {
            // The charged attack starts while the key is held (retail newchar capture: the
            // greatsword's 2071 came 998 and 1110 ms after the press, before the releases at
            // 1181 and 1633 ms).
            self.charge = Some(Charge {
                charged: true,
                ..charge
            });
            (AttackKind::Charged, charged_at_ms)
        } else {
            return None;
        };
        let started_ms = step_ms.saturating_add(after_ms);
        let attack = KeyAttack {
            step: charge.step,
            kind,
            started_ms,
            pressed_ms,
        };
        if kind == AttackKind::Light && started_ms > record_ms {
            self.queued = Some((attack, continues_combo));
            return self.queued_due(record, record_ms);
        }
        if continues_combo {
            self.combo = Some(ComboState {
                step: charge.step,
                kind,
                started_ms,
            });
        }
        Some(attack)
    }

    /// Reads `record` at `record_ms` for a stance that aims, aimed in it, whose shots the
    /// player sequence table does not have (a bow and a gun fire the shots their slayer state
    /// shows: [`SimWorld::attack_input`]): a press (`pressed`, [`AttackKeys::pressed_in`])
    /// draws, and the release shoots the aimed shot at once, or when [`AIMED_SHOT_GAP_MS`] after
    /// the last shot ends; holding the key shoots nothing.
    ///
    /// Observed (4,885 retail bow shots of 42 ledgers, 2026-11-17): the arrow spawned a median
    /// 77 ms after the key's release (p10 27, p90 152 ms), a tap of 50 ms fired too, and no
    /// arrow came on a hold without a release. Live 2026-11-17: the hold's charged attack shot
    /// 0.23 s after the press with the aim then, and its 1.8 s `Bow_Gunbutt` held off the next
    /// presses, so the arrows the client showed at its releases did not exist or missed. The
    /// drawn shot of a long hold (retail: 125 m/s after 700 ms, its own damage row) is not built:
    /// the aim's charged shot reads as its plain one here (Unknown: its damage).
    fn aimed_record(
        &mut self,
        pressed: bool,
        record: &InputRecord,
        (record_ms, share): (u64, u32),
        continues_combo: bool,
    ) -> Option<KeyAttack> {
        let counter = record.u16_after_mask;
        self.charge = if pressed {
            Some(Charge::pressed(0, counter, 0))
        } else {
            self.charge
                .map(|charge| charge.after_record(counter, share))
        };
        self.queued = None;
        if !record.attack_released() {
            return None;
        }
        let since_press_ms = self.charge.take()?.since_press_ms();
        let ready_ms = self
            .combo
            .map_or(0, |last| last.started_ms.saturating_add(AIMED_SHOT_GAP_MS));
        let attack = KeyAttack {
            step: 0,
            kind: AttackKind::Light,
            started_ms: record_ms.max(ready_ms),
            pressed_ms: record_ms.saturating_sub(since_press_ms),
        };
        if continues_combo {
            self.combo = Some(ComboState {
                step: attack.step,
                kind: attack.kind,
                started_ms: attack.started_ms,
            });
        }
        Some(attack)
    }
}

/// How the attack key of a player starts its attacks, by the weapon in its hand
/// ([`SimWorld::attack_input`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFire {
    /// The key starts the basic attacks of the weapon's stance ([`AttackKeys::record`]).
    Attacks,
    /// A spread-shot weapon fires through its own request; the key swings its melee option,
    /// and only a swing without a shot request takes that option in hand
    /// ([`SimWorld::melee_hand`]).
    SpreadShot,
    /// A bow or a gun fires the shots its slayer state shows the other players
    /// ([`StanceSequences::shoots`]): the key starts no attack of its own.
    SeenShots,
}

impl KeyFire {
    /// How the key fires with `held` in the hand (`None`: no weapon), by `data`.
    pub fn of(data: &CombatData, held: Option<&WeaponRow>) -> Self {
        match held {
            Some(weapon) if weapon.spread_shot => Self::SpreadShot,
            Some(weapon)
                if data
                    .player_sequences()
                    .stance(weapon.stance)
                    .is_some_and(StanceSequences::shoots) =>
            {
                Self::SeenShots
            }
            _ => Self::Attacks,
        }
    }
}

/// The root motion of the basic attack `attack` (its action's `AnimationDrivenMotion`,
/// [`BasicAttack::motion`]) moves `body` from `since_ms` after its start on (below 0: it starts
/// that much later): the records the body took since the start are taken again with it, over
/// `ground` with the sea at `sea_level_m`, and a movement key ends it from its next attack's
/// start on ([`BasicAttack::next_attack_from_ms`], [`TrackedBody::start_attack`]). Gives where
/// the attack started; `None` for an attack that leaves the motion to the keys. The sim calls
/// it for every basic attack the attack key starts ([`SimWorld::attack_input`]); the replays of
/// retail captures call it so too (`content-tool` `own_replay`).
pub fn start_attack_motion(
    body: &mut TrackedBody,
    attack: &BasicAttack,
    since_ms: f32,
    ground: &(impl Ground + ?Sized),
    sea_level_m: f32,
) -> Option<Position> {
    let motion = Arc::new(attack.motion.clone()?);
    #[allow(clippy::cast_precision_loss, reason = "an attack of a few seconds")]
    let keys_from_ms = attack.next_attack_from_ms() as f32;
    // The body rolls in the attack's cancel windows, as the sim's dodge
    // ([`PlayingAttack::dodge_free`]).
    #[allow(clippy::cast_precision_loss, reason = "an attack of a few seconds")]
    let dodge_windows_ms = attack.dodge_cancel_ms.as_ref().map(|windows| {
        windows
            .iter()
            .map(|[from, until]| [*from as f32, *until as f32])
            .collect()
    });
    Some(body.start_attack(
        motion,
        (keys_from_ms, dodge_windows_ms),
        since_ms,
        ground,
        sea_level_m,
    ))
}

/// The least time between two aimed shots: a release before it shoots when it ends (Observed,
/// retail bow shots of 42 ledgers: shot to shot p5 531 ms, a sharp peak at 520 to 540 ms; 498
/// arrows came 250 to 700 ms after their release and about 532 ms after the shot before).
const AIMED_SHOT_GAP_MS: u64 = 530;

/// A buffered combo step starts this long after its link's instant clip: in the input record
/// after the one that reaches it (Observed, retail newchar 2026-09-18, the own slayer starts by
/// record counter: the tutorial sword's second step 17 records after the first's light, its
/// link at 533 ms = 16 records; its third 14 after the second, link 433 ms = 13; the next chain
/// 28 after the ender, link 900 ms = 27; the great sword's second step 22 records after the
/// first's light, link 700 ms = 21; its next chain 24 after the ender, link 767 ms = 23).
const BUFFERED_STEP_DELAY_MS: u16 = INPUT_RECORD_MS;

/// The charge a press of the attack key in the record `pressed_at`, at `pressed_ms`, starts in
/// `stance` after the attack `combo`: while that attack plays, a press in one of its links starts
/// the link's step (at the press, or at the link's instant clip when buffered), and a press
/// before its links starts nothing (retail newchar capture, 2026-09-18: every light attack of a
/// greatsword chain started at least 706 ms after the one before, the instant clip of
/// `Attack_Primary` at 700 ms, though the player pressed every 170 ms); after it, or without
/// one, the stance's first step starts at the press.
fn next_charge(
    stance: &Stance,
    combo: Option<ComboState>,
    pressed_at: u16,
    pressed_ms: u64,
) -> Option<Charge> {
    let first = Charge::pressed(0, pressed_at, 0);
    let Some(last) = combo else {
        return Some(first);
    };
    let Some(attack) = stance
        .schedule(last.step)
        .and_then(|schedule| schedule.attack(last.kind))
    else {
        return Some(first);
    };
    let since_ms = pressed_ms.saturating_sub(last.started_ms);
    if since_ms >= attack.length_ms {
        return Some(first);
    }
    attack
        .links
        .iter()
        .find(|link| link.from_ms <= since_ms && since_ms < link.until_ms)
        .map(|link| {
            let from_ms = link.starts_at_ms.map_or(0, |at| {
                (at + u64::from(BUFFERED_STEP_DELAY_MS)).saturating_sub(since_ms)
            });
            Charge::pressed(link.step, pressed_at, from_ms)
        })
}

/// A health amount as the `f32` of the wire (hit messages, the vitals block).
#[allow(clippy::cast_precision_loss, reason = "health stays far below 2^24")]
pub(super) const fn amount_of(amount: u32) -> f32 {
    amount as f32
}

/// The gap a mob's lunge leaves between its body and the player's (Inferred: every retail mob hit
/// landed 0.79 to 1.65 m from the player, middle to middle; a lunge until the bodies touched put
/// mobs in the player on screen, live 2026-09-18; this gap lands a sailor at 1.2 m and Thorpe at
/// 1.5 m, inside every creature's reach).
const LUNGE_GAP_M: f32 = 0.4;

/// Where the motion `motion` of an attack carries a player's body that started it at `start`,
/// `since_ms` after its start, facing `facing`: its offset (right and forward) turned to that
/// facing, the forward travel stopped where the body would touch the homing target's (`target`,
/// its place and body), as the client's capsule stops at a mob's.
fn lunge_place(
    motion: &AttackMotion,
    start: Position,
    facing: f32,
    since_ms: u64,
    target: Option<(Position, Capsule)>,
) -> Position {
    // An attack of a few seconds.
    #[allow(clippy::cast_precision_loss, reason = "an attack of a few seconds")]
    let [right, forward] = motion.offset_at(since_ms as f32);
    let forward = target.map_or(forward, |(at, body)| {
        let stop_m = PLAYER_CAPSULE.radius_m + body.radius_m;
        forward.min((start.horizontal_distance(at) - stop_m).max(0.0))
    });
    // Yaw 0 faces +y; yaw grows toward -x (see `yaw_toward`).
    let (sin, cos) = facing.sin_cos();
    Position {
        x: start.x - sin * forward + cos * right,
        y: start.y + cos * forward + sin * right,
        z: start.z,
    }
}

/// The fewest input records between two spread shots of the shot attack `attack`: its next
/// attack's start ([`BasicAttack::next_attack_from_ms`]: the blunderbuss hip fire's
/// `CanTransition` marker at 0.76666665 s, 23 records; the aimed fire's
/// `Firearm_Shoot_Primary_UpperBody` entry leaves for `Firearm_Aim_UpperBody` at the same time).
/// The server times the gap on its own clock ([`shot_gap_ms`]). Retail
/// (2026-09-18 capture, 56 gaps between 57 shots): the shortest gap was 23 records, on 5 shots,
/// none shorter; the ammo (two loads, then a reload) makes the longer ones.
fn shot_records(attack: &BasicAttack) -> u64 {
    attack.next_attack_from_ms() / u64::from(INPUT_RECORD_MS)
}

/// Undying (T383): the least server time between two spread shots of `attack`: its
/// [`shot_records`] in ms, less [`SHOT_JITTER_MS`] for the network.
fn shot_gap_ms(attack: &BasicAttack) -> u64 {
    (shot_records(attack) * u64::from(INPUT_RECORD_MS)).saturating_sub(SHOT_JITTER_MS)
}

// Undying (T383): how much nearer than the shot gap two shots may arrive (Inferred: a first
// request held back by a resend or a late tick, the second on time). The magazine (two shots,
// then a reload) bounds the rest.
const SHOT_JITTER_MS: u64 = 250;
// Undying (T383): the most pellets of one shot. The content holds no pellet count per weapon;
// the server knows the six- and eight-pellet configs, so more than eight is no weapon's shot.
const MAX_PELLETS: usize = EIGHT_PELLETS;
// Undying (T383): the half angle of the aim cone a claimed target must lie in, seen from the
// shooter's server position along the request's aim. Generous on purpose: the aim is the
// camera's (over the shoulder, so parallax near the shooter), the pellets spread, a large
// mob's hit volume reaches well off its centre and both positions lag. 60 degrees still
// refuses targets beside or behind the shooter.
const AIM_CONE_HALF_ANGLE_DEG: f32 = 60.0;
// Undying (T383): nearer than this (3D) a target is not held to the aim cone: at point-blank
// range the line between two foot positions says little about where the gun points.
const POINT_BLANK_M: f32 = 3.0;
// Undying (T383): slack of the 3D range over the hit scan's range: the muzzle's height above
// the feet and the target's hit volume.
const SHOT_RANGE_SLACK_3D_M: f32 = 2.0;
// Undying (T383): the shortest aim a request may carry (a unit vector in half floats);
// shorter or not finite is no aim.
const MIN_AIM_LENGTH: f32 = 0.5;

/// Undying (T383): the request's aim as a unit vector, `None` when it is not one a client sends.
fn unit_aim([x, y, z]: [f32; 3]) -> Option<[f32; 3]> {
    let length = (x * x + y * y + z * z).sqrt();
    (length.is_finite() && length >= MIN_AIM_LENGTH)
        .then(|| [x / length, y / length, z / length])
}

/// Undying (T383): whether `target` lies in the aim cone of a shot from `from` along the unit
/// `aim` ([`AIM_CONE_HALF_ANGLE_DEG`]), or within [`POINT_BLANK_M`].
fn in_aim_cone(from: Position, aim: [f32; 3], target: Position) -> bool {
    let length = from.distance(target);
    if length <= POINT_BLANK_M {
        return true;
    }
    let along = (aim[0] * (target.x - from.x)
        + aim[1] * (target.y - from.y)
        + aim[2] * (target.z - from.z))
        / length;
    along >= AIM_CONE_HALF_ANGLE_DEG.to_radians().cos()
}

/// How near an attack key press a spread shot request shows that the attack was a shot. The
/// client sends its 2719 at the press, before the input that carries the key's release (live
/// 2026-09-18: the release came 0.2 to 0.5 s after the shot); the network adds a few ticks
/// (Inferred).
const SHOT_PAIR_MS: u64 = 300;
/// The pellets of a shot that uses the eight-pellet config.
const EIGHT_PELLETS: usize = 8;
/// The pellet config id of the answer on six-pellet shots (ranged note).
const SIX_PELLET_CONFIG: u64 = 230;
/// The pellet config id of the answer on eight-pellet shots (ranged note).
const EIGHT_PELLET_CONFIG: u64 = 231;

/// How a mob's hit on a player lands ([`SimWorld::mob_hit_style`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct MobHitStyle {
    /// The 3601 item tag: its row's damage type.
    tag: u8,
    /// Its row's affix: the share of the hit of another type.
    affix: Option<AffixDamage>,
    /// The multiple of the pace's hit.
    damage_scale: f64,
    /// The stamina a block takes.
    block_stamina: f32,
    /// Its row, for the status effects it puts on the player ([`SimWorld::mob_hit_effects`]).
    row: Option<RowKey>,
    /// A projectile's hit ([`SimWorld::defend`]).
    ranged: bool,
    /// A block stops it ([`AttackRow::blockable`]).
    blockable: bool,
    /// Its row's damage category: which armor takes it off.
    category: DamageCategory,
    /// Its row's power level after the level disparity
    /// ([`nw_content::combat::CombatData::incoming_hit`]): which hit reaction it starts
    /// ([`super::hit_reaction`]).
    power_level: u32,
    /// Its row's `HitStun` after the level disparity, frames: how long its reaction stuns.
    hit_stun: u32,
    /// The grit it takes from a player whose grit is on ([`AttackRow::stagger`]).
    stagger: f32,
    /// What it adds to the reaction count of a player it shakes ([`AttackRow::stun_breakout`]).
    breakout: f32,
    /// It passed the player's block: the 3601 says so ([`OnDamageMsg::through_block`]).
    through_block: bool,
    /// Undying (skillc): its row's pushes ([`super::forced_motion`]).
    impacts: RowImpacts,
    /// Undying (skillc): a crit: its row's crit push.
    crit: bool,
}

/// What a block does with a mob's hit on a player ([`SimWorld::defend`]), and how it shakes the
/// player ([`super::hit_reaction`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Blow {
    /// The stamina its block takes.
    pub stamina: f32,
    /// A projectile's hit: only a weapon with `CanBlockRanged` blocks it.
    pub ranged: bool,
    /// A block stops it at all.
    pub blockable: bool,
    /// Its power level ([`MobHitStyle::power_level`]).
    pub power_level: u32,
    /// Its stun ([`MobHitStyle::hit_stun`]).
    pub hit_stun: u32,
    /// The grit it takes ([`MobHitStyle::stagger`]).
    pub stagger: f32,
    /// What it adds to the reaction count ([`MobHitStyle::breakout`]).
    pub breakout: f32,
    /// Undying (skillc): its row's pushes ([`super::forced_motion`]); none from another sim.
    pub impacts: RowImpacts,
    /// Undying (skillc): a crit.
    pub crit: bool,
}

impl MobHitStyle {
    /// The hit of a mob without rows the tables have: [`DEFAULT_HIT_TAG`], physical, and
    /// [`DEFAULT_BLOCK_STAMINA`] for a block.
    const PLAIN: Self = Self {
        tag: DEFAULT_HIT_TAG,
        affix: None,
        damage_scale: 1.0,
        block_stamina: DEFAULT_BLOCK_STAMINA,
        row: None,
        ranged: false,
        blockable: true,
        category: DamageCategory::Physical,
        power_level: 0,
        hit_stun: 0,
        stagger: 0.0,
        breakout: 0.0,
        through_block: false,
        impacts: RowImpacts::NONE,
        crit: false,
    };

    /// The same hit, through the player's block when `guard` held it in part or broke.
    pub(super) const fn past(self, guard: Option<Guard>) -> Self {
        Self {
            through_block: guard.is_some(),
            ..self
        }
    }

    /// The hit of a siege area of row `row` (a barrel's `FireBarrelDropper_DoT`): its row's
    /// damage type, affix, category and coefficient (Observed: `invasion-71657c7d8159622a`
    /// 862.680 s to 864.187 s, four 3601 on the own player 0.5 s apart with item tag 9, `Fire`,
    /// the row's type).
    pub(super) fn of_area(row: &AttackRow) -> Self {
        Self {
            tag: row.damage_type.unwrap_or(DEFAULT_HIT_TAG),
            affix: row.affix,
            damage_scale: row.coefficient,
            blockable: row.blockable,
            category: row.category,
            impacts: row.impacts,
            ..Self::PLAIN
        }
    }

    /// What a block does with the hit.
    pub(super) const fn blow(self) -> Blow {
        Blow {
            stamina: self.block_stamina,
            ranged: self.ranged,
            blockable: self.blockable,
            power_level: self.power_level,
            hit_stun: self.hit_stun,
            stagger: self.stagger,
            breakout: self.breakout,
            impacts: self.impacts,
            crit: self.crit,
        }
    }

    /// The style of the same hit by a projectile.
    pub(super) const fn fired(self) -> Self {
        Self {
            ranged: true,
            ..self
        }
    }

    /// Its row does no damage: a coefficient of 0 (the grenadier bomb's own
    /// `Drowned_Miner_Bomb`, whose explosion hurts instead, [`super::mob_shot`]).
    pub(super) fn is_harmless(&self) -> bool {
        self.damage_scale <= 0.0
    }
}

/// A mob swing that has not hit yet.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PendingMobSwing {
    /// When it hits.
    lands_ms: u64,
    /// The server time it started.
    started_ms: u64,
    swing: MobAttackIntent,
    /// The hit of its move, when the mob has moves.
    hit: Option<MoveHit>,
}

/// Undying (T390): the mob, hit number and target of a swing that is one shape of a hit.
fn one_hit_of(intent: &MobAttackIntent) -> Option<(u64, u32, u64)> {
    let hit = intent.strike.as_ref()?.one_hit?;
    Some((intent.mob, hit, intent.target))
}

/// A mob swing whose damage window is open and that did not reach its target yet: it is judged
/// again each tick until the window closes ([`crate::mob_ai::Strike::open_until_ms`]).
#[derive(Debug, Clone)]
pub(super) struct OpenMobSwing {
    swing: MobAttackIntent,
    /// The hit of its move, when the mob has moves.
    hit: Option<MoveHit>,
    /// The server time of its first miss: a reel of the mob after it ends the swing.
    since_ms: u64,
}

/// Where a player aims an attack.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Aim {
    /// The camera yaw of the input that attacked.
    pub facing: Option<f32>,
    /// The camera pitch of that input (positive looks down).
    pub pitch: Option<f32>,
    /// The mob the player locked on (the input's target row).
    pub lock_target: Option<u64>,
    /// The point under the crosshair (the input's aim point), when one came with the attack.
    pub point: Option<Position>,
    /// The camera point of that input: a shot flies to what its look meets
    /// ([`SimWorld::crosshair_point`]).
    pub camera: Option<Position>,
}

/// A player's basic attack, or the hit of an ability's fragment, that has not landed yet.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PlayerSwing {
    attacker: ConnectionRef,
    aim: Aim,
    /// The attack key's attack; `None` for an ability's hit
    /// ([`SimWorld::start_ability_strike`]).
    kind: Option<AttackKind>,
    attack: BasicAttack,
    /// When the attack started.
    started_ms: u64,
    /// When its attack key was pressed.
    pressed_ms: u64,
    /// The melee option slot to take in hand when it lands, while the server holds a spread-shot
    /// weapon: unless a shot request came within [`SHOT_PAIR_MS`] of [`PlayerSwing::pressed_ms`],
    /// the attack was a swing of the weapon the client holds. It lands no earlier than
    /// [`SHOT_PAIR_MS`] after it was read, so that a shot request can come.
    hand: Option<u32>,
    /// The earliest time it lands.
    not_before_ms: u64,
    /// The targets its shapes hit, by hit group ([`hit_groups`]).
    hits: Vec<(usize, u64)>,
    /// When its shapes were last swept.
    swept_ms: Option<u64>,
    /// Where the attacker's body stood when it started: the attack's own motion carries the
    /// swing from there ([`lunge_place`]); `None` when the body was not known.
    start: Option<Position>,
}

impl PlayerSwing {
    /// Undying: the player that swings, for a sim border that waits for its end.
    pub(super) const fn attacker(&self) -> &ConnectionRef {
        &self.attacker
    }

    /// When it lands first: its damage window opens, its projectile or hit scan fires.
    fn due_ms(&self) -> u64 {
        let after_ms = match self.attack.hit {
            AttackHit::Melee { window_ms, .. } => window_ms[0],
            AttackHit::Projectile { fire_ms, .. } | AttackHit::HitScan { fire_ms, .. } => fire_ms,
        };
        self.started_ms
            .saturating_add(after_ms)
            .max(self.not_before_ms)
    }

    /// When its damage window closes (its fire time for a shot).
    fn closes_ms(&self) -> u64 {
        match self.attack.hit {
            AttackHit::Melee { window_ms, .. } => self
                .started_ms
                .saturating_add(window_ms[1])
                .max(self.not_before_ms),
            AttackHit::Projectile { .. } | AttackHit::HitScan { .. } => self.due_ms(),
        }
    }

    /// Whether it is the swing of the player of `connection`.
    pub(super) fn is_of(&self, connection: &ConnectionRef) -> bool {
        self.attacker == *connection
    }

    /// Whether it began to land by `now_ms`: a hit reaction then stops it no more.
    pub(super) fn opened(&self, now_ms: u64) -> bool {
        now_ms >= self.due_ms()
    }
}

/// What a hit for another sim carries besides its amount and threat.
#[derive(Debug, Clone, Copy)]
enum RemoteBlow {
    /// A mob's hit on a player: its block stamina, reaction and grit.
    Mob(Blow),
    /// A player's hit on a mob: the stagger its grit takes there.
    Player {
        /// The hit's stagger (weapon `BaseStaggerDamage` x row `StaggerDmgModifier`).
        stagger: f32,
        /// Undying (T354): where the attacker stands ([`Hit::attacker_at`]).
        at: Option<[i32; 3]>,
    },
}

/// What a due swing did.
enum Landing {
    /// It landed or missed: its results.
    Done(Vec<Result<AttackOutcome, AttackRefusal>>),
    /// Its damage window is still open: the hits of this tick.
    Waiting(Vec<Result<AttackOutcome, AttackRefusal>>),
}

/// Milliseconds per client input record (retail: 34 ms apart, median; input note).
pub const INPUT_RECORD_MS: u16 = 33;

/// The client's input records per second while its input is not throttled (frame time 0.0333 s).
const RECORDS_PER_S: f32 = 30.0;
/// A 30 Hz input record in [`record_share`] units.
pub const ONE_RECORD_SHARE: u32 = 1_000;
/// The longest frame time a record counts, in [`record_share`] units: a record of the client's
/// throttled 20 Hz input (0.05 s). No retail record has a longer one, and a longer one would let
/// a client make its holds shorter than they are.
const THROTTLED_RECORD_SHARE: u32 = 1_500;

/// The frame time `frame_s` of one input record in 30 Hz records, in thousandths: 1,000 for a
/// 30 Hz record, 1,500 for a record of the throttled 20 Hz input; at most 1,500.
///
/// Observed (heavy hold study 2026-11-29, 1,220 retail ledgers): the frame time of every retail
/// record was 0.0333 s or 0.05 s (15 % of the records of a sixth of the ledgers), and retail
/// started the hold of an attack by the time held, not by the records: the hold `39` after the
/// press start `9840` came 19 records after the press in 1,848 holds of 30 Hz records (633 ms)
/// and 13 records after it in all 38 holds of 20 Hz records (650 ms), for example
/// `02-monarchs-bluffs-acf1c5c4f3afd689/12a_msq_22_destroyshrine-The-Plot-against-Prydwen`
/// 424,984 ms into the ledger (press record 10847, hold start 10860). Counted by records, a 20 Hz
/// client's hold took 950 ms, and its heavy attacks stopped.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0..=1,500 first"
)]
pub fn record_share(frame_s: f32) -> u32 {
    let share = (frame_s * RECORDS_PER_S * ONE_RECORD_SHARE as f32).round();
    share.clamp(0.0, THROTTLED_RECORD_SHARE as f32) as u32
}

/// The time on the hold of `share` ([`record_share`] units), ms: a 30 Hz record counts
/// [`INPUT_RECORD_MS`].
fn share_ms(share: u64) -> u64 {
    share.saturating_mul(u64::from(INPUT_RECORD_MS)) / u64::from(ONE_RECORD_SHARE)
}

/// How far behind the last record a record may come and still be an older copy; a record
/// further behind is the client's new count. The client starts its record counter again at 1
/// when it loads a level (live 2026-09-18, our run-9 capture: 11336, then 1 at the open-world
/// load), while older copies in one input trail by a few records (Inferred: 512 records, about
/// 17 s, is far beyond both).
const COUNTER_RESTART_GAP: i16 = 512;

/// Whether input counter `counter` comes after `last`: later, wrapping at `u16::MAX`, or so far
/// behind that the client counts again from the start (a level load). A record seen before a
/// restart must not hide every record after it (live 2026-09-18: no attack on the beach counted).
impl Vitals {
    /// The weapon key (0 for the first) and the swap weapon key pressed in the records of
    /// `records` (newest first) that were not read for them yet; each record counts once. The
    /// keys have a counter of their own: they change the weapon in a hit reaction too, where
    /// the attack keys are not read ([`SimWorld::attack_input`]).
    fn take_weapon_keys(&mut self, records: &[InputRecord]) -> (Option<u32>, bool) {
        let mut weapon_key = None;
        let mut swap_pressed = false;
        for record in records.iter().rev() {
            let counter = record.u16_after_mask;
            if self
                .weapon_key_counter
                .is_some_and(|last| !counter_is_newer(counter, last))
            {
                continue;
            }
            self.weapon_key_counter = Some(counter);
            weapon_key = record.weapon_key_pressed().or(weapon_key);
            swap_pressed |= record.weapon_swap_pressed();
        }
        (weapon_key, swap_pressed)
    }
}

impl SimWorld {
    /// Undying: the weapon keys `keys` of player `entity` that change the weapon now. A press
    /// while its attack runs waits for the attack's end, and a newer press replaces it. Retail
    /// (`reports/recordings/emotes.md`, 40 combat ledgers): of 25 weapon key or swap presses
    /// in an attack, 23 changed the own paperdoll's active map with the state that ended the
    /// attack (within 60 ms of it; 450 ms after the press at the median, none before), 2 not at
    /// all; no refusal. Outside an attack 1,556 changed it 45 ms after the press (median).
    fn hold_weapon_keys(
        &mut self,
        entity: Entity,
        keys: (Option<u32>, bool),
    ) -> (Option<u32>, bool) {
        let runs = self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| player.slayer.attack_runs());
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return keys;
        };
        held_weapon_keys(&mut vitals.held_weapon_keys, runs, keys)
    }
}

/// The weapon keys that change the weapon now, of the newest `keys` and the ones `held` from an
/// attack that ran (`runs`: one runs now) ([`SimWorld::hold_weapon_keys`]).
fn held_weapon_keys(
    held: &mut Option<(Option<u32>, bool)>,
    runs: bool,
    keys: (Option<u32>, bool),
) -> (Option<u32>, bool) {
    let pressed = keys.0.is_some() || keys.1;
    if runs {
        if pressed {
            *held = Some(keys);
        }
        return (None, false);
    }
    if pressed {
        *held = None;
        return keys;
    }
    held.take().unwrap_or((None, false))
}

/// What a press of a weapon key or of the swap weapon key did ([`draw_by_key`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyDraw {
    /// No such key was pressed.
    NoKey,
    /// A key was pressed: it drew a weapon with every weapon sheathed, or the hand kept its own.
    Drawn,
    /// The hand went from one drawn weapon to another: the player's `OnWeaponSwap` passives fire.
    Swapped,
}

/// The draw of a press of a weapon key (`weapon_key`) or of the swap weapon key
/// (`swap_pressed`: [`Gear::swap_key`]) by player `number` at `now_ms`.
fn draw_by_key(
    gear: &mut Gear,
    number: u64,
    (weapon_key, swap_pressed): (Option<u32>, bool),
    now_ms: u64,
    time_ns: u64,
) -> KeyDraw {
    let Some(key) = weapon_key.or_else(|| swap_pressed.then(|| gear.swap_key()).flatten()) else {
        return KeyDraw::NoKey;
    };
    let before = gear.drawn();
    if gear.draw(key, now_ms, time_ns) {
        tracing::debug!(player = number, key, "weapon drawn");
        if before.is_some() {
            return KeyDraw::Swapped;
        }
    }
    KeyDraw::Drawn
}

pub(super) const fn counter_is_newer(counter: u16, last: u16) -> bool {
    let ahead = counter.wrapping_sub(last) as i16;
    ahead > 0 || ahead < -COUNTER_RESTART_GAP
}

/// One attack of a player on another player.
struct PvpStrike<'a> {
    /// The attacker's entity and number.
    entity: Entity,
    number: u64,
    /// The attacker's connection.
    attacker: &'a ConnectionRef,
    /// Where the attacker stands.
    from: Position,
    /// The target's number.
    target: u64,
    /// The attack's row.
    row: &'a AttackRow,
    /// The most distance the hit may reach (`None`: the attack's homing or shot checked it).
    reach_m: Option<f32>,
}

/// The factor of a hit that no balance or style changes.
const PLAIN_DAMAGE_FACTOR: f64 = 1.0;

/// One hit a player lands: who, on what, with which weapon and attack row.
struct Strike<'a> {
    entity: Entity,
    number: u64,
    attacker: &'a ConnectionRef,
    target: u64,
    view: &'a TargetView,
    /// The weapon in the hand and its gear score; `None`: the config's weapon.
    held: Option<(WeaponRow, u32)>,
    row: &'a AttackRow,
    /// It is a ranged shot that met the target's head.
    headshot: bool,
}

/// Undying (T390): the mannequin tag of the stance of an empty hand.
const UNARMED_STANCE: &str = "Unarmed";

/// Undying (T390): the attack interval's slack, one sim tick. A swing's hit lands at the first
/// tick at or after its due time, so two hits due the interval apart can land a tick less apart.
/// Live 2026-12-03 06:34 to 06:37 (build 0012, 6 bots in two runs tapping the sword every 600 ms): all 7
/// `too_fast` refusals in 642 taps were a C2 hit 364 to 371 ms after the C1 hit. Content gaps
/// between first hits sit at the interval (`player-attacks.json`: sword C1 to C2 400 ms, hatchet
/// C2 to C3 399 ms). A swing's start still keeps to its combo's links ([`AttackKeys`]).
pub(super) const PACE_SLACK_MS: u64 = crate::config::TICK_MS;

/// How [`SimWorld::hit_paced`] counts a hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Pace {
    /// The attack interval applies (a second target of one swing is not a second attack).
    pub(super) paced: bool,
    /// It is a ranged shot that met the target's head ([`super::projectile::meets_head`]).
    pub(super) headshot: bool,
}

impl Pace {
    /// A hit that is no head shot.
    pub(super) const fn of(paced: bool) -> Self {
        Self {
            paced,
            headshot: false,
        }
    }
}

/// The crit chance of a hit from behind and of a head shot: a hit from behind is a crit
/// (Observed: 510 of 560 retail melee hits that could crit from behind a mob were crits); a head
/// shot does a crit's damage, marked `Headshot` and not `Crit` (Observed: no retail head shot of
/// 346 carries `Crit`; Inferred: its damage, 1.07 to 1.55 times a body shot in 6 ledgers, as a
/// crit's 1.17 to 1.62).
const CERTAIN_CRIT: f64 = 1.0;

/// What an attack sees of its target.
struct TargetView {
    position: Position,
    dead: bool,
    returning: bool,
    /// Its level, for its armor.
    level: u32,
    /// The crc32 of its vitals id, for the share of each damage type its row takes.
    vitals: Option<u32>,
    /// The sim of a ghost target; `None` when the target is here.
    owner: Option<BusId>,
}

impl SimWorld {
    /// The player of `attacker` attacks `target` with its weapon's attack `damage_id`.
    ///
    /// # Errors
    ///
    /// Returns [`AttackRefusal`] when a check refuses the attack; nothing changes then.
    pub fn attack(
        &mut self,
        attacker: &ConnectionRef,
        target: u64,
        damage_id: &str,
        now_ms: u64,
    ) -> Result<AttackOutcome, AttackRefusal> {
        let reach_m = self.combat.attack_reach_m + self.combat.reach_margin_m;
        self.hit(attacker, target, damage_id, Some(reach_m), now_ms)
    }

    /// The player of `attacker` hits `target` with its weapon's attack `damage_id`: `reach_m`
    /// caps the distance (`None`: the attack's homing or shot checked it); the attack interval
    /// since its last hit applies.
    pub(super) fn hit(
        &mut self,
        attacker: &ConnectionRef,
        target: u64,
        damage_id: &str,
        reach_m: Option<f32>,
        now_ms: u64,
    ) -> Result<AttackOutcome, AttackRefusal> {
        self.hit_paced(attacker, target, damage_id, reach_m, Pace::of(true), now_ms)
    }

    /// Whether player `other` is a foe of player `entity`: the two fight each other in a duel
    /// ([`super::duel`]), or they are foes in open-world PvP: both hold the PvP flag (`PvP_Flag`
    /// toggles 2525), they are of two different factions, and they are not in one group; or
    /// both hold the free-for-all flag ([`super::faction::FfaWatch`]) and are not in one group,
    /// whatever their factions.
    /// Inferred from the game's rule: the flag opens a player to the two other factions only,
    /// the free-for-all zone opens it to every player, and a group's members never hurt each
    /// other; no retail capture holds a refused hit to read the rule from. In an arena match only
    /// the match's rule holds ([`super::arena_match`]: two teams, in a round; Inferred).
    pub(super) fn pvp_foes(&self, entity: Entity, other: Entity) -> bool {
        let number = |entity: Entity| self.world.get::<Player>(entity).map(|player| player.number);
        if number(entity)
            .zip(number(other))
            .is_some_and(|(first, second)| first != second && self.duels.fighting(first, second))
        {
            return true;
        }
        if self.in_arena_match() {
            return number(entity)
                .zip(number(other))
                .is_some_and(|(first, second)| self.arena_foes(first, second));
        }
        // In a war's instance only the war's rule holds ([`super::war_fight`]: two sides).
        if let Some(foes) = self.war_foes(entity, other) {
            return foes;
        }
        // In an Outpost Rush match only its rule holds ([`super::outpost_rush`]: two teams).
        if let Some(foes) = self.outpost_rush_foes(entity, other) {
            return foes;
        }
        let side = |entity: Entity| {
            self.world.get::<Player>(entity).map(|player| {
                (
                    player.pvp_flagged.then_some(player.faction.faction),
                    player.ffa.flagged(),
                    player.social.group_entity_number(),
                )
            })
        };
        let (
            Some((faction, free_for_all, group)),
            Some((other_faction, other_free_for_all, other_group)),
        ) = (side(entity), side(other))
        else {
            return false;
        };
        let flagged_foes = faction
            .zip(other_faction)
            .is_some_and(|(faction, other_faction)| faction != other_faction);
        entity != other
            && (flagged_foes || (free_for_all && other_free_for_all))
            && (group.is_none() || group != other_group)
    }

    /// The PvP foes of player `entity` ([`SimWorld::pvp_foes`]) that an attack can meet, alive or
    /// on death's door, by their numbers, with their bodies.
    pub(super) fn foe_places(&mut self, entity: Entity) -> Vec<(u64, Position, Capsule)> {
        let mut query = self.world.query::<(Entity, &Player, &Body, &Vitals)>();
        let candidates: Vec<(Entity, u64, Position)> = query
            .iter(&self.world)
            .filter(|(_, _, _, vitals)| !vitals.health.is_dead() || vitals.downed())
            .map(|(other, player, body, _)| (other, player.number, body.motion.position()))
            .collect();
        candidates
            .into_iter()
            .filter(|(other, _, _)| self.pvp_foes(entity, *other))
            .map(|(_, number, at)| (number, at, PLAYER_CAPSULE))
            .collect()
    }

    /// Everything an attack of player `entity` can meet: the mobs ([`SimWorld::target_places`])
    /// and its PvP foes ([`SimWorld::foe_places`]), and in a war the siege structures of the
    /// other side ([`SimWorld::structure_places`]).
    ///
    /// Undying (T390): a foe at each place where it stood in the look-back too, as a mob
    /// ([`SimWorld::target_places`]): the attacker's client shows it a little behind the server.
    pub(super) fn attack_places(&mut self, entity: Entity) -> Vec<(u64, Position, Capsule)> {
        let mut places = self.target_places();
        let foes = self.foe_places(entity);
        let looked_back: Vec<(u64, Position, Capsule)> = foes
            .iter()
            .flat_map(|(foe, _, body)| {
                self.player_trails
                    .recent(*foe)
                    .map(move |place| (*foe, place, *body))
            })
            .collect();
        places.extend(foes);
        places.extend(looked_back);
        places.extend(self.structure_places(entity));
        places.extend(self.camp_places(entity));
        places
    }

    /// Where the target `target` of an attack is: a mob (here or a ghost) or a player.
    pub(super) fn target_at(&mut self, target: u64) -> Option<Position> {
        if spawn_index(target).is_some() {
            return self
                .mob_states()
                .find(|(mob, _, _)| *mob == target)
                .map(|(_, at, _)| at);
        }
        let entity = self.player_by_number(target)?;
        Some(self.world.get::<Body>(entity)?.motion.position())
    }

    /// A hit on another player, a PvP foe of the attacker ([`SimWorld::pvp_foes`]; any other
    /// player is no target). The damage rolls as a hit on a mob does ([`player_hit`]: the
    /// weapon's base damage, the row's coefficient and the crit), times the open-world PvP
    /// balance of the weapon's class ([`nw_content::combat::CombatData::pvp_damage_factor`]) and
    /// the attacker's status effects; the target's worn armor takes its share against the
    /// attacker's weapon ([`SimWorld::worn_armor_share`]), its status effects their share.
    /// The target's block and dodge meet it as they meet a creature's hit ([`SimWorld::defend`]:
    /// a dodged or wholly blocked hit is a miss), then it lands as any hit on a player does
    /// ([`SimWorld::apply_hit_with`]: 3601 to the target, its death and recap), shakes the
    /// target ([`super::hit_reaction`]), and the attacker gets its 2071.
    fn pvp_hit(&mut self, pvp: PvpStrike<'_>, now_ms: u64) -> Result<AttackOutcome, AttackRefusal> {
        let PvpStrike {
            entity,
            number,
            attacker,
            from,
            target,
            row,
            reach_m,
        } = pvp;
        let target_entity = self
            .player_by_number(target)
            .ok_or(AttackRefusal::UnknownTarget)?;
        if !self.pvp_foes(entity, target_entity) {
            return Err(AttackRefusal::UnknownTarget);
        }
        let at = self
            .world
            .get::<Body>(target_entity)
            .ok_or(AttackRefusal::UnknownTarget)?
            .motion
            .position();
        // Undying (T390): where the foe is for this hit and the nearest place of its look-back
        // trail, from the attacker (a hit past the shape's reach now met a look-back place).
        if tracing::enabled!(tracing::Level::DEBUG) {
            let look_back_m = self
                .player_trails
                .recent(target)
                .map(|place| place.horizontal_distance(from))
                .reduce(f32::min);
            tracing::debug!(
                attacker = number,
                target,
                current_m = ?Some(at.horizontal_distance(from)),
                look_back_m = ?look_back_m,
                reach_m = ?reach_m,
                "pvp hit places"
            );
        }
        if reach_m.is_some_and(|reach_m| at.horizontal_distance(from) > reach_m) {
            return Err(self.out_of_reach(entity, now_ms));
        }
        if self
            .world
            .get::<Vitals>(target_entity)
            .is_none_or(|vitals| vitals.health.is_dead() && !vitals.downed())
        {
            return Err(AttackRefusal::TargetDead);
        }
        let (weapon, pvp_factor, gear_score) = self
            .world
            .get::<Player>(entity)
            .and_then(|player| {
                player
                    .gear
                    .as_ref()?
                    .main_weapon()
                    .map(|(item, gear_score)| (item.to_owned(), gear_score))
            })
            .and_then(|(item, gear_score)| {
                let data = &self.combat.data;
                Some((
                    *data.weapon_of_item(&item)?,
                    data.pvp_damage_factor(&item),
                    Some(gear_score),
                ))
            })
            .unwrap_or((*self.combat.data.weapon(), PLAIN_DAMAGE_FACTOR, None));
        let (crit_chance, crit_multiplier) = self.player_crit(entity, &weapon);
        let attack = PlayerAttack {
            base_damage: weapon.base_damage * gear_score.map_or(1.0, weapon_damage_scale),
            coefficient: row.coefficient,
            scaling: self.damage_scaling(entity, &weapon),
            can_crit: row.can_crit,
            crit_chance,
            crit_multiplier,
        };
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.last_attack_ms = Some(now_ms);
        }
        let worn_share = self.worn_armor_share(target, number, row.category);
        let rend = self.player_armor_scale(target_entity, row.category);
        let tag = row.damage_type.unwrap_or(HIT_TAG);
        // The attacker's passives the hit fires add to the sum of its modifiers (a crit fires
        // its own); the target's passives that a hit taken fires lower it.
        let row_key = RowKey::of(&row.table, &row.damage_id);
        let mods = self.passive_hit_mods(entity, target, &[Trigger::Hit], Some(row_key), now_ms);
        let attack = PlayerAttack {
            crit_chance: (attack.crit_chance + mods.crit_chance).clamp(0.0, 1.0),
            crit_multiplier: attack.crit_multiplier + mods.crit_damage,
            ..attack
        };
        let crit = attack.rolls_crit(&mut self.dice);
        let crit_mods = if crit {
            self.passive_hit_mods(entity, target, &[Trigger::Crit], Some(row_key), now_ms)
        } else {
            HitMods::default()
        };
        let modifier = self.equip_load_damage(entity)
            + mods.dealt_share_for(HitAim::default())
            + crit_mods.dealt_share_for(HitAim::default());
        // Undying (perks1): the passives' armor penetration takes its share of the armor.
        let armor_share = rent_share(
            worn_share,
            rend * mods.armor_scale_with(crit_mods),
            row.category,
        );
        let mut hit = player_hit(&attack, crit, modifier, armor_share);
        let taken_triggers: Vec<Trigger> = std::iter::once(Trigger::HitTaken)
            .chain(crit.then_some(Trigger::CritTaken))
            .collect();
        let taken = self
            .passive_hit_mods(
                target_entity,
                number,
                &taken_triggers,
                Some(row_key),
                now_ms,
            )
            .taken_scale();
        let scale = pvp_factor * taken * self.player_hit_scale(entity, target, tag);
        // A hit of a few thousand points.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a scaled hit stays a few thousand points"
        )]
        {
            hit.amount = (f64::from(hit.amount) * scale).round() as u32;
        }
        // The ceiling and the damage rate of a hit on a mob hold for a hit on a player too: a
        // weapon's and an ability's ([`SimWorld::checked_hit`]).
        hit.amount = self.checked_hit(
            entity,
            target,
            (&attack, self.combat.min_attack_interval_ms),
            hit.amount,
            now_ms,
        );
        let stability = self
            .held_weapon(target_entity)
            .map_or(self.combat.data.weapon().block_stability, |(held, _)| {
                held.block_stability
            });
        // A player's hit on a player shakes it by the row's base `PowerLevel` and `HitStun`
        // (Inferred: the client reads the base column for a target that is no creature, as it
        // does for a creature's hit on a player; no PvP reaction was captured), and its block
        // takes the attacker weapon's block stamina as a creature's hit does.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "a block stamina of a few dozen points and a stagger of a few hundred"
        )]
        let style = MobHitStyle {
            tag,
            affix: row.affix,
            damage_scale: PLAIN_DAMAGE_FACTOR,
            block_stamina: row.block_stamina(&weapon, stability) as f32,
            row: Some(row_key),
            ranged: false,
            blockable: row.blockable,
            category: row.category,
            power_level: row.power_level,
            hit_stun: row.hit_stun,
            stagger: row.stagger(&weapon) as f32,
            breakout: row.stun_breakout as f32,
            through_block: false,
            impacts: row.impacts,
            crit: hit.crit,
        };
        let Some((amount, guard)) = self.defend(
            target_entity,
            (target, number),
            (hit.amount, Some(row_key)),
            style.blow(),
            now_ms,
        ) else {
            return Ok(AttackOutcome::Missed);
        };
        hit.amount = amount;
        let outcome = self
            .apply_hit_with(target, number, hit.amount, 0, now_ms, Some(&style.past(guard)))
            .ok_or(AttackRefusal::TargetDead)?;
        self.shake(
            target_entity,
            number,
            (style.blow(), guard),
            Some(&outcome),
            now_ms,
        );
        let killed = matches!(outcome, AttackOutcome::Killed { .. });
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.combat.hit(now_ms, killed);
        }
        self.duel_hit(number, target);
        let triggers: Vec<Trigger> = [
            Some(Trigger::Hit),
            hit.crit.then_some(Trigger::Crit),
            killed.then_some(Trigger::Kill),
            killed.then_some(Trigger::Executed),
        ]
        .into_iter()
        .flatten()
        .collect();
        self.run_passives(
            (entity, target),
            &triggers,
            (Some(row_key), hit.amount),
            now_ms,
        );
        self.run_passives(
            (target_entity, number),
            &taken_triggers,
            (Some(row_key), hit.amount),
            now_ms,
        );
        let item = DamageItem {
            tag,
            amount: amount_of(hit.amount),
            scale: (1.0 - armor_share) as f32,
        };
        // The hit that put the target down at death's door says so.
        let downed = !killed
            && self
                .world
                .get::<Vitals>(target_entity)
                .is_some_and(|vitals| vitals.deaths_door_since_ms == Some(now_ms));
        let message = DamageDealtMsg::melee(number, target, item, hit.crit, killed);
        let message = if downed {
            message.deaths_door()
        } else {
            message
        };
        self.send_reliable(attacker.clone(), &ServerMessage::DamageDealt(message));
        Ok(outcome)
    }

    /// As [`SimWorld::hit`]; the attack interval applies only when `pace` is paced (a second
    /// target of one swing is not a second attack), and a head shot does a crit's damage.
    pub(super) fn hit_paced(
        &mut self,
        attacker: &ConnectionRef,
        target: u64,
        damage_id: &str,
        reach_m: Option<f32>,
        pace: Pace,
        now_ms: u64,
    ) -> Result<AttackOutcome, AttackRefusal> {
        let paced = pace.paced;
        let entity = *self
            .by_connection
            .get(attacker)
            .ok_or(AttackRefusal::NotInWorld)?;
        let number = self
            .world
            .get::<Player>(entity)
            .ok_or(AttackRefusal::NotInWorld)?
            .number;
        let position = self
            .world
            .get::<Body>(entity)
            .ok_or(AttackRefusal::NotInWorld)?
            .motion
            .position();
        let vitals = *self
            .world
            .get::<Vitals>(entity)
            .ok_or(AttackRefusal::NotInWorld)?;
        if vitals.health.is_dead() {
            return Err(AttackRefusal::Dead);
        }
        if let Some(outcome) = self.structure_hit(entity, number, target, damage_id) {
            return outcome;
        }
        if let Some(outcome) = self.camp_hit(entity, number, target, damage_id) {
            return outcome;
        }
        if self
            .mobs
            .tree(target)
            .is_some_and(|mind| mind.spares(number))
        {
            return Err(AttackRefusal::OwnSide);
        }
        if spawn_index(target).is_none() {
            let row = self
                .combat
                .data
                .attack(damage_id)
                .ok_or(AttackRefusal::NotWeaponAttack)?
                .clone();
            if paced {
                self.check_pace(entity, &vitals, now_ms)?;
            }
            let pvp = PvpStrike {
                entity,
                number,
                attacker,
                from: position,
                target,
                row: &row,
                reach_m,
            };
            let outcome = self.pvp_hit(pvp, now_ms);
            self.keep_pace_clock(entity, paced, vitals.last_attack_ms);
            return outcome;
        }
        let view = self
            .target_view(target)
            .ok_or(AttackRefusal::UnknownTarget)?;
        if view.dead {
            return Err(AttackRefusal::TargetDead);
        }
        if view.returning {
            return Err(AttackRefusal::Returning);
        }
        let row = self
            .combat
            .data
            .attack(damage_id)
            .ok_or(AttackRefusal::NotWeaponAttack)?
            .clone();
        if reach_m.is_some_and(|reach_m| view.position.horizontal_distance(position) > reach_m) {
            return Err(self.out_of_reach(entity, now_ms));
        }
        if paced {
            self.check_pace(entity, &vitals, now_ms)?;
        }
        // The weapon in the hand, else the config's; its gear score sets the armor share.
        let held = self.held_weapon(entity);
        let outcome = self.strike(
            Strike {
                entity,
                number,
                attacker,
                target,
                view: &view,
                held,
                row: &row,
                headshot: pace.headshot,
            },
            now_ms,
            |amount, crit, killed, scale| {
                let item = DamageItem {
                    tag: row.damage_type.unwrap_or(HIT_TAG),
                    amount,
                    scale,
                };
                DamageDealtMsg::melee(number, target, item, crit, killed)
            },
        );
        self.keep_pace_clock(entity, paced, vitals.last_attack_ms);
        outcome
    }

    /// Undying (T390): an unpaced hit (an ability's, a second target of one swing) leaves the
    /// attack interval's clock at `before`: only the attack key's hits pace the next one. An
    /// ability hit set it, and an honest light hit under 400 ms after it was refused as too
    /// fast (abilities keep their own cooldowns; the attack keys are read while one plays).
    fn keep_pace_clock(&mut self, entity: Entity, paced: bool, before: Option<u64>) {
        if paced {
            return;
        }
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.last_attack_ms = before;
        }
    }

    /// The refusal of an attack of player `entity` at `now_ms` on a target out of reach, counted
    /// for its flag score.
    fn out_of_reach(&mut self, entity: Entity, now_ms: u64) -> AttackRefusal {
        self.note_suspect(
            entity,
            Suspect::AttackOutOfReach,
            || serde_json::Value::Null,
            now_ms,
        );
        AttackRefusal::OutOfReach
    }

    /// Undying (skillb): the attack interval of player `entity`: its drawn weapon's
    /// ([`crate::config::DEFAULT_ATTACK_INTERVALS`]), else the config's.
    fn attack_interval_ms(&self, entity: Entity) -> u64 {
        self.held_weapon(entity)
            .and_then(|(weapon, _)| self.combat.attack_intervals.get(&weapon.stance).copied())
            .unwrap_or(self.combat.min_attack_interval_ms)
    }

    /// Refuses an attack of player `entity` at `now_ms` that comes sooner than its attack
    /// interval ([`SimWorld::attack_interval_ms`]), less [`PACE_SLACK_MS`], after the last one
    /// of `vitals`, and counts the refusal for its flag score.
    fn check_pace(
        &mut self,
        entity: Entity,
        vitals: &Vitals,
        now_ms: u64,
    ) -> Result<(), AttackRefusal> {
        // Undying (T390): a tick of slack ([`PACE_SLACK_MS`]).
        let interval_ms = self.attack_interval_ms(entity);
        let too_fast = vitals.last_attack_ms.is_some_and(|last| {
            now_ms.saturating_sub(last).saturating_add(PACE_SLACK_MS) < interval_ms
        });
        if !too_fast {
            return Ok(());
        }
        self.note_suspect(
            entity,
            Suspect::AttackTooFast,
            || serde_json::Value::Null,
            now_ms,
        );
        Err(AttackRefusal::TooFast)
    }

    /// Lands one hit of `strike` at `now_ms`: rolls the damage of its weapon (else the config's)
    /// and row against the target's level, applies it here or sends it to the target's sim, and
    /// tells the attacker with the message `dealt` makes of the amount, the crit, the kill and the
    /// share of the damage the armor let through. A mob that absorbs hits (Thorpe in his
    /// intermission) takes none. A mob of this sim whose block is up stops a blockable hit from
    /// its front ([`SimWorld::mob_blocks`]): its `BlockDamageMitigation` share of the hit goes
    /// (all of it in every retail row), the hit takes stamina from its guard, and the attacker
    /// gets the hit marked `Resisted` (retail: 3,315 of 4,586 such hits, 0 damage).
    fn strike(
        &mut self,
        strike: Strike<'_>,
        now_ms: u64,
        dealt: impl Fn(f32, bool, bool, f32) -> DamageDealtMsg,
    ) -> Result<AttackOutcome, AttackRefusal> {
        let Strike {
            entity,
            number,
            attacker,
            target,
            view,
            held,
            row,
            headshot,
        } = strike;
        let weapon = held.map_or_else(|| *self.combat.data.weapon(), |(weapon, _)| weapon);
        let plain_share = held
            .zip(self.combat.data.level(view.level))
            .map_or(self.combat.armor_share, |((_, gear_score), level)| {
                armor_share(mob_armor(level, row.category), gear_score)
            });
        // The mob's rend effects lower its armor (`PhysicalArmor`, `ElementalArmor`).
        let rend = self.mob_effects.get(&target).map_or(1.0, |effects| {
            effects.armor_scale(
                &self.content.status_effects,
                row.category != DamageCategory::Elemental,
            )
        });
        let unpierced_share = rent_share(plain_share, rend, row.category);
        let tag = row.damage_type.unwrap_or(HIT_TAG);
        // The mob's vitals row takes more or less of the damage type (`WKN*`, `ABS*`).
        let vitals_share = view
            .vitals
            .and_then(|vitals| self.combat.data.mob_type(vitals))
            .map_or(1.0, |kind| kind.taken_share(tag));
        let row_key = RowKey::of(&row.table, &row.damage_id);
        let aim = HitAim {
            headshot: headshot && row.headshot,
            behind: row.backstab && self.stands_behind(entity, target, view.position),
        };
        // The passives that the hit fires change its crit before the roll.
        let hit_triggers: Vec<Trigger> = std::iter::once(Trigger::Hit)
            .chain(aim.triggers())
            .collect();
        let mods = self.passive_hit_mods(entity, target, &hit_triggers, Some(row_key), now_ms);
        let (crit_chance, crit_multiplier) = self.player_crit(entity, &weapon);
        let (crit_chance, crit_multiplier) = (
            if aim.headshot || aim.behind {
                CERTAIN_CRIT
            } else {
                crit_chance + mods.crit_chance
            },
            crit_multiplier + mods.crit_damage,
        );
        let attack = PlayerAttack {
            base_damage: weapon.base_damage
                * held.map_or(1.0, |(_, gear_score)| weapon_damage_scale(gear_score)),
            coefficient: row.coefficient,
            scaling: self.damage_scaling(entity, &weapon),
            can_crit: row.can_crit,
            crit_chance,
            crit_multiplier,
        };
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.last_attack_ms = Some(now_ms);
        }
        if view.owner.is_none() && self.mobs.absorbing(target, now_ms) {
            if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                player.combat.hit(now_ms, false);
            }
            // Retail (hits study 2026-12-04, 224 absorbed hits): the hit's own type, flags, crit
            // and shake at amount 0, and no 1924 with it (0 of 224).
            let crit = attack.rolls_crit(&mut self.dice) && !aim.headshot;
            let message = dealt(0.0, crit, false, 0.0).fully_absorbed();
            let message = if aim.headshot {
                message.headshot()
            } else {
                message
            };
            self.send_reliable(attacker.clone(), &ServerMessage::DamageDealt(message));
            return Ok(AttackOutcome::Hit { target, amount: 0 });
        }
        let rolled_crit = attack.rolls_crit(&mut self.dice);
        // A head shot does a crit's damage without being a crit.
        let crit = rolled_crit && !aim.headshot;
        // The passives the hit fires add to the sum of its modifiers (a crit fires its own),
        // with the share of the attacker's equip load.
        let crit_mods = if crit {
            self.passive_hit_mods(entity, target, &[Trigger::Crit], Some(row_key), now_ms)
        } else {
            HitMods::default()
        };
        let modifier = self.equip_load_damage(entity)
            + mods.dealt_share_for(aim)
            + crit_mods.dealt_share_for(aim);
        // Undying (perks1): the passives' armor penetration (Penetrating Wrecking Ball, Rapid
        // Shot) takes its share of the mob's armor.
        let pierce = mods.armor_scale_with(crit_mods);
        let armor_share = if pierce < 1.0 {
            rent_share(plain_share, rend * pierce, row.category)
        } else {
            unpierced_share
        };
        let mut hit = player_hit(&attack, rolled_crit, modifier, armor_share);
        hit.crit = crit;
        let block = (view.owner.is_none() && row.blockable)
            .then(|| self.mob_blocks(entity, target))
            .flatten();
        let guard = block.and_then(|_| {
            // A few dozen stamina points.
            let loss = row.block_stamina(&weapon, NO_BLOCK_STABILITY) as f32;
            self.mobs.guard_hit(target, loss, now_ms)
        });
        // A hit the block did not take lowers the stamina of a mob whose grit is on; a mob of
        // another sim takes it there ([`Hit::stagger_milli`]).
        // Stagger of about a hundred points.
        #[allow(
            clippy::cast_possible_truncation,
            reason = "stagger of about a hundred"
        )]
        let stagger = row.stagger(&weapon) as f32;
        if block.is_none() && view.owner.is_none() {
            self.grit_hit(target, number, stagger, now_ms);
        }
        // The status effects of the player and of the mob scale the hit (`Dmg*`, `Abs*`).
        let effects_scale = self.player_hit_scale(entity, target, tag);
        let through = block.map_or(1.0, |guard| f64::from(1.0 - guard.mitigation));
        // A hit of a few thousand points.
        hit.amount =
            (f64::from(hit.amount) * vitals_share * effects_scale * through).round() as u32;
        hit.amount = self.checked_hit(
            entity,
            target,
            (&attack, self.combat.min_attack_interval_ms),
            hit.amount,
            now_ms,
        );
        // Undying (perks1): the passives' threat shares (the threat gems) scale the hit's threat.
        let threat = scaled_threat(
            row.threat.saturating_add(u64::from(hit.amount)),
            mods.threat_scale_with(crit_mods),
        );
        let outcome = match &view.owner {
            None => self
                .apply_hit(target, number, hit.amount, threat, now_ms)
                .ok_or(AttackRefusal::TargetDead)?,
            Some(owner) => {
                let at = self.world.get::<Body>(entity);
                let at = at.map(|body| Hit::cm_of(body.motion.position().into()));
                AttackOutcome::Remote(self.remote_hit(
                    owner.clone(),
                    (target, number),
                    (hit.amount, threat),
                    RemoteBlow::Player { stagger, at },
                ))
            }
        };
        let killed = matches!(outcome, AttackOutcome::Killed { .. });
        // The hit fills the attacker's heart rune: the row's `AttackRuneCharge`, or
        // `AttackBlockedRuneCharge` when the mob's block takes it.
        let points = if block.is_some() {
            row.rune_charge.attack_blocked
        } else {
            row.rune_charge.attack
        };
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            // A charge of some points.
            #[allow(clippy::cast_possible_truncation, reason = "charge points up to 100")]
            player.abilities.charge.gain(points as f32);
        }
        if matches!(outcome, AttackOutcome::Hit { .. }) {
            // Undying (mob behaviour 4): a hit that breaks the guard plays the mob's broken
            // guard instead (Observed: blocked player hits of power level 2 and 3 played
            // `BrokenGuard` or `r_BlockBroken` 273 of 335 times).
            if guard != Some(GuardHit::Broken)
                && let Some(from) = self
                    .world
                    .get::<Body>(entity)
                    .map(|body| body.motion.position())
            {
                let creature_type = self
                    .mobs
                    .vitals_of(target)
                    .and_then(|vitals| self.content.kill_rewards.creature_type(vitals));
                let movable = super::forced_motion::movable(creature_type);
                self.mob_timelines.hurt_with_power(
                    target,
                    from,
                    limiter_chain_count(creature_type),
                    (
                        row.creature_hit_stun,
                        row.creature_power_level,
                        block.is_some(),
                    ),
                );
                // Undying (skillc): the row's push of a creature (`_AI` columns).
                if movable && view.owner.is_none() {
                    let source = self.impact_source(from, row.impacts.from_attacker);
                    let impact = row.impacts.on_creature(block.is_some(), hit.crit);
                    self.push_mob(target, source, impact, now_ms);
                }
            }
            if view.owner.is_none() && block.is_none() {
                self.player_hit_effects(target, number, row_key, hit.amount);
            }
        }
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.combat.hit(now_ms, killed);
        }
        let triggers: Vec<Trigger> = [
            Some(Trigger::Hit),
            hit.crit.then_some(Trigger::Crit),
            killed.then_some(Trigger::Kill),
            killed.then_some(Trigger::Executed),
            block.map(|_| Trigger::BlockedHit),
            (guard == Some(GuardHit::Broken)).then_some(Trigger::TargetBlockBreak),
        ]
        .into_iter()
        .flatten()
        .chain(aim.triggers())
        .collect();
        self.run_passives(
            (entity, target),
            &triggers,
            (Some(row_key), hit.amount),
            now_ms,
        );
        // A resisted hit shows no crit (hits study 2026-12-04: 6 of 2,054 retail resisted melee
        // hits, against 14,507 of 46,321 unblocked in the same ledgers).
        let message = dealt(
            amount_of(hit.amount),
            hit.crit && block.is_none(),
            killed,
            ((1.0 - armor_share) * vitals_share) as f32,
        );
        let message = if block.is_some() {
            message.resisted()
        } else {
            message
        };
        let message = if aim.headshot {
            message.headshot()
        } else {
            message
        };
        self.send_reliable(attacker.clone(), &ServerMessage::DamageDealt(message));
        Ok(outcome)
    }

    /// Whether player `entity` stands behind mob `mob` at `at` ([`HitSide::of`]; a mob of
    /// another sim faces Unknown: not from behind).
    fn stands_behind(&self, entity: Entity, mob: u64, at: Position) -> bool {
        self.world.get::<Body>(entity).is_some_and(|body| {
            HitSide::of(at, self.mobs.facing(mob), body.motion.position()) == HitSide::Back
        })
    }

    /// The guard stamina of mob `mob` of this sim in whole segments of its guard's max
    /// ([`nw_messages::stamina_segments`]), when it has a guard: its card and its states carry
    /// it as ALC child 44, from which the client draws the guard bar.
    pub(super) fn guard_segments(&self, mob: u64) -> Option<u8> {
        let guard = self.mobs.guard(mob)?;
        let stamina = self.mobs.guard_stamina(mob)?;
        Some(nw_messages::stamina_segments(stamina, guard.stamina_max))
    }

    /// The guard of mob `mob` of this sim when its block is up and stops some of a hit
    /// ([`MobGuard::blocks`]), and player `entity` stands in front of it (Inferred: the half in
    /// front of its facing; retail let 1,243 hits through raised mob blocks, and which side
    /// they came from is Unknown).
    fn mob_blocks(&self, entity: Entity, mob: u64) -> Option<MobGuard> {
        if !self.mobs.blocking(mob) {
            return None;
        }
        let guard = self.mobs.guard(mob).filter(MobGuard::blocks)?;
        let from = self.world.get::<Body>(entity)?.motion.position();
        let at = self.mobs.get(mob)?.position;
        let yaw = self.mobs.facing(mob)?;
        let (forward_x, forward_y) = (-yaw.sin(), yaw.cos());
        let in_front = forward_x * (from.x - at.x) + forward_y * (from.y - at.y) >= 0.0;
        in_front.then_some(guard)
    }

    /// The player of `shooter` fires the spread shot `request` at `now_ms` with the spread-shot
    /// weapon it wears (ranged note): the answer goes to the shooter at once, then each pellet that
    /// hit a living mob in range lands as one hit. Retail trusts the targets the client names.
    pub fn spreadshot(
        &mut self,
        shooter: &ConnectionRef,
        request: &SpreadshotRequestMsg,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let refused = |refusal| vec![Err(refusal)];
        let Some(entity) = self.by_connection.get(shooter).copied() else {
            return refused(AttackRefusal::NotInWorld);
        };
        let (Some(player), Some(body), Some(vitals)) = (
            self.world.get::<Player>(entity),
            self.world.get::<Body>(entity),
            self.world.get::<Vitals>(entity),
        ) else {
            return refused(AttackRefusal::NotInWorld);
        };
        if vitals.health.is_dead() {
            return refused(AttackRefusal::Dead);
        }
        // Undying (T383): no weapon fires more than MAX_PELLETS pellets.
        if request.pellets.len() > MAX_PELLETS {
            return refused(AttackRefusal::NotWeaponAttack);
        }
        let last_shot_ms = vitals.last_shot_ms;
        let number = player.number;
        let position = body.motion.position();
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.shot_requested_ms = Some(now_ms);
        }
        let data = Arc::clone(&self.combat.data);
        // A shot shows the spread-shot weapon in the client's hand: the server's hand follows
        // when it holds another option (a weapon key it missed, or a handoff).
        self.take_in_hand(entity, number, |weapon| weapon.spread_shot);
        let Some(player) = self.world.get::<Player>(entity) else {
            return refused(AttackRefusal::NotInWorld);
        };
        let held = player.gear.as_ref().and_then(|gear| {
            let (item, gear_score) = gear.main_weapon()?;
            let weapon = *data.weapon_of_item(item)?;
            weapon.spread_shot.then_some((weapon, gear_score))
        });
        let Some(held) = held else {
            return refused(AttackRefusal::NotWeaponAttack);
        };
        // The stance's light attack is the shot: its hit scan's range and its damage row
        // (`BlunderbussPrimaryFire_Spread`, 14 m; `Blunderbuss_Primary_Attack`).
        let shot = data
            .stance(held.0.stance)
            .and_then(|stance| stance.attack(AttackKind::Light))
            .and_then(|attack| match attack.hit {
                AttackHit::HitScan { range_m, .. } => {
                    Some((data.attack(&attack.damage_row)?, range_m, attack))
                }
                AttackHit::Melee { .. } | AttackHit::Projectile { .. } => None,
            });
        let Some((row, range_m, attack)) = shot else {
            return refused(AttackRefusal::NotWeaponAttack);
        };
        // Undying (T383): the gap is timed on the server's clock; the request's frame is the
        // client's own counter.
        if last_shot_ms.is_some_and(|last| now_ms.saturating_sub(last) < shot_gap_ms(attack)) {
            self.note_suspect(
                entity,
                Suspect::AttackTooFast,
                || serde_json::Value::Null,
                now_ms,
            );
            return refused(AttackRefusal::TooFast);
        }
        // Undying (T383): a shot without a real aim cannot name what it hit.
        let Some(aim) = unit_aim(request.aim()) else {
            return refused(AttackRefusal::NoAim);
        };
        let fired = self
            .world
            .get_mut::<Player>(entity)
            .and_then(|mut player| Some(player.gear.as_mut()?.fire(now_ms)))
            .unwrap_or(false);
        if !fired {
            return refused(AttackRefusal::NoAmmo);
        }
        if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) {
            vitals.last_shot_ms = Some(now_ms);
        }
        let config = if request.pellets.len() == EIGHT_PELLETS {
            EIGHT_PELLET_CONFIG
        } else {
            SIX_PELLET_CONFIG
        };
        // The shooter and every player that sees it get the shot (Observed: retail's 2570 is in
        // 104 ledgers, its request 2719 in 25: the others are remote shooters' shots). A spread
        // shot is a hit scan: it has no projectile entity.
        let processed = ServerMessage::SpreadshotProcessed(SpreadshotProcessedMsg {
            request: request.clone(),
            damage: lowercase_crc32(&row.damage_id),
            config,
        });
        let viewers: Vec<ConnectionRef> = self
            .players_within(position, self.settings.interest_radius_m)
            .into_iter()
            .filter_map(|viewer| Some(self.world.get::<Player>(viewer)?.connection.clone()))
            .filter(|connection| connection != shooter)
            .collect();
        self.send_reliable(shooter.clone(), &processed);
        for viewer in viewers {
            self.send_reliable(viewer, &processed);
        }
        request
            .pellet_targets()
            .into_iter()
            .map(|target| {
                if spawn_index(target).is_none() {
                    return Err(AttackRefusal::UnknownTarget);
                }
                let view = self
                    .target_view(target)
                    .ok_or(AttackRefusal::UnknownTarget)?;
                if view.dead {
                    return Err(AttackRefusal::TargetDead);
                }
                if view.returning {
                    return Err(AttackRefusal::Returning);
                }
                // Undying (T383): also within range in 3D and inside the shot's aim cone. No
                // line-of-sight check: the sim has no line-of-sight helper.
                if view.position.horizontal_distance(position) > range_m
                    || view.position.distance(position) > range_m + SHOT_RANGE_SLACK_3D_M
                    || !in_aim_cone(position, aim, view.position)
                {
                    return Err(self.out_of_reach(entity, now_ms));
                }
                self.strike(
                    Strike {
                        entity,
                        number,
                        attacker: shooter,
                        target,
                        view: &view,
                        held: Some(held),
                        row,
                        headshot: false,
                    },
                    now_ms,
                    |amount, crit, killed, scale| {
                        DamageDealtMsg::pellet(number, target, amount, scale, crit, killed)
                    },
                )
            })
            .collect()
    }

    /// The hit and death messages since the last call.
    pub fn take_messages(&mut self) -> Vec<Outgoing> {
        std::mem::take(&mut self.combat_messages)
    }

    /// Queues `message` for `connection`, reliable on the message channel.
    pub(super) fn send_reliable(&mut self, connection: ConnectionRef, message: &ServerMessage) {
        match message.envelope() {
            Ok(envelope) => self.combat_messages.push(Outgoing {
                connection,
                channel: MESSAGE_CHANNEL,
                reliable: true,
                envelopes: vec![envelope],
            }),
            Err(error) => tracing::error!(%error, "combat message not encoded"),
        }
    }

    /// Uses the quick slot items whose press is due at `now_ms`, at server time `server_ms` (ms
    /// since 2000-01-01).
    pub(super) fn drink_due(&mut self, now_ms: u64, server_ms: u64) {
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.drinks)
            .into_iter()
            .partition(|(_, _, at)| now_ms >= *at);
        self.drinks = later;
        for (number, quick_slot, _) in due {
            self.drink(number, quick_slot, now_ms, server_ms);
        }
    }

    /// The player `number` uses the item of its quick slot `quick_slot` (a paperdoll slot,
    /// [`slot::QUICK_SLOTS`]) at `now_ms`. A healing potion is
    /// drunk unless the slot is empty, holds a disabled item (`javelin.disabled-item-classes`),
    /// or the item's cooldown runs (xp-potion-exit note, section 2.5): one less in the slot, the
    /// cooldown, the heal (`health` + `health share` x max, at most to the max) and the heal's
    /// visual script, without a heal number (retail `newchar-linux-2026-09-12`: the 608 at
    /// 517.215 s and the health 548.35 to 865.59 at 517.231 s, no 4298 in the whole ledger; a
    /// 4298 tells a healer of another player). Another consumable (food: live 2026-10-29, the
    /// light ration gave no buff from the quick slot) is used as from the bag
    /// ([`SimWorld::consume`]).
    fn drink(&mut self, number: u64, quick_slot: u32, now_ms: u64, server_ms: u64) {
        let Some(entity) = self.player_by_number(number) else {
            return;
        };
        let worn = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref()?.worn_item(quick_slot))
            .map(str::to_owned);
        // Food and other consumables that do not heal at once take effect as a use from the bag.
        if let Some(item) = worn
            && self.combat.data.heal_of_item(&item).is_none()
        {
            self.consume(
                entity,
                number,
                &item,
                super::item_calls::UsedFrom::Worn(quick_slot),
                now_ms,
            );
            return;
        }
        let data = Arc::clone(&self.combat.data);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let player = &mut *player;
        let Some(gear) = player.gear.as_mut() else {
            tracing::debug!(player = number, "drink: no gear");
            return;
        };
        let Some(item) = gear.worn_item(quick_slot).map(str::to_owned) else {
            tracing::debug!(
                player = number,
                quick_slot,
                "drink: the quick slot is empty"
            );
            return;
        };
        if self.content.is_item_disabled(&item) {
            tracing::debug!(player = number, item, "drink: the item's class is disabled");
            return;
        }
        let Some(heal) = data.heal_of_item(&item) else {
            tracing::debug!(player = number, item, "drink: the item does not heal");
            return;
        };
        let now_us = server_ms.saturating_mul(US_PER_MS);
        let cooldown = Some((heal.cooldown_id.as_str(), heal.cooldown_s));
        if !super::item_calls::start_cooldown(&mut player.cooldowns, &item, cooldown, now_us) {
            tracing::debug!(player = number, item, "drink: the cooldown runs");
            return;
        }
        gear.use_one(quick_slot, ItemReason::Use);
        player.cooldowns_changed = true;
        let connection = player.connection.clone();
        // The held `HealMod`s and `ConsumableHealMod`s scale the potion (disease: less).
        let heal_scale = player
            .status_effects
            .heal_scale(&self.content.status_effects, true);
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return;
        };
        let max = f64::from(vitals.health.max());
        // The heal fits a `u32`: it is below the max health and a flat amount.
        let amount = ((heal.health + heal.health_share * max) * heal_scale).round() as u32;
        let healed = vitals.health.heal(amount);
        tracing::debug!(player = number, item, amount, healed, "drink");
        self.send_reliable(
            connection,
            &ServerMessage::AdjustFxScripts(AdjustFxScriptsMsg::on(number, HEAL_SCRIPT)),
        );
        self.run_own_passives(
            entity,
            (Trigger::UsedConsumable, EventCause::default()),
            now_ms,
        );
    }

    /// The dead player of `connection` lives again with full health, when `min_respawn_ms` have
    /// passed since its death (M6-B spec section 8.2), at a respawn place, never where it died
    /// (respawn note, 2026-09-18: retail moved its three open-world deaths 305 to 541 m): in the
    /// tutorial at the start of its newest fight ([`Tutorial::respawn_at`]); in the open world
    /// at the respawn point `point` its client chose, else at the known point nearest its death
    /// ([`nw_content::respawn_points`]). In the open world a public point farther than
    /// [`RESPAWN_REACH_M`] from the death place is not taken: the player comes back at the point
    /// nearest its death, and the try counts for its flag score. No mob keeps it as a target, a respawn point is walked
    /// floor, and the body falls from its new place to the floor it finds (in the tutorial after
    /// the move into the water: into the sea). Gives where it came back.
    ///
    /// # Errors
    ///
    /// Returns [`RespawnRefusal`] when there is no player, it is alive, or it died too recently.
    pub fn request_respawn(
        &mut self,
        connection: &ConnectionRef,
        point: Option<u64>,
        now_ms: u64,
    ) -> Result<Position, RespawnRefusal> {
        if self.in_arena_match() {
            return Err(RespawnRefusal::InArenaMatch);
        }
        let min_ms = self.combat.min_respawn_ms;
        let entity = self
            .by_connection
            .get(connection)
            .copied()
            .ok_or(RespawnRefusal::NotInWorld)?;
        let vitals = self
            .world
            .get::<Vitals>(entity)
            .ok_or(RespawnRefusal::NotInWorld)?;
        let since = vitals.dead_since_ms.ok_or(RespawnRefusal::NotDead)?;
        if now_ms.saturating_sub(since) < min_ms {
            return Err(RespawnRefusal::TooSoon);
        }
        // In a war's instance the dead respawn at their side's place at a wave
        // ([`super::war_fight`]); in an Outpost Rush match at their team's spot
        // ([`super::outpost_rush`]).
        let war_place = match self.outpost_rush_respawn(entity) {
            Some(spot) => Some(spot),
            None => match self.war_respawn(entity, now_ms) {
                Ok(place) => place,
                Err(refusal) => {
                    // Undying (T477): not silent: the death screen counts the rest down.
                    self.send_war_wave_wait(entity, now_ms);
                    return Err(refusal);
                }
            },
        };
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return Err(RespawnRefusal::NotInWorld);
        };
        vitals.health.refill();
        vitals.dead_since_ms = None;
        // Full mana at a respawn (retail: 42 of 42 respawns below the max came back at 100).
        // The respawn cooldown goes to -1 (Observed: after every answered retail 1938).
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.abilities.mana.refill();
            nw_messages::put_respawn_cooldown(
                &mut player.extra_members,
                nw_messages::RESPAWNED_COOLDOWN_S,
            );
        }
        let number = self
            .world
            .get::<Player>(entity)
            .map(|player| player.number)
            .ok_or(RespawnRefusal::NotInWorld)?;
        let died_at = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
            .ok_or(RespawnRefusal::NotInWorld)?;
        let to = if let Some(at) = war_place {
            at
        } else if self.is_tutorial() {
            self.tutorials
                .get(&number)
                .map_or(TUTORIAL_START, Tutorial::respawn_at)
        } else {
            // A point no capture shows is a capital of the level: an inn or a respawn camp the
            // player bound (travel study: retail's 1938 named the bound ids).
            let public = point.and_then(|point| {
                respawn_point(point).or_else(|| self.content.travel.spawn_point(point))
            });
            let out_of_reach = !self.instance_sim
                && public.is_some_and(|[x, y, _]| {
                    died_at.horizontal_distance(Position { x, y, z: died_at.z }) > RESPAWN_REACH_M
                });
            if out_of_reach {
                self.note_suspect(
                    entity,
                    Suspect::FarRespawn,
                    || serde_json::json!({ "point": point, "at": public }),
                    now_ms,
                );
            }
            let at = public
                .filter(|_| !out_of_reach)
                .or_else(|| {
                    point
                        .filter(|_| public.is_none())
                        .and_then(|point| self.own_spawn_point(entity, point, died_at))
                })
                .unwrap_or_else(|| nearest_respawn_point([died_at.x, died_at.y, died_at.z]));
            let at = Position {
                x: at[0],
                y: at[1],
                z: at[2],
            };
            // A respawn point stands on a floor. The tutorial's respawn places are not all
            // floors: the one after the move into the water is in the air over the sea.
            self.walked_floor.walked(at);
            at
        };
        self.mobs.forget(number);
        self.scripted_swings.retain(|swing| swing.target != number);
        self.place_player(entity, to, None, Placement::Drop, now_ms);
        Ok(to)
    }

    /// Keeps whether the player holds block, starts a dodge roll on a new press of the dodge key
    /// and a quick slot use on a new press of a quick slot key (the first, newest record), then
    /// reads the attacks (a press and its release) in the records of `records` not read before,
    /// oldest first, with the stance of the weapon the attack key uses: a release picks the light or
    /// heavy attack by the hold, a hold to the charge starts the charged attack
    /// ([`Stance::released`]); a bow or a gun fires the shots its slayer state showed the other
    /// players ([`super::slayer::SlayerTrack::take_fired`]), not attacks of its keys. The first
    /// attack starts ([`SimWorld::player_swings_due`] lands it); the others of the same message
    /// are [`AttackRefusal::TooFast`], which this returns.
    /// The counter of the newest record carries over to the next message. Nothing for a
    /// connection without a player.
    pub fn attack_input(
        &mut self,
        connection: &ConnectionRef,
        records: &[InputRecord],
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let Some(entity) = self.by_connection.get(connection).copied() else {
            return Vec::new();
        };
        let Some(number) = self.world.get::<Player>(entity).map(|player| player.number) else {
            return Vec::new();
        };
        // The shots the other players saw go out since the last message, taken every message
        // ([`super::slayer::FiredShot`]).
        let fired = self
            .world
            .get_mut::<Player>(entity)
            .map(|mut player| player.slayer.take_fired())
            .unwrap_or_default();
        let swimming = self.world.get::<Body>(entity).is_some_and(|body| {
            body.motion.position().z <= self.settings.ocean_level_m + SWIM_HEIGHT_M
        });
        self.end_free_reaction(entity, now_ms);
        if let Some(newest) = records.first() {
            self.stamina_input(entity, number, newest, swimming, now_ms);
        }
        self.ability_presses(entity, records);
        if !self.player_control(entity).may_fight() {
            tracing::debug!(player = number, "attack keys while stunned");
            // A weapon key or the swap key changes the weapon here too. Retail, 1,220 ledgers:
            // of 55 such presses inside an own hit reaction that changed the weapon, 46 changed
            // the own paperdoll before the reaction ended and 9 came 15 to 56 ms before its
            // end; the change came 25 to 135 ms after the press (median 49 ms; outside a
            // reaction 46 to 48 ms). Unread, the client held the other weapon than the server
            // and its ability keys used the wrong weapon (live 2026-11-26 00:22). The sheathe
            // key is not read here: no retail press of it fell inside a reaction (Unknown).
            let weapon_keys = self
                .world
                .get_mut::<Vitals>(entity)
                .map(|mut vitals| vitals.take_weapon_keys(records));
            let time_ns = unix_ns(self.server_ms);
            let key_draw = if let Some(weapon_keys) = weapon_keys
                && let Some(mut player) = self.world.get_mut::<Player>(entity)
                && let Some(gear) = player.gear.as_mut()
            {
                draw_by_key(gear, number, weapon_keys, now_ms, time_ns)
            } else {
                KeyDraw::NoKey
            };
            if key_draw == KeyDraw::Swapped {
                self.run_own_passives(entity, (Trigger::WeaponSwap, EventCause::default()), now_ms);
            }
            if let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
                && vitals.reaction.is_some()
            {
                // A hit reaction's records start nothing, and they are not read again once it
                // lets the keys go (Observed, newchar 2026-09-18: the presses of records 7688
                // and 7693 in the great sword's `2960` started nothing; the press in its end
                // record 7699 started the press start).
                for record in records.iter().rev() {
                    vitals.keys.note_down(record);
                }
                vitals.input_counter = records
                    .first()
                    .map(|newest| newest.u16_after_mask)
                    .or(vitals.input_counter);
                vitals.drop_attack_keys();
            }
            return Vec::new();
        }
        // The weapon the attack key uses: the one in the hand, else, while the hand holds a
        // spread-shot weapon (which fires through its own request), the melee option.
        let data = Arc::clone(&self.combat.data);
        let held = self.held_weapon(entity).map(|(weapon, _)| weapon);
        let fire = KeyFire::of(&data, held.as_ref());
        let spread = fire == KeyFire::SpreadShot;
        let shoots_as_seen = fire == KeyFire::SeenShots;
        let (stance, hand) = if spread {
            let melee = self.world.get::<Player>(entity).and_then(|player| {
                let gear = player.gear.as_ref()?;
                let slot_id = gear.option_with(|item| {
                    data.weapon_of_item(item)
                        .and_then(|weapon| data.stance(weapon.stance))
                        .is_some_and(Self::swings)
                })?;
                let weapon = data.weapon_of_item(gear.worn_item(slot_id)?)?;
                Some((data.stance(weapon.stance)?, slot_id))
            });
            match melee {
                Some((stance, slot_id)) => (Some(stance), Some(slot_id)),
                None => (None, None),
            }
        } else if held.is_none() && self.has_gear(entity) {
            // Undying (T390): a hand with no weapon swings no sword. The content's `Unarmed`
            // stance has no light, heavy or combo (`player-attacks.json`), and the slayer's
            // stance of no weapon has no press start (`player-sequences.json`): the swing hit
            // and nobody saw it (live 2026-12-03, build 0012: 0 starts in 1375 bot taps with
            // 828 hits). The config's weapon stays for a player with no gear at all.
            (data.stance(nw_content::player_attacks::stance_key(UNARMED_STANCE)), None)
        } else {
            let weapon = held.unwrap_or(*data.weapon());
            (data.stance(weapon.stance), None)
        };
        // A stance effect the player holds (the great sword's `Greatsword_Stance_Offense`)
        // gives the stance's variant: its own attacks and charge times.
        let stance = stance.map(|stance| {
            let effects = self
                .world
                .get::<Player>(entity)
                .map(|player| &player.status_effects);
            stance.with_effects(|effect| {
                effects.is_some_and(|effects| effects.holds(lowercase_crc32(effect)))
            })
        });
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return Vec::new();
        };
        // The client sends the newest record first, then older copies with fewer fields (swing
        // note: counters 7290, 7289, 7288); each record counts once, oldest first, at its own
        // time: one record time before the newer one. An attack is a press and its release, or a
        // hold to the charge, of a combo step.
        let mut attacks: Vec<KeyAttack> = Vec::new();
        let weapon_keys = vitals.take_weapon_keys(records);
        // A new press of the attack key, which draws a sheathed weapon (`Gear::draw_to_attack`).
        let mut attack_pressed = false;
        // A new press of the block key (the right-click: a block or an aim), which draws a
        // sheathed weapon as the attack key does. Observed in 400 retail ledgers: of 1,052 block
        // presses with every main-hand option sheathed, 487 started the weapon's block or aim
        // within 0.8 s (median 36 ms), and the aims drew the weapon (median 34 ms). Ours started
        // nothing, and the other players saw no block (live 2026-11-18).
        let mut block_pressed = false;
        // A new press of the sheathe key ([`Gear::draw_selected`]).
        let mut sheathe_pressed = false;
        let newest_counter = records.first().map(|record| record.u16_after_mask);
        // A record's time: one record time before the newer one.
        let record_ms_of = |counter: u16| {
            let behind = newest_counter.map_or(0, |newest| newest.wrapping_sub(counter));
            now_ms.saturating_sub(u64::from(behind.saturating_mul(INPUT_RECORD_MS)))
        };
        // A record without a frame time has the newer record's ([`crate::camera::record_views`]).
        let views = crate::camera::record_views(records);
        // Undying (T390): the record of the first attack ([`SlayerTrack::server_cast`]).
        let mut first_counter: Option<u16> = None;
        for (record, view) in records.iter().zip(views).rev() {
            let counter = record.u16_after_mask;
            if vitals
                .input_counter
                .is_some_and(|last| !counter_is_newer(counter, last))
            {
                continue;
            }
            vitals.input_counter = Some(counter);
            let pressed = vitals.keys.pressed_in(record);
            attack_pressed |= pressed;
            block_pressed |= record.blocking() && !vitals.keys.blocking;
            sheathe_pressed |= record.sheathe_pressed();
            let record_ms = record_ms_of(counter);
            let share = record_share(view.frame_s());
            match vitals
                .keys
                .read(fire, stance, record, (record_ms, share), attacks.is_empty())
            {
                Some(attack) => {
                    if attacks.is_empty() {
                        first_counter = Some(counter);
                    }
                    attacks.push(attack);
                }
                // A press or release that starts nothing: a press before the links of the attack
                // that plays, or a release with no charge (live 2026-11-12: light attacks of some
                // players started no swing, and the log could not show why).
                None if !shoots_as_seen && (pressed || record.attack_released()) => {
                    tracing::debug!(
                        player = number,
                        counter,
                        pressed,
                        released = record.attack_released(),
                        stance = stance.is_some(),
                        keys = ?vitals.keys,
                        "attack key starts no attack"
                    )
                }
                None => {}
            }
        }
        // The shots the others saw go out start at their record's time, else (a held aimed shot,
        // a hip re-fire, sent with an own state) at the newest record's.
        let fired_aimed = shoots_as_seen.then(|| {
            for shot in &fired {
                let started_ms = shot.record.map_or(now_ms, |record| {
                    record_ms_of(record.wrapping_sub(OWN_STATE_LEAD))
                });
                attacks.push(KeyAttack {
                    step: 0,
                    kind: shot.kind,
                    started_ms,
                    pressed_ms: started_ms,
                });
            }
            fired.first().is_some_and(|shot| shot.aimed)
        });
        let lock_target = records.first().and_then(InputRecord::lock_target);
        if std::mem::replace(&mut vitals.lock_target, lock_target) != lock_target {
            tracing::info!(player = number, target = ?lock_target, "lock target");
        }
        let weapon_keys = self.hold_weapon_keys(entity, weapon_keys);
        let time_ns = unix_ns(self.server_ms);
        let sheathe_ms = self.sheathe_ms(entity);
        let mut key_draw = KeyDraw::NoKey;
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
        {
            key_draw = draw_by_key(gear, number, weapon_keys, now_ms, time_ns);
            if key_draw != KeyDraw::NoKey {
                // The key's draw is all this message does to the weapon.
            } else if sheathe_pressed && gear.drawn().is_some() {
                // The sheathe key with a weapon drawn starts the sheathe action.
                if let Some(after_ms) = sheathe_ms
                    && gear.sheathe(now_ms, after_ms)
                {
                    tracing::debug!(player = number, after_ms, "weapon sheathed by the key");
                }
            } else if sheathe_pressed && gear.draw_selected(now_ms, time_ns) {
                tracing::debug!(player = number, "weapon drawn by the sheathe key");
            } else if attack_pressed && gear.draw_to_attack(time_ns) {
                tracing::debug!(player = number, "weapon drawn to attack");
            } else if block_pressed && gear.draw_to_attack(time_ns) {
                tracing::debug!(player = number, "weapon drawn to block or aim");
            }
        }
        if key_draw == KeyDraw::Swapped {
            self.run_own_passives(entity, (Trigger::WeaponSwap, EventCause::default()), now_ms);
        }
        // Every attack of one message has the same receive time, so only the first can hit: the
        // others are too fast, and a client cannot make the loop search for targets per record.
        let Some(&KeyAttack {
            step,
            kind,
            started_ms,
            pressed_ms,
        }) = attacks.first()
        else {
            return Vec::new();
        };
        if spread {
            // An attack with the spread-shot weapon empty is the client's reload, not a swing:
            // the client sends no shot then, and taking the melee option in hand made the client
            // swap weapons when the reload ended (live 2026-09-18: after every second shot).
            let empty = self
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref().map(Gear::held_empty))
                .unwrap_or(false);
            if empty {
                tracing::debug!(player = number, "attack with an empty spread-shot weapon");
                return Vec::new();
            }
            if hand.is_none() {
                return Vec::new();
            }
        }
        // With the right-click held, a gun or a bow fires the aimed shot of its aim fragment
        // (`MusketAttack1`, `BowAttack1`, the drawn charge's `BowAttack2`), not the hip fire
        // (`MusketAttack_Hipfire`, `BowAttack_Hipshot`; `player_2h_ranged.adb`,
        // `player_bow.adb`): the shot the others saw is aimed or not.
        let aiming =
            fired_aimed.unwrap_or_else(|| records.first().is_some_and(InputRecord::blocking));
        let Some(attack) = stance
            .and_then(|stance| stance.played(step, kind, aiming))
            .cloned()
        else {
            tracing::debug!(
                player = number,
                step,
                ?kind,
                "attack of a stance without it"
            );
            return vec![Err(AttackRefusal::NotWeaponAttack)];
        };
        if !spread && held.is_some_and(|weapon| weapon.max_loaded_ammo > 0) {
            // A weapon with loaded shots that fires through the server's attack (`MaxLoadedAmmo`
            // of a musket) takes one; with none loaded the attack is the client's reload, as
            // the spread-shot weapon's above.
            let fired = self
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| Some(player.gear.as_mut()?.fire(now_ms)))
                .unwrap_or(false);
            if !fired {
                tracing::debug!(player = number, "attack with an empty weapon");
                return Vec::new();
            }
        }
        let (view, point, camera) = self
            .world
            .get::<Player>(entity)
            .map_or((None, None, None), |player| {
                (player.view, fresh_aim(player.aim, now_ms), player.camera)
            });
        let newest_view = records.first().and_then(|newest| newest.bit_6);
        let mut attack = attack;
        self.keep_held_shapes(entity, &mut attack);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.attack_playing = Some(PlayingAttack::of(&attack, started_ms));
            // Undying (T390): a staff's or gauntlet's light attack starts its cast for the
            // others in the same record ([`super::slayer::SlayerTrack::server_cast`]).
            if kind == AttackKind::Light
                && !shoots_as_seen
                && !spread
                && let Some(counter) = first_counter
            {
                player
                    .slayer
                    .server_cast(super::members::own_state_counter(counter));
            }
        }
        // The attack's root motion moves the body (a spread-shot weapon's swing waits for its
        // hand: [`SimWorld::melee_hand`]); its swing sweeps from where it started.
        let moved_from = if spread {
            None
        } else {
            self.start_body_attack(connection, entity, &attack, started_ms, now_ms)
        };
        let start = moved_from.or_else(|| {
            self.world
                .get::<Body>(entity)
                .map(|body| body.motion.position())
        });
        self.player_swings.push(PlayerSwing {
            attacker: connection.clone(),
            aim: Aim {
                facing: newest_view
                    .map(|[yaw, _]| yaw)
                    .or(view.map(|view| view.yaw)),
                pitch: newest_view
                    .map(|[_, pitch]| pitch)
                    .or(view.map(|view| view.pitch)),
                lock_target,
                point,
                camera,
            },
            kind: Some(kind),
            attack,
            started_ms,
            pressed_ms,
            hand,
            not_before_ms: if hand.is_some() {
                now_ms.saturating_add(SHOT_PAIR_MS)
            } else {
                now_ms
            },
            hits: Vec::new(),
            swept_ms: None,
            start,
        });
        attacks[1..]
            .iter()
            .map(|_| Err(AttackRefusal::TooFast))
            .collect()
    }

    /// The root motion of the basic attack `attack`, started at `started_ms`, moves the body of
    /// player `entity` of `connection` from the records of the input message read at `now_ms` on
    /// ([`start_attack_motion`]): its moves of that message are taken again with the motion,
    /// over the ground its body moves on (the level with the solids shown to it, the mobs'
    /// capsules), and the server's place takes the body's new place. Gives where the attack
    /// started; `None` for an attack that leaves the motion to the keys.
    ///
    /// Observed (attack motion study 2026-11-21, `camerabody` fresh 1 s windows of the retail
    /// newchar tutorial and 11 open world ledgers): retail's place went a median 0.84 m in a
    /// standing swing's second, where the keys alone left the body standing; with the motion
    /// the keys-only body erred by 0.55/1.90 m (median/90th percentile) in the tutorial's
    /// standing swings against 0.72/2.08 m, by 0.77/2.29 against 1.25/3.68 m in its moving
    /// ones, and in the open world by 0.72/1.81 against 0.80/2.23 and 0.55/1.31 against
    /// 0.56/1.61 m.
    fn start_body_attack(
        &mut self,
        connection: &ConnectionRef,
        entity: Entity,
        attack: &BasicAttack,
        started_ms: u64,
        now_ms: u64,
    ) -> Option<Position> {
        attack.motion.as_ref()?;
        let at = self.world.get::<Body>(entity)?.motion.position();
        let characters = self.character_bodies_near(at);
        let level = Arc::clone(&self.ground);
        let sea_level_m = self.settings.ocean_level_m;
        #[allow(
            clippy::cast_precision_loss,
            reason = "an attack starts within seconds of its message"
        )]
        let since_ms = if now_ms >= started_ms {
            (now_ms - started_ms) as f32
        } else {
            -((started_ms - now_ms) as f32)
        };
        let (started, moved_to) = {
            let mut player = self.world.get_mut::<Player>(entity)?;
            let with_solids = player
                .solids
                .clone()
                .map(|solids| LevelGround::new(&*level, solids));
            let level: &dyn Ground = match &with_solids {
                Some(ground) => ground,
                None => &*level,
            };
            let ground = AmongCharacters {
                ground: level,
                characters: &characters,
            };
            let started =
                start_attack_motion(&mut player.tracked, attack, since_ms, &ground, sea_level_m)?;
            (started, player.tracked.position())
        };
        if moved_to != at
            && let Err(refusal) = self.move_to(connection, moved_to, now_ms)
        {
            tracing::debug!(?refusal, "attack motion move refused");
        }
        Some(started)
    }

    /// Whether `stance` has a melee basic attack.
    fn swings(stance: &Stance) -> bool {
        [AttackKind::Light, AttackKind::Heavy, AttackKind::Charged]
            .into_iter()
            .filter_map(|kind| stance.attack(kind))
            .any(|attack| matches!(attack.hit, AttackHit::Melee { .. }))
    }

    /// Lands the player attacks due at `now_ms` ([`SimWorld::land`]), then the projectiles that
    /// got to their mob ([`SimWorld::projectile_flights_due`]). A melee attack waits through its
    /// damage window for a target.
    pub(super) fn player_swings_due(
        &mut self,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let mut results = Vec::new();
        let mut later = Vec::new();
        for mut swing in std::mem::take(&mut self.player_swings) {
            if now_ms < swing.due_ms() {
                later.push(swing);
                continue;
            }
            if let Some(slot_id) = swing.hand.take()
                && !self.melee_hand(&swing, slot_id)
            {
                continue;
            }
            match self.land(&mut swing, now_ms) {
                Landing::Done(landed) => results.extend(landed),
                Landing::Waiting(landed) => {
                    results.extend(landed);
                    later.push(swing);
                }
            }
        }
        self.player_swings = later;
        self.tick_shot_entities(now_ms);
        results.extend(self.projectile_flights_due(now_ms));
        results
    }

    /// The hit `attack` of the fragment of an ability action that player `entity` starts at
    /// `now_ms` ([`super::abilities::AbilityEvent::Strike`]) lands as a basic attack's does
    /// ([`SimWorld::player_swings_due`]): its shapes sweep through its damage window on the
    /// player's body, turned by its homing toward a target in reach, else along the player's
    /// view; a shot fires along the view at its fire time. The fragment's root motion moves the
    /// player's body from the next input record on (an ability's dash or leap carried the client
    /// metres with no movement key, and a body of the keys alone stayed behind).
    pub(super) fn start_ability_strike(
        &mut self,
        entity: Entity,
        attack: BasicAttack,
        now_ms: u64,
    ) {
        let lock_target = self
            .world
            .get::<Vitals>(entity)
            .and_then(Vitals::lock_target);
        let start = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position());
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        let swing = PlayerSwing {
            attacker: player.connection.clone(),
            aim: Aim {
                facing: player.view.map(|view| view.yaw),
                pitch: player.view.map(|view| view.pitch),
                lock_target,
                point: fresh_aim(player.aim, now_ms),
                camera: player.camera,
            },
            kind: None,
            attack,
            started_ms: now_ms,
            pressed_ms: now_ms,
            hand: None,
            not_before_ms: now_ms,
            hits: Vec::new(),
            swept_ms: None,
            start,
        };
        tracing::debug!(
            player = player.number,
            action = swing.attack.action,
            damage_row = swing.attack.damage_row,
            "ability strike"
        );
        let motion = swing.attack.motion.clone().map(Arc::new);
        // An attack's time is a few seconds of milliseconds.
        #[allow(clippy::cast_precision_loss)]
        let keys_from_ms = swing.attack.next_attack_from_ms() as f32;
        self.player_swings.push(swing);
        // The fragment's root motion moves the body ([`nw_sim_core::TrackedBody::start_motion`]).
        if let Some(motion) = motion
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            player.tracked.start_motion(motion, keys_from_ms);
        }
    }

    /// Whether `swing`, made while the server held a spread-shot weapon, was a swing of the melee
    /// option `slot_id`: then the server's hand takes that weapon. A shot request from
    /// [`SHOT_PAIR_MS`] before the press on shows it was a shot.
    fn melee_hand(&mut self, swing: &PlayerSwing, slot_id: u32) -> bool {
        let Some(entity) = self.by_connection.get(&swing.attacker).copied() else {
            return false;
        };
        let shot = self
            .world
            .get::<Vitals>(entity)
            .and_then(|vitals| vitals.shot_requested_ms)
            .is_some_and(|requested| requested.saturating_add(SHOT_PAIR_MS) >= swing.pressed_ms);
        if shot {
            return false;
        }
        let time_ns = unix_ns(self.server_ms);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            let number = player.number;
            if let Some(gear) = player.gear.as_mut() {
                gear.take_in_hand(slot_id, time_ns);
                tracing::debug!(
                    player = number,
                    slot_id,
                    "melee attack with no shot: hand follows"
                );
            }
        }
        true
    }

    /// The server's hand of player `entity` (`number`) takes the lowest main-hand option whose
    /// weapon `wanted` picks, when it holds another one.
    fn take_in_hand(&mut self, entity: Entity, number: u64, wanted: impl Fn(&WeaponRow) -> bool) {
        if self
            .held_weapon(entity)
            .is_some_and(|(weapon, _)| wanted(&weapon))
        {
            return;
        }
        let data = Arc::clone(&self.combat.data);
        let time_ns = unix_ns(self.server_ms);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let Some(gear) = player.gear.as_mut() else {
            return;
        };
        let Some(slot_id) = gear.option_with(|item| data.weapon_of_item(item).is_some_and(&wanted))
        else {
            return;
        };
        gear.take_in_hand(slot_id, time_ns);
        tracing::debug!(player = number, slot_id, "hand follows the client");
    }

    /// When the use of the item in quick slot `quick_slot` of player `entity` takes effect after
    /// its press: at the use of the item's `MannequinTag` in `stance` (a potion at `Potion`, 333
    /// ms; food at `Eat`, 1,000 ms), a mount food at [`MOUNT_FOOD_USE_MS`]. `None` for an empty
    /// slot or an item that no use plays.
    fn quick_slot_use_ms(
        &self,
        entity: Entity,
        quick_slot: u32,
        stance: Option<&Stance>,
    ) -> Option<u64> {
        let player = self.world.get::<Player>(entity)?;
        let item = player.gear.as_ref()?.worn_item(quick_slot)?;
        let consumable = self.content.item_rules.consumable(item)?;
        if consumable.mount_only {
            return Some(MOUNT_FOOD_USE_MS);
        }
        stance?.use_effect_ms(consumable.use_tag.as_deref()?)
    }

    /// The block, dodge and quick slot keys of the newest input record `newest` of player
    /// `number`: a release of block starts its stamina's regen delay again; a new press of dodge
    /// starts a roll, or a dash when `swimming`, if its stamina allows it, and a roll keeps mob
    /// hits off in its stance's invulnerability window; a new press of a quick slot key uses the
    /// slot's item when its use takes effect ([`SimWorld::quick_slot_use_ms`]).
    fn stamina_input(
        &mut self,
        entity: Entity,
        number: u64,
        newest: &InputRecord,
        swimming: bool,
        now_ms: u64,
    ) {
        // Undying (T389): the stance is read through an own handle on the combat data, so it
        // borrows nothing of `self` and is not copied (a whole stance, with its variants and
        // reaction table, was cloned for every input message).
        let data = Arc::clone(&self.combat.data);
        let weapon = self
            .held_weapon(entity)
            .map_or(*data.weapon(), |(weapon, _)| weapon);
        let stance = data.stance(weapon.stance);
        let dodge_free = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.attack_playing.as_ref())
            .is_none_or(|playing| playing.dodge_free(now_ms));
        let quick_key = newest.quick_slot_key();
        let quick_use = quick_key.and_then(|key| {
            let quick_slot = slot::QUICK_SLOTS[key];
            Some((
                quick_slot,
                self.quick_slot_use_ms(entity, quick_slot, stance)?,
            ))
        });
        // A stun keeps the block down and the dodge back; a root or tether only the dodge.
        let control = self.player_control(entity);
        let effect_control = self.effect_control(entity);
        let Some(mut vitals) = self.world.get_mut::<Vitals>(entity) else {
            return;
        };
        // The right-click of a weapon that aims (a bow, a gun) is its aim, no block (Observed: in
        // 398 retail ledgers other players' aim starts came with the block flag in 380 of 20,372,
        // their block starts in 14,914 of 21,959; live 2026-11-17 a bow's aim sent the block and
        // the other player saw no aim).
        let aims = stance.is_some_and(|stance| stance.aimed.is_some());
        let block_key = newest.blocking() && control.may_fight() && !aims;
        let block_released = vitals.block_key && !block_key;
        if block_key != vitals.block_key {
            tracing::debug!(player = number, block_key, "block key");
        }
        vitals.block_key = block_key;
        if block_released {
            vitals.guard_broken = false;
        }
        let dodge = newest.dodging();
        vitals.dodge_waiting = if dodge && !vitals.dodge_held {
            Some(now_ms)
        } else {
            vitals
                .dodge_waiting
                .filter(|pressed_ms| dodge || now_ms <= pressed_ms.saturating_add(DODGE_BUFFER_MS))
        };
        vitals.dodge_held = dodge;
        // `Dodge_Stunlock`: a hit reaction lets the dodge go once the reaction count reached its
        // breakout, unless an effect keeps the dodge back.
        let breaks_out = vitals.reaction.is_some()
            && vitals.reaction_count.dodge_breaks_out()
            && effect_control.may_dodge();
        let dodge_pressed =
            vitals.dodge_waiting.is_some() && dodge_free && (control.may_dodge() || breaks_out);
        if dodge_pressed {
            vitals.dodge_waiting = None;
            // The dodge's `ResetReactionCount`.
            vitals.reaction_count = ReactionCount::NONE;
            if breaks_out {
                vitals.reaction = None;
            }
        } else if vitals.dodge_waiting.is_some() {
            tracing::debug!(player = number, "dodge waits for a cancel window");
        }
        // A hit reaction clears the quick slot inputs (`ClearInput` `Use_Quickslot_1` to 4).
        if quick_key != vitals.quick_slot_held
            && vitals.reaction.is_none()
            && let Some((quick_slot, use_ms)) = quick_use
        {
            self.drinks
                .push((number, quick_slot, now_ms.saturating_add(use_ms)));
        }
        vitals.quick_slot_held = quick_key;
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if breaks_out && dodge_pressed {
            player.slayer.break_reaction();
            player.tracked.break_reaction();
            tracing::debug!(player = number, "dodge broke the hit reaction out");
        }
        player.stamina.hold_block(block_key);
        if block_released {
            player.stamina.block_released();
        }
        let kind = if swimming {
            Dodge::SwimDash
        } else {
            Dodge::Roll
        };
        if dodge_pressed
            && player.stamina.dodge(kind, now_ms)
            && kind == Dodge::Roll
            && let Some([from_ms, until_ms]) =
                stance.and_then(|stance| stance.dodge_invulnerable_ms)
            && let Some(mut vitals) = self.world.get_mut::<Vitals>(entity)
        {
            vitals.invulnerable_ms = Some((
                now_ms.saturating_add(from_ms),
                now_ms.saturating_add(until_ms),
            ));
        }
    }

    /// Runs the stamina of every player one tick at `now_ms`.
    pub(super) fn tick_stamina(&mut self, now_ms: u64) {
        let rules = &self.content.status_effects;
        let mut query = self.world.query::<&mut Player>();
        for mut player in query.iter_mut(&mut self.world) {
            // A multiple near 1.
            let regen_scale = player.status_effects.stamina_regen_scale(rules) as f32;
            player.stamina.tick(now_ms, regen_scale);
        }
    }

    /// Moves every player's hands on to `now_ms` at server time `server_ms`: a new weapon in a
    /// main-hand option gets its shots, a drawn weapon reaches the hand, an empty one is loaded.
    pub(super) fn tick_hands(&mut self, now_ms: u64, server_ms: u64) {
        let data = Arc::clone(&self.combat.data);
        let weapon_of = |item: &str| {
            let weapon = data.weapon_of_item(item)?;
            Some((weapon.max_loaded_ammo, weapon.reload_ms))
        };
        let mut query = self.world.query::<&mut Player>();
        for mut player in query.iter_mut(&mut self.world) {
            if let Some(gear) = player.gear.as_mut() {
                gear.arm(weapon_of, unix_ns(server_ms));
                gear.tick_hands(now_ms, unix_ns(server_ms));
            }
        }
    }

    /// How long the sheathe action of the weapon in the hand of player `entity` takes to put it
    /// away ([`Stance::sheathe_ms`]); `None` when the weapon or its stance's marker is not known.
    fn sheathe_ms(&self, entity: Entity) -> Option<u64> {
        let (weapon, _) = self.held_weapon(entity)?;
        self.combat.data.stance(weapon.stance)?.sheathe_ms
    }

    /// Player `entity` stands at `at` at `now_ms`: in deep water (its body at the swim floor, as
    /// [`nw_sim_core::character`] swims) the sheathe action starts and puts the drawn weapon away
    /// (`playeractions_sheathe.actionlist`: `Sheathe_MainHand_*_UB` starts on `IfWaterDepth`
    /// `Deep`, the depth at which `playeractions_swim.actionlist` starts the swim).
    pub(super) fn sheathe_in_deep_water(&mut self, entity: Entity, at: Position, now_ms: u64) {
        if at.z > swim_floor(self.settings.ocean_level_m) {
            return;
        }
        let Some(after_ms) = self.sheathe_ms(entity) else {
            return;
        };
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
            && gear.sheathe(now_ms, after_ms)
        {
            tracing::debug!(
                player = player.number,
                after_ms,
                "weapon sheathed in deep water"
            );
        }
    }

    /// The weapon in the hand of the player `entity` with its gear score, when its row is known.
    /// How the player `entity` blocks a projectile: with the shield worn with its weapon in the
    /// hand when that has `CanBlockRanged`, else with that weapon (Inferred: a shield's block is
    /// the shield's); `None` when neither blocks one.
    fn ranged_block_of(&self, entity: Entity) -> Option<RangedBlock> {
        let gear = self.world.get::<Player>(entity)?.gear.as_ref()?;
        let block = |item: &str| self.combat.data.weapon_of_item(item)?.ranged_block;
        gear.off_hand_weapon()
            .and_then(block)
            .or_else(|| gear.main_weapon().and_then(|(item, _)| block(item)))
    }

    /// Undying (T390): whether player `entity` has gear (a bag and worn slots).
    fn has_gear(&self, entity: Entity) -> bool {
        self.world
            .get::<Player>(entity)
            .is_some_and(|player| player.gear.is_some())
    }

    pub(super) fn held_weapon(&self, entity: Entity) -> Option<(WeaponRow, u32)> {
        let (item, gear_score) = self
            .world
            .get::<Player>(entity)?
            .gear
            .as_ref()?
            .main_weapon()?;
        Some((*self.combat.data.weapon_of_item(item)?, gear_score))
    }

    /// Every living, not returning mob, here or a ghost, with its body, at each place where it
    /// stood in the look-back ([`super::mob_trail`]): the client shows it a little behind the
    /// server.
    pub(super) fn target_places(&mut self) -> Vec<(u64, Position, Capsule)> {
        let candidates: Vec<(u64, Position, Capsule)> = self
            .mob_states()
            .filter(|(_, _, state)| state.health > 0 && !state.returning)
            .map(|(mob, at, _)| (mob, at, self.mobs.capsule(mob)))
            .collect();
        candidates
            .iter()
            .flat_map(|(mob, at, body)| {
                std::iter::once(*at)
                    .chain(self.mob_trails.recent(*mob))
                    .map(move |place| (*mob, place, *body))
            })
            .collect()
    }

    /// The capsules of the living mobs (here or ghosts) within [`CHARACTER_SEARCH_M`] of `at`
    /// on the ground plane: the player's body does not walk, lunge or follow its camera through
    /// one ([`nw_sim_core::AmongCharacters`]). Observed: the client's capsule stops at a mob's
    /// (`AICharacterCollider_*` filters block the player's, `default.collisionfilters`), and in
    /// the live run of 2026-11-12 (16:52:28 to 16:52:35) the server's body went through the
    /// standing pistoleer to 0.14 m of its centre and stayed 0.5 m beyond it, so the light
    /// swings along the client's view swept the air behind the mob.
    /// Undying (loop3): the living bodies are read once while the mobs and the ghosts stay the
    /// same ([`super::mob_bodies`]), not from every awake mob for every input record.
    pub(super) fn character_bodies_near(&mut self, at: Position) -> Vec<CharacterBody> {
        let key = (self.mobs.key(), self.ghosts.key());
        if !self.mob_bodies.holds(key) {
            let bodies: Vec<(Position, CharacterBody)> = self
                .mob_places()
                .filter(|(_, _, health)| *health > 0)
                .map(|(mob, place, _)| {
                    let body = CharacterBody {
                        x: place.x,
                        y: place.y,
                        radius_m: self.mobs.capsule(mob).radius_m,
                    };
                    (place, body)
                })
                .collect();
            self.mob_bodies.read(key, bodies);
        }
        self.mob_bodies.near(at, CHARACTER_SEARCH_M)
    }

    /// The target of the homing `homing` of a player at `from` with the aim `aim` among `places`:
    /// the locked target when it is in reach, else the best one in reach at the aim's yaw
    /// ([`homing_score`]); `None` when none is.
    fn homing_target(
        homing: &Homing,
        from: Position,
        aim: Aim,
        places: &[(u64, Position, Capsule)],
    ) -> Option<u64> {
        let best = |facing: Option<f32>, wanted: Option<u64>| {
            places
                .iter()
                .filter(|(mob, _, _)| wanted.is_none_or(|wanted| wanted == *mob))
                .filter_map(|(mob, at, body)| {
                    Some((
                        homing_score(homing, from, facing, *at, body.radius_m)?,
                        *mob,
                    ))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, mob)| mob)
        };
        aim.lock_target
            .and_then(|lock| best(None, Some(lock)))
            .or_else(|| best(Some(aim.facing?), None))
    }

    /// Lands `swing` at `now_ms`, when it is due. A melee attack sweeps its shapes from their
    /// poses of its last sweep to their poses now ([`SimWorld::sweep`]); it misses when its window
    /// closes without a hit. A shot flies, or hits at once, along the aim ([`SimWorld::cast`]).
    fn land(&mut self, swing: &mut PlayerSwing, now_ms: u64) -> Landing {
        let done = |refusal| Landing::Done(vec![Err(refusal)]);
        let Some(entity) = self.by_connection.get(&swing.attacker).copied() else {
            return done(AttackRefusal::NotInWorld);
        };
        if self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.health.is_dead())
        {
            return done(AttackRefusal::Dead);
        }
        let Some(position) = self
            .world
            .get::<Body>(entity)
            .map(|body| body.motion.position())
        else {
            return done(AttackRefusal::NotInWorld);
        };
        let places = self.attack_places(entity);
        match swing.attack.hit.clone() {
            AttackHit::Melee { homing, shapes, .. } => {
                let landed = self.sweep(swing, homing.as_ref(), &shapes, position, &places, now_ms);
                if now_ms < swing.closes_ms() {
                    Landing::Waiting(landed)
                } else if swing.hits.is_empty() {
                    Landing::Done(vec![Ok(AttackOutcome::Missed)])
                } else {
                    Landing::Done(landed)
                }
            }
            // Undying: a shot leaves the aim joint of the body the client's camera shows
            // ([`SimWorld::shot_from`]).
            AttackHit::Projectile {
                range_m,
                radius_m,
                flight,
                ..
            } => {
                let from = self.shot_from(entity, position, swing.aim.facing);
                self.fire(
                    swing,
                    Shot::projectile(range_m, radius_m, flight),
                    from,
                    &places,
                    now_ms,
                )
            }
            AttackHit::HitScan { range_m, .. } => {
                let from = self.shot_from(entity, position, swing.aim.facing);
                self.fire(swing, Shot::hit_scan(range_m), from, &places, now_ms)
            }
        }
    }

    /// The yaw a player at `from` faces in a melee attack with `aim`: toward the target of the
    /// attack's homing when one is in its reach (the clip turns the attacker,
    /// `ApplyRotationDuringCameraLock` toward a locked one), else the aim's; with the homing
    /// target's place and body.
    fn melee_facing(
        homing: Option<&Homing>,
        from: Position,
        aim: Aim,
        places: &[(u64, Position, Capsule)],
    ) -> Option<(f32, Option<(Position, Capsule)>)> {
        let target = homing
            .and_then(|homing| Self::homing_target(homing, from, aim, places))
            .and_then(|target| places.iter().find(|(mob, _, _)| *mob == target))
            .map(|(_, at, body)| (*at, *body));
        target
            .map(|(at, _)| yaw_toward(from, at))
            .or(aim.facing)
            .map(|facing| (facing, target))
    }

    /// Sweeps the shapes of `swing` (a melee attack of homing `homing`) at `now_ms`: each shape
    /// whose window meets the time since the last sweep goes from its pose then to its pose now,
    /// facing [`SimWorld::melee_facing`], on the body at `position` and at the place the attack's
    /// own motion carried the body to from its start ([`lunge_place`]), and hits every target of
    /// `places` it touches that its hit group ([`hit_groups`]) has not hit yet; while a window is
    /// open, a target whose body overlaps the attacker's at either place is touched whatever the
    /// facing. The first hit of a swing keeps the attack interval; the others of the same swing do
    /// not.
    ///
    /// Observed (retail melee hits of 1,195 ledgers, 2026-11-17): sword light hits landed a
    /// median 1.14 m from the mob, after the lunge moved the body 1.5 to 2.9 m in from up to
    /// 4.6 m; 38 of 539 sword light hits within 1 m had the mob more than 90° off the server's
    /// facing. The server's body here does not play the attack's root motion: a swing on it
    /// alone missed mobs 2.2 to 3.7 m straight ahead (live 2026-11-17).
    fn sweep(
        &mut self,
        swing: &mut PlayerSwing,
        homing: Option<&Homing>,
        shapes: &[MeleeShape],
        position: Position,
        places: &[(u64, Position, Capsule)],
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let to_ms = now_ms.saturating_sub(swing.started_ms);
        let from_ms = swing
            .swept_ms
            .map_or(0, |swept| swept.saturating_sub(swing.started_ms));
        swing.swept_ms = Some(now_ms);
        let Some((facing, target)) = Self::melee_facing(homing, position, swing.aim, places) else {
            tracing::debug!(
                attacker = ?swing.attacker,
                action = swing.attack.action,
                lock = ?swing.aim.lock_target,
                "player swing without a facing: no homing target and no view yaw"
            );
            return Vec::new();
        };
        let lunged = swing
            .start
            .zip(swing.attack.motion.as_ref())
            .map(|(start, motion)| lunge_place(motion, start, facing, to_ms, target));
        let bodies: Vec<Position> = std::iter::once(position).chain(lunged).collect();
        // Each mob touched once per hit group, with the damage row of the group's first shape that
        // touched it: a clip's own row, else the attack's.
        let groups = hit_groups(shapes);
        let mut touched: Vec<(usize, u64, &str)> = Vec::new();
        for (shape, &group) in shapes.iter().zip(&groups) {
            let [open_ms, close_ms] = shape.window_ms;
            if to_ms < open_ms || from_ms > close_ms {
                continue;
            }
            let (Some(from), Some(to)) = (
                shape.pose_at(from_ms.max(open_ms)),
                shape.pose_at(to_ms.min(close_ms)),
            ) else {
                continue;
            };
            let row = shape
                .damage_row
                .as_deref()
                .unwrap_or(&swing.attack.damage_row);
            for own in &bodies {
                let frame = body_frame(*own, facing);
                let swept = SweptShape {
                    shape: shape.shape,
                    from: frame.then_local(&from),
                    to: frame.then_local(&to),
                };
                for (mob, at, body) in places {
                    if !swing.hits.contains(&(group, *mob))
                        && !touched.iter().any(|(g, hit, _)| *g == group && hit == mob)
                        && (bodies_overlap(*own, PLAYER_CAPSULE, *at, *body)
                            || swept.touches(*at, *body))
                    {
                        touched.push((group, *mob, row));
                    }
                }
            }
        }
        tracing::debug!(
            attacker = ?swing.attacker,
            x = position.x,
            y = position.y,
            z = position.z,
            lunged = ?lunged.map(|at| (at.x, at.y)),
            facing,
            kind = ?swing.kind,
            action = swing.attack.action,
            ?touched,
            targets = places.len(),
            "player swing"
        );
        let touched: Vec<(usize, u64, String)> = touched
            .into_iter()
            .map(|(group, mob, row)| (group, mob, row.to_owned()))
            .collect();
        touched
            .into_iter()
            .map(|(group, target, damage_id)| {
                // The first hit of an attack key's attack keeps the attack interval; an
                // ability's hit passed the ability engine's tests when its action started.
                let paced = swing.hits.is_empty() && swing.kind.is_some();
                swing.hits.push((group, target));
                self.hit_paced(
                    &swing.attacker,
                    target,
                    &damage_id,
                    None,
                    Pace::of(paced),
                    now_ms,
                )
            })
            .collect()
    }

    /// Fires `shot` of `swing` from `position` along its aim ([`SimWorld::shot_aim`]) at
    /// `now_ms`.
    fn fire(
        &mut self,
        swing: &PlayerSwing,
        shot: Shot,
        position: Position,
        places: &[(u64, Position, Capsule)],
        now_ms: u64,
    ) -> Landing {
        let Some((position, line)) = self.shot_aim(&shot, (position, swing.aim), places) else {
            return Landing::Done(vec![Err(AttackRefusal::NoAim)]);
        };
        Landing::Done(self.cast(
            &swing.attacker,
            (shot, ShotHit::plain(swing.attack.damage_row.as_str())),
            (position, line),
            places,
            now_ms,
        ))
    }

    /// What an attack sees of the mob `target`: here, or a ghost of its owner.
    fn target_view(&mut self, target: u64) -> Option<TargetView> {
        if let Some(mob) = self.mobs.get(target) {
            let view = TargetView {
                position: mob.position,
                dead: mob.health.is_dead(),
                returning: mob.returning(self.mobs.ai()),
                level: 0,
                vitals: None,
                owner: None,
            };
            return Some(TargetView {
                level: self.mobs.level(target).unwrap_or_default(),
                vitals: self.mobs.vitals_of(target),
                ..view
            });
        }
        let (owner, ghost) = self.ghost(target)?;
        let state = ghost.mob?;
        Some(TargetView {
            position: ghost.position,
            dead: state.health == 0,
            returning: state.returning,
            level: state.level,
            vitals: Some(state.vitals_id),
            owner: Some(owner.clone()),
        })
    }

    /// A hit of `amount` with `threat` from `attacker` for `owner`, the sim of `target`; a mob's
    /// hit on a player carries the stamina its block takes and whether it is a projectile's, a
    /// player's hit on a mob its stagger for the mob's grit.
    fn remote_hit(
        &self,
        owner: BusId,
        (target, attacker): (u64, u64),
        (amount, threat): (u32, u64),
        blow: RemoteBlow,
    ) -> RemoteHit {
        let (mob_blow, player_stagger, attacker_at) = match blow {
            RemoteBlow::Mob(blow) => (Some(blow), 0.0, None),
            RemoteBlow::Player { stagger, at } => (None, stagger, at),
        };
        RemoteHit {
            owner,
            hit: Hit {
                target,
                attacker,
                attacker_sim: self.me.id.clone(),
                amount,
                threat,
                block_stamina_milli: mob_blow.map(|blow| Hit::milli_of(blow.stamina)),
                ranged: mob_blow.is_some_and(|blow| blow.ranged),
                unblockable: mob_blow.is_some_and(|blow| !blow.blockable),
                power_level: mob_blow.map_or(0, |blow| blow.power_level),
                hit_stun: mob_blow.map_or(0, |blow| blow.hit_stun),
                stagger_milli: Hit::milli_of(mob_blow.map_or(player_stagger, |blow| blow.stagger)),
                breakout_milli: mob_blow.map_or(0, |blow| Hit::milli_of(blow.breakout)),
                attacker_at,
            },
        }
    }

    /// A player's hit `hit` from another sim lands on `hit.target` here at `now_ms`: the grit
    /// of a mob takes its stagger ([`Hit::stagger`]; the attacker's sim runs no block for a mob
    /// of another sim), then the hit applies ([`SimWorld::apply_hit`]).
    pub fn remote_player_hit(&mut self, hit: &Hit, now_ms: u64) -> Option<AttackOutcome> {
        // Undying (T354): the hit counts for the kill's credit.
        self.note_remote_attacker(hit.target, hit.attacker, &hit.attacker_sim);
        if let Some(at) = hit.attacker_at {
            self.note_remote_place(hit.target, hit.attacker, &hit.attacker_sim, at);
        }
        let stagger = hit.stagger();
        if stagger > 0.0 && self.mobs.get(hit.target).is_some() {
            self.grit_hit(hit.target, hit.attacker, stagger, now_ms);
        }
        self.apply_hit(hit.target, hit.attacker, hit.amount, hit.threat, now_ms)
    }

    /// Applies a hit of `amount` with `threat` from `attacker` on `target`, a mob or a player of
    /// this sim. Returns `None` when the target is not here, is dead, (a mob) is returning, or
    /// (a player) is frozen for a handoff, whose offer already carries its health.
    pub fn apply_hit(
        &mut self,
        target: u64,
        attacker: u64,
        amount: u32,
        threat: u64,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        self.apply_hit_with(target, attacker, amount, threat, now_ms, None)
    }

    /// Applies the hit of a siege area of `style` ([`MobHitStyle::of_area`]; `None`: a row the
    /// tables lack) and of `health` (the slice's base damage times the row's coefficient) from
    /// `source` on `target`. A player of this sim takes it less its worn armor's share against
    /// the hit's category, and its 3601 carries the hit's type and the share kept (Observed:
    /// `invasion-71657c7d8159622a` 862.680 s, item `9:1125.1355:0.707632` = 1,200 x 1.325 x
    /// 0.707632); a mob takes it whole (Inferred: no capture shows a siege area on a mob).
    pub(super) fn area_hit(
        &mut self,
        target: u64,
        source: u64,
        health: f64,
        style: Option<&MobHitStyle>,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        let kept = if self.player_by_number(target).is_some() {
            let category = style.map_or(DamageCategory::Physical, |style| style.category);
            1.0 - self.worn_armor_share(target, source, category)
        } else {
            1.0
        };
        // A hit of a few thousand points.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a hit of thousands"
        )]
        let amount = (health * kept).round().max(0.0) as u32;
        self.apply_hit_with(target, source, amount, 0, now_ms, style)
    }

    /// Mob `mob`, killed by player `killer`, counts for the kill tasks of the quests of each
    /// player the kill credits ([`SimWorld::kill_credit_takers`]; `TaskKillContribution`; the
    /// tutorial counts its kills in its encounter).
    fn quest_kill(&mut self, mob: u64, killer: u64, now_ms: u64) {
        let Some(facts) = self.killed_mob(mob) else {
            return;
        };
        let takers = self.kill_credit_takers(mob, killer);
        self.quest_kill_of(&facts, &takers, now_ms);
    }

    /// The kill of `facts` counts for the kill tasks of the quests of `takers` (Undying, T354:
    /// also for a kill on another sim).
    pub(super) fn quest_kill_of(
        &mut self,
        facts: &super::kill_rewards::KilledMob,
        takers: &[u64],
        now_ms: u64,
    ) {
        let content = Arc::clone(&self.content);
        let Some((vitals_id, categories)) = content.kill_types.of(facts.vitals) else {
            return;
        };
        let spawn_categories = content.kill_types.spawn_categories(facts.category);
        for &taker in takers {
            self.quest_event(
                taker,
                Event::Killed {
                    vitals_id,
                    categories,
                    spawn_categories: &spawn_categories,
                },
                now_ms,
            );
        }
    }

    /// [`SimWorld::apply_hit`] of a mob hit of `style`: a player's 3601 carries its damage type
    /// and its affix's part as a second item (else [`DEFAULT_HIT_TAG`]).
    fn apply_hit_with(
        &mut self,
        target: u64,
        attacker: u64,
        amount: u32,
        threat: u64,
        now_ms: u64,
        style: Option<&MobHitStyle>,
    ) -> Option<AttackOutcome> {
        if spawn_index(target).is_some() {
            let [x, y, z] = self.attacker_position(attacker);
            if !self
                .mobs
                .hurt(target, attacker, Position { x, y, z }, threat, now_ms)
            {
                return None;
            }
            // Undying (T473): a GM's `!power`.
            let amount = self.powered_hit(attacker, amount);
            // A scripted boss's rules, then the mob's health floor ([`super::health_floors`]).
            let amount = self.boss_hit_amount(target, attacker, amount, now_ms);
            let amount = self.floored_hit(target, attacker, amount);
            let damage = self.mobs.get_mut(target)?.health.take(amount);
            self.note_mob_damage(target, attacker, amount);
            self.outpost_rush_hit(target, attacker, amount);
            tracing::debug!(
                mob = target,
                attacker,
                amount,
                left = self.mobs.health(target),
                "mob hurt"
            );
            let outcome = match damage {
                Damage::Killed => {
                    self.mobs.died(target, now_ms);
                    AttackOutcome::Killed { target }
                }
                Damage::Hurt | Damage::AlreadyDead => AttackOutcome::Hit { target, amount },
            };
            if damage != Damage::AlreadyDead {
                self.wear_weapon(attacker);
            }
            if matches!(outcome, AttackOutcome::Killed { .. }) {
                self.drop_loot(target, attacker, now_ms);
                self.quest_kill(target, attacker, now_ms);
                self.note_kill(target, attacker);
                self.reward_kill(target, attacker);
            }
            return Some(outcome);
        }
        let entity = self.player_by_number(target)?;
        let player = self.world.get::<Player>(entity)?;
        if player.frozen || self.is_god(entity) {
            return None;
        }
        let connection = player.connection.clone();
        let attacker_at = self.attacker_position(attacker);
        let category = style.map_or(DamageCategory::Physical, |style| style.category);
        let kept = 1.0 - self.worn_armor_share(target, attacker, category);
        // A share of a hit: f32 holds it.
        let scale = self.mobs.hit_scale(attacker, kept as f32);
        // The player's status effects take their share of the hit (`Abs*`).
        let tag = style.map_or(DEFAULT_HIT_TAG, |style| style.tag);
        let amount = self.player_absorbs(entity, tag, amount);
        self.player_hit_taken(entity);
        let goes_down = self.goes_down(entity, attacker);
        let door = &self.content.deaths_door;
        let delay_ms = door.delay_ms;
        let mut vitals = self.world.get_mut::<Vitals>(entity)?;
        let max_health = amount_of(vitals.health.max());
        let finishes = vitals.downed();
        let damage = match vitals.deaths_door_since_ms {
            // A downed player takes no hit in the door's delay; after it a hit kills it.
            Some(since) if now_ms < since.saturating_add(delay_ms) => return None,
            Some(since) => {
                vitals.close_deaths_door(now_ms.saturating_sub(since), now_ms);
                Damage::Killed
            }
            None => vitals.health.take(amount),
        };
        if damage == Damage::AlreadyDead {
            return None;
        }
        let downs = damage == Damage::Killed && !finishes && goes_down;
        if downs {
            vitals.deaths_door_since_ms = Some(now_ms);
            tracing::debug!(player = target, attacker, "player at death's door");
        } else if damage == Damage::Killed {
            vitals.dead_since_ms = Some(now_ms);
        }
        // A hit is combat: it ends the road boost on the frame of the hit
        // (`Traversal_Road_Sprint_Speed_Boost_CombatRemoval` `IfDamaged`). Death's door ends the
        // effects with `RemoveOnDeathsDoor` (1,573 rows: burns, slows, stuns).
        let rules = &self.content.status_effects;
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            player.tracked.enter_combat();
            player.combat.hit_taken(now_ms);
            if downs {
                player.status_effects.deaths_door(rules);
            }
        }
        // A hit ends a summon and takes mount stamina; a death ends the ride ([`super::mount`]).
        self.mount_hit(
            entity,
            amount_of(amount),
            max_health,
            damage == Damage::Killed,
            now_ms,
        );
        self.outpost_rush_hit(target, attacker, amount);
        let total = amount_of(amount);
        let affix = style.and_then(|style| style.affix);
        // A share of a hit: f32 holds it.
        let affix_share = affix.map_or(0.0, |affix| affix.share as f32);
        let melee = MeleeDamage {
            attacker,
            amount: total * (1.0 - affix_share),
            max_health,
            attacker_at,
            tag: style.map_or(DEFAULT_HIT_TAG, |style| style.tag),
            scale,
            fire: affix.map(|affix| (affix.damage_type, total * affix_share)),
        };
        let mut taken = OnDamageMsg::melee(target, &melee);
        if style.is_some_and(|style| style.ranged) {
            taken = taken.ranged();
        }
        if style.is_some_and(|style| style.through_block) {
            taken = taken.through_block();
        }
        self.send_reliable(connection.clone(), &ServerMessage::OnDamage(taken));
        if damage == Damage::Hurt || downs {
            return Some(AttackOutcome::Hit { target, amount });
        }
        self.player_died(entity, target, attacker, connection);
        Some(AttackOutcome::Killed { target })
    }

    /// Whether player `entity` killed by `attacker` goes down to death's door first: the sim's
    /// game mode allows it and the attacker is not too many levels above
    /// ([`nw_content::deaths_door::DeathsDoorRules::takes`]).
    fn goes_down(&mut self, entity: Entity, attacker: u64) -> bool {
        let attacker_player = self.player_by_number(attacker);
        let progression = &self.content.progression;
        let level_of_player = |entity: Entity| {
            self.world
                .get::<Player>(entity)
                .map(|player| progression.level_of(player.experience))
        };
        let attacker_level = self
            .mobs
            .level(attacker)
            .or_else(|| attacker_player.and_then(level_of_player));
        let gap = attacker_level
            .zip(level_of_player(entity))
            .map(|(attacker, own)| i64::from(attacker) - i64::from(own));
        let mode = self.instance_run.as_ref().map(|run| run.game_mode());
        // The loser of a duel goes down; it does not die (Observed: retail `duel_capture`).
        let duel = self
            .world
            .get::<Player>(entity)
            .is_some_and(|player| self.duels.fighting(player.number, attacker));
        duel || self.content.deaths_door.takes(mode, gap)
    }

    /// Player `entity` (`target`) died to `attacker`: its mobs forget it, its quests count the
    /// death, its worn items wear, its weapon goes away, its departure is saved and its client
    /// gets its death recap.
    pub(super) fn player_died(
        &mut self,
        entity: Entity,
        target: u64,
        attacker: u64,
        connection: ConnectionRef,
    ) {
        self.mobs.forget(target);
        self.meta_event(entity, super::meta_achievements::MetaEvent::Died);
        let now_ms = self.last_now_ms;
        self.quest_event(target, crate::objectives::Event::Died, now_ms);
        // A death wears the worn items (durability loss, [`super::repair`]); a player killer
        // makes it a PvP death.
        let by_player =
            spawn_index(attacker).is_none() && self.player_by_number(attacker).is_some();
        self.wear_at_death(entity, by_player);
        // A player's kill of a player counts for the killer's quests as game event
        // `PlayerKill` (Inferred: the only use of that id in the game data is the event of
        // `C10A_Q6_KillPlayers`, "Kill Players in the Citadel", no row of `GameEventData` has
        // it, and no retail capture of that quest exists).
        if by_player {
            self.quest_event(
                attacker,
                crate::objectives::Event::GameEvent(PLAYER_KILL_EVENT),
                now_ms,
            );
        }
        // A death puts the drawn weapon away (retail: 161 put-aways at the 4299).
        let time_ns = unix_ns(self.server_ms);
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(gear) = player.gear.as_mut()
        {
            gear.put_away(time_ns, None);
        }
        if let Some(departure) = self.departure(entity) {
            self.deaths.push(departure);
        }
        self.send_reliable(
            connection,
            &ServerMessage::DeathRecap(DeathRecapMsg::of(target)),
        );
        // Undying (T477): in a war the death screen counts down to the respawn wave.
        self.send_war_wave_wait(entity, now_ms);
        self.arena_death(target, attacker);
    }

    /// Where `attacker` stands: a mob or a player, here or as a ghost; the origin when it is
    /// none of them (retail always names the creature's position in a hit on a player).
    pub(super) fn attacker_position(&mut self, attacker: u64) -> [f32; 3] {
        self.attacker_at(attacker)
            .map_or([0.0; 3], |at| [at.x, at.y, at.z])
    }

    /// Where `attacker` (a mob, a player of this sim or a ghost) is; `None` when it is not
    /// known here.
    fn attacker_at(&mut self, attacker: u64) -> Option<Position> {
        match self.mobs.get(attacker) {
            Some(mob) => Some(mob.position),
            None => self
                .player_by_number(attacker)
                .and_then(|entity| self.world.get::<Body>(entity))
                .map(|body| body.motion.position())
                .or_else(|| self.ghost(attacker).map(|(_, ghost)| ghost.position)),
        }
    }

    /// A player's unblocked hit of stagger `stagger` from `attacker` lands on mob `target` of
    /// this sim at `now_ms`: the mob's grit takes it ([`Mobs::grit_hit`]), and its stagger
    /// faces the side the attacker stands on.
    pub(super) fn grit_hit(&mut self, target: u64, attacker: u64, stagger: f32, now_ms: u64) {
        let from = self.attacker_at(attacker);
        self.mobs.grit_hit(target, stagger, from, now_ms);
    }

    /// The player with entity number `number`.
    pub(super) fn player_by_number(&mut self, number: u64) -> Option<Entity> {
        let mut query = self.world.query::<(Entity, &Player)>();
        query
            .iter(&self.world)
            .find(|(_, player)| player.number == number)
            .map(|(entity, _)| entity)
    }

    /// Starts the swings `started` at `now_ms`, server time `server_ms` (their animation) and
    /// gives the swings that hit now: each lands its mob's hit delay after its start (retail: the
    /// hit came a fixed time after the attack started, per creature; creature-animation note,
    /// section 5.1).
    pub(super) fn swings_landing(
        &mut self,
        started: Vec<MobAttackIntent>,
        now_ms: u64,
        server_ms: u64,
    ) -> Vec<(MobAttackIntent, Option<MoveHit>)> {
        for swing in started {
            let pending = |lands_after_ms: u64, hit| PendingMobSwing {
                lands_ms: now_ms.saturating_add(lands_after_ms),
                started_ms: server_ms,
                swing: swing.clone(),
                hit,
            };
            match (swing.mob_move, &swing.strike) {
                (Some(mob_move), _) => {
                    self.mob_timelines
                        .play(swing.mob, mob_move.fragment, mob_move.length_ms);
                    for hit in mob_move.hits {
                        self.swings.push(pending(hit.at_ms, Some(*hit)));
                    }
                }
                // A damage window hits when it comes; its tree plays the attack.
                (None, Some(_)) => self.swings.push(pending(0, None)),
                (None, None) => {
                    self.mob_timelines.attacked(swing.mob);
                    self.swings
                        .push(pending(self.mobs.hit_delay_ms(swing.mob), None));
                }
            }
        }
        let (landing, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.swings)
            .into_iter()
            .partition(|pending| now_ms >= pending.lands_ms);
        self.swings = later;
        landing
            .into_iter()
            // A mob that died or reeled from a player's hit before its swing landed does not hit.
            .filter(|pending| {
                self.mobs
                    .health(pending.swing.mob)
                    .is_some_and(|health| health > 0)
                    && !self
                        .mob_timelines
                        .reeled_since(pending.swing.mob, pending.started_ms)
            })
            .map(|pending| (pending.swing, pending.hit))
            .collect()
    }

    /// Whether the swing `intent` of a mob at `at` reaches its target's body at `body`. A mob
    /// with a reach (its damage window's, or its pace's) lunges first (a damage window's reach
    /// has no lunge: its `Homing` clips moved the body in, `crate::mob_homing`), when the target is within
    /// its lunge turn of where it aimed: toward the body, up to its longest lunge, to where it
    /// stops or the bodies touch; then its wedge must touch the body (collision note: every
    /// retail mob hit landed 0.79 to 1.65 m from the player). A paced mob without one hits
    /// within its gait's swing start plus [`crate::mobs::SWING_HIT_MARGIN_M`].
    fn mob_swing_reaches(
        &mut self,
        intent: &MobAttackIntent,
        at: Position,
        body: Position,
    ) -> bool {
        let capsule = self.mobs.capsule(intent.mob);
        // Undying (T390): a shape on the root reaches its radius around its place there, on
        // the mob as it faces (`mob_ai::root_place`).
        if let Some(strike) = intent.strike.as_ref()
            && let Some([right, ahead]) = strike.root_at
        {
            let facing = self
                .mobs
                .facing(intent.mob)
                .unwrap_or_else(|| yaw_toward(at, intent.target_at));
            // Forward is `(-sin, cos)`, right `(cos, sin)` (`nw_sim_core::yaw_toward`).
            let (sin, cos) = facing.sin_cos();
            // Undying (T390): a box touches the bodies that reach into it (`mob_ai::root_box`).
            if let Some([half_right, half_ahead]) = strike.root_box {
                let (dx, dy) = (body.x - at.x, body.y - at.y);
                let body_right = dx * cos + dy * sin;
                let body_ahead = dy * cos - dx * sin;
                return (body_right - right).abs() <= half_right + PLAYER_CAPSULE.radius_m
                    && (body_ahead - ahead).abs() <= half_ahead + PLAYER_CAPSULE.radius_m
                    && super::hit_shape::heights_overlap(at, capsule, body, PLAYER_CAPSULE);
            }
            let place = Position {
                x: at.x + right * cos - ahead * sin,
                y: at.y + right * sin + ahead * cos,
                z: at.z,
            };
            return Wedge {
                from: place,
                own: capsule,
                facing,
                reach_m: strike.reach.reach_m,
                half_arc_rad: std::f32::consts::PI,
            }
            .touches(body, PLAYER_CAPSULE);
        }
        // A damage window's shape reaches from the front of the body (`mob_ai::window_reach`);
        // the wedge's reach starts at the body's middle.
        let reach = intent
            .strike
            .as_ref()
            .map(|strike| MobReach {
                reach_m: strike.reach.reach_m + capsule.radius_m,
                ..strike.reach
            })
            .or_else(|| self.mobs.reach(intent.mob));
        let Some(reach) = reach else {
            return self
                .mobs
                .hit_reach_m(intent.mob)
                .is_some_and(|reach_m| body.horizontal_distance(at) <= reach_m);
        };
        let aim = yaw_toward(at, intent.target_at);
        let toward = yaw_toward(at, body);
        let (from, facing) = if turn(aim, toward).abs() <= reach.lunge_turn_rad {
            let stop_m = capsule.radius_m + PLAYER_CAPSULE.radius_m + LUNGE_GAP_M;
            let lunge_m = (body.horizontal_distance(at) - stop_m).clamp(0.0, reach.lunge_max_m);
            let from = self
                .mobs
                .lunge_over(intent.mob, body, lunge_m, &*self.mob_ground)
                .unwrap_or(at);
            (from, toward)
        } else {
            (at, aim)
        };
        Wedge {
            from,
            own: capsule,
            facing,
            reach_m: reach.reach_m,
            half_arc_rad: MOB_SWING_HALF_ARC_RAD,
        }
        .touches(body, PLAYER_CAPSULE)
    }

    /// What the held effects of player `entity` keep it from doing (`Stunned`, `NoDodge`,
    /// `Silenced`), and its hit reaction: until the reaction's free point it can neither
    /// attack, block, dodge nor use an ability (`player.grid`, `From="Reaction"`: the attacks,
    /// the dodge, the block and the uses start at `CanTransition`).
    pub(super) fn player_control(&self, entity: Entity) -> Control {
        let effects = self.effect_control(entity);
        let reacting = self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.reaction.is_some());
        effects.with(Control {
            stunned: reacting,
            ..Control::default()
        })
    }

    /// What the held effects of player `entity` alone keep it from doing.
    fn effect_control(&self, entity: Entity) -> Control {
        self.world
            .get::<Player>(entity)
            .map_or_else(Control::default, |player| {
                player.status_effects.control(&self.content.status_effects)
            })
    }

    /// The crit chance and multiplier of player `entity`'s hits with `weapon`: the weapon's, plus
    /// its held effects' `CritChanceModifier` and `CritDamageModifier`.
    fn player_crit(&self, entity: Entity, weapon: &WeaponRow) -> (f64, f64) {
        let (chance, damage) = self
            .world
            .get::<Player>(entity)
            .map_or((0.0, 0.0), |player| {
                player
                    .status_effects
                    .crit_mods(&self.content.status_effects)
            });
        (
            (weapon.crit_chance + chance).clamp(0.0, 1.0),
            weapon.crit_multiplier + damage,
        )
    }

    /// `W` of a hit of player `entity` with `weapon`: the multiple of the weapon's damage from
    /// the player's level and from each attribute the weapon scales with
    /// ([`nw_content::attribute_damage::AttributeDamage::scaling`]). An attribute counts with
    /// the points its held effects add (food). Unknown: attribute points of worn gear are not
    /// counted (the sim does not read them).
    fn damage_scaling(&self, entity: Entity, weapon: &WeaponRow) -> f64 {
        self.level_and_attributes(entity)
            .map_or(PLAIN_DAMAGE_FACTOR, |(level, values)| {
                self.content
                    .attribute_damage
                    .scaling(level, values, weapon.scaling)
            })
    }

    /// The level (from 1, as the damage and heal rules count it) and the attribute values (by
    /// attribute id, with the points its held effects add: food) of player `entity`.
    pub(super) fn level_and_attributes(
        &self,
        entity: Entity,
    ) -> Option<(u32, [u32; ATTRIBUTE_COUNT])> {
        let content = &self.content;
        let player = self.world.get::<Player>(entity)?;
        // The progression counts levels from 0; the damage rule from 1.
        let level = content.progression.level_of(player.experience) + 1;
        let mut values = [0; ATTRIBUTE_COUNT];
        for (index, value) in values.iter_mut().enumerate() {
            let id = u32::try_from(index).unwrap_or(u32::MAX);
            *value = player
                .attributes
                .value(&content.progression.points, id)
                .saturating_add(
                    player
                        .status_effects
                        .attribute_bonus(&content.status_effects, index),
                );
        }
        Some((level, values))
    }

    /// The share the equip load of player `entity` adds to the damage of its hits
    /// (`EquipLoadDamageMult*`: light 0.15, medium 0, heavy -0.15 in build 25810808).
    fn equip_load_damage(&self, entity: Entity) -> f64 {
        self.world
            .get::<Player>(entity)
            .and_then(|player| player.status_effects.equip_load())
            .map_or(0.0, |load| self.content.equip_load_damage(load))
    }

    /// The multiple of player `entity`'s armor against a hit of `category` from its held effects
    /// (`PhysicalArmor`, `ElementalArmor`).
    fn player_armor_scale(&self, entity: Entity, category: DamageCategory) -> f64 {
        self.world.get::<Player>(entity).map_or(1.0, |player| {
            player.status_effects.armor_scale(
                &self.content.status_effects,
                category != DamageCategory::Elemental,
            )
        })
    }

    /// The share of a hit of `category` by `attacker` that the worn armor of player `number`
    /// takes off ([`armor_share`] of [`SimWorld::player_armor`] against
    /// [`SimWorld::attacker_gear_score`]).
    pub(super) fn worn_armor_share(
        &mut self,
        number: u64,
        attacker: u64,
        category: DamageCategory,
    ) -> f64 {
        armor_share(
            self.player_armor(number, category),
            self.attacker_gear_score(attacker),
        )
    }

    /// The gear score of `attacker` that a defender's armor mitigates: a mob's level row's
    /// `GearScore` (`VitalsLevelData`), a player's weapon in the hand; else (a player of another
    /// sim, a player with no weapon) the weakest weapon gear score, `Min Possible Weapon Gear
    /// Score` (Inferred).
    fn attacker_gear_score(&mut self, attacker: u64) -> u32 {
        let mob = self
            .mobs
            .level(attacker)
            .and_then(|level| self.combat.data.level(level))
            .map(|row| row.gear_score);
        let player = self.player_by_number(attacker).and_then(|entity| {
            let (_, gear_score) = self
                .world
                .get::<Player>(entity)?
                .gear
                .as_ref()?
                .main_weapon()?;
            Some(gear_score)
        });
        mob.or(player)
            .unwrap_or(nw_sim_core::combat::MIN_WEAPON_GEAR_SCORE)
    }

    /// The armor rating of player `number` against a hit of `category`: over its worn armor
    /// items, each item's share of a set (`ArmorRatingScaleFactor`) times its set's physical or
    /// elemental scale factor times the rating of its gear score ([`armor_rating`];
    /// `ArmorItemDefinitions`). Inferred: the pieces add. Retail check: the four starter pieces
    /// of gear score 75 (the helmet comes later) against a level 1 sailor (gear score 50) keep
    /// 0.6091 of a hit; retail kept 0.6006 (live capture 2026-09-12, 3601 scale), 1.4 % apart.
    /// A player of another sim (a ghost) rates by the items that show on it, at their base gear
    /// score (Inferred: a ghost carries no gear score).
    ///
    /// Undying (T174): the sum is times `combat.player_armor_factor` (1.0 by default). Observed:
    /// the retail kept shares of the four starter pieces (0.6006) and of all five (0.5612,
    /// `HeavyHead_Balanced` 0.15) against gear score 50 both fit the rating times 1.0359 (ours:
    /// 0.6091 and 0.5698); an added rating does not (+4.8 and +5.5: Constitution's
    /// `ModifierValueSum` 5 is not it). The `ArmorItemDefinitions` `DEF*` cells are 0 and no
    /// equip load effect has `PhysicalArmor`; the cause is Unknown, so the factor is the owner's.
    fn player_armor(&mut self, number: u64, category: DamageCategory) -> f64 {
        let entity = self.player_by_number(number);
        let worn: Vec<(&str, u32)> =
            match entity.and_then(|entity| self.world.get::<Player>(entity)?.gear.as_ref()) {
                Some(gear) => {
                    let visible = gear.visible_items();
                    ARMOR_SLOTS
                        .iter()
                        .filter_map(|slot_id| {
                            let gear_score = visible
                                .iter()
                                .find(|item| item.slot == *slot_id)?
                                .item?
                                .gear_score;
                            Some((gear.worn_item(*slot_id)?, gear_score))
                        })
                        .collect()
                }
                None => self
                    .ghost(number)
                    .and_then(|(_, ghost)| ghost.player)
                    .map(|player| {
                        player
                            .items
                            .iter()
                            .flatten()
                            .filter(|item| ARMOR_SLOTS.contains(&u32::from(item.slot)))
                            .filter_map(|item| {
                                let kit = self.content.kits.item_at(item.item_index)?;
                                Some((kit.item_id.as_str(), kit.gear_score))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            };
        worn.into_iter()
            .filter_map(|(item, gear_score)| {
                let armor = self.combat.data.armor_of_item(item)?;
                let scale = if category == DamageCategory::Elemental {
                    armor.elemental_scale
                } else {
                    armor.physical_scale
                };
                Some(armor.rating_share * scale * armor_rating(gear_score))
            })
            .sum::<f64>()
            * self.combat.player_armor_factor
    }

    /// How the hit `intent` of a mob, of the move hit `move_hit` when it has one, lands on the
    /// player `defender`, from its damage rows: the row's damage type and affix, its multiple, and
    /// the stamina a block takes ([`AttackRow::block_stamina`], with the weapon's `BlockStability`
    /// of a defender of this sim, else of the config's weapon: a player of another sim blocks
    /// there). The row is the damage window's (its multiple is the row's coefficient,
    /// [`crate::mobs::ROW_CARRIES_ATTACK`]), or a paced mob's move row over its attack row (which
    /// the pace's attack factor fits), times its second phase's multiple. A mob without rows the
    /// tables have hits with [`DEFAULT_HIT_TAG`] and takes [`DEFAULT_BLOCK_STAMINA`].
    fn mob_hit_style(
        &self,
        intent: &MobAttackIntent,
        move_hit: Option<MoveHit>,
        defender: Option<Entity>,
    ) -> MobHitStyle {
        let data = &self.combat.data;
        let plain = MobHitStyle::PLAIN;
        // The mob's empower buffs raise what a block takes (`StaminaDamageModifier`).
        // A multiple near 1.
        let empower = self.mob_effects.get(&intent.mob).map_or(1.0, |effects| {
            effects.block_stamina_scale(&self.content.status_effects) as f32
        });
        let stability = defender
            .and_then(|defender| self.held_weapon(defender))
            .map_or(data.weapon().block_stability, |(weapon, _)| {
                weapon.block_stability
            });
        if let Some(strike) = &intent.strike {
            let Some(row) = data.mob_strike(&strike.table, &strike.row) else {
                tracing::warn!(mob = intent.mob, ?strike, "mob damage row missing");
                return plain;
            };
            let weapon = strike
                .weapon
                .as_deref()
                .and_then(|weapon| data.weapon_of_item(weapon));
            let incoming = self.incoming_hit(intent.mob, defender, row);
            let block_stamina = weapon
                // A few dozen stamina points.
                .map_or(DEFAULT_BLOCK_STAMINA, |weapon| {
                    row.block_stamina(weapon, stability) as f32
                });
            return MobHitStyle {
                tag: row.damage_type.unwrap_or(DEFAULT_HIT_TAG),
                affix: row.affix,
                damage_scale: row.coefficient,
                block_stamina: block_stamina * empower,
                row: Some(RowKey::of(&row.table, &row.damage_id)),
                ranged: false,
                blockable: row.blockable,
                category: row.category,
                power_level: incoming.power_level,
                hit_stun: incoming.hit_stun,
                // A stagger of a few hundred.
                stagger: weapon.map_or(0.0, |weapon| row.stagger(weapon) as f32),
                // A count of a few hits.
                breakout: row.stun_breakout as f32,
                through_block: false,
                impacts: row.impacts,
                crit: false,
            };
        }
        let mob = intent.mob;
        let Some(attack) = self.mobs.attack(mob) else {
            return plain;
        };
        let attack_row = data.table_attack(attack.table, attack.row);
        let row = match move_hit {
            Some(hit) => data.table_attack(attack.table, hit.row),
            None => attack_row,
        };
        let weapon = data.weapon_of_item(attack.weapon);
        let (Some(row), Some(attack_row), Some(weapon)) = (row, attack_row, weapon) else {
            tracing::warn!(mob, ?attack, "mob attack rows missing");
            return plain;
        };
        let phase_mult = self
            .mobs
            .phase_two(mob)
            .map_or(1.0, |phase| phase.damage_mult);
        let incoming = self.incoming_hit(mob, defender, row);
        MobHitStyle {
            tag: row.damage_type.unwrap_or(DEFAULT_HIT_TAG),
            affix: row.affix,
            damage_scale: row.coefficient / attack_row.coefficient * phase_mult,
            // A few dozen stamina points.
            block_stamina: row.block_stamina(weapon, stability) as f32 * empower,
            row: Some(RowKey::of(&row.table, &row.damage_id)),
            ranged: false,
            blockable: row.blockable,
            category: row.category,
            power_level: incoming.power_level,
            hit_stun: incoming.hit_stun,
            // A stagger of a few hundred.
            stagger: row.stagger(weapon) as f32,
            // A count of a few hits.
            breakout: row.stun_breakout as f32,
            through_block: false,
            impacts: row.impacts,
            crit: false,
        }
    }

    /// How mob `mob`'s hit of `row` shakes player `defender` (`None`: a player ghost, whose
    /// level this sim does not have: the row's own): the row's `PowerLevel` and `HitStun`,
    /// shifted by the levels the mob stands above the player
    /// ([`nw_content::combat::CombatData::incoming_hit`]).
    fn incoming_hit(&self, mob: u64, defender: Option<Entity>, row: &AttackRow) -> IncomingHit {
        let progression = &self.content.progression;
        let disparity = defender
            .and_then(|defender| self.world.get::<Player>(defender))
            .map(|player| progression.level_of(player.experience))
            .zip(self.mobs.level(mob))
            .map_or(0, |(own, mob)| i64::from(mob) - i64::from(own));
        self.combat.data.incoming_hit(row, disparity)
    }

    /// How the player `entity` (number `target`) takes the hit of `amount` of `attacker` (a mob,
    /// or a player's PvP hit) whose block takes the stamina of `blow`: the health it takes and
    /// how its block met the hit, or `None` when it takes none.
    ///
    /// - A player whose client has not spawned into the world yet takes no hit (spawn
    ///   protection: it would die at the loading screen otherwise).
    /// - A swing into a dodge roll misses: retail sends no hit message then.
    /// - A held block with stamina takes the hit's block stamina and no health; in the tutorial
    ///   retail sends 2218 `blocked` 1 with no 3601, in the open world only the stamina change
    ///   (newchar-retail 1353915: `cur` 100 to 86.8, no 2218, no 3601).
    /// - The blocked hit that takes the last stamina breaks the guard: it takes half its health
    ///   and the block ends until the key is let go (newchar-retail 422387: `cur` 24.265 to 0,
    ///   2218 `blocked` 1 and a 3601 of 17.025, the same attack unblocked 34.05; `isBlockActive`
    ///   0 at 422423 while the key stayed held).
    /// - In the tutorial every other hit comes with 2218 `blocked` 0; retail sent no 2218 in the
    ///   open world (0 of 34 hits in general-other-01, none in newchar-retail after 764894).
    /// - A projectile's hit (`blow`'s flag) is blocked only by a weapon with `CanBlockRanged`
    ///   ([`SimWorld::ranged_block_of`]): its block takes the block stamina times
    ///   `RangedBlockStaminaDamageScaling`, and `RangedBlockHealthDamageScaling` of the health
    ///   passes it (Inferred from the data: no retail ranged block was captured).
    /// - A block fires the player's `OnBlockedHitTaken` passives, a guard break its
    ///   `OnBlockBreak` ones ([`super::passives`]); the hit's row `row` is known for a mob of
    ///   this sim.
    /// - A held block that takes the whole hit plays its hit reaction here
    ///   ([`super::hit_reaction`]: the upper-body shake); a hit that passes plays it where it
    ///   lands ([`SimWorld::shake`]).
    fn defend(
        &mut self,
        entity: Entity,
        (target, attacker): (u64, u64),
        (amount, row): (u32, Option<RowKey>),
        blow: Blow,
        now_ms: u64,
    ) -> Option<(u32, Option<Guard>)> {
        let vitals = *self.world.get::<Vitals>(entity)?;
        if !vitals.spawned {
            return None;
        }
        if vitals
            .invulnerable_ms
            .is_some_and(|(from, until)| from <= now_ms && now_ms < until)
        {
            tracing::debug!(attacker, target, "hit on a player missed: dodge");
            self.run_passives(
                (entity, attacker),
                &[Trigger::HitTakenWhileInvulnerable],
                (row, 0),
                now_ms,
            );
            return None;
        }
        let tutorial = self.is_tutorial();
        let ranged_block = blow.ranged.then(|| self.ranged_block_of(entity));
        let (can_block, block_stamina, passes) = match ranged_block {
            None => (blow.blockable, blow.stamina, 0.0),
            Some(None) => (false, blow.stamina, 1.0),
            Some(Some(block)) => (
                blow.blockable,
                // A few dozen stamina points.
                blow.stamina * block.stamina_scale as f32,
                block.health_scale,
            ),
        };
        let mut player = self.world.get_mut::<Player>(entity)?;
        let block_up = !player
            .attack_playing
            .as_ref()
            .is_some_and(|playing| playing.block_disabled(now_ms));
        let guard = (can_block && vitals.blocking() && block_up && player.stamina.current() > 0.0)
            .then(|| player.stamina.blocked_hit(block_stamina));
        let stamina = player.stamina.current();
        let connection = player.connection.clone();
        // Undying (skillc): Riposte's counter waits for this (`IfDamagedByPowerLevel`).
        if !blow.impacts.no_reaction {
            player.abilities.damaged(now_ms);
        }
        // Undying (T390): a dead player, or one down at death's door within the door's delay,
        // takes no hit ([`SimWorld::apply_hit_with`] refuses it), so it is not logged as one: the
        // log's hits are the ones that can land.
        if let Some(why) = vitals.hit_refusal(self.content.deaths_door.delay_ms, now_ms) {
            tracing::debug!(attacker, target, amount, "hit on a player refused: {why}");
        } else {
            tracing::debug!(
                attacker,
                target,
                block_key = vitals.block_key,
                guard_broken = vitals.guard_broken,
                ?guard,
                stamina,
                amount,
                "hit on a player"
            );
        }
        if tutorial {
            self.send_reliable(
                connection,
                &ServerMessage::MeleeHit(MeleeHitMsg::on(target, guard.is_some())),
            );
        }
        let passed = match guard {
            // A hit of a few hundred points.
            Some(Guard::Held) => {
                Some((f64::from(amount) * passes).round() as u32).filter(|passed| *passed > 0)
            }
            Some(Guard::Broken) => {
                self.world.get_mut::<Vitals>(entity)?.guard_broken = true;
                Some(amount / BROKEN_GUARD_DAMAGE_DIVISOR)
            }
            None => Some(amount),
        };
        if guard.is_some() {
            self.outpost_rush_blocked(target, amount.saturating_sub(passed.unwrap_or(0)));
        }
        let trigger = match guard {
            Some(Guard::Held) => Some(Trigger::BlockedHitTaken),
            Some(Guard::Broken) => Some(Trigger::BlockBreak),
            None => None,
        };
        if let Some(trigger) = trigger {
            self.run_passives(
                (entity, attacker),
                &[trigger],
                (row, passed.unwrap_or(0)),
                now_ms,
            );
        }
        // The hit fills the player's heart rune: its row's `HitRuneCharge`, or
        // `HitBlockedRuneCharge` for a block that held.
        if let Some(row) = row {
            let charge = self.combat.data.rune_charge(row);
            let points = if matches!(guard, Some(Guard::Held)) {
                charge.hit_blocked
            } else {
                charge.hit
            };
            if let Some(mut player) = self.world.get_mut::<Player>(entity) {
                // A charge of some points.
                #[allow(clippy::cast_possible_truncation, reason = "charge points up to 100")]
                player.abilities.charge.gain(points as f32);
            }
        }
        if passed.is_none() {
            // A block that took the whole hit lands nothing, and still shakes the upper body
            // (Observed, newchar 2026-09-18: `22=20` after the blocked 2218 at 414.090 s).
            self.react_to_hit(entity, attacker, blow, guard, now_ms);
        }
        passed.map(|amount| (amount, guard))
    }

    /// The hit reaction of the hit of `attacker` (a mob or a player) that `outcome` landed on
    /// player `entity` with `blow` and `guard` ([`super::hit_reaction`]): a hit that left the
    /// player alive shakes it.
    fn shake(
        &mut self,
        entity: Entity,
        attacker: u64,
        (blow, guard): (Blow, Option<Guard>),
        outcome: Option<&AttackOutcome>,
        now_ms: u64,
    ) {
        if matches!(outcome, Some(AttackOutcome::Hit { .. })) {
            self.react_to_hit(entity, attacker, blow, guard, now_ms);
        }
    }

    /// A mob hit from another sim on player `target` of this one, with `blow` (its block stamina
    /// and whether it is a projectile's): it takes its block and dodge here, where the player's
    /// state is, then lands. Returns `None` when it takes no health
    /// (see [`SimWorld::defend`]) or the player is not here.
    pub fn remote_mob_hit(
        &mut self,
        target: u64,
        attacker: u64,
        amount: u32,
        blow: Blow,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        let entity = self.player_by_number(target)?;
        // Undying (T390): a hit of no damage (a row of coefficient 0) staggers nobody.
        let damages = amount > 0;
        let (amount, guard) =
            self.defend(entity, (target, attacker), (amount, None), blow, now_ms)?;
        let outcome = self.apply_hit(target, attacker, amount, 0, now_ms);
        if damages {
            self.shake(entity, attacker, (blow, guard), outcome.as_ref(), now_ms);
        }
        if outcome.is_some() {
            self.run_passives(
                (entity, attacker),
                &[Trigger::HitTaken],
                (None, amount),
                now_ms,
            );
        }
        outcome
    }

    /// Applies the mobs' hits on the players of this sim; a hit on a player ghost goes to its
    /// sim. A swing of a damage window that does not reach its target is judged again each tick
    /// while its window is open: the body still moves in by its `Homing` clips then. Judged
    /// once at the window's start, the beach first mate's `Attack_Close_2H_Axe_05` (window
    /// 0.650 to 1.067 s, homing move 0.600 to 0.833 s) missed a player 2.6 m away who stood
    /// still (live 2026-11-26 00:22). Retail: 5 hits of that attack landed 687 to 779 ms after
    /// its start, inside the window and after its start, from starts up to 3.07 m away.
    pub(super) fn mob_hits(
        &mut self,
        intents: Vec<(MobAttackIntent, Option<MoveHit>)>,
        now_ms: u64,
    ) -> Vec<AttackOutcome> {
        // A mob that died or reeled since its first miss does not hit any more.
        let waiting: Vec<_> = std::mem::take(&mut self.open_swings)
            .into_iter()
            .filter(|open| {
                self.mobs
                    .health(open.swing.mob)
                    .is_some_and(|health| health > 0)
                    && !self
                        .mob_timelines
                        .reeled_since(open.swing.mob, open.since_ms)
            })
            .map(|open| (open.swing, open.hit, Some(open.since_ms)))
            .collect();
        // Undying (T390): the shapes of one hit ([`crate::mob_ai::Strike::one_hit`]) land on
        // their target once: the first that reaches it lands, the others are dropped.
        let mut landed: Vec<(u64, u32, u64)> = Vec::new();
        let outcomes = intents
            .into_iter()
            .map(|(intent, move_hit)| (intent, move_hit, None))
            .chain(waiting)
            .filter_map(|(intent, move_hit, waits_since_ms)| {
                let one_hit = one_hit_of(&intent);
                if one_hit.is_some_and(|hit| landed.contains(&hit)) {
                    return None;
                }
                if EncounterObjects::is_object(intent.target) {
                    landed.extend(one_hit);
                    self.mob_hit_on_object(&intent, move_hit, now_ms);
                    return None;
                }
                let defender = self.player_by_number(intent.target);
                let (amount, style, at) = self.mob_intent_hit(&intent, move_hit, defender)?;
                if waits_since_ms.is_none() {
                    tracing::debug!(
                        mob = intent.mob,
                        target = intent.target,
                        x = at.x,
                        y = at.y,
                        z = at.z,
                        amount,
                        "mob attack"
                    );
                }
                if let Some(clip) = intent
                    .strike
                    .as_ref()
                    .and_then(|strike| strike.ranged.as_ref())
                {
                    self.fire_mob_shot(&intent, clip, amount, style, at, now_ms);
                    return None;
                }
                if let Some(entity) = defender {
                    // A swing at a player who moved away misses: retail sends no hit message.
                    let body = self.world.get::<Body>(entity)?.motion.position();
                    if !self.mob_swing_reaches(&intent, at, body) {
                        let open = intent
                            .strike
                            .as_ref()
                            .and_then(|strike| strike.open_until_ms)
                            .is_some_and(|until_ms| now_ms < until_ms);
                        if open {
                            self.open_swings.push(OpenMobSwing {
                                since_ms: waits_since_ms.unwrap_or(self.server_ms),
                                swing: intent,
                                hit: move_hit,
                            });
                            return None;
                        }
                        tracing::debug!(
                            mob = intent.mob,
                            attack = intent.strike.as_ref().map(|strike| strike.row.as_str()),
                            reason = "out of reach",
                            distance = at.horizontal_distance(body),
                            dz = body.z - at.z,
                            "mob attack not started"
                        );
                        return None;
                    }
                }
                landed.extend(one_hit);
                self.land_mob_hit(intent.target, intent.mob, amount, style, now_ms)
            })
            .collect();
        self.open_swings
            .retain(|open| !one_hit_of(&open.swing).is_some_and(|hit| landed.contains(&hit)));
        outcomes
    }

    /// The amount and style of the hit of `intent` on its target `defender` (`None`: a player
    /// ghost), and where the mob is: its attack's hit after the target's armor, scaled by its
    /// row and its effects.
    pub(super) fn mob_intent_hit(
        &mut self,
        intent: &MobAttackIntent,
        move_hit: Option<MoveHit>,
        defender: Option<Entity>,
    ) -> Option<(u32, MobHitStyle, Position)> {
        // The same hit for a player of this sim and one of another (a ghost).
        let style = self.mob_hit_style(intent, move_hit, defender);
        // The player's rend effects lower its armor; a ghost's take theirs at home.
        let armor_share = rent_share(
            self.worn_armor_share(intent.target, intent.mob, style.category),
            defender.map_or(1.0, |defender| {
                self.player_armor_scale(defender, style.category)
            }),
            style.category,
        );
        let (amount, at) = self.mob_hit_through(intent, &style, armor_share)?;
        Some((amount, style, at))
    }

    /// The amount of the hit of `intent` in `style` once `armor_share` of it is taken off, and
    /// where the mob is: its attack's hit, scaled by its row and its effects.
    fn mob_hit_through(
        &self,
        intent: &MobAttackIntent,
        style: &MobHitStyle,
        armor_share: f64,
    ) -> Option<(u32, Position)> {
        let mob = self.mobs.get(intent.mob)?;
        let at = mob.position;
        let hit = mob_hit(&mob.attack, armor_share);
        let scaled =
            f64::from(hit.amount) * style.damage_scale * self.mob_hit_scale(intent.mob, style.tag);
        // A hit of a few hundred points.
        Some((scaled.round() as u32, at))
    }

    /// The hit of `intent` on the defended start object it targets
    /// ([`super::encounter_roots::EncounterObjects::hurt`]), at `now_ms`: its row's hit after
    /// the armor of the object's vitals level against the mob's gear score, as a player's hit on
    /// a mob takes its level's armor (Inferred: the structure's own `PhysicalMitigation` and
    /// `ABS` cells are not read, as for a mob). Inferred: it lands when its window comes, with
    /// no reach check (the tree starts the structure attack within 2.25 m of the object, which
    /// does not move), and a ranged clip's shot lands at once.
    fn mob_hit_on_object(
        &mut self,
        intent: &MobAttackIntent,
        move_hit: Option<MoveHit>,
        now_ms: u64,
    ) {
        let Some(armor) = self
            .encounter_objects
            .defended_level(intent.target)
            .and_then(|level| self.combat.data.level(level))
            .copied()
        else {
            return;
        };
        let style = self.mob_hit_style(intent, move_hit, None);
        let gear_score = self.attacker_gear_score(intent.mob);
        let share = rent_share(
            armor_share(mob_armor(&armor, style.category), gear_score),
            1.0,
            style.category,
        );
        let Some((amount, _)) = self.mob_hit_through(intent, &style, share) else {
            return;
        };
        if self.encounter_objects.hurt(intent.target, amount, now_ms) {
            tracing::debug!(
                mob = intent.mob,
                object = intent.target,
                amount,
                health = self.encounter_objects.defended_health(intent.target),
                "mob hit a defended object"
            );
        }
    }

    /// Lands a mob's hit of `amount` in `style` on the player `target`: on a player of this sim
    /// it takes the block and dodge ([`SimWorld::defend`]) and its row's status effects; a hit
    /// on a player ghost goes to its sim.
    pub(super) fn land_mob_hit(
        &mut self,
        target: u64,
        mob: u64,
        amount: u32,
        style: MobHitStyle,
        now_ms: u64,
    ) -> Option<AttackOutcome> {
        if let Some(entity) = self.player_by_number(target) {
            // The player's passives that a hit taken fires lower it.
            let taken = self
                .passive_hit_mods(entity, mob, &[Trigger::HitTaken], style.row, now_ms)
                .taken_scale();
            // A hit of a few hundred points.
            let amount = (f64::from(amount) * taken).round() as u32;
            // Undying (T390): a hit of no damage staggers nobody (live 0014: the dryads'
            // `Dryad_Bomb`, row `Mushroom` of coefficient 0, stunned players for 600 ms).
            let damages = amount > 0;
            let (amount, guard) = self.defend(
                entity,
                (target, mob),
                (amount, style.row),
                style.blow(),
                now_ms,
            )?;
            let outcome =
                self.apply_hit_with(target, mob, amount, 0, now_ms, Some(&style.past(guard)));
            if damages {
                self.shake(entity, mob, (style.blow(), guard), outcome.as_ref(), now_ms);
            }
            if outcome.is_some() {
                self.mob_hit_effects(entity, mob, style.row, amount);
                self.run_passives(
                    (entity, mob),
                    &[Trigger::HitTaken],
                    (style.row, amount),
                    now_ms,
                );
            }
            return outcome;
        }
        let (owner, ghost) = self.ghost(target)?;
        let owner = owner.clone();
        ghost.mob.is_none().then(|| {
            AttackOutcome::Remote(self.remote_hit(
                owner,
                (target, mob),
                (amount, 0),
                RemoteBlow::Mob(style.blow()),
            ))
        })
    }
}

/// The hit group of each of `shapes`: shapes whose windows overlap are one group, and a target
/// takes one hit per group. Observed (2071 hits of the own player, 1,324 retail ledgers): the
/// dagger's C1 (`[133,300]`, `[367,567]`) landed 2 hits on 22 of 22 targets, its C2 2 on 17 of
/// 18, the rapier's C2 2 on 132 of 176; the sword's C3 (3 shapes, one window) 1 on 540 of 689.
pub(super) fn hit_groups(shapes: &[MeleeShape]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..shapes.len()).collect();
    order.sort_by_key(|&at| shapes[at].window_ms);
    let mut groups = vec![0; shapes.len()];
    let mut group = 0;
    let mut close_ms: Option<u64> = None;
    for at in order {
        let [open, close] = shapes[at].window_ms;
        match close_ms {
            Some(end) if open < end => close_ms = Some(end.max(close)),
            Some(_) => {
                group += 1;
                close_ms = Some(close);
            }
            None => close_ms = Some(close),
        }
        groups[at] = group;
    }
    groups
}

#[cfg(test)]
mod tests {
    /// Undying (T390): a hit on a player down at death's door within the door's delay lands
    /// nowhere (no 3601) and is logged as refused; after the delay it kills, and lands. Before,
    /// it was logged as "hit on a player" (life staff run 1203-115003: 6 "lost" 3601s, all on
    /// downed bots, and a 3601 joined 903 ms late to the wrong hit).
    #[test]
    fn a_hit_in_the_death_s_door_delay_is_logged_as_refused() {
        const DOWN_MS: u64 = 10_000;
        const DELAY_MS: u64 = 1_000;
        let mut vitals = super::Vitals::new(super::Health::at(0, 100), true);
        vitals.deaths_door_since_ms = Some(DOWN_MS);
        assert_eq!(
            vitals.hit_refusal(DELAY_MS, DOWN_MS + DELAY_MS / 2),
            Some("death's door delay")
        );
        assert_eq!(
            vitals.hit_refusal(DELAY_MS, DOWN_MS + DELAY_MS),
            None,
            "it kills"
        );
        vitals.deaths_door_since_ms = None;
        assert_eq!(vitals.hit_refusal(DELAY_MS, DOWN_MS), Some("dead"));
        let alive = super::Vitals::new(super::Health::full(100), true);
        assert_eq!(alive.hit_refusal(DELAY_MS, DOWN_MS), None);
    }

    use nw_sim_core::MobState;

    use super::*;
    use crate::combat::RespawnRefusal;
    use crate::combat::test_support::TEST_PLAYER_HEALTH;
    use crate::combat::tests::test_combat;
    use crate::config::tests::committed;
    use crate::mobs::{VitalsSpawn, mob_entity};
    use crate::world::gear::{self, Gear};
    use crate::world::tests::{
        BORDER_X, CELL_M, MANY, MAX_PLAYERS, NOW, SERVER_TIME, admit_at, connection, join,
        messages_to, settings, slot, table, test_spawn, tick, world_with_spawns,
        world_with_spawns_in,
    };
    use crate::world::{MoveError, WorldSettings};
    use nw_bus::{Ghost, MobGhost, Point};
    use nw_content::combat::{CombatData, CombatRows};
    use nw_content::player_attacks::stance_key;
    use nw_messages::{
        BodyCodec, DamageDealtMsg, DeathRecapMsg, FacetHeader, RAW_ID_LEN,
        ServerMessage, SlotBits, SpreadHit,
    };

    const LIGHT: &str = "1H_Sword_Attack1";
    /// Yaw toward -x: player 1 of [`fight`] stands east of the mob and faces it.
    const FACING_WEST: f32 = std::f32::consts::FRAC_PI_2;
    const FACING_EAST: f32 = -std::f32::consts::FRAC_PI_2;
    const MOB_X: f32 = CELL_M / 2.0;
    /// 64 x 1.0 x (1 - 0.35), rounded.
    const SWORD_HIT: u32 = 42;
    const MOB_HEALTH: u32 = 1000;
    const INTERVAL_MS: u64 = crate::config::DEFAULT_MIN_ATTACK_INTERVAL_MS;
    const TICK_MS: u64 = 33;
    const MOB_RESPAWN_MS: u64 = crate::config::DEFAULT_MOB_RESPAWN_MS;
    /// The committed `min_respawn_ms`.
    const MIN_RESPAWN_MS: u64 = 2_000;
    /// Far beyond any wait.
    const LONG_AFTER_MS: u64 = 60_000;
    const LETHAL: u32 = 100_000;
    /// A distance from the mob's middle that the sword's light swing reaches: its capsule's
    /// middle passes 1.06 m ahead of the root, 0.3 m long each way and 0.3 m round, and the test
    /// mob is 0.5 m round (`player-attacks-25810808.json`).
    const SWORD_REACH_M: f32 = 1.2;

    fn mob() -> u64 {
        mob_entity(0)
    }

    /// A world with one mob and player 1 two metres from it.
    fn fight() -> SimWorld {
        fight_at(MOB_X + 2.0)
    }

    /// A world with one mob and player 1 at `x`.
    fn fight_at(x: f32) -> SimWorld {
        fight_in(world_with_spawns(vec![test_spawn(MOB_X)]), x)
    }

    /// [`fight`] on the tutorial level.
    fn tutorial_fight() -> SimWorld {
        let mut tutorial = settings(MANY, MAX_PLAYERS);
        tutorial.level = nw_messages::TUTORIAL_LEVEL;
        fight_in(
            world_with_spawns_in(tutorial, vec![test_spawn(MOB_X)]),
            MOB_X + 2.0,
        )
    }

    /// `world` with player 1 at `x`. It has no gear, so it swings the config's weapon (the
    /// test sword).
    fn fight_in(mut world: SimWorld, x: f32) -> SimWorld {
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, x);
        no_gear(&mut world, 1);
        world
    }

    /// Undying (T390): player `number` without gear: it swings the config's weapon. An arrival
    /// has a bag now, and an empty hand swings nothing.
    fn no_gear(world: &mut SimWorld, number: u64) {
        let entity = world.by_connection[&connection(number)];
        world.world.get_mut::<Player>(entity).expect("player").gear = None;
    }

    fn health_of(world: &mut SimWorld, number: u64) -> Health {
        let entity = world.player_by_number(number).expect("player");
        world.world.get::<Vitals>(entity).expect("vitals").health
    }

    fn mob_health(world: &mut SimWorld) -> Health {
        world.mobs.get_mut(mob()).expect("mob").health
    }

    /// A record read at `ms` with the frame time of the client's 30 Hz input.
    const fn at_30_hz(ms: u64) -> (u64, u32) {
        (ms, ONE_RECORD_SHARE)
    }

    /// What one input record of a test does with the attack key.
    #[derive(Clone, Copy)]
    enum Key {
        Press,
        Hold,
        Release,
        /// A controller's trigger held: the attack key's held bit (value 2 bit 63) with no press.
        PadHold,
        /// None of the attack key's bits.
        Idle,
    }

    /// Live 2026-11-17: a controller's attacks started nothing (94 releases, 5 presses); its
    /// trigger's held record is its press.
    #[test]
    fn a_controller_trigger_held_without_a_press_attacks() {
        const HELD_RECORDS: u16 = 3;
        let stance = sword();
        let mut keys = AttackKeys::NONE;
        let ms = |counter: u16| NOW + u64::from(counter.saturating_mul(INPUT_RECORD_MS));
        let mut started = Vec::new();
        for counter in 1..=HELD_RECORDS {
            let record = message(counter, &[Key::PadHold]).remove(0);
            started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
        }
        let release = message(HELD_RECORDS + 1, &[Key::Release]).remove(0);
        started.extend(keys.record(
            Some(&stance),
            &release,
            at_30_hz(ms(HELD_RECORDS + 1)),
            true,
        ));
        assert_eq!(
            started.iter().map(|attack| attack.kind).collect::<Vec<_>>(),
            [AttackKind::Light],
            "one tap of the trigger: one light attack"
        );
        let mouse = |counter: u16, key: Key| message(counter, &[key]).remove(0);
        let mut mouse_keys = AttackKeys::NONE;
        assert!(mouse_keys.pressed_in(&mouse(1, Key::Press)));
        mouse_keys.note_down(&mouse(1, Key::Press));
        assert!(
            !mouse_keys.pressed_in(&mouse(2, Key::PadHold)),
            "a key already down is no new press"
        );
    }

    /// Held key study 2026-11-29: a retail key held after its charged attack charged the next
    /// step from the charged attack's first combo link, and charged again.
    #[test]
    fn a_key_held_past_its_charged_attack_charges_the_next_step_with_keyboard_and_pad() {
        const HOLD_RECORDS: u16 = 120;
        let stance = sword();
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        for (first, held) in [(Key::Press, Key::Hold), (Key::PadHold, Key::PadHold)] {
            let mut keys = AttackKeys::NONE;
            let mut started = Vec::new();
            for counter in 1..=HOLD_RECORDS {
                let key = if counter == 1 { first } else { held };
                let record = message(counter, &[key]).remove(0);
                started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
            }
            assert!(started.len() >= 2, "{started:?}");
            assert!(
                started
                    .iter()
                    .all(|attack| attack.kind == AttackKind::Charged),
                "{started:?}"
            );
            let charged = stance
                .schedule(started[0].step)
                .and_then(|schedule| schedule.charged)
                .expect("charged attack");
            let link = charged.links[0];
            let next_charged_at = stance
                .schedule(link.step)
                .and_then(|schedule| schedule.charged_at_ms)
                .expect("charge");
            let due = started[0].started_ms
                + link.starts_at_ms.expect("buffered link")
                + u64::from(BUFFERED_STEP_DELAY_MS)
                + next_charged_at;
            assert_eq!(started[1].step, link.step);
            assert!(
                started[1].started_ms.abs_diff(due) <= u64::from(INPUT_RECORD_MS),
                "{} against {due}",
                started[1].started_ms
            );
        }
        // A release after the charged attack starts nothing; a new hold starts over.
        let mut keys = AttackKeys::NONE;
        let charged_records = u16::try_from(
            stance
                .charged_at_ms
                .expect("charge")
                .div_ceil(u64::from(INPUT_RECORD_MS)),
        )
        .expect("records");
        let mut started = Vec::new();
        for counter in 1..=charged_records + 2 {
            let key = if counter == 1 { Key::Press } else { Key::Hold };
            let record = message(counter, &[key]).remove(0);
            started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
        }
        let release = message(charged_records + 3, &[Key::Release]).remove(0);
        started.extend(keys.record(
            Some(&stance),
            &release,
            at_30_hz(ms(charged_records + 3)),
            true,
        ));
        assert_eq!(started.len(), 1, "{started:?}");
    }

    /// The retail fire staff stance (`MagicStaff,Fire`).
    fn fire_staff() -> Stance {
        crate::combat::test_support::test_player_attacks()
            .stance(stance_key("MagicStaff,Fire"))
            .cloned()
            .expect("fire staff stance")
    }

    /// Live 2026-12-02: clicked back to back, every second fire staff shot was lost: the server
    /// dropped a press inside the 1,167 ms cast, which the client buffers from 267 ms
    /// (`Magic_Staff_Cast_Primary_C1`, `player_magicstaff_fire.adb`).
    #[test]
    fn a_fire_staff_click_in_the_cast_before_shoots_after_it() {
        const CLICK_RECORDS: u16 = 3;
        /// The second click, after the first's press: inside the cast's buffered link.
        const SECOND_CLICK_RECORDS: u16 = 18;
        let stance = fire_staff();
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        let mut keys = AttackKeys::NONE;
        let mut started = Vec::new();
        let click = |keys: &mut AttackKeys, first: u16| {
            let mut shots = Vec::new();
            for counter in first..first + CLICK_RECORDS {
                let key = match counter - first {
                    0 => Key::Press,
                    n if n + 1 == CLICK_RECORDS => Key::Release,
                    _ => Key::Hold,
                };
                let record = message(counter, &[key]).remove(0);
                shots.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
            }
            shots
        };
        started.extend(click(&mut keys, 1));
        assert_eq!(started.len(), 1, "the first click shoots");
        started.extend(click(&mut keys, 1 + SECOND_CLICK_RECORDS));
        let length_ms = stance.light.as_ref().expect("light").length_ms;
        for counter in 1 + SECOND_CLICK_RECORDS + CLICK_RECORDS..60 {
            let record = message(counter, &[Key::Idle]).remove(0);
            started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
        }
        assert_eq!(started.len(), 2, "the second click shoots too: {started:?}");
        assert!(
            started.iter().all(|shot| shot.kind == AttackKind::Light),
            "{started:?}"
        );
        let gap_ms = started[1].started_ms - started[0].started_ms;
        assert!(gap_ms <= length_ms, "after the cast's link, not its end: {gap_ms} ms");
    }

    /// Undying (T390): the attack starts of `stance` that the records of `keys` start, one
    /// record each at 30 Hz from counter 1: `P` press, `H` held, `R` release, `.` none of the
    /// three bits.
    fn starts_of(stance: &Stance, keys: &str) -> Vec<KeyAttack> {
        let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
        let mut attack_keys = AttackKeys::NONE;
        let mut started = Vec::new();
        for (key, counter) in keys.chars().zip(1u16..) {
            let key = match key {
                'P' => Key::Press,
                'H' => Key::Hold,
                'R' => Key::Release,
                _ => Key::Idle,
            };
            let record = message(counter, &[key]).remove(0);
            started.extend(attack_keys.record(Some(stance), &record, at_30_hz(ms(counter)), true));
        }
        started
    }

    /// Undying (T390): clicks every 100 ms for 5 s start every step of the combo, each at its
    /// link's instant clip plus the buffered step's record, or by the key's release after it
    /// when the key is down then (at most three records more), and no step is lost; the fire
    /// staff shoots once per cast. With the held bit in the records and without it: the owner's
    /// client sent no held bit between the press and the release in 66 of 166 presses (live
    /// 2026-12-03 13:12 to 13:14, build 0019, `P...R` in a running fire staff cast), and the
    /// server took each for a key let go: 28 fire staff clicks of 13:13:12 to 13:13:31 shot
    /// nothing, while the slayer showed the casts.
    #[test]
    fn clicks_every_100_ms_start_every_combo_step_at_its_link() {
        const CLICKS: usize = 50;
        const LATE_MS: u64 = 3 * INPUT_RECORD_MS as u64;
        for stance in [sword(), fire_staff()] {
            for click in ["PHR", "P.R"] {
                let keys = click.repeat(CLICKS);
                let started = starts_of(&stance, &keys);
                let tags = &stance.tags;
                assert!(!started.is_empty(), "{tags} {click}: no start");
                // The first click starts the first step at its release.
                assert_eq!(started[0].step, 0, "{tags} {click}");
                assert_eq!(started[0].started_ms, NOW + 3 * u64::from(INPUT_RECORD_MS));
                for pair in started.windows(2) {
                    let (last, next) = (pair[0], pair[1]);
                    let attack = stance
                        .schedule(last.step)
                        .and_then(|schedule| schedule.attack(last.kind))
                        .expect("its attack");
                    let link = attack.links[0];
                    let due_ms = last.started_ms
                        + link.starts_at_ms.expect("a buffered link")
                        + u64::from(BUFFERED_STEP_DELAY_MS);
                    assert_eq!(next.step, link.step, "{tags} {click}: {started:?}");
                    assert_eq!(next.kind, AttackKind::Light, "{tags} {click}");
                    assert!(
                        (due_ms..=due_ms + LATE_MS).contains(&next.started_ms),
                        "{tags} {click}: due {due_ms}, {next:?}"
                    );
                }
                // Every step that the 5 s hold: none lost.
                let end_ms = NOW + CLICKS as u64 * 3 * u64::from(INPUT_RECORD_MS);
                let last = started.last().expect("a start");
                let attack = stance
                    .schedule(last.step)
                    .and_then(|schedule| schedule.attack(last.kind))
                    .expect("its attack");
                let next_due = last.started_ms
                    + attack.links[0].starts_at_ms.expect("buffered")
                    + u64::from(BUFFERED_STEP_DELAY_MS);
                assert!(
                    next_due + LATE_MS > end_ms,
                    "{tags} {click}: the clicks end before the next step: {started:?}"
                );
            }
        }
    }

    /// Undying (T390): the owner's own records of 13:13:11.7 to 13:13:19.2 (live 2026-12-03, build
    /// 0019, player 4312, fire staff from record 6125): 24 clicks without a held bit, none
    /// started a shot. Each click whose cast was free, or buffered, shoots.
    #[test]
    fn the_owner_s_fire_staff_clicks_without_a_held_bit_shoot() {
        const OWNER_KEYS: &str = "............P...R..P..R...P..R...............P....R...........P..R.P..R..P.R..P..R.P...R.P..R................P....R.......P...R...P...R...P..R...P...R..P...R..P..R..P...R..P...R..P...R..........P...R...P...R..P..R....P...R....";
        let started = starts_of(&fire_staff(), OWNER_KEYS);
        let length_ms = fire_staff().light.expect("light").length_ms;
        // 24 clicks over 7.5 s: a shot at the first and one per cast after.
        assert!(started.len() >= 6, "{started:?}");
        for pair in started.windows(2) {
            assert!(pair[1].started_ms - pair[0].started_ms <= length_ms, "{started:?}");
        }
    }

    /// Live 2026-12-02: the fire staff shot on after the game menu opened. The tutorial run's log
    /// of the same day: a click after `UiScreenOpened` sent its press and no held bit and no
    /// release after it, and the server started the sword's charged attacks on its own for 60 s.
    #[test]
    fn a_key_let_go_without_its_release_charges_nothing() {
        const RECORDS: u16 = 150;
        for stance in [fire_staff(), sword()] {
            let ms = |counter: u16| NOW + u64::from(counter) * u64::from(INPUT_RECORD_MS);
            let mut keys = AttackKeys::NONE;
            let mut started = Vec::new();
            for counter in 1..=RECORDS {
                let key = if counter == 1 { Key::Press } else { Key::Idle };
                let record = message(counter, &[key]).remove(0);
                started.extend(keys.record(Some(&stance), &record, at_30_hz(ms(counter)), true));
            }
            assert!(started.is_empty(), "{}: {started:?}", stance.tags);
            // The next click shoots as ever.
            let press = message(RECORDS + 1, &[Key::Press]).remove(0);
            let release = message(RECORDS + 2, &[Key::Release]).remove(0);
            started.extend(keys.record(Some(&stance), &press, at_30_hz(ms(RECORDS + 1)), true));
            started.extend(keys.record(
                Some(&stance),
                &release,
                at_30_hz(ms(RECORDS + 2)),
                true,
            ));
            assert_eq!(
                started.iter().map(|shot| shot.kind).collect::<Vec<_>>(),
                [AttackKind::Light],
                "{}",
                stance.tags
            );
        }
    }

    /// Live 2026-11-17: a controller player's block button set the attack press bit in its block
    /// start and the server started a charged heavy attack in the block.
    #[test]
    fn a_press_bit_in_the_block_start_is_no_press_and_one_in_a_held_block_is() {
        let mut keys = AttackKeys::NONE;
        let start = aimed_key(1, Key::Press);
        assert!(!keys.pressed_in(&start), "the block button's own bit");
        keys.note_down(&start);
        let release = aimed_key(2, Key::Release);
        keys.note_down(&release);
        assert!(
            keys.pressed_in(&aimed_key(3, Key::Press)),
            "an attack from the held block"
        );
    }

    /// Right-click held: input slot value 1, bit 62.
    const AIM_VALUE: usize = 1;
    const AIM_BIT: u32 = 62;

    /// The record of `key` in the message of counter `counter`, with the right-click held.
    fn aimed_key(counter: u16, key: Key) -> InputRecord {
        let mut record = message(counter, &[key]).remove(0);
        record.slots.values[AIM_VALUE] |= 1 << AIM_BIT;
        record
    }

    /// Retail bow shots (4,885 of 42 ledgers): the arrow came after the release, never on a
    /// hold, and a release before the 530 ms after a shot shot when they ended. Live
    /// 2026-11-17: the hold shot 0.23 s after the press and the next presses were dropped.
    #[test]
    fn an_aimed_shot_draws_on_the_press_and_shoots_on_the_release() {
        const HOLD_RECORDS: u16 = 30;
        const SECOND_PRESS_MS: u64 = 200;
        const SECOND_RELEASE_MS: u64 = 300;
        let mut stance = sword();
        stance.aimed = sword().attack(AttackKind::Light).cloned();
        let mut keys = AttackKeys::NONE;
        let ms = |counter: u16| NOW + u64::from(counter.saturating_mul(INPUT_RECORD_MS));
        // The aim is held from the record before the press.
        keys.note_down(&aimed_key(0, Key::Hold));
        assert_eq!(
            keys.record(
                Some(&stance),
                &aimed_key(1, Key::Press),
                at_30_hz(ms(1)),
                true
            ),
            None,
            "the press draws"
        );
        for counter in 2..HOLD_RECORDS {
            assert_eq!(
                keys.record(
                    Some(&stance),
                    &aimed_key(counter, Key::Hold),
                    at_30_hz(ms(counter)),
                    true
                ),
                None,
                "a hold shoots nothing"
            );
        }
        let released_ms = ms(HOLD_RECORDS);
        let shot = keys
            .record(
                Some(&stance),
                &aimed_key(HOLD_RECORDS, Key::Release),
                at_30_hz(released_ms),
                true,
            )
            .expect("the release shoots");
        assert_eq!(
            (shot.kind, shot.started_ms),
            (AttackKind::Light, released_ms)
        );
        assert_eq!(
            keys.record(
                Some(&stance),
                &aimed_key(HOLD_RECORDS + 1, Key::Press),
                at_30_hz(released_ms + SECOND_PRESS_MS),
                true,
            ),
            None
        );
        let second = keys
            .record(
                Some(&stance),
                &aimed_key(HOLD_RECORDS + 2, Key::Release),
                at_30_hz(released_ms + SECOND_RELEASE_MS),
                true,
            )
            .expect("an early release shoots too");
        assert_eq!(
            second.started_ms,
            released_ms + AIMED_SHOT_GAP_MS,
            "when the last shot's time ends"
        );
    }

    /// The records of one message in the client's order, newest first, from `keys` oldest first,
    /// with counters from `first_counter` up (retail press: value 2 bit 40; release: value 2
    /// bit 31; held: value 2 bit 63, from the record after the press to the release).
    fn message(first_counter: u16, keys: &[Key]) -> Vec<InputRecord> {
        const ACTION_VALUES: usize = 10;
        let mut records: Vec<InputRecord> = keys
            .iter()
            .zip(first_counter..)
            .map(|(key, counter)| {
                let mut values = vec![0; ACTION_VALUES];
                values[2] = match key {
                    Key::Press => 1 << 40,
                    Key::Hold | Key::PadHold => 1 << 63,
                    Key::Release => 1 << 31,
                    Key::Idle => 0,
                };
                InputRecord {
                    u16_after_mask: counter,
                    slots: nw_messages::InputSlots {
                        count: 19,
                        values,
                        bytes: [128; 4],
                    },
                    bit_6: Some([FACING_WEST, 0.0]),
                    ..InputRecord::default()
                }
            })
            .collect();
        records.reverse();
        records
    }

    /// The test sword's stance ([`crate::combat::test_support::TEST_SWORD_STANCE`]).
    fn sword() -> Stance {
        crate::combat::test_support::test_player_attacks()
            .stance(nw_content::player_attacks::stance_key(
                crate::combat::test_support::TEST_SWORD_STANCE,
            ))
            .cloned()
            .expect("sword stance")
    }

    /// The damage window of the sword's attack `kind`.
    fn window(kind: AttackKind) -> [u64; 2] {
        match sword().attack(kind).expect("attack").hit {
            AttackHit::Melee { window_ms, .. } => window_ms,
            AttackHit::Projectile { .. } | AttackHit::HitScan { .. } => panic!("a melee attack"),
        }
    }

    /// When a sword light attack's damage window opens after its start.
    fn light_hit_ms() -> u64 {
        window(AttackKind::Light)[0]
    }

    /// The results of the player attacks due at each tick from `from` to `to`.
    fn through(
        world: &mut SimWorld,
        from: u64,
        to: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let mut results = Vec::new();
        let mut now = from;
        loop {
            results.extend(world.player_swings_due(now));
            if now >= to {
                return results;
            }
            now = (now + TICK_MS).min(to);
        }
    }

    /// The results of the sword's light attack started at `start`, through its window.
    fn light_through(
        world: &mut SimWorld,
        start: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let [open, close] = window(AttackKind::Light);
        through(world, start + open, start + close)
    }

    /// A fight after one tick with player 1 [`SWORD_REACH_M`] east of the mob.
    fn close_fight() -> SimWorld {
        let mut world = fight_at(MOB_X + SWORD_REACH_M);
        tick(&mut world, NOW);
        world
    }

    /// The sword attack `kind` of player `number` with `aim`, started at `now`: its results
    /// through its window.
    fn swing(
        world: &mut SimWorld,
        number: u64,
        aim: Aim,
        kind: AttackKind,
        now: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let attack = sword().attack(kind).cloned().expect("attack");
        world.player_swings.push(PlayerSwing {
            attacker: connection(number),
            aim,
            kind: Some(kind),
            attack,
            started_ms: now,
            pressed_ms: now,
            hand: None,
            not_before_ms: now,
            hits: Vec::new(),
            swept_ms: None,
            start: None,
        });
        let [open, close] = window(kind);
        through(world, now + open, now + close)
    }

    fn facing(yaw: f32) -> Aim {
        Aim {
            facing: Some(yaw),
            pitch: Some(0.0),
            lock_target: None,
            point: None,
            camera: None,
        }
    }

    /// A fight after one tick, which wakes the mob.
    fn awake_fight() -> SimWorld {
        let mut world = fight();
        tick(&mut world, NOW);
        world
    }

    /// The basic attack the attack key starts moves the body by its root motion, along the
    /// view, with no movement key (retail great sword swings in the open of
    /// `12-5_survivors-Amidst-the-Wreckage`: 1.30 to 1.97 m in 1 s, the motion 1.32 m; the
    /// server's body of the keys alone stood still).
    #[test]
    fn the_attack_key_s_swing_moves_the_body_by_its_root_motion() {
        /// Far from the mob: its capsule does not stop the lunge.
        const AWAY_M: f32 = 12.0;
        /// The still records after the swing: over the light attack's 1.42 s.
        const STILL_RECORDS: u16 = 50;
        /// The test sword's light attack goes 2.13 m forward (`player-attacks-25810808.json`).
        const LUNGE_M: f32 = 2.13;
        const CLOSE_M: f32 = 0.05;
        let mut world = fight_at(MOB_X + AWAY_M);
        tick(&mut world, NOW);
        let at = |world: &mut SimWorld| {
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let start = at(&mut world);
        let swing = message(1, &[Key::Press, Key::Release]);
        let _ = world.move_from_input(&connection(1), &swing, NOW);
        world.attack_input(&connection(1), &swing, NOW);
        for counter in 3..3 + STILL_RECORDS {
            let now = NOW + u64::from(counter - 2) * u64::from(INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), &message(counter, &[Key::Idle]), now);
        }
        let end = at(&mut world);
        // The view faces west (-x).
        assert!(
            (start.x - end.x - LUNGE_M).abs() < CLOSE_M && (end.y - start.y).abs() < CLOSE_M,
            "from {start:?} to {end:?}"
        );
    }

    #[test]
    fn a_tap_is_one_light_attack_that_hits_in_its_damage_window() {
        let mut world = close_fight();
        let refused = world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        assert!(refused.is_empty());
        // The light attack starts at the release (`Attack_Heavy_NotHeld` of the sword's
        // `Attack_Start_Charge`), which is the newest record of the message.
        assert!(
            world.player_swings_due(NOW + light_hit_ms() - 1).is_empty(),
            "still swinging"
        );
        assert_eq!(
            light_through(&mut world, NOW),
            vec![Ok(AttackOutcome::Hit {
                target: mob(),
                amount: SWORD_HIT
            })]
        );
        assert!(
            through(&mut world, NOW, NOW + LONG_AFTER_MS).is_empty(),
            "it hits once"
        );
    }

    /// Undying (T390): a light attack hit under the attack interval after an ability's hit
    /// lands: only the attack key's hits pace the next one.
    #[test]
    fn a_light_attack_soon_after_an_ability_s_hit_lands() {
        let mut world = close_fight();
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(nw_messages::LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        let attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        let [open, close] = window(AttackKind::Light);
        world.start_ability_strike(entity, attack, NOW);
        let ability = through(&mut world, NOW + open, NOW + close);
        assert!(matches!(ability.as_slice(), [Ok(_)]), "the ability hits: {ability:?}");
        let light = swing(
            &mut world,
            1,
            facing(FACING_WEST),
            AttackKind::Light,
            NOW + INTERVAL_MS / 2,
        );
        assert!(matches!(light.as_slice(), [Ok(_)]), "{light:?}");
    }

    /// An ability's hit (a flail's Trip, `1h_Flail_Ability_Trip`) sweeps as a swing of its own,
    /// right after a light attack hit: the attack interval of the attack key does not hold it
    /// back (live 2026-11-12: the abilities' hits were never swept, so they did no damage).
    #[test]
    fn an_ability_strike_lands_as_a_swing_without_the_attack_interval() {
        let mut world = close_fight();
        let light = swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, NOW);
        assert_eq!(light.len(), 1, "the light attack hits");
        let entity = world.player_by_number(1).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").view = Some(nw_messages::LookDir {
            yaw: FACING_WEST,
            pitch: 0.0,
        });
        let attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        let [open, close] = window(AttackKind::Light);
        let started = NOW + close;
        world.start_ability_strike(entity, attack, started);
        assert_eq!(world.player_swings[0].kind, None, "an ability's hit");
        let landed = through(&mut world, started + open, started + close);
        assert!(
            matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
            "the strike hits: {landed:?}"
        );
    }

    /// Retail `12a_msq_15_defeatnavigator` from 182.13 s: the great sword's Dash Attack
    /// (`Ability_Greatsword_DashAttack`, ability key 1, no movement key) carried the own place
    /// 6.2 m along the camera's forward in about a second, where the fragment's root motion goes
    /// 6.1 m; the server's body of the keys alone stood still (key physics study 2026-11-19:
    /// 6 m off in the fresh-start replay).
    #[test]
    fn an_ability_s_root_motion_carries_the_body_with_no_movement_key() {
        /// The Dash Attack's root motion, cut to its start-up and its dash: still to 550 ms,
        /// 6.1 m forward at 1,100 ms (the table's dash is still to 400 ms, 6.1 m at 1,100 ms).
        const STEP_MS: f32 = 550.0;
        const DASH_M: f32 = 6.1;
        /// No mob within the character search of the body on its way.
        const CLEAR_OF_MOB_M: f32 = 30.0;
        /// Input records past the dash's 1.1 s, in messages of three.
        const MESSAGES: u16 = 14;
        const RECORDS_PER_MESSAGE: u16 = 3;
        /// How far the body may end from the dash's end, m: one record's step.
        const ENDS_WITHIN_M: f32 = 0.4;
        /// How far it may go off the dash's line, m.
        const CLOSE_M: f32 = 0.01;
        let mut world = fight_at(MOB_X + CLEAR_OF_MOB_M);
        tick(&mut world, NOW);
        let entity = world.player_by_number(1).expect("player");
        let body_at = |world: &SimWorld| {
            world
                .world
                .get::<Body>(entity)
                .expect("body")
                .motion
                .position()
        };
        let start = body_at(&world);
        let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        attack.motion = Some(AttackMotion {
            step_ms: STEP_MS,
            offsets: vec![[0.0, 0.0], [0.0, 0.0], [0.0, DASH_M]],
            inherit_velocity: false,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        });
        world.start_ability_strike(entity, attack, NOW);
        for index in 0..MESSAGES {
            let first = 1 + index * RECORDS_PER_MESSAGE;
            let records = message(first, &[Key::Hold; RECORDS_PER_MESSAGE as usize]);
            let at = NOW + u64::from(first + RECORDS_PER_MESSAGE) * u64::from(INPUT_RECORD_MS);
            let _ = world.move_from_input(&connection(1), &records, at);
        }
        let end = body_at(&world);
        // The records face west (-x): the dash goes along the camera's forward.
        assert!(
            (start.x - end.x - DASH_M).abs() < ENDS_WITHIN_M && (end.y - start.y).abs() < CLOSE_M,
            "the dash carries the body {DASH_M} m west: from {start:?} to {end:?}"
        );
    }

    #[test]
    fn a_hold_to_the_charge_starts_the_charged_attack_while_the_key_is_held() {
        // Retail newchar capture: the greatsword's charged hit (2071) came 998 ms after the
        // press, before the release at 1181 ms.
        let charged_at = sword().charged_at_ms.expect("charge");
        let hold_records = charged_at.div_ceil(u64::from(INPUT_RECORD_MS));
        let mut world = awake_fight();
        let mut keys = vec![Key::Press];
        keys.extend(std::iter::repeat_n(
            Key::Hold,
            usize::try_from(hold_records).expect("records"),
        ));
        world.attack_input(&connection(1), &message(1, &keys), NOW);
        assert_eq!(world.player_swings[0].kind, Some(AttackKind::Charged));
        // It starts at the charge, after the press of the oldest record.
        let held = hold_records * u64::from(INPUT_RECORD_MS);
        let due = NOW - held + charged_at + window(AttackKind::Charged)[0];
        assert!(world.player_swings_due(due - 1).is_empty());
        assert_eq!(world.player_swings_due(due).len(), 1, "before the release");
        let next = u16::try_from(hold_records).expect("counter") + 2;
        world.attack_input(
            &connection(1),
            &message(next, &[Key::Release]),
            NOW + INTERVAL_MS,
        );
        assert!(
            world.player_swings_due(NOW + LONG_AFTER_MS).is_empty(),
            "the release starts nothing more"
        );
    }

    /// Heavy hold study 2026-11-29: every retail record's frame time is 0.0333 or 0.05 s, and a
    /// longer one counts as 0.05 s.
    #[test]
    fn a_record_counts_its_frame_time_in_30_hz_records() {
        const THIRTY_HZ_S: f32 = 1.0 / 30.0;
        const TWENTY_HZ_S: f32 = 0.05;
        const ONE_SECOND_S: f32 = 1.0;
        assert_eq!(record_share(THIRTY_HZ_S), ONE_RECORD_SHARE);
        assert_eq!(record_share(TWENTY_HZ_S), THROTTLED_RECORD_SHARE);
        assert_eq!(
            record_share(ONE_SECOND_S),
            THROTTLED_RECORD_SHARE,
            "no longer hold"
        );
        assert_eq!(
            record_share(crate::camera::RecordView::default().frame_s()),
            ONE_RECORD_SHARE,
            "a record without a frame time"
        );
    }

    /// Heavy hold study 2026-11-29: a throttled 20 Hz client's records are 50 ms; counted by
    /// records, its holds took 1.5 times as long and its charged attacks stopped.
    #[test]
    fn a_throttled_client_s_hold_starts_the_charged_attack_by_its_time_with_keyboard_and_pad() {
        const THROTTLED_FRAME_S: f32 = 0.05;
        let charged_at = sword().charged_at_ms.expect("charge");
        let held_ms = |records: u64, share: u32| share_ms(records * u64::from(share));
        let records_to = |share: u32| {
            (1..)
                .find(|records| held_ms(*records, share) >= charged_at)
                .expect("records")
        };
        let throttled = records_to(THROTTLED_RECORD_SHARE);
        assert!(
            throttled < records_to(ONE_RECORD_SHARE),
            "fewer 50 ms records"
        );
        let kind_after = |first: Key, held: Key, records: u64| {
            let mut world = awake_fight();
            let mut keys = vec![first];
            keys.extend(std::iter::repeat_n(
                held,
                usize::try_from(records).expect("records"),
            ));
            let mut message = message(1, &keys);
            for record in &mut message {
                record.bit_5 = Some(THROTTLED_FRAME_S);
            }
            world.attack_input(&connection(1), &message, NOW);
            world.player_swings.first().and_then(|swing| swing.kind)
        };
        for (first, held) in [(Key::Press, Key::Hold), (Key::PadHold, Key::PadHold)] {
            assert_eq!(
                kind_after(first, held, throttled - 1),
                None,
                "before the charge"
            );
            assert_eq!(
                kind_after(first, held, throttled),
                Some(AttackKind::Charged),
                "at the charge's time"
            );
        }
    }

    #[test]
    fn the_hold_picks_the_light_or_the_heavy_attack() {
        // The sword's `Attack_Start_Charge`: a release before 333 ms is the light attack, from
        // 333 ms the heavy one.
        let heavy_from = sword().heavy_from_ms.expect("heavy");
        let records = |hold_ms: u64| hold_ms.div_ceil(u64::from(INPUT_RECORD_MS));
        let kind_of = |hold_records: u64| {
            let mut world = awake_fight();
            let mut keys = vec![Key::Press];
            keys.extend(std::iter::repeat_n(
                Key::Hold,
                usize::try_from(hold_records).expect("records") - 1,
            ));
            keys.push(Key::Release);
            world.attack_input(&connection(1), &message(1, &keys), NOW);
            world.player_swings[0].kind
        };
        assert_eq!(kind_of(records(heavy_from) - 1), Some(AttackKind::Light));
        assert_eq!(kind_of(records(heavy_from)), Some(AttackKind::Heavy));
    }

    #[test]
    fn a_press_attacks_at_its_release_in_a_later_message() {
        let mut world = close_fight();
        let pressed = message(1, &[Key::Press, Key::Hold]);
        world.attack_input(&connection(1), &pressed, NOW);
        assert!(light_through(&mut world, NOW).is_empty());
        let released = message(3, &[Key::Release]);
        world.attack_input(&connection(1), &released, NOW + INTERVAL_MS);
        assert_eq!(light_through(&mut world, NOW + INTERVAL_MS).len(), 1);
    }

    /// The retail tutorial's attack key messages of the sword and of the great sword
    /// ([`retail_swings`]).
    const RETAIL_TUTORIAL_SWORD_KEYS: &str =
        include_str!("testdata/tutorial-sword-keys-2026-09-18.txt");
    const RETAIL_TUTORIAL_GREATSWORD_KEYS: &str =
        include_str!("testdata/tutorial-greatsword-keys-2026-09-18.txt");
    /// The great sword's retail `MannequinTag`.
    const GREATSWORD_STANCE: &str = "2H_Melee,GreatSword";

    /// The kind and start (ms after [`NOW`]) of every swing that the retail messages `keys`
    /// start with the weapon of stance `stance` in the hand, each message read at its own time
    /// after [`NOW`], with the attack and sequence tables that `tables` puts on the test data.
    fn retail_swings(
        keys: &str,
        stance: &str,
        hits: &[RetailHit],
        tables: impl FnOnce(CombatData) -> CombatData,
    ) -> Vec<(AttackKind, u64)> {
        const KEY_VALUE: usize = 2;
        const PRESS_BIT: u32 = 40;
        const RELEASE_BIT: u32 = 31;
        const HELD_BIT: u32 = 63;
        const ACTION_VALUES: usize = 10;
        let mut source = crate::combat::test_support::test_source();
        for (_, weapon) in &mut source.weapons {
            weapon.stance = nw_content::player_attacks::stance_key(stance);
        }
        let mut world = awake_fight();
        world.combat.data = Arc::new(tables(test_data_of(source)));
        let entity = world.player_by_number(1).expect("player");
        let mut hits = hits.iter().peekable();
        let mut swings = Vec::new();
        for line in keys.lines().filter(|line| !line.starts_with('#')) {
            let mut fields = line.split(' ');
            let after_ms: u64 = fields.next().and_then(|ms| ms.parse().ok()).expect("time");
            while let Some(hit) = hits.next_if(|hit| hit.at_ms <= after_ms) {
                world.react_to_hit(
                    entity,
                    mob(),
                    shaking(hit.power_level, hit.hit_stun),
                    hit.guard,
                    NOW + hit.at_ms,
                );
            }
            let records: Vec<InputRecord> = fields
                .map(|record| {
                    let (counter, flags) = record.split_once(':').expect("counter:flags");
                    let mut values = vec![0; ACTION_VALUES];
                    for (flag, bit) in [('P', PRESS_BIT), ('R', RELEASE_BIT), ('H', HELD_BIT)] {
                        if flags.contains(flag) {
                            values[KEY_VALUE] |= 1 << bit;
                        }
                    }
                    InputRecord {
                        u16_after_mask: counter.parse().expect("counter"),
                        slots: nw_messages::InputSlots {
                            count: 19,
                            values,
                            bytes: [128; 4],
                        },
                        bit_6: Some([FACING_WEST, 0.0]),
                        ..InputRecord::default()
                    }
                })
                .collect();
            let now = NOW + after_ms;
            world.attack_input(&connection(1), &records, now);
            swings.extend(
                world
                    .player_swings
                    .drain(..)
                    .filter_map(|swing| Some((swing.kind?, swing.started_ms - NOW))),
            );
        }
        swings
    }

    /// The retail attacks of [`RETAIL_TUTORIAL_SWORD_KEYS`]: the own slayer starts of the sword's
    /// lights (`463`, `484`, `2030`), its charged attack (`2922`, 19 records into the hold) and
    /// its heavy attack (`549`, at the release 18 records after the press), in ms after the
    /// first message (Observed, newchar 2026-09-18 from 1792695769613 ms).
    const RETAIL_TUTORIAL_SWORD_ATTACKS: [(AttackKind, u64); 22] = [
        (AttackKind::Light, 132),
        (AttackKind::Light, 700),
        (AttackKind::Light, 1_215),
        (AttackKind::Light, 2_116),
        (AttackKind::Charged, 5_366),
        (AttackKind::Light, 6_233),
        (AttackKind::Light, 6_798),
        (AttackKind::Light, 7_266),
        (AttackKind::Heavy, 13_432),
        (AttackKind::Light, 14_167),
        (AttackKind::Light, 14_799),
        (AttackKind::Light, 15_265),
        (AttackKind::Light, 16_300),
        (AttackKind::Light, 17_015),
        (AttackKind::Light, 17_530),
        (AttackKind::Light, 18_532),
        (AttackKind::Charged, 24_648),
        (AttackKind::Light, 25_348),
        (AttackKind::Light, 25_949),
        (AttackKind::Light, 26_432),
        (AttackKind::Light, 27_367),
        (AttackKind::Light, 28_248),
    ];
    /// The same of [`RETAIL_TUTORIAL_GREATSWORD_KEYS`]: the lights `4510`, `486` and `494` and
    /// the charged attack `57` (Observed, from 1792695887395 ms), with the hit reactions of
    /// [`RETAIL_TUTORIAL_GREATSWORD_HITS`] between them.
    const RETAIL_TUTORIAL_GREATSWORD_ATTACKS: [(AttackKind, u64); 23] = [
        (AttackKind::Charged, 614),
        (AttackKind::Light, 1_365),
        (AttackKind::Light, 2_213),
        (AttackKind::Light, 3_095),
        (AttackKind::Light, 3_830),
        (AttackKind::Light, 4_613),
        (AttackKind::Light, 5_497),
        (AttackKind::Light, 6_214),
        (AttackKind::Light, 82_727),
        (AttackKind::Light, 83_545),
        (AttackKind::Light, 84_295),
        (AttackKind::Light, 85_212),
        (AttackKind::Light, 85_927),
        (AttackKind::Light, 86_661),
        (AttackKind::Light, 88_045),
        (AttackKind::Light, 88_776),
        (AttackKind::Light, 224_620),
        (AttackKind::Light, 225_555),
        (AttackKind::Light, 226_287),
        (AttackKind::Light, 227_140),
        (AttackKind::Light, 227_855),
        (AttackKind::Charged, 231_410),
        (AttackKind::Light, 233_004),
    ];
    /// A mob's hit of the retail tutorial that shook the player.
    struct RetailHit {
        /// Its 2218, ms after the first message.
        at_ms: u64,
        power_level: u32,
        /// Frames.
        hit_stun: u32,
        guard: Option<Guard>,
    }

    /// The hits of [`RETAIL_TUTORIAL_GREATSWORD_KEYS`] that shook the player (Observed, newchar
    /// 2026-09-18, the 2218 times; front hits, the levels and stuns of the reactions the
    /// player played: `2960` (`r_R2_F`, level 2) ended 17 and 15 records after its start
    /// (`HitStun` 18 of `Attack_Stretch_Smash`, 16 of `Attack_SwipeR_01`), `3446` (`r_R1_F`) 12
    /// twice, `3528` (`r_R3_F`) 24; the guard break `2125` (`r_B0_Break`) after a blocked
    /// 2218 that took the last stamina).
    const RETAIL_TUTORIAL_GREATSWORD_HITS: [RetailHit; 6] = [
        RetailHit {
            at_ms: 87_406,
            power_level: 2,
            hit_stun: 18,
            guard: None,
        },
        RetailHit {
            at_ms: 223_969,
            power_level: 0,
            hit_stun: 0,
            guard: Some(Guard::Broken),
        },
        RetailHit {
            at_ms: 228_869,
            power_level: 2,
            hit_stun: 16,
            guard: None,
        },
        RetailHit {
            at_ms: 231_969,
            power_level: 1,
            hit_stun: 13,
            guard: None,
        },
        RetailHit {
            at_ms: 232_436,
            power_level: 1,
            hit_stun: 13,
            guard: None,
        },
        RetailHit {
            at_ms: 233_104,
            power_level: 3,
            hit_stun: 25,
            guard: None,
        },
    ];

    /// How far one of our swings may start from the retail attack it stands for: six input
    /// records (Observed: at most 191 ms in these captures; the retail times are the times of
    /// the server's answers in the capture, ours the swing starts).
    const RETAIL_ATTACK_MATCH_MS: u64 = 200;

    /// `ours` are the attacks of `retail`, one for one and in order: of the same kind, each
    /// within [`RETAIL_ATTACK_MATCH_MS`].
    fn assert_retail_attacks(ours: &[(AttackKind, u64)], retail: &[(AttackKind, u64)]) {
        assert_eq!(ours.len(), retail.len(), "retail's attack count: {ours:?}");
        for ((our, ms), (kind, at_ms)) in ours.iter().zip(retail) {
            assert!(
                our == kind && ms.abs_diff(*at_ms) <= RETAIL_ATTACK_MATCH_MS,
                "the retail {kind:?} at {at_ms} ms: our {our:?} at {ms} ms"
            );
        }
    }

    #[test]
    fn the_retail_tutorial_taps_start_light_attacks() {
        // Live 2026-11-12 (tutorial): light presses that started no light swing. The retail
        // tutorial's own presses, message by message, through the attack key code.
        let with_reactions = crate::world::hit_reaction::test_support::with_reactions;
        assert_retail_attacks(
            &retail_swings(
                RETAIL_TUTORIAL_SWORD_KEYS,
                crate::combat::test_support::TEST_SWORD_STANCE,
                &[],
                with_reactions,
            ),
            &RETAIL_TUTORIAL_SWORD_ATTACKS,
        );
        assert_retail_attacks(
            &retail_swings(
                RETAIL_TUTORIAL_GREATSWORD_KEYS,
                GREATSWORD_STANCE,
                &RETAIL_TUTORIAL_GREATSWORD_HITS,
                with_reactions,
            ),
            &RETAIL_TUTORIAL_GREATSWORD_ATTACKS,
        );
    }

    /// `data` with the attack and sequence tables of the repository's content layout.
    fn with_built_tables(data: CombatData) -> CombatData {
        let layout = nw_content::layout::repo_layout();
        data.with_player_attacks(
            nw_content::player_attacks::PlayerAttacks::load(&layout).expect("player attack table"),
        )
        .with_player_sequences(
            nw_content::player_sequences::PlayerSequences::load(&layout)
                .expect("player sequence table"),
        )
    }

    #[test]
    #[ignore = "needs the build 25810808 content in NW_CONTENT_DIR"]
    fn the_built_tables_start_the_retail_tutorial_sword_attacks() {
        // The table `content-tool player-attacks` builds from the paks: the retail tutorial's
        // sword attacks.
        assert_retail_attacks(
            &retail_swings(
                RETAIL_TUTORIAL_SWORD_KEYS,
                crate::combat::test_support::TEST_SWORD_STANCE,
                &[],
                with_built_tables,
            ),
            &RETAIL_TUTORIAL_SWORD_ATTACKS,
        );
    }

    #[test]
    #[ignore = "needs the build 25810808 content in NW_CONTENT_DIR"]
    fn the_built_tables_start_the_retail_tutorial_great_sword_attacks_with_its_reactions() {
        // The tables `content-tool player-attacks` builds from the paks (with the chained clips
        // timed, 2026-11-12) and the mined sequences: the great sword's attacks with the six
        // retail hits played by the built reaction rows.
        assert_retail_attacks(
            &retail_swings(
                RETAIL_TUTORIAL_GREATSWORD_KEYS,
                GREATSWORD_STANCE,
                &RETAIL_TUTORIAL_GREATSWORD_HITS,
                with_built_tables,
            ),
            &RETAIL_TUTORIAL_GREATSWORD_ATTACKS,
        );
    }

    #[test]
    fn a_counter_that_starts_again_after_a_level_load_is_read() {
        /// The client's count before the open-world load (run-9 capture: 11336), then 1.
        const BEFORE_LOAD: u16 = 11_336;
        assert!(counter_is_newer(1, BEFORE_LOAD), "the count starts again");
        assert!(
            !counter_is_newer(BEFORE_LOAD - 3, BEFORE_LOAD),
            "an older copy"
        );
        assert!(counter_is_newer(0, u16::MAX), "the count wraps");
        let mut world = close_fight();
        world.attack_input(&connection(1), &message(BEFORE_LOAD, &[Key::Idle]), NOW);
        let restarted = message(1, &[Key::Press, Key::Release]);
        world.attack_input(&connection(1), &restarted, NOW + INTERVAL_MS);
        assert_eq!(
            light_through(&mut world, NOW + INTERVAL_MS).len(),
            1,
            "the attack after the load swings"
        );
    }

    #[test]
    fn an_older_copy_is_not_read_again() {
        let mut world = close_fight();
        let tap = message(5, &[Key::Press, Key::Release]);
        world.attack_input(&connection(1), &tap, NOW);
        assert_eq!(light_through(&mut world, NOW).len(), 1);
        // The next message repeats records 5 and 6 after the new record 7.
        let mut next = message(7, &[Key::Idle]);
        next.extend(tap);
        world.attack_input(&connection(1), &next, NOW + INTERVAL_MS);
        assert!(light_through(&mut world, NOW + INTERVAL_MS).is_empty());
    }

    #[test]
    fn presses_before_the_attacks_links_start_nothing_and_a_swing_out_of_reach_misses() {
        let mut world = awake_fight();
        join(&mut world, 2, MOB_X + 10.0);
        no_gear(&mut world, 2);
        let records = message(
            1,
            &[
                Key::Press,
                Key::Release,
                Key::Press,
                Key::Release,
                Key::Press,
                Key::Release,
            ],
        );
        assert!(world.attack_input(&connection(2), &records, NOW).is_empty());
        assert_eq!(
            world.player_swings.len(),
            1,
            "one attack: the others came too soon"
        );
        // The first release, four records before the newest, starts it.
        let start = NOW - 4 * u64::from(INPUT_RECORD_MS);
        assert_eq!(world.player_swings[0].started_ms, start);
        let opened = world.player_swings_due(start + light_hit_ms());
        assert!(opened.is_empty(), "it waits through its window: {opened:?}");
        assert_eq!(
            world.player_swings_due(start + window(AttackKind::Light)[1]),
            vec![Ok(AttackOutcome::Missed)],
            "and misses when it closes"
        );
    }

    /// The records of one message: a tap, holds up to `link_ms` after its release, and another
    /// tap.
    fn tap_then_tap(link_ms: u64) -> Vec<InputRecord> {
        let holds = usize::try_from(link_ms.div_ceil(u64::from(INPUT_RECORD_MS))).expect("records");
        let mut keys = vec![Key::Press, Key::Release];
        keys.extend(std::iter::repeat_n(Key::Hold, holds));
        keys.extend([Key::Press, Key::Release]);
        message(1, &keys)
    }

    /// Undying (T390): a player with gear but no weapon in the hand starts no swing: the
    /// content's empty hand has no attack, and the slayer starts none (live 2026-12-03: the
    /// loadbots' invisible sword hits).
    #[test]
    fn an_empty_hand_swings_nothing() {
        let mut world = awake_fight();
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(Gear::carried_in(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            &[],
            None,
            None,
        ));
        let results = world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        assert!(results.is_empty(), "{results:?}");
        assert!(world.player_swings.is_empty(), "no swing");
        assert!(
            through(&mut world, NOW, NOW + 2_000).is_empty(),
            "no hit"
        );
    }

    #[test]
    fn a_second_attack_in_one_message_is_too_fast() {
        let link = sword().light.expect("light").links[1];
        let mut world = awake_fight();
        let records = tap_then_tap(link.from_ms);
        assert_eq!(
            world.attack_input(&connection(1), &records, NOW),
            vec![Err(AttackRefusal::TooFast)],
            "the second light attack of the combo came in the same message"
        );
        assert_eq!(world.player_swings.len(), 1);
    }

    #[test]
    fn a_press_in_a_link_starts_the_next_combo_step_and_after_the_attack_the_first() {
        let sword = sword();
        let light = sword.light.clone().expect("light");
        let buffered = light.links[0];
        let second = sword.combo[buffered.step - 1]
            .light
            .clone()
            .expect("second light");
        let mut world = awake_fight();
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        // A press 2 records into the buffered window, released at once: the second step waits
        // for the record after the window's instant clip and attacks there (the key is no longer
        // held).
        let pressed_ms = NOW + buffered.from_ms + 2 * u64::from(INPUT_RECORD_MS);
        world.attack_input(
            &connection(1),
            &message(3, &[Key::Press, Key::Release]),
            pressed_ms + u64::from(INPUT_RECORD_MS),
        );
        assert_eq!(world.player_swings.len(), 1, "the step waits for its start");
        let due_ms =
            NOW + buffered.starts_at_ms.expect("buffered") + u64::from(BUFFERED_STEP_DELAY_MS);
        world.attack_input(&connection(1), &message(5, &[Key::Idle]), due_ms);
        let swing = world.player_swings.last().expect("second swing");
        assert_eq!(swing.attack.action, second.action);
        assert_eq!(swing.started_ms, due_ms);
        // A press before the second attack's links starts nothing...
        let second_start = swing.started_ms;
        world.attack_input(
            &connection(1),
            &message(6, &[Key::Press, Key::Release]),
            second_start + u64::from(INPUT_RECORD_MS),
        );
        assert_eq!(world.player_swings.len(), 2);
        // ...and one after it starts the stance's first step at the press.
        let after = second_start + second.length_ms + u64::from(INPUT_RECORD_MS);
        world.attack_input(
            &connection(1),
            &message(8, &[Key::Press, Key::Release]),
            after,
        );
        let third = world.player_swings.last().expect("third swing");
        assert_eq!(third.attack.action, light.action);
        assert_eq!(third.started_ms, after);
    }

    #[test]
    fn a_swing_with_no_mob_in_reach_still_swings_and_misses() {
        let mut world = awake_fight();
        join(&mut world, 2, MOB_X + 10.0);
        assert_eq!(
            swing(&mut world, 2, facing(FACING_WEST), AttackKind::Light, NOW),
            vec![Ok(AttackOutcome::Missed)]
        );
        assert_eq!(
            swing(&mut world, 7, facing(FACING_WEST), AttackKind::Light, NOW),
            vec![Err(AttackRefusal::NotInWorld)]
        );
    }

    #[test]
    fn a_swing_at_nothing_is_still_a_swing() {
        // Run 13: 34 swings at nothing went to the log as refused. The client plays them: its
        // action goes to its own state and the other players' views, attacks cost no stamina,
        // and only the hit is absent.
        /// A light attack sequence the client started in the retail newchar capture (`r1`
        /// 5051:ffff000a), and its states.
        const LIGHT_SEQUENCE: u64 = 5051;
        const LIGHT_STATES: u64 = 0xffff_000a;
        let mut world = awake_fight();
        join(&mut world, 2, MOB_X + 10.0);
        no_gear(&mut world, 2);
        let entity = world.player_by_number(2).expect("player");
        let mut records = message(1, &[Key::Press, Key::Release]);
        let press = records.last_mut().expect("the press, oldest");
        press.row_1 = Some([LIGHT_SEQUENCE, LIGHT_STATES, 0]);
        let press_counter = press.u16_after_mask;
        let _ = world.move_from_input(&connection(2), &records, NOW);
        assert!(world.attack_input(&connection(2), &records, NOW).is_empty());
        let started = world.player_swings.first().expect("a swing").started_ms;
        assert_eq!(
            world.player_swings_due(started + window(AttackKind::Light)[1]),
            vec![Ok(AttackOutcome::Missed)]
        );
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let pressed_in = crate::world::members::own_state_counter(press_counter);
        player.slayer.advance(pressed_in, NOW);
        let due = player.slayer.take_due().state.expect("the action goes out");
        assert_eq!(due.sequence, LIGHT_SEQUENCE);
        assert_eq!(due.started, Some(pressed_in));
        assert!(player.stamina.take_change().is_none(), "no stamina spent");
    }

    #[test]
    fn a_swing_turns_to_its_homing_target_and_misses_what_its_shape_does_not_reach() {
        /// 50 degrees off the facing: inside the sword homing's 60 degrees.
        const OFF_DEG: f32 = 50.0;
        let mut world = close_fight();
        assert!(matches!(
            swing(&mut world, 1, facing(FACING_WEST - OFF_DEG.to_radians()), AttackKind::Light, NOW).as_slice(),
            [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()
        ));
        assert_eq!(
            swing(
                &mut world,
                1,
                facing(FACING_EAST),
                AttackKind::Light,
                NOW + LONG_AFTER_MS
            ),
            vec![Ok(AttackOutcome::Missed)],
            "no homing to a mob behind, and the swing is in front"
        );
        // Inside the homing's 3.75 m radius, beyond the blade.
        let mut far = fight_at(MOB_X + 3.0);
        tick(&mut far, NOW);
        assert_eq!(
            swing(&mut far, 1, facing(FACING_WEST), AttackKind::Light, NOW),
            vec![Ok(AttackOutcome::Missed)],
            "the homing turns, the client moves the body: the shape does not reach"
        );
    }

    /// A world after a tick at `NOW` with the mob, at first 1 m west of player 1, lunged 4 m away
    /// behind it on the server, and where it stands now; the client still shows it in front.
    fn lunged_away() -> (SimWorld, Position) {
        const LUNGE_M: f32 = 4.0;
        let mut world = fight_at(MOB_X + 1.0);
        tick(&mut world, NOW);
        let entity = world.by_connection[&connection(1)];
        let from = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let away = Position {
            x: MOB_X - LUNGE_M,
            ..from
        };
        let away = world.mobs.lunge(mob(), away, LUNGE_M).expect("lunged");
        (world, away)
    }

    #[test]
    fn a_swing_finds_a_mob_where_it_stood_in_the_look_back() {
        // Retail confirms a melee hit up to 0.2 s back
        // (`javelin.server-melee-hit-confirmation-max-lookback-time-sec`).
        let (mut world, _) = lunged_away();
        let window = window(AttackKind::Light);
        let start = NOW - window[0];
        assert!(matches!(
            swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, start).as_slice(),
            [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()
        ));
        // Past the look-back the old place is gone.
        let (mut world, away) = lunged_away();
        let late_ms = NOW + 7 * TICK_MS;
        world
            .mob_trails
            .record(late_ms, [(mob(), away)].into_iter());
        let late = late_ms - window[0];
        assert_eq!(
            swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, late),
            vec![Ok(AttackOutcome::Missed)]
        );
    }

    /// Two mobs, at `MOB_X` and 2 m east, and player 1 between them; the targets of a light swing
    /// with the aim `aim`.
    fn two_mobs_aside(aim: Aim) -> Vec<u64> {
        let mut world = world_with_spawns(vec![test_spawn(MOB_X), test_spawn(MOB_X + 2.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 1.0);
        tick(&mut world, NOW);
        swing(&mut world, 1, aim, AttackKind::Light, NOW)
            .into_iter()
            .filter_map(|result| match result {
                Ok(AttackOutcome::Hit { target, .. }) => Some(target),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_swing_hits_every_mob_its_shape_passes() {
        // Two mobs side by side, 0.9 m apart, in front of player 1 (retail: 4 of the 84 melee
        // hits of 2026-09-18 were second targets of one swing).
        let beside = |dy: f32| VitalsSpawn {
            position: [MOB_X, 10.0 + dy, 50.0],
            ..test_spawn(MOB_X)
        };
        let mut world = world_with_spawns(vec![beside(-0.45), beside(0.45)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + SWORD_REACH_M);
        tick(&mut world, NOW);
        let mut hit: Vec<u64> = swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, NOW)
            .into_iter()
            .filter_map(|result| match result {
                Ok(AttackOutcome::Hit { target, .. }) => Some(target),
                _ => None,
            })
            .collect();
        hit.sort_unstable();
        assert_eq!(
            hit,
            vec![mob_entity(0), mob_entity(1)],
            "the second is no second attack"
        );
    }

    /// Live 2026-11-17: light swings missed mobs 2.2 to 3.7 m straight ahead; retail's lunge
    /// moved the body 1.5 to 2.9 m in and the hits landed a median 1.14 m from the mob.
    #[test]
    fn a_swing_lunges_by_its_attack_motion_from_where_it_started() {
        const START_M: f32 = 3.0;
        const LUNGE_M: f32 = 2.0;
        const LUNGE_STEP_MS: f32 = 100.0;
        let swing_with = |motion: Option<AttackMotion>| {
            let mut world = fight_at(MOB_X + START_M);
            tick(&mut world, NOW);
            let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
            attack.motion = motion;
            let start = world
                .player_by_number(1)
                .and_then(|entity| world.world.get::<Body>(entity))
                .map(|body| body.motion.position());
            world.player_swings.push(PlayerSwing {
                attacker: connection(1),
                aim: facing(FACING_WEST),
                kind: Some(AttackKind::Light),
                attack,
                started_ms: NOW,
                pressed_ms: NOW,
                hand: None,
                not_before_ms: NOW,
                hits: Vec::new(),
                swept_ms: None,
                start,
            });
            light_through(&mut world, NOW)
        };
        assert_eq!(
            swing_with(None),
            vec![Ok(AttackOutcome::Missed)],
            "the body alone stands out of reach"
        );
        let lunge = AttackMotion {
            step_ms: LUNGE_STEP_MS,
            offsets: vec![[0.0, 0.0], [0.0, LUNGE_M]],
            inherit_velocity: false,
            inherit_max_mps: None,
            decel_mps2: [0.0; 2],
        };
        assert!(
            matches!(
                swing_with(Some(lunge)).as_slice(),
                [Ok(AttackOutcome::Hit { .. })]
            ),
            "the lunge carries the swing in"
        );
    }

    /// Retail: 38 of 539 sword light hits within 1 m had the mob more than 90° off the server's
    /// facing (live 2026-11-17: swings at mobs 0.4 to 0.8 m away missed with the mob behind).
    #[test]
    fn a_mob_overlapping_the_player_is_hit_whatever_the_facing() {
        const OVERLAP_M: f32 = 0.3;
        let mut world = fight_at(MOB_X + OVERLAP_M);
        tick(&mut world, NOW);
        let away = swing(&mut world, 1, facing(-FACING_WEST), AttackKind::Light, NOW);
        assert!(
            away.iter()
                .any(|result| matches!(result, Ok(AttackOutcome::Hit { .. }))),
            "{away:?}"
        );
    }

    /// A shape whose clip names its own `DamageTableRow` hits with that row, not the attack's
    /// (Observed: the flail slam's `1H_Flail_Ability_Slam_Stagger` clip,
    /// `playermaleanims_1h_meleeattach.adb`).
    #[test]
    fn a_shape_with_its_own_damage_row_hits_with_that_row() {
        /// The shape's own row in the test player table.
        const CLIP_ROW: &str = "1H_Sword_Attack1_Clip";
        /// The coefficient of [`CLIP_ROW`]: twice the attack's row.
        const CLIP_FACTOR: f64 = 2.0;
        /// 64 x 2.0 x (1 - 0.35), rounded.
        const CLIP_HIT: u32 = 83;
        let mut world = close_fight();
        let mut source = crate::combat::test_support::test_source();
        let mut clip_row = source
            .attacks
            .iter()
            .find(|row| row.damage_id == LIGHT)
            .cloned()
            .expect("the light row");
        clip_row.damage_id = CLIP_ROW.to_owned();
        clip_row.coefficient = CLIP_FACTOR;
        source.attacks.push(clip_row);
        world.combat.data = Arc::new(test_data_of(source));
        let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        let AttackHit::Melee { shapes, .. } = &mut attack.hit else {
            panic!("a melee attack");
        };
        for shape in shapes.iter_mut() {
            shape.damage_row = Some(CLIP_ROW.to_owned());
        }
        assert_eq!(attack.damage_row, LIGHT, "the attack keeps its own row");
        world.player_swings.push(PlayerSwing {
            attacker: connection(1),
            aim: facing(FACING_WEST),
            kind: Some(AttackKind::Light),
            attack,
            started_ms: NOW,
            pressed_ms: NOW,
            hand: None,
            not_before_ms: NOW,
            hits: Vec::new(),
            swept_ms: None,
            start: None,
        });
        assert_eq!(
            light_through(&mut world, NOW),
            vec![Ok(AttackOutcome::Hit {
                target: mob(),
                amount: CLIP_HIT
            })]
        );
    }

    /// Undying: a target takes one hit per hit group of a swing, as retail's dagger C1
    /// (`[133,300]`, `[367,567]`: 2 hits on 22 of 22 targets, the second 195/204/235 ms after
    /// the first; ledger 1539314111588990986, the C1 `1185` of record 1802); shapes of one window
    /// hit once (the sword C3's 3 shapes: 1 hit on 540 of 689 targets).
    #[test]
    fn a_swing_hits_a_target_once_per_hit_group() {
        /// The second group's window, after the light's own.
        const LATER: [u64; 2] = [533, 633];
        let mut world = close_fight();
        let mut attack = sword().attack(AttackKind::Light).cloned().expect("attack");
        let AttackHit::Melee { window_ms, shapes, .. } = &mut attack.hit else {
            panic!("a melee attack");
        };
        // The attack's window spans its shapes', as the table's does.
        window_ms[1] = LATER[1];
        let first = shapes[0].clone();
        let mut later = first.clone();
        later.window_ms = LATER;
        shapes.push(first);
        shapes.push(later);
        assert_eq!(hit_groups(shapes), vec![0, 0, 1], "one window is one group");
        world.player_swings.push(PlayerSwing {
            attacker: connection(1),
            aim: facing(FACING_WEST),
            kind: Some(AttackKind::Light),
            attack,
            started_ms: NOW,
            pressed_ms: NOW,
            hand: None,
            not_before_ms: NOW,
            hits: Vec::new(),
            swept_ms: None,
            start: None,
        });
        let [open, _] = window(AttackKind::Light);
        let landed = through(&mut world, NOW + open, NOW + LATER[1]);
        assert_eq!(
            landed
                .iter()
                .filter(|result| matches!(result, Ok(AttackOutcome::Hit { .. })))
                .count(),
            2,
            "{landed:?}"
        );
    }

    /// Windows that touch are two groups (the dagger C2's `[100,233]` and `[233,333]`: 2 hits on
    /// 17 of 18 targets); windows that overlap are one (the flail heavy's `[200,267]` and
    /// `[167,267]`: 1 hit on 187 of 223).
    #[test]
    fn touching_windows_are_two_hit_groups_and_overlapping_ones_one() {
        let shape = |window_ms: [u64; 2]| MeleeShape {
            window_ms,
            shape: nw_content::player_attacks::ShapeKind::Sphere { radius_m: 1.0 },
            step_ms: 0.0,
            poses: Vec::new(),
            damage_row: None,
            condition: None,
        };
        assert_eq!(
            hit_groups(&[shape([233, 333]), shape([100, 233]), shape([100, 233])]),
            vec![1, 0, 0]
        );
        assert_eq!(hit_groups(&[shape([200, 267]), shape([167, 267])]), vec![0, 0]);
    }

    #[test]
    fn the_client_names_a_target_only_by_its_lock_and_the_server_checks_it() {
        // Retail 2026-09-18: around 84 melee hits the client sent nothing but inputs and time
        // syncs; row 3 of the input named the hit's target on the 49 hits during a lock, from
        // 734 to 799 ms before them. A lock turns the swing to its target at any angle...
        let locked = |target: u64| Aim {
            lock_target: Some(target),
            ..facing(FACING_EAST)
        };
        assert_eq!(two_mobs_aside(locked(mob_entity(0))), vec![mob_entity(0)]);
        // ...but its target must be in the homing reach.
        let mut world = world_with_spawns(vec![test_spawn(MOB_X), test_spawn(MOB_X - 6.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, MOB_X + 1.0);
        tick(&mut world, NOW);
        let far_locked = Aim {
            lock_target: Some(mob_entity(1)),
            ..facing(FACING_WEST)
        };
        assert!(
            matches!(
                swing(&mut world, 1, far_locked, AttackKind::Light, NOW).as_slice(),
                [Ok(AttackOutcome::Hit { target, .. })] if *target == mob_entity(0)
            ),
            "the far locked mob is out of reach: the homing takes the near one"
        );
        // Without a yaw, only the lock aims.
        let no_yaw = Aim::default();
        assert_eq!(two_mobs_aside(no_yaw), Vec::<u64>::new());
    }

    #[test]
    fn a_ghost_mob_in_reach_is_a_target() {
        /// In the sword's reach east of player 1 of [`border`].
        const GHOST_X: f32 = BORDER_X - 1.5 + SWORD_REACH_M;
        let mut world = border();
        world.set_ghosts(&sim_b(), vec![mob_ghost(GHOST_X, MOB_HEALTH, true)], NOW);
        assert_eq!(
            swing(&mut world, 1, facing(FACING_EAST), AttackKind::Light, NOW),
            vec![Ok(AttackOutcome::Missed)],
            "a returning mob is no target"
        );
        world.set_ghosts(&sim_b(), vec![mob_ghost(GHOST_X, MOB_HEALTH, false)], NOW);
        let results = swing(&mut world, 1, facing(FACING_EAST), AttackKind::Light, NOW);
        let [Ok(AttackOutcome::Remote(remote))] = results.as_slice() else {
            panic!("a remote hit");
        };
        assert_eq!(remote.hit.target, mob());
    }

    fn amount(hit: u32) -> f32 {
        f32::from(u16::try_from(hit).expect("small"))
    }

    /// The 2071 of a light sword hit on the mob: the config's attack rows name no damage type,
    /// and the config's armor share.
    fn light_hit_dealt(world: &SimWorld) -> DamageDealtMsg {
        let item = DamageItem {
            tag: HIT_TAG,
            amount: amount(SWORD_HIT),
            scale: (1.0 - world.combat.armor_share) as f32,
        };
        DamageDealtMsg::melee(1, mob(), item, false, false)
    }

    /// A mob's vitals row scales a hit of a damage type (`WKN*` less `ABS*`). Retail: a thrust
    /// hit on a starter sailor (`WKNThrust` 0.2) had the scale 0.8413777 where the slash hit of
    /// the same sword had 0.70114803 (own capture of 2026-09-18); the 2071 carries the armor
    /// share times that row share.
    #[test]
    fn a_mob_row_scales_a_hit_of_a_damage_type_it_is_weak_to_or_absorbs() {
        const WEAKNESS: f64 = 0.2;
        const ABSORPTION: f64 = 0.3;
        /// [`SWORD_HIT`] times 1.2 and times 0.7, rounded.
        const WEAK_HIT: u32 = 50;
        const ABSORBED_HIT: u32 = 29;
        let dealt_with = |added: f64| {
            let mut source = crate::combat::test_support::test_source();
            source.base_types[0].1.taken_by_type = vec![(HIT_TAG, added)];
            let mut world = fight();
            world.combat.data = Arc::new(test_data_of(source));
            tick(&mut world, NOW);
            world.take_messages();
            world
                .attack(&connection(1), mob(), LIGHT, NOW)
                .expect("hit");
            let dealt = messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::DamageDealt(dealt) => Some(dealt),
                    _ => None,
                })
                .expect("a 2071");
            let kept = 1.0 - world.combat.armor_share;
            (
                dealt.items,
                MOB_HEALTH - mob_health(&mut world).current(),
                kept,
            )
        };
        for (added, hit) in [(WEAKNESS, WEAK_HIT), (-ABSORPTION, ABSORBED_HIT)] {
            let (items, lost, kept) = dealt_with(added);
            assert_eq!(lost, hit, "the mob loses the scaled hit");
            assert_eq!(
                items,
                vec![DamageItem {
                    tag: HIT_TAG,
                    amount: amount(hit),
                    scale: (kept * (1.0 + added)) as f32,
                }]
            );
        }
    }

    /// Retail: 510 of 560 melee hits that could crit from behind a mob were crits; the test
    /// sword never crits from the front.
    #[test]
    fn a_hit_from_behind_a_mob_is_a_crit() {
        let mut world = fight();
        tick(&mut world, NOW);
        let dealt_from = |world: &mut SimWorld, to: nw_bus::Point, now: u64| {
            world.teleport_player(1, to, now);
            world.take_messages();
            world
                .attack(&connection(1), mob(), LIGHT, now)
                .expect("hit");
            messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::DamageDealt(dealt) => Some(dealt),
                    _ => None,
                })
                .expect("a 2071")
        };
        let at = world.mobs.get(mob()).expect("mob").position;
        let yaw = world.mobs.facing(mob()).expect("a tree mob faces");
        // One metre behind and one ahead, along its facing (-sin, cos).
        let place = |ahead: f32| nw_bus::Point {
            x: at.x - yaw.sin() * ahead,
            y: at.y + yaw.cos() * ahead,
            z: at.z,
        };
        let front = dealt_from(&mut world, place(1.0), NOW + TICK_MS);
        assert!(!front.is_crit(), "from the front: {front:?}");
        let back = dealt_from(&mut world, place(-1.0), NOW + TICK_MS + INTERVAL_MS);
        assert!(back.is_crit(), "from behind: {back:?}");
    }

    #[test]
    fn a_raised_mob_block_stops_a_hit_and_the_attacker_sees_it_resisted() {
        // All-capture sweep 2026-11-09: 3,315 of 4,586 direct player hits on a mob whose
        // damage receiver said `isBlockActive` 1 came back `Resisted` with 0 damage.
        const GUARD: MobGuard = MobGuard {
            stamina_max: 50.0,
            stamina_initial: 50.0,
            row_stamina_max: 50.0,
            row_stamina_initial: 50.0,
            tick_rate: 2.0,
            regen_per_s: 2.0,
            mitigation: 1.0,
            beast: false,
        };
        let mut world = fight();
        world.mobs.set_guard(mob(), GUARD);
        tick(&mut world, NOW);
        assert!(
            world.mobs.blocking(mob()),
            "the guarded mob raises its block"
        );
        world.take_messages();
        let before = mob_health(&mut world).current();
        world
            .attack(&connection(1), mob(), LIGHT, NOW + TICK_MS)
            .expect("hit");
        assert_eq!(
            mob_health(&mut world).current(),
            before,
            "the block stops all of it"
        );
        let dealt: Vec<DamageDealtMsg> = messages_to(&world.take_messages(), 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::DamageDealt(dealt) => Some(dealt),
                _ => None,
            })
            .collect();
        assert_eq!(dealt.len(), 1);
        assert!(dealt[0].is_resisted(), "{:?}", dealt[0]);
    }

    /// Hits study 2026-12-04: retail marked 6 of 2,054 resisted melee hits `Crit`, against
    /// 14,507 of 46,321 unblocked ones in the same ledgers; a sure crit on a raised block shows
    /// as `0x00a0`.
    #[test]
    fn a_resisted_hit_shows_no_crit() {
        let mut source = crate::combat::test_support::test_source();
        source.weapons[0].1.crit_chance = 1.0;
        let mut world = fight();
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        let guard = MobGuard::of((250, 250, 2, 0), 1).expect("a guard");
        world.mobs.set_guard(mob(), guard);
        tick(&mut world, NOW);
        assert!(world.mobs.blocking(mob()), "the guard is up");
        world.take_messages();
        world
            .attack(&connection(1), mob(), LIGHT, NOW + TICK_MS)
            .expect("hit");
        let dealt = messages_to(&world.take_messages(), 1)
            .into_iter()
            .find_map(|message| match message {
                ServerMessage::DamageDealt(dealt) => Some(dealt),
                _ => None,
            })
            .expect("a 2071");
        assert!(dealt.is_resisted(), "{dealt:?}");
        assert!(!dealt.is_crit(), "{dealt:?}");
    }

    #[test]
    fn a_large_mob_guard_shows_254_segments_and_its_first_blocked_hit_lowers_them() {
        // `Evil_Knight_Heavy_Named_DG_GreatCleave_00`: `StaminaBaseMax` 250, 2 per 0 s, x
        // `Dungeon+` 6 = 1,500; retail child 44 is 254 on its card and 250 after its first hit
        // (EXP-Glacial-Tarn interest 35, 535.163 s). A sword light's 36 x 0.4 x 0.75 = 10.8 of
        // 1,500 leaves 1,489.2, 252 of 254 segments.
        const SWORD_BLOCK_DAMAGE: f64 = 36.0;
        const LIGHT_BLOCK_MOD: f64 = 0.4;
        const DUNGEON_PLUS_STAMINA_MOD: f64 = 6.0;
        const AFTER_ONE_LIGHT: u8 = 252;
        let knight = MobGuard::of((250, 250, 2, 0), 1)
            .expect("a guard")
            .in_category(DUNGEON_PLUS_STAMINA_MOD);
        let mut source = crate::combat::test_support::test_source();
        source.weapons[0].1.block_stamina_damage = SWORD_BLOCK_DAMAGE;
        for row in &mut source.attacks {
            if row.damage_id == LIGHT {
                row.block_stamina_mod = LIGHT_BLOCK_MOD;
            }
        }
        let mut world = fight();
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        world.mobs.set_guard(mob(), knight);
        tick(&mut world, NOW);
        assert!(world.mobs.blocking(mob()), "the guard is up");
        assert_eq!(
            world.guard_segments(mob()),
            Some(nw_messages::MAX_STAMINA_SEGMENTS),
            "a full guard of 1,500 shows 254"
        );
        world
            .attack(&connection(1), mob(), LIGHT, NOW + TICK_MS)
            .expect("a hit");
        assert_eq!(world.guard_segments(mob()), Some(AFTER_ONE_LIGHT));
    }

    #[test]
    fn an_unblocked_hit_lowers_the_stamina_bar_of_a_mob_whose_grit_is_on() {
        // `Bear_Grizzly_Named_00`: 1,000 stamina of 200 segments, `BlockDamageMitigation` 0
        // (its block stops nothing); a great sword heavy's stagger, 60 x 1.85.
        const BEAR_STAMINA: f32 = 1_000.0;
        const GREAT_SWORD_STAGGER: f64 = 60.0;
        const HEAVY_STAGGER_MOD: f64 = 1.85;
        const FULL_BEAR: u8 = 200;
        /// The entity number of a player of another sim.
        const REMOTE_PLAYER: u64 = 900;
        let bear = MobGuard::of((1_000, 1_000, 0, 0), 0)
            .expect("a stamina")
            .in_vitals_categories(Some("Bear_Grizzly_Named_00,Hostile,Beast,Predator"));
        let mut source = crate::combat::test_support::test_source();
        source.weapons[0].1.stagger_damage = GREAT_SWORD_STAGGER;
        for row in &mut source.attacks {
            if row.damage_id == LIGHT {
                row.stagger_mod = HEAVY_STAGGER_MOD;
            }
        }
        let data = Arc::new(test_data_of(source));
        let stagger = (GREAT_SWORD_STAGGER * HEAVY_STAGGER_MOD) as f32;
        // A player of another sim: its sim sends the hit's stagger with it.
        let remote_hit = Hit {
            target: mob(),
            attacker: REMOTE_PLAYER,
            attacker_sim: slot("sim-b").id,
            amount: 1,
            threat: 1,
            block_stamina_milli: None,
            ranged: false,
            unblockable: false,
            power_level: 0,
            hit_stun: 0,
            stagger_milli: Hit::milli_of(stagger),
            breakout_milli: 0,
            attacker_at: None,
        };
        // The world's mobs think with the AI of its combat settings.
        let hit_bar = |ai, remote: bool| {
            let mut combat = committed().combat_settings(Arc::clone(&data), Arc::from([]), ai);
            combat.spawns = vec![test_spawn(MOB_X)].into();
            let mut world = fight_in(
                SimWorld::new(
                    crate::world::tests::settings(
                        crate::world::tests::MANY,
                        crate::world::tests::MAX_PLAYERS,
                    ),
                    crate::login::WorldIds::random(0).expect("ids"),
                    Arc::new(Flat),
                    slot("sim-a"),
                    combat,
                    Arc::default(),
                ),
                MOB_X + 2.0,
            );
            world.mobs.set_guard(mob(), bear);
            tick(&mut world, NOW);
            assert_eq!(world.guard_segments(mob()), Some(FULL_BEAR));
            if remote {
                world
                    .remote_player_hit(&remote_hit, NOW + TICK_MS)
                    .expect("a hit");
            } else {
                world
                    .attack(&connection(1), mob(), LIGHT, NOW + TICK_MS)
                    .expect("a hit");
            }
            world.guard_segments(mob())
        };
        // A beast: its grit takes 0.75 of the share.
        let lost = MobGuard::grit_loss(stagger, 0.0, nw_content::combat::GritBody::Large);
        let after_one = Some(nw_messages::stamina_segments(
            BEAR_STAMINA - lost,
            BEAR_STAMINA,
        ));
        assert_eq!(
            hit_bar(crate::combat::tests::test_stagger_mob_ai(), true),
            after_one,
            "a hit from another sim takes the stagger it carries"
        );
        assert_eq!(
            hit_bar(crate::combat::tests::test_stagger_mob_ai(), false),
            Some(nw_messages::stamina_segments(
                BEAR_STAMINA - lost,
                BEAR_STAMINA
            )),
            "its grit takes the stagger from its stamina"
        );
        assert_eq!(
            hit_bar(crate::combat::tests::test_mob_ai(), false),
            Some(FULL_BEAR),
            "a mob without the stagger keeps it"
        );
    }

    #[test]
    fn light_sword_hits_in_a_row_break_a_raised_mob_guard_and_the_next_hit_lands() {
        // The live "infinite block" (2026-11-12 16:52:21 to 16:52:34): six blocked hits 1.1 s
        // apart, because only every second swing landed. With the damned pistoleer's guard
        // (`StaminaBaseMax` 50, `StaminaBaseTickRate` 2, `StaminaTickDelay` 1) and the sword's
        // rows (`SwordT*` `BlockStaminaDamage` 36, `1H_Sword_Attack1` `BlockStaminaDmgMod` 0.4),
        // every swing of a combo landing breaks it.
        const SWORD_BLOCK_DAMAGE: f64 = 36.0;
        const LIGHT_BLOCK_MOD: f64 = 0.4;
        const PISTOLEER_GUARD: MobGuard = MobGuard {
            stamina_max: 50.0,
            stamina_initial: 50.0,
            row_stamina_max: 50.0,
            row_stamina_initial: 50.0,
            tick_rate: 2.0,
            regen_per_s: 2.0,
            mitigation: 1.0,
            beast: false,
        };
        /// Light swings of a sword combo land about this far apart (live: 0.55 s).
        const SWING_GAP_MS: u64 = 550;
        /// Hits of 10.8 stamina (0.75 of 14.4) against a regen of 1.1 per gap: the sixth
        /// empties 50.
        const HITS_TO_BREAK: usize = 6;
        let mut source = crate::combat::test_support::test_source();
        source.weapons[0].1.block_stamina_damage = SWORD_BLOCK_DAMAGE;
        for row in &mut source.attacks {
            if row.damage_id == LIGHT {
                row.block_stamina_mod = LIGHT_BLOCK_MOD;
            }
        }
        let mut world = fight();
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        world.mobs.set_guard(mob(), PISTOLEER_GUARD);
        tick(&mut world, NOW);
        assert!(world.mobs.blocking(mob()), "the guard is up");
        let full = mob_health(&mut world).current();
        let mut at = NOW;
        for hit in 1..=HITS_TO_BREAK {
            at += SWING_GAP_MS;
            tick(&mut world, at);
            world
                .attack(&connection(1), mob(), LIGHT, at)
                .expect("a hit");
            assert_eq!(
                mob_health(&mut world).current(),
                full,
                "blocked hit {hit} takes no health"
            );
            // Each blocked hit lowers the guard the mob's states show (ALC child 44).
            if hit < HITS_TO_BREAK {
                let stamina = world.mobs.guard_stamina(mob()).expect("a guard");
                assert!(
                    stamina > 0.0 && stamina < PISTOLEER_GUARD.stamina_max,
                    "after hit {hit}: {stamina}"
                );
            }
        }
        assert_eq!(
            world.mobs.guard_stamina(mob()),
            Some(0.0),
            "the breaking hit empties it"
        );
        at += SWING_GAP_MS;
        tick(&mut world, at);
        assert!(!world.mobs.blocking(mob()), "the guard broke");
        world
            .attack(&connection(1), mob(), LIGHT, at)
            .expect("a hit");
        assert!(
            mob_health(&mut world).current() < full,
            "the hit after the break lands"
        );
    }

    #[test]
    fn a_held_passive_raises_the_hit_that_fires_it_then_waits_its_cooldown() {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PASSIVE: &str = "Passive_Test_DmgOnLight";
        /// `ActivationCooldown` seconds, and the time after which it fires again.
        const COOLDOWN_S: f64 = 1.0;
        const AFTER_COOLDOWN_MS: u64 = 1_000;
        /// Between two attacks: past the attack interval, inside the cooldown.
        const NEXT_ATTACK_MS: u64 = 500;
        /// The passive's `BaseDamage`: it adds into the sum `M` of the hit formula.
        const BASE_DAMAGE: f64 = 0.5;
        /// 64 x (1 + 0.5) x (1 - 0.35) = 62.4, rounded: the formula rounds once, after the
        /// sum (package 1 combat finding), not the rounded plain hit x 1.5.
        const BOOSTED_HIT: u32 = 62;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_hit": true,
                "base_damage": BASE_DAMAGE,
                "damage_table_row": LIGHT,
                "activation_cooldown": COOLDOWN_S
            }))
            .expect("row")];
        let mut world = fight();
        let mut content = (*world.content).clone();
        // Every value of the first attribute holds the passive.
        content.attribute_bonuses = AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
        content.passive_abilities = PassiveAbilities::build(&rows, []);
        world.content = Arc::new(content);
        let dealt = |world: &mut SimWorld, at_ms: u64| {
            let before = mob_health(world).current();
            world
                .attack(&connection(1), mob(), LIGHT, at_ms)
                .expect("hit");
            before - mob_health(world).current()
        };
        let boosted = dealt(&mut world, NOW);
        let plain = dealt(&mut world, NOW + NEXT_ATTACK_MS);
        assert_eq!(plain, SWORD_HIT, "inside the cooldown: the plain hit");
        assert_eq!(boosted, BOOSTED_HIT, "BaseDamage 0.5 adds half of the base");
        assert_eq!(
            dealt(&mut world, NOW + AFTER_COOLDOWN_MS),
            boosted,
            "the cooldown ran out"
        );
    }

    #[test]
    fn a_hit_above_its_ceiling_is_clamped_and_flagged() {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PASSIVE: &str = "Passive_Test_StackedPastEveryRetailOne";
        /// A passive `BaseDamage` far past every retail modifier sum.
        const BASE_DAMAGE: f64 = 50.0;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_hit": true,
                "base_damage": BASE_DAMAGE,
                "damage_table_row": LIGHT,
            }))
            .expect("row")];
        let mut world = fight();
        let mut content = (*world.content).clone();
        content.attribute_bonuses = AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
        content.passive_abilities = PassiveAbilities::build(&rows, []);
        world.content = Arc::new(content);
        let before = mob_health(&mut world).current();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        let dealt = before - mob_health(&mut world).current();
        let unclamped = f64::from(SWORD_HIT) * (1.0 + BASE_DAMAGE);
        assert!(
            f64::from(dealt) < unclamped / 2.0,
            "clamped: {dealt} of about {unclamped}"
        );
        let rows = world.take_audit_rows(NOW);
        assert!(
            rows.iter()
                .any(|row| (row.command.as_str(), row.target.as_str())
                    == ("damage", "above_ceiling")),
            "flagged: {rows:?}"
        );
    }

    #[test]
    fn a_plain_hit_is_under_its_ceiling_and_not_flagged() {
        let mut world = fight();
        let before = mob_health(&mut world).current();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        assert_eq!(before - mob_health(&mut world).current(), SWORD_HIT);
        assert!(world.take_audit_rows(NOW).is_empty());
    }

    #[test]
    fn a_hit_sends_the_attacker_a_2071() {
        let mut world = fight();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        assert_eq!(
            messages_to(&world.take_messages(), 1),
            vec![ServerMessage::DamageDealt(light_hit_dealt(&world))]
        );
        assert!(world.take_messages().is_empty(), "taken once");
        let entity = world.by_connection[&connection(1)];
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let status = player.combat.take_change(NOW, NOW).expect("in combat");
        assert_eq!(status.in_combat, Some(true), "the hit starts the combat");
    }

    #[test]
    fn a_hit_on_an_absorbing_mob_sends_the_attacker_one_absorbed_2071() {
        /// How long the mob absorbs hits, from `NOW`.
        const ABSORB_MS: u64 = 1_000;
        let mut world = fight();
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, None, None, NOW)
            .expect("rows");
        world.mobs.absorb(mob, NOW + ABSORB_MS);
        world.attack(&connection(1), mob, LIGHT, NOW).expect("hit");
        // Retail (hits study 2026-12-04): 224 absorbed hits, none with a 1924; the weapon's own
        // tag at amount and scale 0.
        let sent = messages_to(&world.take_messages(), 1);
        let [ServerMessage::DamageDealt(hit)] = sent.as_slice() else {
            panic!("one 2071, no 1924: {sent:?}");
        };
        assert!(hit.is_absorbed());
        assert_eq!(hit.u64_c, nw_messages::facet_entity(mob));
        assert!(
            hit.items
                .iter()
                .all(|item| item.amount == 0.0 && item.scale == 0.0)
        );
        assert_eq!(
            world.mobs.health(mob),
            Some(MOB_HEALTH),
            "an absorbed hit does no damage"
        );
    }

    /// The shots and reload time of the test blunderbuss (retail `BlunderbussT2`: 2, 1.46 s).
    const BLUNDERBUSS_SHOTS: u8 = 2;
    const BLUNDERBUSS_RELOAD_MS: u64 = 1_460;
    /// The blunderbuss's `MannequinTag`.
    const BLUNDERBUSS_STANCE: &str = "2H_Ranged,Blunderbuss";

    /// The combat data of `source` with the retail stances.
    fn test_data_of(source: nw_content::combat::CombatSource) -> CombatData {
        CombatData::build(source, &CombatRows::default())
            .expect("data")
            .with_player_attacks(crate::combat::test_support::test_player_attacks())
    }

    /// [`fight_at`] `x` with player 1 wearing the kit sword, whose stats are a spread-shot weapon.
    fn shooter_at(x: f32) -> SimWorld {
        const BLUNDERBUSS: &str = "BlunderbussT2";
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            BLUNDERBUSS.to_owned(),
            WeaponRow {
                spread_shot: true,
                max_loaded_ammo: BLUNDERBUSS_SHOTS,
                reload_ms: BLUNDERBUSS_RELOAD_MS,
                stance: stance_key(BLUNDERBUSS_STANCE),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), BLUNDERBUSS.to_owned()));
        let data = test_data_of(source);
        let mut world = fight_at(x);
        world.combat = committed().combat_settings(
            Arc::new(data),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Gear::starter(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            Some(gear::tests::BACKSTORY),
        );
        world.tick_hands(NOW, SERVER_TIME);
        world
    }

    /// [`fight_at`] `x` with player 1 holding a blunderbuss in main-hand option 1 (the kit sword
    /// with spread-shot stats) and a melee weapon in option 2 (the kit staff with the test
    /// sword's stats).
    fn gun_and_blade_at(x: f32) -> SimWorld {
        const BLUNDERBUSS: &str = "BlunderbussT2";
        let mut source = crate::combat::test_support::test_source();
        let (blade, sword) = source.weapons[0].clone();
        source.weapons.push((
            BLUNDERBUSS.to_owned(),
            WeaponRow {
                spread_shot: true,
                max_loaded_ammo: BLUNDERBUSS_SHOTS,
                reload_ms: BLUNDERBUSS_RELOAD_MS,
                stance: stance_key(BLUNDERBUSS_STANCE),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), BLUNDERBUSS.to_owned()));
        source
            .item_stats
            .push((gear::tests::STAFF.to_owned(), blade));
        let data = test_data_of(source);
        let mut world = fight_at(x);
        world.combat = committed().combat_settings(
            Arc::new(data),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        let entity = world.by_connection[&connection(1)];
        let mut gear = Gear::starter(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            Some(gear::tests::BACKSTORY),
        )
        .expect("gear");
        let kits = gear::tests::kits();
        assert!(gear.add(
            kits.item(gear::tests::STAFF).expect("staff"),
            1,
            ItemReason::GmGive
        ));
        let staff = gear::instance_id(gear::tests::CHARACTER, gear::tests::STAFF);
        assert_eq!(
            gear.equip(
                0,
                slot::MAIN_HAND_OPTION_2,
                1,
                staff,
                gear::tests::none_disabled
            ),
            Ok(gear::tests::STAFF.to_owned())
        );
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        world.tick_hands(NOW, SERVER_TIME);
        tick(&mut world, NOW);
        world
    }

    /// When a tap at [`NOW`] made while the server holds the blunderbuss lands: after its hit
    /// time and the wait for a shot request.
    fn lands_at() -> u64 {
        NOW + light_hit_ms().max(SHOT_PAIR_MS)
    }

    fn drawn(world: &SimWorld) -> Option<u32> {
        let entity = world.by_connection[&connection(1)];
        world.world.get::<Player>(entity)?.gear.as_ref()?.drawn()
    }

    #[test]
    fn a_tap_with_every_weapon_sheathed_draws_the_weapon_and_the_client_is_told() {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        let gear_change = |world: &mut SimWorld| {
            world
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| player.gear.as_mut()?.take_change())
        };
        gear_change(&mut world);
        assert_eq!(drawn(&world), None, "every weapon sheathed at login");
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1));
        let hands = gear_change(&mut world)
            .and_then(|states| states.paperdoll.public)
            .and_then(|public| public.attached);
        assert_eq!(
            hands,
            Some(SlotBits::of([slot::MAIN_HAND_OPTION_1])),
            "the client is told the weapon is in the hand"
        );
    }

    #[test]
    fn a_melee_attack_with_no_shot_takes_the_melee_weapon_in_hand() {
        let mut world = gun_and_blade_at(MOB_X + SWORD_REACH_M);
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        let early = world.player_swings_due(NOW + SHOT_PAIR_MS - 1);
        assert!(early.is_empty(), "it waits for a shot request: {early:?}");
        let landed = through(&mut world, lands_at(), NOW + window(AttackKind::Light)[1]);
        assert!(
            matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
            "{landed:?}"
        );
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2));
    }

    #[test]
    fn an_attack_with_a_shot_is_the_shot() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        world.spreadshot(&connection(1), &shot(2), NOW + INPUT_RECORD_MS as u64);
        assert!(world.player_swings_due(lands_at()).is_empty());
        assert_ne!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2));
    }

    #[test]
    fn a_shot_before_the_attack_input_is_the_shot_and_nothing_switches() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        let entity = world.by_connection[&connection(1)];
        let gear_change = |world: &mut SimWorld| {
            world
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| player.gear.as_mut()?.take_change())
        };
        gear_change(&mut world);
        // The client sends the shot at the press; the release comes in a later input.
        world.spreadshot(&connection(1), &shot(2), NOW);
        let released_ms = NOW + SHOT_PAIR_MS;
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            released_ms,
        );
        assert!(
            world
                .player_swings_due(released_ms + light_hit_ms() + SHOT_PAIR_MS)
                .is_empty()
        );
        assert_ne!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2));
        // The shot's ammo change goes out; then a swing with no shot follows the client's hand.
        gear_change(&mut world);
        world.attack_input(
            &connection(1),
            &message(3, &[Key::Press, Key::Release]),
            released_ms + LONG_AFTER_MS,
        );
        world.player_swings_due(released_ms + LONG_AFTER_MS + light_hit_ms() + SHOT_PAIR_MS);
        assert_eq!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_2),
            "a swing with no shot"
        );
        assert_eq!(
            gear_change(&mut world),
            None,
            "the client is not told to switch"
        );
    }

    #[test]
    fn an_attack_with_the_gun_empty_reloads_and_swaps_nothing() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        for (frame, shot_at) in [(0, NOW), (SHOT_RECORDS, NOW + SHOT_GAP_MS)] {
            world.spreadshot(&connection(1), &shot_at_frame(2, frame), shot_at);
        }
        let empty_at = NOW + 2 * SHOT_GAP_MS;
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            empty_at,
        );
        assert!(
            world.player_swings_due(empty_at + LONG_AFTER_MS).is_empty(),
            "no swing"
        );
        assert_ne!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_2),
            "the blunderbuss stays in hand"
        );
    }

    #[test]
    fn a_shot_takes_the_spread_shot_weapon_in_hand() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        world.attack_input(
            &connection(1),
            &message(1, &[Key::Press, Key::Release]),
            NOW,
        );
        world.player_swings_due(lands_at());
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_2), "the blade");
        let later = lands_at() + SHOT_GAP_MS;
        let results = world.spreadshot(&connection(1), &shot(2), later);
        assert!(
            matches!(results.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "{results:?}"
        );
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1));
    }

    /// [`fight_at`] `x` with player 1 holding a weapon of the stance `tags` (the kit sword with
    /// that stance), with no player sequence table.
    fn caster_at(x: f32, tags: &str) -> SimWorld {
        caster_with(
            x,
            tags,
            nw_content::player_sequences::PlayerSequences::default(),
        )
    }

    /// [`caster_at`] with the player sequence table `sequences`.
    fn caster_with(
        x: f32,
        tags: &str,
        sequences: nw_content::player_sequences::PlayerSequences,
    ) -> SimWorld {
        const CASTER: &str = "CasterT2";
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            CASTER.to_owned(),
            WeaponRow {
                stance: stance_key(tags),
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), CASTER.to_owned()));
        let data = test_data_of(source).with_player_sequences(sequences);
        let mut world = fight_at(x);
        world.combat = committed().combat_settings(
            Arc::new(data),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Gear::starter(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            Some(gear::tests::BACKSTORY),
        );
        tick(&mut world, NOW);
        world
    }

    #[test]
    fn ranged_and_magic_attacks_fly_to_a_mob_far_away() {
        /// Out of every melee reach, inside every projectile's flight.
        const AWAY_M: f32 = 15.0;
        // The retail stances whose light attack is a projectile (the life staff's is Unknown).
        for tags in [
            "MagicStaff,Fire",
            "MagicGauntlet,VoidGauntlet",
            "MagicGauntlet,Ice",
            "Bow,LongBow",
            "2H_Ranged,Rifle",
        ] {
            let mut world = caster_at(MOB_X + AWAY_M, tags);
            let attack = world
                .combat
                .data
                .stance(stance_key(tags))
                .and_then(|stance| stance.attack(AttackKind::Light))
                .cloned()
                .expect("a light attack");
            let AttackHit::Projectile {
                fire_ms, flight, ..
            } = attack.hit
            else {
                panic!("{tags}: a projectile");
            };
            world.attack_input(
                &connection(1),
                &message(1, &[Key::Press, Key::Release]),
                NOW,
            );
            let fired = NOW + fire_ms.max(window_start(&attack));
            assert!(
                world.player_swings_due(fired).is_empty(),
                "{tags}: the projectile is on its way"
            );
            // The cast flies to the mob's middle on its line.
            let flight_s = flight.time_to(AWAY_M).expect("in flight");
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a flight of a few hundred ms"
            )]
            let flight_ms = (flight_s * 1_000.0) as u64;
            assert!(
                world.player_swings_due(fired + flight_ms / 2).is_empty(),
                "{tags}: still flying"
            );
            let landed = world.player_swings_due(fired + flight_ms + 1);
            assert!(
                matches!(landed.as_slice(), [Ok(AttackOutcome::Hit { target, .. })] if *target == mob()),
                "{tags}: {landed:?}"
            );
        }
        let mut world = caster_at(MOB_X + AWAY_M, "MagicGauntlet,Ice");
        let mut away = message(1, &[Key::Press, Key::Release]);
        for record in &mut away {
            record.bit_6 = Some([FACING_EAST, 0.0]);
        }
        world.attack_input(&connection(1), &away, NOW + LONG_AFTER_MS);
        assert_eq!(
            world.player_swings_due(NOW + 2 * LONG_AFTER_MS),
            vec![Ok(AttackOutcome::Missed)],
            "a cast away from the mob meets nothing"
        );
    }

    #[test]
    fn a_gun_fires_its_aimed_shot_while_aiming_and_waits_for_its_load() {
        /// The musket's stance and its aimed shot's row (`player_2h_ranged.adb`).
        const MUSKET: &str = "2H_Ranged,Rifle";
        const MUSKET_STATS: &str = "MusketT2";
        const AIMED_ROW: &str = "MusketAttack1";
        /// The aimed row hits twice as hard as the hip fire's in this test.
        const AIMED_COEFFICIENT: f64 = 2.0;
        /// One load, loaded again 1 s after the shot (`MaxLoadedAmmo`, `AutoReloadAmmoSeconds`).
        const LOADS: u8 = 1;
        const RELOAD_MS: u64 = 1_000;
        const AWAY_M: f32 = 15.0;
        let mut stances: Vec<Stance> =
            serde_json::from_str(crate::combat::test_support::TEST_PLAYER_ATTACKS)
                .expect("player attack table");
        let musket = stances
            .iter_mut()
            .find(|stance| stance.tags == MUSKET)
            .expect("the musket's stance");
        let hip = musket.light.clone().expect("the hip fire");
        musket.aimed = Some(BasicAttack {
            damage_row: AIMED_ROW.to_owned(),
            ..hip.clone()
        });
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons.push((
            MUSKET_STATS.to_owned(),
            WeaponRow {
                stance: stance_key(MUSKET),
                max_loaded_ammo: LOADS,
                reload_ms: RELOAD_MS,
                ..sword
            },
        ));
        source
            .item_stats
            .push((gear::tests::SWORD.to_owned(), MUSKET_STATS.to_owned()));
        let hip_row = source
            .attacks
            .iter()
            .find(|row| row.damage_id == hip.damage_row)
            .cloned()
            .expect("the hip fire's row");
        source.attacks.push(AttackRow {
            damage_id: AIMED_ROW.to_owned(),
            coefficient: AIMED_COEFFICIENT,
            ..hip_row
        });
        let data = CombatData::build(source, &CombatRows::default())
            .expect("data")
            .with_player_attacks(nw_content::player_attacks::PlayerAttacks::of_stances(
                stances,
            ));
        let mut world = fight_at(MOB_X + AWAY_M);
        world.combat = committed().combat_settings(
            Arc::new(data),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Gear::starter(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            Some(gear::tests::BACKSTORY),
        );
        tick(&mut world, NOW);
        let amount = |landed: Vec<Result<AttackOutcome, AttackRefusal>>| match landed.as_slice() {
            [Ok(AttackOutcome::Hit { amount, .. })] => *amount,
            other => panic!("one hit: {other:?}"),
        };
        /// Long enough for the musket bolt to reach a mob 15 m away.
        const PROJECTILE_FLIGHT_MS: u64 = 1_000;
        // The aim is held from the record before the press.
        let mut aimed = message(0, &[Key::Hold, Key::Press, Key::Release]);
        for record in &mut aimed {
            record.slots.values[AIM_VALUE] |= 1 << AIM_BIT;
        }
        let shot = |world: &mut SimWorld, fired_ms: u64| {
            let _ = world.player_swings_due(fired_ms);
            amount(world.player_swings_due(fired_ms + PROJECTILE_FLIGHT_MS))
        };
        world.attack_input(&connection(1), &aimed, NOW);
        // Retail: an aim start came with the block flag in 380 of 20,372 cases.
        assert!(
            !world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .blocking(),
            "the gun's aim is no block"
        );
        let aimed_hit = shot(&mut world, NOW + LONG_AFTER_MS);
        world.attack_input(
            &connection(1),
            &message(3, &[Key::Press, Key::Release]),
            NOW + LONG_AFTER_MS,
        );
        assert!(
            world.player_swings_due(NOW + 2 * LONG_AFTER_MS).is_empty(),
            "no load: the client reloads"
        );
        let loaded_ms = NOW + 2 * LONG_AFTER_MS;
        world.tick_hands(loaded_ms, loaded_ms);
        world.attack_input(
            &connection(1),
            &message(5, &[Key::Press, Key::Release]),
            loaded_ms,
        );
        let hip_hit = shot(&mut world, loaded_ms + LONG_AFTER_MS);
        assert!(
            aimed_hit > hip_hit,
            "the aimed row hits harder: {aimed_hit} against {hip_hit}"
        );
    }

    /// A bow or a gun of player 1 [`caster_with`] the retail sequence table, drawn by a press at
    /// [`NOW`]: its shots are those its slayer state shows.
    fn drawn_shooter(tags: &str) -> SimWorld {
        /// Out of every melee reach.
        const AWAY_M: f32 = 15.0;
        let mut world = caster_with(
            MOB_X + AWAY_M,
            tags,
            crate::combat::test_support::test_player_sequences(),
        );
        shoot_records(&mut world, &message(1, &[Key::Press, Key::Release]), NOW);
        world
    }

    /// The server reads `records` (newest first) at `at_ms` as it reads a client input: the
    /// move (which steps the slayer state), then the attack keys; then the own state of the
    /// newest record goes out.
    fn shoot_records(world: &mut SimWorld, records: &[InputRecord], at_ms: u64) {
        let _ = world.move_from_input(&connection(1), records, at_ms);
        world.attack_input(&connection(1), records, at_ms);
        let entity = world.by_connection[&connection(1)];
        let newest = records.first().expect("a record").u16_after_mask;
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        player
            .slayer
            .advance(crate::world::members::own_state_counter(newest), at_ms);
        let _ = player.slayer.take_due();
    }

    /// Undying (T390): build 0020's fire staff spam (6 bots, 60 s, clicks every 100 ms): 137
    /// shots flew and the slayer showed 111 casts (`16=33` starts), as it waited for the cast's
    /// end while the attack code re-cast at the cast's link. Every shot the attack code starts
    /// is a cast start the others see, with the held bit and without it.
    #[test]
    fn every_fire_staff_shot_of_a_spam_is_a_cast_the_others_see() {
        const STAFF: &str = "MagicStaff,Fire";
        /// The second slot's cast state (`16=33`, `player-sequences.json`).
        const CAST_STATE: u64 = 33;
        /// 10 s of clicks: one shot per cast, about 1.1 s each.
        const CLICKS: usize = 100;
        const FIRST: u16 = 10;
        for click in ["PHR", "P.R"] {
            let mut world = drawn_shooter(STAFF);
            world.player_swings.clear();
            let entity = world.by_connection[&connection(1)];
            let from_ms = NOW + LONG_AFTER_MS;
            let mut casts: Vec<u16> = Vec::new();
            let mut shots = Vec::new();
            for (key, counter) in click.repeat(CLICKS).chars().zip(FIRST..) {
                let key = match key {
                    'P' => Key::Press,
                    'H' => Key::Hold,
                    'R' => Key::Release,
                    _ => Key::Idle,
                };
                let records = message(counter, &[key]);
                let at_ms = from_ms + u64::from(counter - FIRST) * u64::from(INPUT_RECORD_MS);
                let _ = world.move_from_input(&connection(1), &records, at_ms);
                let before = world.player_swings.len();
                world.attack_input(&connection(1), &records, at_ms);
                if world.player_swings.len() > before {
                    shots.push(counter);
                }
                let mut player = world.world.get_mut::<Player>(entity).expect("player");
                player
                    .slayer
                    .advance(crate::world::members::own_state_counter(counter), at_ms);
                if let Some(slots) = player.slayer.take_due().slots
                    && slots.second.state == Some(CAST_STATE)
                    && let Some(started) = slots.second.started
                    && casts.last() != Some(&started)
                {
                    casts.push(started);
                }
            }
            assert!(shots.len() >= 8, "{click}: {shots:?}");
            // Each cast starts in its shot's record.
            let shot_states: Vec<u16> = shots
                .iter()
                .map(|counter| crate::world::members::own_state_counter(*counter))
                .collect();
            assert_eq!(casts, shot_states, "{click}: shots {shots:?}");
        }
    }

    /// One record per message from counter `first` at `from_ms`, one record time apart, with
    /// the key `key(i)` of the `i`-th and the aim held when `aimed`; the swings (action, start)
    /// that started.
    fn shots_of(
        world: &mut SimWorld,
        first: u16,
        from_ms: u64,
        count: u16,
        aimed: bool,
        key: impl Fn(u16) -> Key,
    ) -> Vec<(String, u64)> {
        for i in 0..count {
            let mut records = message(first + i, &[key(i)]);
            if aimed {
                for record in &mut records {
                    record.slots.values[AIM_VALUE] |= 1 << AIM_BIT;
                }
            }
            let at_ms = from_ms + u64::from(i) * u64::from(INPUT_RECORD_MS);
            shoot_records(world, &records, at_ms);
        }
        world
            .player_swings
            .iter()
            .map(|swing| (swing.attack.action.clone(), swing.started_ms))
            .collect()
    }

    /// Retail bow (rifle study 2026-11-20, 1,195 ledgers): 29 hip presses held 167 to 1,000 ms
    /// each sent the hip shot `16=33 18=4720` at the press, and none a melee start. Live
    /// 2026-11-20: ours read the hold as the charged attack and swung `Bow_Gunbutt` 0.27 s after
    /// the press; no arrow flew, and the swing held off the next hip shots.
    #[test]
    fn a_bow_hip_press_held_past_the_charge_shoots_its_hip_shot_with_keyboard_and_controller() {
        const BOW: &str = "Bow,LongBow";
        /// A hold of 330 ms: past the stance's 167 ms charge.
        const HOLD_RECORDS: u16 = 10;
        const FIRST: u16 = 10;
        let from_ms = NOW + LONG_AFTER_MS;
        for (device, down, hold) in [
            ("keyboard", Key::Press, Key::Hold),
            ("controller", Key::PadHold, Key::PadHold),
        ] {
            let mut world = drawn_shooter(BOW);
            let hip = world
                .combat
                .data
                .stance(stance_key(BOW))
                .and_then(|stance| stance.attack(AttackKind::Light))
                .cloned()
                .expect("the hip shot");
            let key = |i: u16| match i {
                0 => down,
                HOLD_RECORDS => Key::Release,
                _ => hold,
            };
            let swings = shots_of(&mut world, FIRST, from_ms, HOLD_RECORDS + 1, false, key);
            assert_eq!(
                swings,
                vec![(hip.action.clone(), from_ms)],
                "{device}: the hip shot at the press, no swing"
            );
        }
    }

    /// Retail musket (rifle study 2026-11-20): the first aimed shot goes out 267 ms after the
    /// aim's start; presses in the shot's reload before its `18=1716` step fire nothing; a later
    /// one waits for the next shot 1,734 ms after the shot before. Live 2026-11-20: ours fired
    /// an aimed shot every 530 ms of fast presses (22 in 11 s) while the client played one shot
    /// and its reload.
    #[test]
    fn a_musket_fires_one_aimed_shot_per_reload_however_fast_the_presses_come() {
        const MUSKET: &str = "2H_Ranged,Rifle";
        /// A press every 200 ms for 2.2 s.
        const PRESS_EVERY: u16 = 6;
        const RECORDS: u16 = 66;
        const FIRST: u16 = 10;
        let from_ms = NOW + LONG_AFTER_MS;
        for (device, down) in [("keyboard", Key::Press), ("controller", Key::PadHold)] {
            let mut world = drawn_shooter(MUSKET);
            let sequences = world
                .combat
                .data
                .player_sequences()
                .stance(stance_key(MUSKET))
                .cloned()
                .expect("the musket's sequences");
            let gap_ms = sequences.alt_fire_gap_ms.expect("the gap");
            let ready_ms = sequences.alt_fire_ready_ms.expect("the aim's ready time");
            let aimed = world
                .combat
                .data
                .stance(stance_key(MUSKET))
                .and_then(|stance| stance.aimed_attack(AttackKind::Light))
                .cloned()
                .expect("the aimed shot");
            // The aim starts in the first record (a block start presses no key), the presses
            // from the next on.
            let key = |i: u16| match i % PRESS_EVERY {
                1 => down,
                2 => Key::Release,
                _ => Key::Hold,
            };
            let swings = shots_of(&mut world, FIRST, from_ms, RECORDS, true, key);
            let starts: Vec<u64> = swings
                .iter()
                .filter(|(action, _)| *action == aimed.action)
                .map(|(_, started_ms)| *started_ms)
                .collect();
            assert_eq!(starts.len(), 2, "{device}: two shots: {swings:?}");
            let ready = from_ms + ready_ms;
            assert!(
                (ready..ready + 3 * u64::from(INPUT_RECORD_MS)).contains(&starts[0]),
                "{device}: the first once the aim is up: {} ms after it",
                starts[0] - from_ms
            );
            let gap = starts[1] - starts[0];
            assert!(
                (gap_ms..gap_ms + 2 * u64::from(INPUT_RECORD_MS)).contains(&gap),
                "{device}: the waiting press shoots at the gap: {gap} ms"
            );
        }
    }

    /// When `attack` lands at the earliest, after it starts.
    fn window_start(attack: &BasicAttack) -> u64 {
        match attack.hit {
            AttackHit::Melee { window_ms, .. } => window_ms[0],
            AttackHit::Projectile { fire_ms, .. } | AttackHit::HitScan { fire_ms, .. } => fire_ms,
        }
    }

    /// A shot of `pellets` pellets on [`mob`], whose last pellet missed.
    fn shot(pellets: usize) -> SpreadshotRequestMsg {
        const HIT: [u8; 2] = [0x00, 0x10];
        const MISS: [u8; 2] = [0xff, 0xfe];
        let mut pellets = vec![HIT; pellets];
        if let Some(last) = pellets.last_mut() {
            *last = MISS;
        }
        SpreadshotRequestMsg {
            header: FacetHeader::of(0, 1),
            frame: 0,
            flag: 1,
            seed: 0,
            origin: [MOB_X + 2.0, 0.0, 0.0],
            // Toward the mob: the shooters stand east of it. -1.0 as a half float.
            direction: [0xbc, 0x00, 0, 0, 0, 0],
            pellets,
            hits: vec![SpreadHit {
                raw_id: [0; RAW_ID_LEN],
                facet_entity: nw_messages::facet_entity(mob()),
                extra: 0,
            }],
            times: vec![0],
        }
    }

    /// The input records between two hip-fire shots: the blunderbuss hip fire's `CanTransition`
    /// marker at 0.76666665 s (`player_blunderbuss.adb`), the shortest retail gap (23 records on
    /// 5 of 56 gaps, 2026-09-18).
    const SHOT_RECORDS: u16 = 23;
    /// [`SHOT_RECORDS`] in ms.
    const SHOT_GAP_MS: u64 = SHOT_RECORDS as u64 * INPUT_RECORD_MS as u64;

    /// [`shot`] in the client's input record `frame`.
    fn shot_at_frame(pellets: usize, frame: u16) -> SpreadshotRequestMsg {
        SpreadshotRequestMsg {
            frame,
            ..shot(pellets)
        }
    }

    #[test]
    fn the_shot_gap_is_the_hip_fire_can_transition_marker_in_records() {
        let stance = crate::combat::test_support::test_player_attacks()
            .stance(stance_key(BLUNDERBUSS_STANCE))
            .cloned()
            .expect("blunderbuss stance");
        let hip_fire = stance.attack(AttackKind::Light).expect("hip fire");
        assert_eq!(hip_fire.can_transition_ms, Some(767));
        assert_eq!(shot_records(hip_fire), u64::from(SHOT_RECORDS));
    }

    #[test]
    fn the_shot_gap_is_timed_on_the_server_with_room_for_jitter() {
        let earliest = NOW + SHOT_GAP_MS - SHOT_JITTER_MS;
        let mut world = shooter_at(MOB_X + 2.0);
        let first = world.spreadshot(&connection(1), &shot_at_frame(2, 100), NOW);
        assert!(first.iter().all(Result::is_ok), "{first:?}");
        // The client's frame counter no longer counts: a frame far ahead is still too soon.
        assert_eq!(
            world
                .spreadshot(
                    &connection(1),
                    &shot_at_frame(2, 100 + 10 * SHOT_RECORDS),
                    earliest - 1
                )
                .as_slice(),
            [Err(AttackRefusal::TooFast)]
        );
        // A shot that came a little early (jitter) is still taken.
        let second = world.spreadshot(&connection(1), &shot_at_frame(2, 101), earliest);
        assert!(
            matches!(second.as_slice(), [Ok(AttackOutcome::Hit { .. })]),
            "{second:?}"
        );
    }

    #[test]
    fn more_pellets_than_the_weapon_has_are_refused() {
        let mut world = shooter_at(MOB_X + 2.0);
        assert_eq!(
            world
                .spreadshot(&connection(1), &shot(MAX_PELLETS + 1), NOW)
                .as_slice(),
            [Err(AttackRefusal::NotWeaponAttack)]
        );
        let results = world.spreadshot(&connection(1), &shot(MAX_PELLETS), NOW);
        assert_eq!(results.len(), MAX_PELLETS - 1, "eight pellets, the last missed");
    }

    #[test]
    fn a_shot_without_an_aim_is_refused() {
        let mut world = shooter_at(MOB_X + 2.0);
        let no_aim = SpreadshotRequestMsg {
            direction: [0; 6],
            ..shot(2)
        };
        assert_eq!(
            world.spreadshot(&connection(1), &no_aim, NOW).as_slice(),
            [Err(AttackRefusal::NoAim)]
        );
        // Not-a-number in x.
        let nan = SpreadshotRequestMsg {
            direction: [0x7e, 0x00, 0, 0, 0, 0],
            ..shot(2)
        };
        assert_eq!(
            world.spreadshot(&connection(1), &nan, NOW).as_slice(),
            [Err(AttackRefusal::NoAim)]
        );
    }

    #[test]
    fn a_target_must_lie_in_the_aim_cone_beyond_point_blank() {
        // The mob is 8 m west of the shooter.
        const AWAY_M: f32 = 8.0;
        let aimed = |direction: [u8; 6]| SpreadshotRequestMsg {
            direction,
            ..shot(2)
        };
        // West: on the mob.
        let mut world = shooter_at(MOB_X + AWAY_M);
        assert!(matches!(
            world.spreadshot(&connection(1), &aimed([0xbc, 0, 0, 0, 0, 0]), NOW).as_slice(),
            [Ok(AttackOutcome::Hit { .. })]
        ));
        // North-west (45 degrees off) and a little up: inside the cone.
        let mut world = shooter_at(MOB_X + AWAY_M);
        let off = [0xb9, 0xa8, 0x39, 0xa8, 0x2e, 0x66];
        assert!(matches!(
            world.spreadshot(&connection(1), &aimed(off), NOW).as_slice(),
            [Ok(AttackOutcome::Hit { .. })]
        ));
        // North (90 degrees off) and east (behind): outside.
        for away in [[0, 0, 0x3c, 0, 0, 0], [0x3c, 0, 0, 0, 0, 0]] {
            let mut world = shooter_at(MOB_X + AWAY_M);
            assert_eq!(
                world.spreadshot(&connection(1), &aimed(away), NOW).as_slice(),
                [Err(AttackRefusal::OutOfReach)]
            );
        }
        // At point-blank range the aim is not checked.
        let mut world = shooter_at(MOB_X + POINT_BLANK_M - 0.5);
        assert!(matches!(
            world
                .spreadshot(&connection(1), &aimed([0x3c, 0, 0, 0, 0, 0]), NOW)
                .as_slice(),
            [Ok(AttackOutcome::Hit { .. })]
        ));
    }

    #[test]
    fn the_aim_cone_is_three_dimensional() {
        let from = Position {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        };
        let up_high = Position {
            x: 10.0,
            y: 0.0,
            z: 10.0,
        };
        // Level aim at a target 45 degrees up: in; straight up at a target 10 m away level: out.
        assert!(in_aim_cone(from, [1.0, 0.0, 0.0], up_high));
        let level = Position { z: 0.0, ..up_high };
        assert!(!in_aim_cone(from, [0.0, 0.0, 1.0], level));
        assert_eq!(unit_aim([0.0, 3.0, 4.0]), Some([0.0, 0.6, 0.8]));
        assert_eq!(unit_aim([0.1, 0.1, 0.1]), None);
        assert_eq!(unit_aim([f32::INFINITY, 0.0, 0.0]), None);
    }

    #[test]
    fn each_pellet_that_hit_is_one_hit_after_the_answer() {
        const SIX: usize = 6;
        const EIGHT: usize = 8;
        let mut world = shooter_at(MOB_X + 2.0);
        let request = shot(SIX);
        let results = world.spreadshot(&connection(1), &request, NOW);
        assert_eq!(results.len(), SIX - 1, "the missed pellet does nothing");
        assert!(results.iter().all(|result| matches!(
            result,
            Ok(AttackOutcome::Hit { target, .. }) if *target == mob()
        )));
        let messages = messages_to(&world.take_messages(), 1);
        // The blunderbuss stance's light attack row (`Blunderbuss_Primary_Attack`).
        let expected = SpreadshotProcessedMsg {
            request,
            damage: lowercase_crc32("Blunderbuss_Primary_Attack"),
            config: SIX_PELLET_CONFIG,
        };
        let ServerMessage::SpreadshotProcessed(answer) = &messages[0] else {
            panic!("the answer comes first: {:?}", messages[0]);
        };
        // The answer does not carry the frame, origin and times, so compare its bytes.
        assert_eq!(answer.encode(), expected.encode());
        // 64 x 1.0: the held weapon's gear score against armor rating 0 lets all of it through.
        const PELLET_HIT: u32 = 64;
        const ALL_THROUGH: f32 = 1.0;
        let pellet =
            DamageDealtMsg::pellet(1, mob(), amount(PELLET_HIT), ALL_THROUGH, false, false);
        assert_eq!(
            messages[1..],
            vec![ServerMessage::DamageDealt(pellet); SIX - 1]
        );
        assert_eq!(
            world
                .spreadshot(
                    &connection(1),
                    &shot_at_frame(EIGHT, SHOT_RECORDS),
                    NOW + SHOT_GAP_MS - SHOT_JITTER_MS - 1
                )
                .as_slice(),
            [Err(AttackRefusal::TooFast)]
        );
        world.spreadshot(
            &connection(1),
            &shot_at_frame(EIGHT, SHOT_RECORDS),
            NOW + SHOT_GAP_MS,
        );
        assert!(matches!(
            &messages_to(&world.take_messages(), 1)[0],
            ServerMessage::SpreadshotProcessed(answer) if answer.config == EIGHT_PELLET_CONFIG
        ));
    }

    #[test]
    fn a_shot_without_a_spread_shot_weapon_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.spreadshot(&connection(1), &shot(1), NOW).as_slice(),
            [Err(AttackRefusal::NotWeaponAttack)]
        );
        assert!(messages_to(&world.take_messages(), 1).is_empty());
    }

    #[test]
    fn a_pellet_out_of_range_is_refused() {
        // `BlunderbussPrimaryFire_Spread`: a hit scan of 14 m.
        const SPREAD_RANGE_M: f32 = 14.0;
        let mut world = shooter_at(MOB_X + SPREAD_RANGE_M - 1.0);
        assert!(matches!(
            world.spreadshot(&connection(1), &shot(2), NOW).as_slice(),
            [Ok(AttackOutcome::Hit { .. })]
        ));
        let mut world = shooter_at(MOB_X + SPREAD_RANGE_M + 1.0);
        assert_eq!(
            world.spreadshot(&connection(1), &shot(2), NOW).as_slice(),
            [Err(AttackRefusal::OutOfReach)]
        );
    }

    #[test]
    fn a_remote_hit_sends_the_attacker_a_2071() {
        let mut world = border();
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 1.0, MOB_HEALTH, false)],
            NOW,
        );
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("remote hit");
        assert_eq!(
            messages_to(&world.take_messages(), 1),
            vec![ServerMessage::DamageDealt(light_hit_dealt(&world))]
        );
    }

    /// An input record of a player who holds the block key.
    fn block_held() -> InputRecord {
        InputRecord {
            slots: nw_messages::InputSlots {
                count: 19,
                values: vec![0, 1 << 62],
                ..nw_messages::InputSlots::default()
            },
            ..InputRecord::default()
        }
    }

    /// Ticks `world` until the mob swings at player 1: that tick's output.
    fn until_swing(world: &mut SimWorld, from_ms: u64) -> (u64, crate::world::TickOutput) {
        let mut now = from_ms;
        loop {
            let before = player_stamina(world, 1);
            let output = tick(world, now);
            if !output.mob_hits.is_empty() || player_stamina(world, 1) < before {
                return (now, output);
            }
            now += TICK_MS;
            assert!(now < from_ms + LONG_AFTER_MS, "the mob never swung");
        }
    }

    #[test]
    fn a_blocked_mob_hit_does_no_damage_and_sends_no_2218_in_the_open_world() {
        let mut world = fight();
        assert!(
            world
                .attack_input(&connection(1), &[block_held()], NOW)
                .is_empty()
        );
        let (_, output) = until_swing(&mut world, NOW);
        assert!(output.mob_hits.is_empty(), "a blocked hit did damage");
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
        let stamina = player_stamina(&mut world, 1);
        assert!(stamina < 100.0, "the block took stamina: {stamina}");
        assert!(
            messages_to(&output.messages, 1)
                .iter()
                .all(|message| !matches!(message, ServerMessage::MeleeHit(_))),
            "retail sends no 2218 in the open world"
        );
    }

    #[test]
    fn a_block_fires_the_blocked_hit_passives_of_the_blocker() {
        // `Passive_Sword_Defender_StaminaOnBlock` shape: stamina back on a blocked hit.
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PASSIVE: &str = "Passive_Test_StaminaOnBlock";
        /// `Stamina` points (an integer cell).
        const STAMINA_POINTS: i64 = 10;
        const STAMINA_BACK: f32 = 10.0;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_blocked_hit_taken": true,
                "stamina": STAMINA_POINTS
            }))
            .expect("row")];
        let stamina_after_block = |with_passive: bool| {
            let mut world = fight();
            if with_passive {
                let mut content = (*world.content).clone();
                content.attribute_bonuses =
                    AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
                content.passive_abilities = PassiveAbilities::build(&rows, []);
                world.content = Arc::new(content);
            }
            world.attack_input(&connection(1), &[block_held()], NOW);
            until_swing(&mut world, NOW);
            player_stamina(&mut world, 1)
        };
        let plain = stamina_after_block(false);
        assert!(plain < 100.0, "the block took stamina: {plain}");
        assert!(
            (stamina_after_block(true) - (plain + STAMINA_BACK).min(100.0)).abs() < 1e-3,
            "the passive gives its stamina back"
        );
    }

    /// The passive `rows` held by every player of `world` (an ability at 0 attribute points).
    fn holding(world: &mut SimWorld, rows: &[nw_content::generated::AbilityData]) {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        let mut content = (*world.content).clone();
        content.attribute_bonuses =
            AttributeBonuses::build(rows.iter().map(|row| (0, 0, row.ability_id.clone())), []);
        content.passive_abilities = PassiveAbilities::build(rows, []);
        world.content = Arc::new(content);
    }

    /// A passive that `column` fires and that gives `STAMINA_POINTS` stamina back.
    fn stamina_passive(column: &str) -> nw_content::generated::AbilityData {
        serde_json::from_value(serde_json::json!({
            "ability_id": format!("Passive_Test_{column}"),
            column: true,
            "stamina": STAMINA_POINTS
        }))
        .expect("row")
    }

    /// The stamina points of [`stamina_passive`].
    const STAMINA_POINTS: i64 = 10;
    /// What a test takes from the stamina first, so that a gain shows.
    const STAMINA_SPENT: f32 = 30.0;

    /// The stamina of player 1 of `world` after `event` with and without a passive that
    /// `column` fires, its stamina spent first.
    fn stamina_after(column: &str, event: impl Fn(&mut SimWorld)) -> (f32, f32) {
        let run = |with_passive: bool| {
            let mut world = fight();
            if with_passive {
                holding(&mut world, &[stamina_passive(column)]);
            }
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .stamina
                .blocked_hit(STAMINA_SPENT);
            event(&mut world);
            player_stamina(&mut world, 1)
        };
        (run(false), run(true))
    }

    /// `AbilityData.OnHitTakenWhileInvulnerable` (32 rows, the dodge success perks): a hit that
    /// the dodge's invulnerable time took fires it.
    #[test]
    fn a_hit_in_the_dodge_s_invulnerable_time_fires_the_dodge_success_passives() {
        const INVULNERABLE_MS: u64 = 500;
        let (plain, with) = stamina_after("on_hit_taken_while_invulnerable", |world| {
            let entity = world.player_by_number(1).expect("player");
            world
                .world
                .get_mut::<Vitals>(entity)
                .expect("vitals")
                .invulnerable_ms = Some((NOW, NOW + INVULNERABLE_MS));
            assert_eq!(
                world.defend(entity, (1, mob()), (SWORD_HIT, None), blow(0.0, false), NOW),
                None,
                "the roll takes the hit"
            );
        });
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((with - plain - back).abs() < 1e-3, "{plain} then {with}");
    }

    /// `AbilityData.OnWeaponSwap` (5 rows): a weapon key that takes the other weapon in the hand
    /// fires it; a draw with every weapon sheathed and the key of the weapon in the hand do not.
    #[test]
    fn a_weapon_swap_fires_the_swap_passives_and_a_draw_does_not() {
        let mut world = gun_and_blade_at(MOB_X + 2.0);
        let entity = world.player_by_number(1).expect("player");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let gear = player.gear.as_mut().expect("gear");
        let first = gear
            .drawn()
            .map_or(0, |drawn| drawn - slot::MAIN_HAND_OPTION_1);
        let other = 1 - first;
        let draw = |gear: &mut Gear, key| draw_by_key(gear, 1, (Some(key), false), NOW, 0);
        assert_eq!(draw(gear, first), KeyDraw::Drawn, "the weapon in the hand");
        assert_eq!(draw(gear, other), KeyDraw::Swapped);
        assert!(gear.put_away(0, None));
        assert_eq!(draw(gear, first), KeyDraw::Drawn, "from all sheathed");
        assert_eq!(draw_by_key(gear, 1, (None, false), NOW, 0), KeyDraw::NoKey);
        let (plain, with) = stamina_after("on_weapon_swap", |world| {
            let entity = world.player_by_number(1).expect("player");
            world.run_own_passives(entity, (Trigger::WeaponSwap, EventCause::default()), NOW);
        });
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((with - plain - back).abs() < 1e-3, "{plain} then {with}");
    }

    /// `AbilityData.OnUsedConsumable` (21 rows, the earring potion perks): an event of the
    /// player's own with no other side fires it, and its effects on the other side go nowhere.
    #[test]
    fn a_consumable_use_fires_the_consumable_passives() {
        let (plain, with) = stamina_after("on_used_consumable", |world| {
            let entity = world.player_by_number(1).expect("player");
            world.run_own_passives(
                entity,
                (Trigger::UsedConsumable, EventCause::default()),
                NOW,
            );
        });
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((with - plain - back).abs() < 1e-3, "{plain} then {with}");
    }

    /// The effect columns of a fired passive on the sim (`SelfApplyStatusEffect`,
    /// `OtherApplyStatusEffect`, `RemoveStatusEffects`): a hit puts its effects on the player
    /// and on the mob, and a later event takes the player's off.
    #[test]
    fn a_fired_passive_applies_its_effects_to_both_sides_and_removes_its_own() {
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const BUFF: &str = "Status_Test_PassiveBuff";
        const DEBUFF: &str = "Status_Test_PassiveDebuff";
        let mut world = fight();
        let mut content = (*world.content).clone();
        content.status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: [BUFF, DEBUFF]
                .map(|id| EffectSourceRow {
                    status_id: id.to_owned(),
                    ..EffectSourceRow::default()
                })
                .to_vec(),
            damage_types: Vec::new(),
            hit_effects: Vec::new(),
        });
        world.content = Arc::new(content);
        let rows: [nw_content::generated::AbilityData; 2] = [
            serde_json::from_value(serde_json::json!({
                "ability_id": "Passive_Test_OnHitEffects",
                "on_hit": true,
                "self_apply_status_effect": BUFF,
                "other_apply_status_effect": DEBUFF
            }))
            .expect("row"),
            serde_json::from_value(serde_json::json!({
                "ability_id": "Passive_Test_OnSwapRemove",
                "on_weapon_swap": true,
                "remove_status_effects": BUFF
            }))
            .expect("row"),
        ];
        holding(&mut world, &rows);
        let rules = world.content.status_effects.clone();
        let crc = |id: &str| rules.by_id(id).expect("rule").crc;
        let entity = world.player_by_number(1).expect("player");
        let holds = |world: &SimWorld| {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .status_effects
                .holds(crc(BUFF))
        };
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        assert!(holds(&world), "the holder's effect");
        assert!(
            world
                .mob_effects
                .get(&mob())
                .is_some_and(|effects| effects.holds(crc(DEBUFF))),
            "the effect on the mob"
        );
        world.run_own_passives(entity, (Trigger::WeaponSwap, EventCause::default()), NOW);
        assert!(!holds(&world), "removed by the second passive");
    }

    /// A passive that `trigger_cell` fires (`"column": true`, or `"ability_trigger": cell`) with
    /// `named` (its condition cell and ids), giving `STAMINA_POINTS` stamina back.
    fn named_stamina_passive(
        trigger: (&str, serde_json::Value),
        named: (&str, &str),
    ) -> nw_content::generated::AbilityData {
        let mut row = serde_json::json!({
            "ability_id": "Passive_Test_Named",
            "stamina": STAMINA_POINTS
        });
        row[trigger.0] = trigger.1;
        row[named.0] = serde_json::Value::from(named.1);
        serde_json::from_value(row).expect("row")
    }

    /// The stamina player 1 of `world` got back from its passives in `event`, its stamina spent
    /// first.
    fn stamina_back(world: &mut SimWorld, event: impl FnOnce(&mut SimWorld)) -> f32 {
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(STAMINA_SPENT);
        let before = player_stamina(world, 1);
        event(world);
        player_stamina(world, 1) - before
    }

    /// `OnStatusEffectApplied` (137 rows) with `StatusEffectBeingApplied`: retail's
    /// `Passive_Greatsword_Off_4` added its effect a median 52 ms after
    /// `Greatsword_Stance_Offense` (3,461 times). The application of the named effect fires the
    /// row; another effect's does not.
    #[test]
    fn an_applied_status_effect_fires_the_rows_that_name_it() {
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const STANCE: &str = "Greatsword_Stance_Offense";
        const OTHER: &str = "Status_Test_Other";
        let back_after = |applied: &str| {
            let mut world = fight();
            let mut content = (*world.content).clone();
            content.status_effects = StatusEffectRules::build(StatusEffectSource {
                effects: [STANCE, OTHER]
                    .map(|id| EffectSourceRow {
                        status_id: id.to_owned(),
                        ..EffectSourceRow::default()
                    })
                    .to_vec(),
                damage_types: Vec::new(),
                hit_effects: Vec::new(),
            });
            world.content = Arc::new(content);
            holding(
                &mut world,
                &[named_stamina_passive(
                    ("on_status_effect_applied", true.into()),
                    ("status_effect_being_applied", STANCE),
                )],
            );
            let rules = world.content.status_effects.clone();
            stamina_back(&mut world, |world| {
                let entity = world.player_by_number(1).expect("player");
                assert!(
                    world
                        .world
                        .get_mut::<Player>(entity)
                        .expect("player")
                        .status_effects
                        .add_by_id(&rules, applied, 1.0, 1, NOW)
                );
                world.run_applied_passives(NOW);
            })
        };
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((back_after(STANCE) - back).abs() < 1e-3, "the named effect");
        assert!(back_after(OTHER).abs() < 1e-3, "another effect");
    }

    /// `AbilityTrigger` `OnPerform` and `AfterPerform` with `AbilityList`: retail's
    /// `Status_SkillPerk_Rapier_Evade` came a median 180 ms after the press, the
    /// `AfterPerform` `Status_Perk_Musket_Traps_Haste` 1,367 ms after it. The use (or end) of
    /// a listed ability fires its row; another ability's does not.
    #[test]
    fn a_used_or_ended_ability_fires_the_rows_that_list_it() {
        const LISTED: &str = "Ability_Rapier_Evasion";
        const OTHER: &str = "Ability_Rapier_Flurry";
        for (cell, trigger) in [
            ("OnPerform", Trigger::Performed),
            ("AfterPerform", Trigger::AfterPerformed),
        ] {
            let back_after = |used: &str| {
                let mut world = fight();
                holding(
                    &mut world,
                    &[named_stamina_passive(
                        ("ability_trigger", cell.into()),
                        ("ability_list", LISTED),
                    )],
                );
                stamina_back(&mut world, |world| {
                    let entity = world.player_by_number(1).expect("player");
                    let ability = nw_formats::objectstream::lowercase_crc32(used);
                    world.performed_passives(entity, (trigger, ability), NOW);
                })
            };
            #[allow(clippy::cast_precision_loss, reason = "ten points")]
            let back = STAMINA_POINTS as f32;
            assert!((back_after(LISTED) - back).abs() < 1e-3, "{cell}: listed");
            assert!(back_after(OTHER).abs() < 1e-3, "{cell}: another ability");
        }
    }

    /// `OnHealed` (65 rows): retail's `StatusEffect_Infix_Flail_EmpoweringHeal_TrackingStacks`
    /// came a median 159 ms after the healer's 4298 `OnHealed` (583 of 679). A heal of another
    /// player fires the healer's row; a heal of itself does not.
    #[test]
    fn a_heal_of_another_player_fires_the_healers_healed_passives() {
        const PLAYER_2: u64 = 2;
        const HEALED: u32 = 50;
        let back_after = |target: u64| {
            let mut world = fight();
            join(&mut world, PLAYER_2, MOB_X + 3.0);
            holding(&mut world, &[stamina_passive("on_healed")]);
            stamina_back(&mut world, |world| {
                world.healed_passives((1, target), HEALED, NOW);
            })
        };
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((back_after(PLAYER_2) - back).abs() < 1e-3, "another player");
        assert!(back_after(1).abs() < 1e-3, "itself");
    }

    /// Undying (perks1): an `OnHealed` heal share (`HealScalingValueMultiplier`: Blessed,
    /// Savior) scales the healer's heal of another player, not of itself.
    #[test]
    fn a_healed_passives_heal_share_scales_a_heal_of_another_player() {
        const PLAYER_2: u64 = 2;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        let share: nw_content::generated::AbilityData = serde_json::from_value(serde_json::json!({
            "ability_id": "Passive_Test_HealShare",
            "on_healed": true,
            "heal_scaling_value_multiplier": 0.25
        }))
        .expect("row");
        holding(&mut world, &[share]);
        assert!((world.passive_heal_scale(1, PLAYER_2, NOW) - 1.25).abs() < 1e-9);
        assert!((world.passive_heal_scale(1, 1, NOW) - 1.0).abs() < 1e-9);
    }

    /// Undying (perks1): a hit's threat times its passives' threat scale, rounded.
    #[test]
    fn the_threat_shares_scale_a_hits_threat() {
        assert_eq!(scaled_threat(1000, 1.0), 1000);
        assert_eq!(scaled_threat(1000, 2.5), 2500);
        assert_eq!(scaled_threat(1000, 0.01), 10);
    }

    /// `AbilityData.OnCritTaken` (12 rows: `EquipLoad_CritDmgReduction_*` and the crit perks):
    /// a crit of another player fires the target's crit-taken passives, and their damage
    /// reduction lowers the hit.
    #[test]
    fn a_pvp_crit_fires_the_crit_taken_passives_of_its_target() {
        const PLAYER_2: u64 = 2;
        /// A crit on every hit.
        const CERTAIN: f64 = 1.0;
        const HALF: f64 = 0.5;
        let crits: nw_content::generated::AbilityData = serde_json::from_value(serde_json::json!({
            "ability_id": "Passive_Test_AlwaysCrit",
            "on_hit": true,
            "crit_chance": CERTAIN
        }))
        .expect("row");
        let halves: nw_content::generated::AbilityData =
            serde_json::from_value(serde_json::json!({
                "ability_id": "Passive_Test_CritTakenHalved",
                "on_crit_taken": true,
                "base_damage_reduction": HALF
            }))
            .expect("row");
        let dealt = |rows: &[nw_content::generated::AbilityData]| {
            let mut world = fight();
            join(&mut world, PLAYER_2, MOB_X + 3.0);
            flag(&mut world, 1);
            flag(&mut world, PLAYER_2);
            holding(&mut world, rows);
            match world.attack(&connection(1), PLAYER_2, LIGHT, NOW) {
                Ok(AttackOutcome::Hit { amount, .. }) => amount,
                other => panic!("a hit: {other:?}"),
            }
        };
        let crit = dealt(std::slice::from_ref(&crits));
        let halved = dealt(&[crits, halves]);
        /// The hit rounds to whole points.
        const ROUNDING: f64 = 1.0;
        assert!(
            (f64::from(halved) - f64::from(crit) * HALF).abs() <= ROUNDING,
            "{crit} halved: {halved}"
        );
    }

    #[test]
    fn a_blocked_mob_hit_sends_2218_blocked_in_the_tutorial() {
        let mut world = tutorial_fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        let (_, output) = until_swing(&mut world, NOW);
        assert!(output.mob_hits.is_empty(), "a blocked hit did damage");
        assert!(
            messages_to(&output.messages, 1)
                .contains(&ServerMessage::MeleeHit(MeleeHitMsg::on(1, true)))
        );
    }

    #[test]
    fn the_blocked_hit_that_takes_the_last_stamina_breaks_the_guard() {
        // Retail newchar 422387: the block took the last 24.265 stamina, the hit did half its
        // damage and `isBlockActive` went 0 while the key stayed held.
        const LOW_STAMINA: f32 = 1.0;
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(100.0 - LOW_STAMINA);
        world.attack_input(&connection(1), &[block_held()], NOW);
        let (now, output) = until_swing(&mut world, NOW);
        let [AttackOutcome::Hit { amount, .. }] = output.mob_hits.as_slice() else {
            panic!(
                "the broken guard lets half the hit through: {:?}",
                output.mob_hits
            );
        };
        let share = world.worn_armor_share(1, mob(), DamageCategory::Physical);
        let full = mob_hit(&world.mobs.get(mob()).expect("mob").attack, share).amount;
        assert_eq!(*amount, full / BROKEN_GUARD_DAMAGE_DIVISOR);
        assert_eq!(player_stamina(&mut world, 1), 0.0);
        let vitals = |world: &mut SimWorld| *world.world.get::<Vitals>(entity).expect("vitals");
        assert!(
            !vitals(&mut world).blocking(),
            "the block is down while the key is held"
        );
        world.attack_input(&connection(1), &[block_held()], now + TICK_MS);
        assert!(
            !vitals(&mut world).blocking(),
            "holding the key does not raise it again"
        );
        world.attack_input(&connection(1), &[InputRecord::default()], now + 2 * TICK_MS);
        world.attack_input(&connection(1), &[block_held()], now + 3 * TICK_MS);
        assert!(vitals(&mut world).blocking(), "a new press raises it");
    }

    #[test]
    fn a_projectile_passes_a_block_without_can_block_ranged_and_a_sword_halves_it() {
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        // Build 25810808 swords: `RangedBlockHealthDamageScaling` and
        // `RangedBlockStaminaDamageScaling` 0.5.
        const SWORD_SCALE: f64 = 0.5;
        let blocked = |world: &mut SimWorld, ranged: bool| {
            let entity = world.player_by_number(1).expect("player");
            world.defend(
                entity,
                (1, mob()),
                (AMOUNT, None),
                blow(BLOCK_STAMINA, ranged),
                NOW,
            )
        };
        let mut world = fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        assert_eq!(blocked(&mut world, false), None, "a swing is blocked");
        let stamina = player_stamina(&mut world, 1);
        assert_eq!(
            blocked(&mut world, true),
            Some((AMOUNT, None)),
            "the test sword cannot block a projectile"
        );
        assert!((player_stamina(&mut world, 1) - stamina).abs() < f32::EPSILON);
        let held = {
            let entity = world.player_by_number(1).expect("player");
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let gear = player.gear.insert(gear::tests::gear_with_staff());
            gear.main_weapon().expect("a weapon").0.to_owned()
        };
        let mut source = crate::combat::test_support::test_source();
        let (sword_id, sword) = source.weapons[0].clone();
        source.item_stats.push((held, sword_id));
        source.weapons[0].1 = WeaponRow {
            ranged_block: Some(RangedBlock {
                health_scale: SWORD_SCALE,
                stamina_scale: SWORD_SCALE,
            }),
            ..sword
        };
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        assert_eq!(
            blocked(&mut world, true),
            Some((AMOUNT / 2, Some(Guard::Held))),
            "half passes"
        );
        let taken = stamina - player_stamina(&mut world, 1);
        assert!((taken - BLOCK_STAMINA * SWORD_SCALE as f32).abs() < 0.01);
    }

    #[test]
    fn a_rend_lowers_the_armor_share_and_true_damage_takes_no_armor() {
        const SHARE: f64 = 0.5;
        assert!((rent_share(SHARE, 1.0, DamageCategory::Physical) - SHARE).abs() < 1e-12);
        // Armor 1 against 1 is half; 0.9 of it is 0.9 / 1.9.
        let rent = rent_share(SHARE, 0.9, DamageCategory::Elemental);
        assert!((rent - 0.9 / 1.9).abs() < 1e-12);
        assert_eq!(rent_share(SHARE, 1.0, DamageCategory::True), 0.0);
        assert_eq!(rent_share(0.0, 0.9, DamageCategory::Physical), 0.0);
    }

    /// A blockable blow of `stamina`.
    const fn blow(stamina: f32, ranged: bool) -> Blow {
        Blow {
            stamina,
            ranged,
            blockable: true,
            power_level: 0,
            hit_stun: 0,
            stagger: 0.0,
            breakout: 0.0,
            impacts: RowImpacts::NONE,
            crit: false,
        }
    }

    #[test]
    fn an_unblockable_hit_passes_a_held_block_and_takes_no_stamina() {
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        let mut world = fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        let entity = world.player_by_number(1).expect("player");
        let unblockable = Blow {
            blockable: false,
            ..blow(BLOCK_STAMINA, false)
        };
        assert_eq!(
            world.defend(entity, (1, mob()), (AMOUNT, None), unblockable, NOW),
            Some((AMOUNT, None)),
            "a boss wipe goes through the block"
        );
        assert!((player_stamina(&mut world, 1) - 100.0).abs() < f32::EPSILON);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, unblockable, NOW)
                .is_some(),
            "also from another sim"
        );
        assert_eq!(
            world.defend(
                entity,
                (1, mob()),
                (AMOUNT, None),
                blow(BLOCK_STAMINA, false),
                NOW
            ),
            None
        );
    }

    /// [`awake_fight`] with the great sword's reaction rows in every stance
    /// ([`crate::world::hit_reaction::test_support`]).
    fn reacting_fight() -> SimWorld {
        let mut world = awake_fight();
        world.combat.data = Arc::new(crate::world::hit_reaction::test_support::with_reactions(
            test_data_of(crate::combat::test_support::test_source()),
        ));
        world
    }

    /// A front hit of `power_level` that stuns for `hit_stun` frames.
    const fn shaking(power_level: u32, hit_stun: u32) -> Blow {
        Blow {
            power_level,
            hit_stun,
            ..blow(0.0, false)
        }
    }

    fn reaction_of(world: &mut SimWorld) -> Option<crate::world::hit_reaction::PlayerReaction> {
        reaction_of_player(world, 1)
    }

    #[test]
    fn a_stagger_refuses_the_attack_key_until_its_end_record() {
        // Retail newchar 2026-09-18, the great sword's `2960` of a `HitStun` 18 hit at 87,406
        // ms: the presses of records 7688 and 7693 started nothing, the press of the end record
        // 7699 (536 ms after the hit) started the press start.
        const STUN: u32 = 18;
        const REFUSED_MS: u64 = 290;
        const END_RECORD_MS: u64 = 536;
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        world.react_to_hit(entity, mob(), shaking(2, STUN), None, NOW);
        assert!(reaction_of(&mut world).is_some(), "a level 2 hit staggers");
        world.attack_input(
            &connection(1),
            &message(100, &[Key::Press, Key::Release]),
            NOW + REFUSED_MS,
        );
        assert!(world.player_swings.is_empty(), "a tap in the stagger");
        world.attack_input(
            &connection(1),
            &message(110, &[Key::Press]),
            NOW + END_RECORD_MS,
        );
        assert_eq!(reaction_of(&mut world), None, "free at its end record");
        world.attack_input(
            &connection(1),
            &message(111, &[Key::Release]),
            NOW + END_RECORD_MS + u64::from(INPUT_RECORD_MS),
        );
        assert_eq!(
            world.player_swings.len(),
            1,
            "the press of the end record attacks"
        );
    }

    #[test]
    fn a_held_block_and_a_level_0_hit_shake_nothing_and_a_guard_break_and_level_4_do() {
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        world.react_to_hit(entity, mob(), shaking(2, 18), Some(Guard::Held), NOW);
        assert_eq!(reaction_of(&mut world), None, "a held block");
        world.react_to_hit(entity, mob(), shaking(0, 18), None, NOW);
        assert_eq!(
            reaction_of(&mut world),
            None,
            "level 0: the upper body only"
        );
        world.react_to_hit(entity, mob(), shaking(0, 18), Some(Guard::Broken), NOW);
        assert_eq!(
            reaction_of(&mut world).map(|reaction| reaction.free_ms - NOW),
            // `r_B0_Break`'s marker at 500 ms, less its end record.
            Some(500 - 2 * u64::from(INPUT_RECORD_MS)),
            "a guard break"
        );
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        world.react_to_hit(entity, mob(), shaking(4, 18), None, NOW);
        assert_eq!(
            reaction_of(&mut world).map(|reaction| reaction.free_ms - NOW),
            Some(1_667 - 2 * u64::from(INPUT_RECORD_MS)),
            "a knockdown holds to its marker"
        );
    }

    #[test]
    fn a_mob_hit_that_lands_staggers_and_its_reaction_goes_on_the_wire() {
        const AMOUNT: u32 = 40;
        let mut world = reacting_fight();
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, shaking(2, 18), NOW)
                .is_some()
        );
        assert!(reaction_of(&mut world).is_some(), "the landed hit staggers");
        let entity = world.player_by_number(1).expect("player");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        player.slayer.advance(1, NOW + u64::from(INPUT_RECORD_MS));
        let state = player.slayer.take_due().state.expect("the reaction state");
        assert_eq!((state.state, state.sequence), (Some(4), 2960));
    }

    /// Undying (T390): the dryads' `Dryad_Bomb` mushroom (row `Mushroom` of
    /// `FeralShamanDamageTable`, coefficient 0) hit players for 0 and staggered them for 600 ms
    /// (0014: 3 bot taps lost in those stuns). A hit of no damage shakes nobody; a hit with
    /// damage still does.
    /// Hits study 2026-12-04: retail 3601 of a creature's shot carry `0x22` (983 of 1,089 hits
    /// in a shot-named fragment), of its melee `0x02`; a hit past the block adds `0x40`.
    #[test]
    fn a_mob_shot_s_3601_says_ranged_and_a_hit_past_the_block_says_so() {
        let flags_of = |world: &mut SimWorld, style: MobHitStyle| {
            world.take_messages();
            world.land_mob_hit(1, mob(), 40, style, NOW);
            messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::OnDamage(damage) => Some(damage.flags()),
                    _ => None,
                })
                .expect("a 3601")
        };
        let mut world = reacting_fight();
        assert_eq!(flags_of(&mut world, MobHitStyle::PLAIN), 0x0002);
        assert_eq!(flags_of(&mut world, MobHitStyle::PLAIN.fired()), 0x0022);
        let past = MobHitStyle::PLAIN.past(Some(Guard::Broken));
        assert!(past.through_block);
        assert!(!MobHitStyle::PLAIN.past(None).through_block);
    }

    #[test]
    fn a_mob_hit_of_no_damage_staggers_nobody() {
        let mut world = reacting_fight();
        let style = MobHitStyle {
            damage_scale: 0.0,
            power_level: 2,
            hit_stun: 18,
            ..MobHitStyle::PLAIN
        };
        world.land_mob_hit(1, mob(), 0, style, NOW);
        assert!(reaction_of(&mut world).is_none(), "no damage: no stagger");
        world.remote_mob_hit(1, mob(), 0, shaking(2, 18), NOW);
        assert!(
            reaction_of(&mut world).is_none(),
            "no damage from another sim: no stagger"
        );
        world.land_mob_hit(
            1,
            mob(),
            40,
            MobHitStyle {
                damage_scale: 1.0,
                ..style
            },
            NOW,
        );
        assert!(
            reaction_of(&mut world).is_some(),
            "a hit with damage staggers"
        );
    }

    /// Undying (T374): a hit long after the sim started ends on the sim clock, as the own
    /// states step (live 2026-12-03 00:25:43: the reaction never ended, no moves went out).
    #[test]
    fn a_hit_reaction_on_a_long_running_sim_ends_in_the_own_states() {
        const UP_MS: u64 = 3_000_000;
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        let late = NOW + UP_MS;
        world.react_to_hit(entity, mob(), shaking(2, 18), None, late);
        let place = Position {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        };
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        SimWorld::step_state(&mut player, place, late + u64::from(INPUT_RECORD_MS), SERVER_TIME);
        let start = player.slayer.take_due().state.expect("the reaction state");
        assert_eq!((start.state, start.sequence), (Some(4), 2960));
        SimWorld::step_state(&mut player, place, late + LONG_AFTER_MS, SERVER_TIME);
        let end = player
            .slayer
            .take_due()
            .slots
            .and_then(|slots| slots.second.state);
        // 45: the reaction's end in the second slot.
        assert_eq!(end, Some(45), "the reaction ended");
    }

    /// The fourth slot (state, start, sequence) that player 1's next own state numbered
    /// `number` at `at_ms` carries.
    fn fourth_slot(world: &mut SimWorld, number: u16, at_ms: u64) -> nw_messages::SlotChange {
        let entity = world.player_by_number(1).expect("player");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        player.slayer.advance(number, at_ms);
        player
            .slayer
            .take_due()
            .slots
            .map(|slots| slots.fourth)
            .unwrap_or_default()
    }

    #[test]
    fn a_level_0_hit_shakes_the_upper_body_in_the_fourth_slot_and_holds_nothing() {
        // Retail newchar 2026-09-18 at 94.211 s: `22=20 23=0851 24=b533` (3317) in the next own
        // state, `22=00 23=0861 24=00` 16 records later (`unarmed_r0_f`, 567 ms).
        const AMOUNT: u32 = 40;
        const SHAKE: u64 = 3317;
        const END_RECORDS: u16 = 16;
        let mut world = reacting_fight();
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, shaking(0, 0), NOW)
                .is_some()
        );
        assert!(reaction_of(&mut world).is_none(), "no full-body reaction");
        let record = u64::from(INPUT_RECORD_MS);
        let start = fourth_slot(&mut world, 1, NOW + record);
        assert_eq!(
            (start.state, start.started, start.sequence),
            (Some(0x20), Some(1), Some(SHAKE))
        );
        let before_end = NOW + u64::from(END_RECORDS - 1) * record;
        assert_ne!(
            fourth_slot(&mut world, END_RECORDS - 1, before_end).sequence,
            Some(0),
            "it plays on"
        );
        let end = fourth_slot(&mut world, END_RECORDS, NOW + 567);
        assert_eq!(
            (end.state, end.started, end.sequence),
            (Some(0), Some(END_RECORDS), Some(0))
        );
    }

    #[test]
    fn a_held_block_shakes_the_upper_body_with_the_blocks_entry() {
        // Retail newchar 2026-09-18 at 414.090 s: the great sword's blocked hit, `24=aa1d` (1898).
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        const BLOCK_SHAKE: u64 = 1898;
        let mut world = reacting_fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, blow(BLOCK_STAMINA, false), NOW)
                .is_none(),
            "the block takes the whole hit"
        );
        assert!(reaction_of(&mut world).is_none());
        let start = fourth_slot(&mut world, 1, NOW + u64::from(INPUT_RECORD_MS));
        assert_eq!(start.sequence, Some(BLOCK_SHAKE));
    }

    /// Undying (skillc): player `entity`'s place.
    fn body_at(world: &SimWorld, entity: bevy_ecs::entity::Entity) -> Position {
        world.world.get::<Body>(entity).expect("body").motion.position()
    }

    /// Undying (skillc): the players walked the floor from 2 m behind `start` to 8 m past it.
    fn walk_around(world: &mut SimWorld, start: Position) {
        for step in 0..=40 {
            #[allow(clippy::cast_precision_loss, reason = "a few steps")]
            let x = start.x - 2.0 + step as f32 / 4.0;
            world.walked_floor.walked(Position { x, ..start });
        }
    }

    /// Undying (skillc): a blow of `shaking` whose row pushes a player by `impact`.
    fn pushing(blow: Blow, impact: nw_content::combat::Impact, no_reaction: bool) -> Blow {
        Blow {
            impacts: RowImpacts {
                hit: impact,
                no_reaction,
                ..RowImpacts::NONE
            },
            ..blow
        }
    }

    #[test]
    fn a_stagger_pushes_the_player_away_by_its_rows_impact_with_its_decay() {
        use nw_content::combat::Impact;
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        let start = body_at(&world, entity);
        let impact = Impact {
            side_m: 0.0,
            away_m: 3.0,
            decay: 0.85,
        };
        // Over floor nobody walked on: no push, the reaction plays all the same.
        world.remote_mob_hit(1, mob(), 10, pushing(shaking(2, 18), impact, false), NOW);
        assert!(reaction_of(&mut world).is_some());
        assert!(world.world.get::<Player>(entity).expect("player").push.is_none());
        let mut world = reacting_fight();
        walk_around(&mut world, start);
        world.remote_mob_hit(1, mob(), 10, pushing(shaking(2, 18), impact, false), NOW);
        let push = world.world.get::<Player>(entity).expect("player").push.expect("push");
        assert!((push.to.x - (start.x + 3.0)).abs() < 1e-3, "3 m away from the mob");
        assert!(matches!(
            world.move_to(&connection(1), start, NOW + 1),
            Err(MoveError::Pushed)
        ));
        world.tick_pushes(NOW + 33);
        assert!((body_at(&world, entity).x - (start.x + 0.45)).abs() < 1e-3, "first step 15 %");
        world.tick_pushes(push.end_ms);
        assert!((body_at(&world, entity).x - (start.x + 3.0)).abs() < 1e-3);
        assert!(world.world.get::<Player>(entity).expect("player").moved);
    }

    #[test]
    fn a_no_reaction_hit_only_pushes_evenly_over_400_ms() {
        use nw_content::combat::Impact;
        let mut world = reacting_fight();
        let entity = world.player_by_number(1).expect("player");
        let start = body_at(&world, entity);
        walk_around(&mut world, start);
        let impact = Impact {
            side_m: 0.0,
            away_m: 15.0,
            decay: 1.0,
        };
        world.remote_mob_hit(1, mob(), 10, pushing(shaking(0, 0), impact, true), NOW);
        assert!(reaction_of(&mut world).is_none(), "NoReaction plays none");
        let push = world.world.get::<Player>(entity).expect("player").push.expect("push");
        assert_eq!(push.end_ms, NOW + 400);
        // The walked floor ends some 8 m on (its cells): the push stops there, short of 15 m.
        let gone = push.to.x - start.x;
        assert!(gone > 7.5 && gone < 14.0, "{gone}");
    }

    #[test]
    fn a_hit_pushes_a_mob_in_steps_and_a_pull_stops_short_of_its_source() {
        use nw_content::combat::Impact;
        let mut world = fight();
        let mob_at = world.mobs.get(mob()).expect("mob").position;
        let behind = Position {
            x: mob_at.x + 2.0,
            ..mob_at
        };
        world.push_mob(
            mob(),
            behind,
            Impact {
                side_m: 0.0,
                away_m: 2.0,
                decay: 0.8,
            },
            NOW,
        );
        world.tick_mob_pushes(NOW + 33);
        let first = world.mobs.get(mob()).expect("mob").position;
        assert!((mob_at.x - first.x - 0.4).abs() < 0.02, "first step 20 %");
        world.tick_mob_pushes(NOW + 2_000);
        let pushed = world.mobs.get(mob()).expect("mob").position;
        assert!((mob_at.x - pushed.x - 2.0).abs() < 0.02, "2 m in all");
        // Gravity Well's 7 m pull from 5 m stops 0.75 m short of the well.
        let well = Position {
            x: pushed.x + 5.0,
            ..pushed
        };
        world.push_mob(
            mob(),
            well,
            Impact {
                side_m: 0.0,
                away_m: -7.0,
                decay: 0.0,
            },
            NOW + 2_000,
        );
        world.tick_mob_pushes(NOW + 2_033);
        let pulled = world.mobs.get(mob()).expect("mob").position;
        assert!((well.x - pulled.x - 0.75).abs() < 0.02, "{pulled:?}");
    }

    #[test]
    fn a_dodge_breaks_a_reaction_out_once_the_count_reached_two_and_resets_it() {
        const AMOUNT: u32 = 10;
        let breaking = Blow {
            breakout: 1.0,
            ..shaking(2, 18)
        };
        let mut world = reacting_fight();
        world.remote_mob_hit(1, mob(), AMOUNT, breaking, NOW);
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + TICK_MS);
        assert!(
            reaction_of(&mut world).is_some(),
            "a count of 1 holds the dodge"
        );
        world.attack_input(&connection(1), &[dodge_record(false)], NOW + 2 * TICK_MS);
        world.remote_mob_hit(1, mob(), AMOUNT, breaking, NOW + 3 * TICK_MS);
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + 4 * TICK_MS);
        assert!(
            reaction_of(&mut world).is_none(),
            "a count of 2 lets the dodge break out"
        );
        let entity = world.player_by_number(1).expect("player");
        assert_eq!(
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .reaction_count,
            crate::world::hit_reaction::ReactionCount::NONE,
            "the dodge resets the count"
        );
    }

    #[test]
    fn a_mob_hit_from_another_sim_takes_the_block_here() {
        const BLOCK_STAMINA: f32 = 16.5;
        const AMOUNT: u32 = 40;
        let mut world = fight();
        world.attack_input(&connection(1), &[block_held()], NOW);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, blow(BLOCK_STAMINA, false), NOW)
                .is_none(),
            "a blocked hit takes no health"
        );
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
        assert!((player_stamina(&mut world, 1) - (100.0 - BLOCK_STAMINA)).abs() < 0.01);
        world.attack_input(&connection(1), &[InputRecord::default()], NOW + TICK_MS);
        assert!(
            world
                .remote_mob_hit(1, mob(), AMOUNT, blow(BLOCK_STAMINA, false), NOW + TICK_MS)
                .is_some(),
            "an open player takes it"
        );
        assert_eq!(
            health_of(&mut world, 1).current(),
            TEST_PLAYER_HEALTH - AMOUNT
        );
    }

    fn player_stamina(world: &mut SimWorld, number: u64) -> f32 {
        let entity = world.player_by_number(number).expect("player");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .stamina
            .current()
    }

    #[test]
    fn a_block_without_stamina_lets_the_hit_through() {
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(LETHAL as f32);
        let blocking = InputRecord {
            slots: nw_messages::InputSlots {
                count: 19,
                values: vec![0, 1 << 62],
                ..nw_messages::InputSlots::default()
            },
            ..InputRecord::default()
        };
        world.attack_input(&connection(1), &[blocking], NOW);
        let mut now = NOW;
        while now < NOW + LONG_AFTER_MS {
            let output = tick(&mut world, now);
            let messages = messages_to(&output.messages, 1);
            assert!(
                !messages.contains(&ServerMessage::MeleeHit(MeleeHitMsg::on(1, true))),
                "no block at 0 stamina"
            );
            if !output.mob_hits.is_empty() {
                assert!(health_of(&mut world, 1).current() < TEST_PLAYER_HEALTH);
                return;
            }
            now += TICK_MS;
        }
        panic!("the mob never hit");
    }

    /// The starter mystic's chest (`HeavyChest_Balanced`: 0.35 of a set).
    const CHEST: &str = "MysticArchetypeChest";
    const CHEST_STATS: &str = "HeavyChest_Balanced";
    /// The chest's physical and elemental set scales.
    const SET_SCALE: f64 = 0.874_996_5;
    const ELEMENTAL_SCALE: f64 = 0.5;
    /// The gear score of the starter kit's armor and of the level 1 mob.
    const KIT_GEAR_SCORE: u32 = 75;
    const MOB_GEAR_SCORE: u32 = 50;

    /// The fight world with player 1 in the starter kit, whose chest is [`CHEST_STATS`], against
    /// mobs of gear score [`MOB_GEAR_SCORE`]; the player's entity.
    fn armored_fight() -> (SimWorld, Entity) {
        let mut source = crate::combat::test_support::test_source();
        source.levels[0].1.gear_score = MOB_GEAR_SCORE;
        source
            .item_stats
            .push((CHEST.to_owned(), CHEST_STATS.to_owned()));
        let chest = nw_content::combat::ArmorRow {
            rating_share: 0.35,
            physical_scale: SET_SCALE,
            elemental_scale: ELEMENTAL_SCALE,
        };
        source.armors.push((CHEST_STATS.to_owned(), chest));
        let mut world = fight();
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Gear::starter(
            &gear::tests::kits(),
            gear::tests::CHARACTER,
            Some(gear::tests::BACKSTORY),
        );
        (world, entity)
    }

    /// A player's worn armor rates by its pieces (`ArmorItemDefinitions` of the kit chest,
    /// `HeavyChest_Balanced`: 0.35 of a set, physical scale 0.875) against the mob's level gear
    /// score (retail level 1: 50), physical and elemental apart; without the chest it takes
    /// nothing off.
    /// Undying (T174): the armor factor 1.0359 brings the starter pieces to the retail kept
    /// share of the tutorial sailors' hits (0.6006 against gear score 50).
    #[test]
    fn the_player_armor_factor_scales_the_worn_rating() {
        const RETAIL_FACTOR: f64 = 1.0359;
        let (mut world, _) = armored_fight();
        let plain = world.worn_armor_share(1, mob(), DamageCategory::Physical);
        world.combat.player_armor_factor = RETAIL_FACTOR;
        let scaled = world.worn_armor_share(1, mob(), DamageCategory::Physical);
        let armor = 0.35 * SET_SCALE * armor_rating(KIT_GEAR_SCORE);
        assert!((plain - armor_share(armor, MOB_GEAR_SCORE)).abs() < 1e-9);
        assert!((scaled - armor_share(armor * RETAIL_FACTOR, MOB_GEAR_SCORE)).abs() < 1e-9);
        // The four retail starter pieces (0.85 of a set): kept 0.6006.
        let four = 0.85 * SET_SCALE * armor_rating(KIT_GEAR_SCORE) * RETAIL_FACTOR;
        assert!((1.0 - armor_share(four, MOB_GEAR_SCORE) - 0.6006).abs() < 1e-4);
        let five = SET_SCALE * armor_rating(KIT_GEAR_SCORE) * RETAIL_FACTOR;
        assert!((1.0 - armor_share(five, MOB_GEAR_SCORE) - 0.5612).abs() < 1e-3);
    }

    #[test]
    fn worn_armor_takes_its_share_of_a_mob_hit() {
        let (mut world, entity) = armored_fight();
        let against = |scale: f64| {
            let armor = 0.35 * scale * armor_rating(KIT_GEAR_SCORE);
            armor_share(armor, MOB_GEAR_SCORE)
        };
        let physical = world.worn_armor_share(1, mob(), DamageCategory::Physical);
        assert!((physical - against(SET_SCALE)).abs() < 1e-9, "{physical}");
        let elemental = world.worn_armor_share(1, mob(), DamageCategory::Elemental);
        assert!((elemental - against(ELEMENTAL_SCALE)).abs() < 1e-9);
        world.world.get_mut::<Player>(entity).expect("player").gear = None;
        assert_eq!(
            world.worn_armor_share(1, mob(), DamageCategory::Physical),
            0.0
        );
    }

    /// A siege area's hit on a player takes the worn armor's share against its row's category
    /// off and carries its row's damage type and the share kept in the 3601 (a T1 barrel's
    /// `FireBarrelDropper_DoT`: `Fire`, elemental, 1,200 x 1.325); a mob takes it whole.
    #[test]
    fn a_siege_area_hit_on_a_player_takes_its_row_type_and_the_armor_share() {
        const FIRE_TAG: u8 = 9;
        const BARREL_COEFFICIENT: f64 = 1.325;
        // A tenth of the barrel's hit: the test player and the test mob hold about 1,000 health.
        const BARREL_HEALTH: f64 = 1_200.0 * BARREL_COEFFICIENT / 10.0;
        let (mut world, _) = armored_fight();
        let mut row = crate::combat::test_support::test_source().attacks[0].clone();
        row.damage_type = Some(FIRE_TAG);
        row.category = DamageCategory::Elemental;
        row.coefficient = BARREL_COEFFICIENT;
        row.affix = None;
        let style = MobHitStyle::of_area(&row);
        let kept = 1.0 - world.worn_armor_share(1, mob(), DamageCategory::Elemental);
        assert!(kept < 1.0, "the chest takes a share: {kept}");
        let expected = (BARREL_HEALTH * kept).round() as u32;
        world.take_messages();
        assert_eq!(
            world.area_hit(1, mob(), BARREL_HEALTH, Some(&style), NOW),
            Some(AttackOutcome::Hit {
                target: 1,
                amount: expected
            })
        );
        let damage: Vec<OnDamageMsg> = messages_to(&world.take_messages(), 1)
            .into_iter()
            .filter_map(|message| match message {
                ServerMessage::OnDamage(damage) => Some(damage),
                _ => None,
            })
            .collect();
        assert_eq!(damage.len(), 1, "{damage:?}");
        let item = &damage[0].items[0];
        assert_eq!(item.tag, FIRE_TAG, "the row's damage type");
        assert!((item.amount - amount(expected)).abs() < f32::EPSILON);
        assert!(
            (f64::from(item.scale) - kept).abs() < 1e-6,
            "the share kept"
        );
        let before = mob_health(&mut world).current();
        world.area_hit(mob(), 1, BARREL_HEALTH, Some(&style), NOW);
        assert_eq!(
            before - mob_health(&mut world).current(),
            BARREL_HEALTH.round() as u32,
            "a mob takes it whole"
        );
    }

    #[test]
    fn a_paced_swing_lands_after_its_hit_delay() {
        const DELAY_MS: u64 = 456;
        let mut world = fight();
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (2_500, 4_000),
            speed_mps: 5.5,
            hit_delay_ms: DELAY_MS,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &[],
            phase_two: None,
        };
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let swing = MobAttackIntent {
            mob,
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: None,
        };
        assert!(
            world
                .swings_landing(vec![swing.clone()], NOW, SERVER_TIME)
                .is_empty()
        );
        assert!(
            world
                .swings_landing(Vec::new(), NOW + DELAY_MS - 1, SERVER_TIME)
                .is_empty()
        );
        assert_eq!(
            world.swings_landing(Vec::new(), NOW + DELAY_MS, SERVER_TIME),
            [(swing, None)]
        );
        assert!(
            world
                .swings_landing(Vec::new(), NOW + DELAY_MS + 1, SERVER_TIME)
                .is_empty(),
            "once"
        );
    }

    /// A strike of the test tree's damage row (`mob_ai::test_support`) with a reach that lunges
    /// up to 2 m; its shape reaches 0.8 m in front of the body.
    fn test_strike() -> crate::mob_ai::Strike {
        use crate::mob_ai::test_support::{TEST_MOB_ROW, TEST_MOB_TABLE};
        const SHAPE_REACH_M: f32 = 0.8;
        const LUNGE_M: f32 = 2.0;
        crate::mob_ai::Strike {
            table: TEST_MOB_TABLE.to_owned(),
            row: TEST_MOB_ROW.to_owned(),
            weapon: None,
            reach: MobReach {
                lunge_max_m: LUNGE_M,
                lunge_turn_rad: std::f32::consts::PI,
                reach_m: SHAPE_REACH_M,
            },
            ranged: None,
            open_until_ms: None,
            one_hit: None,
            root_at: None,
            root_box: None,
        }
    }

    #[test]
    fn a_swing_at_a_player_out_of_reach_misses() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 10.0);
        let swing = |target, x| MobAttackIntent {
            mob: mob(),
            target,
            target_at: Position {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: Some(test_strike()),
        };
        assert!(
            world
                .mob_hits(vec![(swing(2, MOB_X + 10.0), None)], NOW)
                .is_empty(),
            "10 m away"
        );
        assert!(messages_to(&world.take_messages(), 2).is_empty());
        assert_eq!(
            world
                .mob_hits(vec![(swing(1, MOB_X + 2.0), None)], NOW)
                .len(),
            1,
            "2 m away"
        );
    }

    /// A mob's structure attack on a supply of the Preiddeu Farms defence takes the supply's
    /// health by the mob's hit after the armor of the supply's vitals level (Inferred; the test
    /// level has no armor), it hits no player, and a broken supply takes no more hits.
    #[test]
    fn a_mob_s_swing_at_a_defended_object_takes_its_health_until_it_breaks() {
        use crate::world::encounter_roots::tests::{
            SUPPLY_HEALTH, SUPPLY_LEVEL, SUPPLY_SLICE, supply_table,
        };
        let mut world = fight();
        let mut source = crate::combat::test_support::test_source();
        let level = source.levels[0].1;
        source.levels.push((SUPPLY_LEVEL, level));
        world.combat.data =
            Arc::new(CombatData::build(source, &CombatRows::default()).expect("rows"));
        world.encounter_objects = EncounterObjects::build(&supply_table());
        let at = [MOB_X + 1.0, 10.0, 50.0];
        let supply = world
            .encounter_objects
            .spawn(SUPPLY_SLICE, at, 0.0)
            .expect("supply");
        let swing = MobAttackIntent {
            mob: mob(),
            target: supply,
            target_at: Position {
                x: at[0],
                y: at[1],
                z: at[2],
            },
            mob_move: None,
            strike: Some(test_strike()),
        };
        let style = world.mob_hit_style(&swing, None, None);
        let (amount, _) = world
            .mob_hit_through(&swing, &style, 0.0)
            .expect("the mob's hit");
        assert!(amount > 0);
        assert!(
            world.mob_hits(vec![(swing.clone(), None)], NOW).is_empty(),
            "no player takes it"
        );
        assert_eq!(
            world.encounter_objects.defended_health(supply),
            Some(SUPPLY_HEALTH - amount)
        );
        let mut swings = 1;
        while world.encounter_objects.defended_place(supply).is_some() {
            world.mob_hits(vec![(swing.clone(), None)], NOW);
            swings += 1;
            assert!(swings <= SUPPLY_HEALTH / amount + 1, "it breaks");
        }
        assert_eq!(world.encounter_objects.defended_health(supply), Some(0));
        world.mob_hits(vec![(swing, None)], NOW);
        assert_eq!(world.encounter_objects.defended_health(supply), Some(0));
        assert!(
            world.encounter_objects.stands(supply),
            "it stands for its delay"
        );
    }

    /// Undying (T390): the shapes of one mob hit ([`crate::mob_ai::Strike::one_hit`]) land on
    /// a player in reach once, whichever reaches; two hits land twice; a shape out of reach that
    /// waits in its open window is dropped once another shape of its hit landed.
    #[test]
    fn the_shapes_of_one_mob_hit_land_once_and_two_hits_land_twice() {
        let swing = |one_hit, reach: Option<MobReach>, open_until_ms| MobAttackIntent {
            mob: mob(),
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: Some(crate::mob_ai::Strike {
                one_hit,
                open_until_ms,
                reach: reach.unwrap_or(test_strike().reach),
                ..test_strike()
            }),
        };
        let narrow = MobReach {
            lunge_max_m: 0.0,
            reach_m: 0.0,
            ..test_strike().reach
        };
        let mut world = fight();
        // A narrow shape out of reach that waits, then two shapes that reach: one hit.
        let shapes = vec![
            (swing(Some(1), Some(narrow), Some(NOW + 400)), None),
            (swing(Some(1), None, None), None),
            (swing(Some(1), None, None), None),
        ];
        assert_eq!(
            world.mob_hits(shapes, NOW).len(),
            1,
            "one hit of three shapes"
        );
        assert!(
            world.open_swings.is_empty(),
            "the waiting shape went with its hit"
        );
        // Two hits of the same mob (a two-hit combo: atk1, then atk2 later) land twice.
        assert_eq!(
            world
                .mob_hits(
                    vec![
                        (swing(Some(2), None, None), None),
                        (swing(Some(3), None, None), None)
                    ],
                    NOW + 1_000
                )
                .len(),
            2
        );
        // Strikes of no hit number land each.
        assert_eq!(
            world
                .mob_hits(
                    vec![
                        (swing(None, None, None), None),
                        (swing(None, None, None), None)
                    ],
                    NOW + 2_000
                )
                .len(),
            2
        );
    }

    /// Undying (T390): the dryad shaman's `Shaman_AOE_Combo` puts six spheres of radius 1.75
    /// on its root, two per hit: `atk1` ahead, `atk2` left, `atk3` right. A player 2.5 m away
    /// takes the one hit of the sphere it stands in, not three (live 0014 to 0016: three hits
    /// of 992 in one tick); 5.5 m away the far sphere's one; 7.5 m away none.
    /// Undying (T390): a box on the mob's root touches the bodies that reach into it: the black
    /// wolf's `Bite_Combo` box (0.6 by 0.8, 1.4 m ahead) and a `Mist_Path_Eruption` box (3 by 3,
    /// 11 m ahead). Judged as a sphere of half its larger size, the bite reached a body 0.75 m to
    /// its side and the eruption missed a body at its corner.
    #[test]
    fn a_box_on_a_mobs_root_hits_the_bodies_in_it() {
        // The player stands 3 m along x; the box is placed so that the body is `body` from its
        // middle, in the mob's frame as the judgement takes it.
        const AWAY_M: f32 = 3.0;
        let hits = |half: [f32; 2], body: [f32; 2]| {
            let player = Position {
                x: MOB_X + AWAY_M,
                y: 10.0,
                z: 50.0,
            };
            let mob_at = Position {
                x: MOB_X,
                y: 10.0,
                z: 50.0,
            };
            let mut world = fight_at(player.x);
            let facing = world
                .mobs
                .facing(mob())
                .unwrap_or_else(|| yaw_toward(mob_at, player));
            let (sin, cos) = facing.sin_cos();
            let (dx, dy) = (player.x - mob_at.x, player.y - mob_at.y);
            let local = [dx * cos + dy * sin, dy * cos - dx * sin];
            let swing = MobAttackIntent {
                mob: mob(),
                target: 1,
                target_at: player,
                mob_move: None,
                strike: Some(crate::mob_ai::Strike {
                    root_at: Some([local[0] - body[0], local[1] - body[1]]),
                    root_box: Some(half),
                    reach: MobReach {
                        lunge_max_m: 0.0,
                        lunge_turn_rad: 0.0,
                        reach_m: half[0].max(half[1]),
                    },
                    ..test_strike()
                }),
            };
            world.mob_hits(vec![(swing, None)], NOW).len()
        };
        const BITE: [f32; 2] = [0.3, 0.4];
        const ERUPTION: [f32; 2] = [1.5, 1.5];
        assert_eq!(hits(BITE, [0.0, 0.1]), 1, "bite, in it");
        assert_eq!(hits(BITE, [0.75, 0.0]), 0, "bite, beside");
        assert_eq!(hits(ERUPTION, [1.8, 1.9]), 1, "eruption, corner");
        assert_eq!(hits(ERUPTION, [0.0, -4.0]), 0, "eruption, short");
    }

    #[test]
    fn the_spheres_on_a_mobs_root_hit_where_they_stand() {
        const RADIUS_M: f32 = 1.75;
        const SPHERES: [(u32, [f32; 2]); 6] = [
            (1, [0.0, 2.5]),
            (1, [0.0, 5.0]),
            (2, [-2.5, 0.0]),
            (2, [-5.0, -1.0]),
            (3, [2.5, 0.0]),
            (3, [5.0, -1.0]),
        ];
        let shapes = |x: f32| {
            SPHERES
                .into_iter()
                .map(|(hit, root_at)| {
                    let swing = MobAttackIntent {
                        mob: mob(),
                        target: 1,
                        target_at: Position {
                            x,
                            y: 10.0,
                            z: 50.0,
                        },
                        mob_move: None,
                        strike: Some(crate::mob_ai::Strike {
                            one_hit: Some(hit),
                            root_at: Some(root_at),
                            reach: MobReach {
                                lunge_max_m: 0.0,
                                lunge_turn_rad: 0.0,
                                reach_m: RADIUS_M,
                            },
                            ..test_strike()
                        }),
                    };
                    (swing, None)
                })
                .collect::<Vec<_>>()
        };
        for (away_m, hits) in [(2.5, 1), (5.5, 1), (7.5, 0)] {
            let mut world = fight_at(MOB_X + away_m);
            assert_eq!(
                world.mob_hits(shapes(MOB_X + away_m), NOW).len(),
                hits,
                "{away_m} m away"
            );
        }
    }

    #[test]
    fn a_swing_reaches_a_player_who_comes_in_reach_while_its_window_is_open() {
        const OPEN_MS: u64 = 400;
        const TICK_MS: u64 = 33;
        let swing = |x| MobAttackIntent {
            mob: mob(),
            target: 1,
            target_at: Position {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: Some(crate::mob_ai::Strike {
                open_until_ms: Some(NOW + OPEN_MS),
                ..test_strike()
            }),
        };
        // The window closes before the player is in reach: one miss.
        let mut late = fight();
        join(&mut late, 2, MOB_X + 10.0);
        let far = MobAttackIntent {
            target: 2,
            ..swing(MOB_X + 10.0)
        };
        assert!(
            late.mob_hits(vec![(far, None)], NOW).is_empty(),
            "10 m away"
        );
        assert_eq!(
            late.open_swings.len(),
            1,
            "it waits while the window is open"
        );
        assert!(late.mob_hits(Vec::new(), NOW + OPEN_MS).is_empty());
        assert!(late.open_swings.is_empty(), "the window closed");
        // The same swing judged again in its window, with the target in reach then.
        let mut world = fight();
        let waiting = OpenMobSwing {
            swing: swing(MOB_X + 2.0),
            hit: None,
            since_ms: world.server_ms,
        };
        world.open_swings.push(waiting);
        assert_eq!(
            world.mob_hits(Vec::new(), NOW + TICK_MS).len(),
            1,
            "2 m away"
        );
        assert!(world.open_swings.is_empty(), "it hits once");
    }

    #[test]
    fn a_mob_with_a_reach_lunges_to_the_player_and_hits() {
        const REACH: crate::mobs::MobReach = crate::mobs::MobReach {
            lunge_max_m: 2.0,
            lunge_turn_rad: std::f32::consts::FRAC_PI_4,
            reach_m: 1.4,
        };
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (2_500, 4_000),
            speed_mps: 5.5,
            hit_delay_ms: 0,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: Some(REACH),
            moves: &[],
            phase_two: None,
        };
        // Player 1 stands 3 m east of the paced mob: out of its 1.4 m reach until it lunges.
        let mut world = fight_at(MOB_X + 3.0);
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let at = |x| Position {
            x,
            y: 10.0,
            z: 50.0,
        };
        let swing = |aimed_x| MobAttackIntent {
            mob,
            target: 1,
            target_at: at(aimed_x),
            mob_move: None,
            strike: None,
        };
        assert_eq!(
            world.mob_hits(vec![(swing(MOB_X + 3.0), None)], NOW).len(),
            1
        );
        // It lunges until a gap is left between the bodies: 0.5 + 0.4 + the gap.
        let stop_m = crate::mobs::DEFAULT_MOB_CAPSULE.radius_m
            + crate::world::hit_shape::PLAYER_CAPSULE.radius_m
            + LUNGE_GAP_M;
        let lunged = world.mobs.get_mut(mob).expect("mob").position;
        assert!((at(MOB_X + 3.0).horizontal_distance(lunged) - stop_m).abs() < 1e-3);
        // Already there, it stays: it never steps into the player.
        assert_eq!(
            world.mob_hits(vec![(swing(MOB_X + 3.0), None)], NOW).len(),
            1
        );
        let again = world.mobs.get_mut(mob).expect("mob").position;
        assert!((at(MOB_X + 3.0).horizontal_distance(again) - stop_m).abs() < 1e-3);
        // Aimed west of itself, the player east is beyond its lunge turn and behind its wedge.
        assert!(
            world
                .mob_hits(vec![(swing(MOB_X - 10.0), None)], NOW)
                .is_empty()
        );
    }

    #[test]
    fn a_swing_into_a_dodge_roll_misses() {
        let mut world = fight();
        let dodge = InputRecord {
            slots: nw_messages::InputSlots {
                count: 19,
                values: vec![0, 1 << 3],
                ..nw_messages::InputSlots::default()
            },
            ..InputRecord::default()
        };
        let mut now = NOW;
        assert!(
            world
                .attack_input(&connection(1), std::slice::from_ref(&dodge), now)
                .is_empty()
        );
        let [_, invulnerable_until] = sword().dodge_invulnerable_ms.expect("a roll");
        while now < NOW + invulnerable_until {
            let output = tick(&mut world, now);
            assert!(output.mob_hits.is_empty(), "a hit landed in the roll");
            assert!(
                messages_to(&output.messages, 1)
                    .iter()
                    .all(|message| !matches!(message, ServerMessage::MeleeHit(_)))
            );
            now += TICK_MS;
        }
        // Holding the key does not roll again; only a new press does.
        assert!(world.attack_input(&connection(1), &[dodge], now).is_empty());
        while now < NOW + LONG_AFTER_MS {
            if !tick(&mut world, now).mob_hits.is_empty() {
                return;
            }
            now += TICK_MS;
        }
        panic!("the mob never hit after the roll");
    }

    /// Retail's sword light attack (`player_sword.adb`, `1H_Melee+Sword` `Attack_Primary`):
    /// `CanDodgeCancel` 0-200 ms and from 500 ms, `CanDodgeBuffer` between.
    fn sword_light_playing(started_ms: u64) -> PlayingAttack {
        PlayingAttack {
            started_ms,
            length_ms: 1_420,
            dodge_cancel_ms: Some(vec![[0, 200], [500, 1_420]]),
            block_disabled_ms: vec![[200, 533]],
            grit: Vec::new(),
        }
    }

    fn dodge_record(held: bool) -> InputRecord {
        InputRecord {
            slots: nw_messages::InputSlots {
                count: 19,
                values: vec![0, u64::from(held) << 3],
                ..nw_messages::InputSlots::default()
            },
            ..InputRecord::default()
        }
    }

    fn stamina_of(world: &mut SimWorld) -> f32 {
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get::<Player>(entity)
            .expect("player")
            .stamina
            .current()
    }

    #[test]
    fn a_dodge_in_an_attack_waits_for_its_cancel_window_held_or_let_go_within_its_buffer() {
        let mut world = fight();
        let entity = world.player_by_number(1).expect("player");
        let attack_at = |world: &mut SimWorld, started_ms: u64| {
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .attack_playing = Some(sword_light_playing(started_ms));
        };
        attack_at(&mut world, NOW);
        let full = stamina_of(&mut world);
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + 300);
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "waits"
        );
        // Dodge study 2026-11-29: 947 retail presses let go before the window rolled there.
        world.attack_input(&connection(1), &[dodge_record(false)], NOW + 400);
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "still waits"
        );
        world.attack_input(&connection(1), &[dodge_record(false)], NOW + 520);
        assert!(
            stamina_of(&mut world) < full,
            "let go: rolled at the window"
        );
        // Held into the window, it rolls there.
        let rolled = stamina_of(&mut world);
        attack_at(&mut world, NOW + 2_000);
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + 2_300);
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + 2_520);
        assert!(stamina_of(&mut world) < rolled, "rolled at the window");
        // Let go and no window within the buffer: the press is gone.
        let rolled = stamina_of(&mut world);
        attack_at(&mut world, NOW + 4_000);
        world.attack_input(&connection(1), &[dodge_record(false)], NOW + 4_200);
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + 4_210);
        world.attack_input(&connection(1), &[dodge_record(false)], NOW + 4_250);
        attack_at(&mut world, NOW + 4_210 + DODGE_BUFFER_MS);
        world.attack_input(
            &connection(1),
            &[dodge_record(false)],
            NOW + 4_510 + DODGE_BUFFER_MS,
        );
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .attack_playing = None;
        world.attack_input(
            &connection(1),
            &[dodge_record(false)],
            NOW + 4_600 + DODGE_BUFFER_MS,
        );
        assert!(
            (stamina_of(&mut world) - rolled).abs() < f32::EPSILON,
            "past the buffer: no roll"
        );
    }

    #[test]
    fn a_stunned_player_cannot_block_or_dodge_and_a_rooted_one_only_blocks() {
        use nw_content::status_effects::{EffectSourceRow, StatusEffectRules, StatusEffectSource};
        const STUN: &str = "AI_Stun_2sec";
        const ROOT: &str = "AI_Isabella_Solo_Root";
        let mut world = fight();
        let mut content = (*world.content).clone();
        let control = |control: Control, id: &str| EffectSourceRow {
            status_id: id.to_owned(),
            control,
            ..EffectSourceRow::default()
        };
        content.status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: vec![
                control(
                    Control {
                        stunned: true,
                        ..Control::default()
                    },
                    STUN,
                ),
                control(
                    Control {
                        no_dodge: true,
                        ..Control::default()
                    },
                    ROOT,
                ),
            ],
            damage_types: Vec::new(),
            hit_effects: Vec::new(),
        });
        world.content = Arc::new(content);
        let rules = world.content.status_effects.clone();
        let entity = world.player_by_number(1).expect("player");
        let hold = |world: &mut SimWorld, id: &str, held: bool| {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let crc = rules.by_id(id).expect("rule").crc;
            if held {
                assert!(player.status_effects.add_by_id(&rules, id, 1.0, 1, NOW));
            } else {
                player.status_effects.remove(crc);
            }
        };
        let vitals = |world: &mut SimWorld| *world.world.get::<Vitals>(entity).expect("vitals");
        hold(&mut world, STUN, true);
        let full = stamina_of(&mut world);
        world.attack_input(&connection(1), &[block_held()], NOW);
        assert!(
            !vitals(&mut world).blocking(),
            "a stun keeps the block down"
        );
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + TICK_MS);
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "no dodge"
        );
        hold(&mut world, STUN, false);
        hold(&mut world, ROOT, true);
        world.attack_input(&connection(1), &[InputRecord::default()], NOW + 2 * TICK_MS);
        world.attack_input(&connection(1), &[block_held()], NOW + 3 * TICK_MS);
        assert!(vitals(&mut world).blocking(), "a root lets the block up");
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + 4 * TICK_MS);
        assert!(
            (stamina_of(&mut world) - full).abs() < f32::EPSILON,
            "but no dodge"
        );
        hold(&mut world, ROOT, false);
        world.attack_input(&connection(1), &[dodge_record(false)], NOW + 5 * TICK_MS);
        world.attack_input(&connection(1), &[dodge_record(true)], NOW + 6 * TICK_MS);
        assert!(stamina_of(&mut world) < full, "free again: it rolls");
    }

    #[test]
    fn a_dodge_is_free_in_the_cancel_windows_and_after_the_attack() {
        let playing = sword_light_playing(NOW);
        // Retail: taken at 17, 566 and 1182 ms.
        for elapsed in [17, 566, 1_182, 1_500] {
            assert!(playing.dodge_free(NOW + elapsed), "{elapsed} ms");
        }
        for elapsed in [252, 400, 414] {
            assert!(!playing.dodge_free(NOW + elapsed), "{elapsed} ms");
        }
        let unmarked = PlayingAttack {
            dodge_cancel_ms: None,
            ..sword_light_playing(NOW)
        };
        assert!(unmarked.dodge_free(NOW + 300));
        // The sword light attack's `BlockDisabled` is 200-533 ms.
        assert!(!playing.block_disabled(NOW + 150));
        assert!(playing.block_disabled(NOW + 300));
        assert!(!playing.block_disabled(NOW + 533));
    }

    #[test]
    fn a_mob_hit_sends_the_player_a_3601() {
        let mut world = fight();
        let mut now = NOW;
        loop {
            let output = tick(&mut world, now);
            if let Some(AttackOutcome::Hit {
                target,
                amount: hit,
            }) = output.mob_hits.first()
            {
                assert_eq!(*target, 1);
                let messages = messages_to(&output.messages, 1);
                assert!(
                    messages.iter().any(|message| matches!(
                        message,
                        ServerMessage::OnDamage(damage)
                            if damage.items[0].amount == amount(*hit)
                                && damage.u64_c == nw_messages::facet_entity(mob())
                    )),
                    "{messages:?}"
                );
                assert!(
                    messages
                        .iter()
                        .all(|message| !matches!(message, ServerMessage::MeleeHit(_))),
                    "retail sends no 2218 in the open world: {messages:?}"
                );
                return;
            }
            now += TICK_MS;
            assert!(now < NOW + LONG_AFTER_MS, "the mob never hit");
        }
    }

    #[test]
    fn a_mob_hit_sends_2218_unblocked_in_the_tutorial() {
        let mut world = tutorial_fight();
        let (_, output) = until_swing(&mut world, NOW);
        assert_eq!(output.mob_hits.len(), 1);
        assert!(
            messages_to(&output.messages, 1)
                .contains(&ServerMessage::MeleeHit(MeleeHitMsg::on(1, false)))
        );
    }

    /// The damage table, rows and weapon of the test paces: the plain swing (slash, block mod
    /// 0.2), a hit of half its coefficient, and a hit with a half fire affix.
    const BOSS_TABLE: &str = "BossDamageTable";
    const BOSS_WEAPON: &str = "BossSword";
    const BOSS_ATTACK: crate::mobs::PaceAttack = crate::mobs::PaceAttack {
        table: BOSS_TABLE,
        row: "Boss_Swing",
        weapon: BOSS_WEAPON,
    };
    /// `DamageTypeData`: Slash 4, Fire 9.
    const SLASH: u8 = 4;
    const FIRE: u8 = 9;

    /// [`fight`] with the rows of [`BOSS_ATTACK`]: its weapon's `BlockStaminaDamage`
    /// `block_damage` and the player's sword's `BlockStability` `stability`.
    fn boss_rows_fight(block_damage: f64, stability: f64) -> SimWorld {
        let mut source = crate::combat::test_support::test_source();
        let sword = source.weapons[0].1;
        source.weapons[0].1 = WeaponRow {
            block_stability: stability,
            ..sword
        };
        source.weapons.push((
            BOSS_WEAPON.to_owned(),
            WeaponRow {
                block_stamina_damage: block_damage,
                ..sword
            },
        ));
        source
            .item_stats
            .push((BOSS_WEAPON.to_owned(), BOSS_WEAPON.to_owned()));
        for (row, coefficient, affix) in [
            ("Boss_Swing", 1.0, None),
            ("Boss_Half", 0.5, None),
            (
                "Boss_Fire",
                1.0,
                Some(nw_content::combat::AffixDamage {
                    share: 0.5,
                    damage_type: FIRE,
                }),
            ),
        ] {
            source.attacks.push(nw_content::combat::AttackRow {
                damage_id: row.to_owned(),
                coefficient,
                can_crit: false,
                threat: 0,
                damage_type: Some(SLASH),
                table: BOSS_TABLE.to_owned(),
                block_stamina_mod: 0.2,
                blockable: true,
                category: DamageCategory::Physical,
                affix,
                backstab: true,
                headshot: true,
                rune_charge: nw_content::combat::RuneChargeRow::default(),
                power_level: 0,
                hit_stun: 0,
                creature_hit_stun: 0,
                creature_power_level: 0,
                stagger_mod: 0.0,
                stun_breakout: 0.0,
                impacts: nw_content::combat::RowImpacts::NONE,
            });
        }
        let mut world = fight();
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        world
    }

    /// A fight with a boss beside player 1: one move of two hits, the second of half the
    /// coefficient, and a second phase with double damage whose move's row has a fire half.
    fn boss_fight() -> (SimWorld, u64, MobAttackIntent) {
        const HITS: [MoveHit; 2] = [
            MoveHit {
                at_ms: 300,
                row: "Boss_Swing",
            },
            MoveHit {
                at_ms: 900,
                row: "Boss_Half",
            },
        ];
        const MOVE: crate::mobs::MobMove = crate::mobs::MobMove {
            fragment: crate::mobs::MoveFragment {
                fragment: 53,
                action: 19,
                tail: 0x8e,
            },
            length_ms: 2_800,
            hits: &HITS,
        };
        const FIRE_HITS: [MoveHit; 1] = [MoveHit {
            at_ms: 300,
            row: "Boss_Fire",
        }];
        const FIRE_MOVE: crate::mobs::MobMove = crate::mobs::MobMove {
            hits: &FIRE_HITS,
            ..MOVE
        };
        const MOVES: [crate::mobs::MobMove; 1] = [MOVE];
        const FIRE_MOVES: [crate::mobs::MobMove; 1] = [FIRE_MOVE];
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (1_000, 1_000),
            speed_mps: 5.5,
            hit_delay_ms: 0,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &MOVES,
            phase_two: Some(crate::mobs::PhaseTwo {
                moves: &FIRE_MOVES,
                damage_mult: 2.0,
            }),
        };
        let mut world = boss_rows_fight(0.0, 0.0);
        let boss = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let swing = MobAttackIntent {
            mob: boss,
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: Some(MOVE),
            strike: None,
        };
        (world, boss, swing)
    }

    #[test]
    fn each_hit_of_a_move_lands_at_its_time() {
        let (mut world, _, swing) = boss_fight();
        assert!(
            world
                .swings_landing(vec![swing], NOW, SERVER_TIME)
                .is_empty()
        );
        let first = world.swings_landing(Vec::new(), NOW + 300, SERVER_TIME);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].1.map(|hit| hit.at_ms), Some(300));
        assert!(
            world
                .swings_landing(Vec::new(), NOW + 899, SERVER_TIME)
                .is_empty()
        );
        let second = world.swings_landing(Vec::new(), NOW + 900, SERVER_TIME);
        assert_eq!(second[0].1.map(|hit| hit.at_ms), Some(900));
    }

    #[test]
    fn a_second_phase_hit_is_larger_and_half_fire() {
        let (mut world, boss, swing) = boss_fight();
        let hit = swing.mob_move.expect("move").hits[0];
        let half_hit = swing.mob_move.expect("move").hits[1];
        let halved = world.mob_hits(vec![(swing.clone(), Some(half_hit))], NOW);
        world.take_messages();
        let first_phase = world.mob_hits(vec![(swing.clone(), Some(hit))], NOW);
        let [AttackOutcome::Hit { amount: base, .. }] = first_phase.as_slice() else {
            panic!("a hit: {first_phase:?}");
        };
        let damage_items = |world: &mut SimWorld| -> Vec<(u8, f32)> {
            messages_to(&world.take_messages(), 1)
                .into_iter()
                .find_map(|message| match message {
                    ServerMessage::OnDamage(damage) => Some(
                        damage
                            .items
                            .iter()
                            .map(|item| (item.tag, item.amount))
                            .collect(),
                    ),
                    _ => None,
                })
                .expect("a 3601")
        };
        assert_eq!(damage_items(&mut world), vec![(SLASH, amount(*base))]);
        assert!(
            matches!(halved.as_slice(), [AttackOutcome::Hit { amount, .. }] if 2 * amount == *base),
            "the coefficient over the attack row's: {halved:?}"
        );
        world.mobs.enter_phase_two(boss);
        let fire_hit = MoveHit {
            at_ms: 300,
            row: "Boss_Fire",
        };
        let second_phase = world.mob_hits(vec![(swing, Some(fire_hit))], NOW);
        let [
            AttackOutcome::Hit {
                amount: doubled, ..
            },
        ] = second_phase.as_slice()
        else {
            panic!("a hit: {second_phase:?}");
        };
        assert_eq!(*doubled, 2 * base);
        let half = amount(*doubled) / 2.0;
        assert_eq!(damage_items(&mut world), vec![(SLASH, half), (FIRE, half)]);
    }

    #[test]
    fn a_blocked_hit_takes_the_attackers_weapon_and_row_stamina() {
        // Retail tutorial: the legionnaire's `Legionnaire_LightStab` (block mod 0.2) with
        // `Legion_1HSpear` (`BlockStaminaDamage` 100) on a warhammer of `BlockStability` 27 took
        // 14.6 stamina.
        const RETAIL_LOSS: f32 = 14.6;
        let mut world = boss_rows_fight(100.0, 27.0);
        let pace = crate::mobs::Pace {
            attack_factor: 1.0,
            swing_gap_ms: (1_000, 1_000),
            speed_mps: 5.5,
            hit_delay_ms: 0,
            attack: BOSS_ATTACK,
            gait: nw_sim_core::Gait {
                swing_start_m: 3.0,
                run_beyond_m: 3.0,
                walk_speed_mps: 5.5,
            },
            sight_m: 20.0,
            hit_scale: 1.0,
            capsule: crate::mobs::DEFAULT_MOB_CAPSULE,
            reach: None,
            moves: &[],
            phase_two: None,
        };
        let mob = world
            .mobs
            .spawn_personal(test_spawn(MOB_X), 1, false, Some(pace), None, NOW)
            .expect("rows");
        let blocking = InputRecord {
            slots: nw_messages::InputSlots {
                count: 19,
                values: vec![0, 1 << 62],
                ..nw_messages::InputSlots::default()
            },
            ..InputRecord::default()
        };
        world.attack_input(&connection(1), &[blocking], NOW);
        let swing = MobAttackIntent {
            mob,
            target: 1,
            target_at: Position {
                x: MOB_X + 2.0,
                y: 10.0,
                z: 50.0,
            },
            mob_move: None,
            strike: None,
        };
        assert!(
            world.mob_hits(vec![(swing, None)], NOW).is_empty(),
            "blocked"
        );
        let loss = 100.0 - player_stamina(&mut world, 1);
        assert!((loss - RETAIL_LOSS).abs() < 1e-3, "{loss}");
    }

    #[test]
    fn spawn_protection_stops_mobs_until_the_client_spawns() {
        let hit_on_one = |outcome: &AttackOutcome| {
            matches!(outcome,
                AttackOutcome::Hit { target, .. } | AttackOutcome::Killed { target } if *target == 1)
        };
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        // A fresh login (not a handoff): spawn-protected until its client spawns.
        world
            .admit(&admit_at(1, MOB_X + 2.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let mut now = NOW;
        while now < NOW + LONG_AFTER_MS {
            let output = tick(&mut world, now);
            assert!(
                !output.mob_hits.iter().any(hit_on_one),
                "a mob hit the player before it spawned",
            );
            now += TICK_MS;
        }
        assert_eq!(
            health_of(&mut world, 1).current(),
            TEST_PLAYER_HEALTH,
            "the protected player kept full health",
        );
        // The spawn (the client's first time sync request after the card) ends the
        // protection, so the same mob can now hit it. A move would not: the client
        // sends movement before the level has loaded (live 2026-09-22).
        world.heard_from(&connection(1));
        loop {
            let output = tick(&mut world, now);
            if output.mob_hits.iter().any(hit_on_one) {
                return;
            }
            now += TICK_MS;
            assert!(
                now < NOW + 2 * LONG_AFTER_MS,
                "the mob never hit after the spawn"
            );
        }
    }

    #[test]
    fn a_remote_mob_hit_sends_the_player_a_3601() {
        let mut world = border();
        assert!(world.apply_hit(1, mob(), SWORD_HIT, 0, NOW).is_some());
        let messages = messages_to(&world.take_messages(), 1);
        let [ServerMessage::OnDamage(damage)] = messages.as_slice() else {
            panic!("{messages:?}");
        };
        assert_eq!(damage.items[0].amount, amount(SWORD_HIT));
        assert_eq!(
            damage.u64_c,
            nw_messages::facet_entity(mob()),
            "the attacker's facet entity"
        );
        assert_eq!(damage.raw_2, [0x02, 0x00], "a direct hit");
    }

    #[test]
    fn a_hit_ends_the_player_s_road_boost() {
        /// Flat ground that is road everywhere.
        struct Road;
        impl nw_sim_core::Ground for Road {
            fn height_at(&self, _: f32, _: f32) -> Option<f32> {
                Some(0.0)
            }
            fn road_share(&self, _: f32, _: f32) -> f32 {
                1.0
            }
        }
        /// Records of 1/30 s past the road boost's sprint delay (3 s).
        const SPRINT_RECORDS: usize = 95;
        const FRAME_S: f32 = 1.0 / 30.0;
        const SEA_M: f32 = -100.0;
        let mut body = nw_sim_core::TrackedBody::new(Position {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        });
        let sprint = nw_sim_core::TrackInput {
            character: nw_sim_core::CharacterInput {
                intent: nw_sim_core::Intent {
                    forward: 1,
                    ..nw_sim_core::Intent::default()
                },
                yaw: 0.0,
                dt_s: FRAME_S,
            },
            view: None,
            boom_key: false,
            action_started: false,
        };
        for _ in 0..SPRINT_RECORDS {
            body.record(sprint, &Road, SEA_M);
        }
        assert!(body.has_road_boost());
        let mut world = border();
        let entity = world.player_by_number(1).expect("player 1");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .tracked = body;
        assert!(world.apply_hit(1, mob(), SWORD_HIT, 0, NOW).is_some());
        let player = world.world.get::<Player>(entity).expect("player");
        assert!(!player.tracked.has_road_boost());
    }

    #[test]
    fn a_death_sends_a_4299() {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let messages = messages_to(&world.take_messages(), 1);
        assert_eq!(
            messages.last(),
            Some(&ServerMessage::DeathRecap(DeathRecapMsg::of(1)))
        );
        assert!(matches!(messages[0], ServerMessage::OnDamage(_)));
    }

    #[test]
    fn a_death_puts_the_drawn_weapon_away() {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        let gear = |world: &mut SimWorld| {
            world
                .world
                .get_mut::<Player>(entity)
                .and_then(|mut player| player.gear.as_mut().map(|gear| gear.draw_to_attack(1)))
        };
        assert_eq!(gear(&mut world), Some(true), "drawn");
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        assert_eq!(drawn(&world), None, "put away at the death");
    }

    /// An input message of one record whose sheathe key is pressed (the packet catalog input 428:
    /// slot value 6, bit 44).
    fn sheathe_message() -> Vec<InputRecord> {
        const SHEATHE_VALUE: usize = 6;
        const SHEATHE_BIT: u32 = 44;
        let mut records = message(1, &[Key::Idle]);
        records[0].slots.values[SHEATHE_VALUE] = 1 << SHEATHE_BIT;
        records
    }

    /// A record of counter `counter` that holds the block key; `pad` adds the attack press bit
    /// that a controller's block button sets in its block start (live 2026-11-17).
    fn block_press(counter: u16, pad: bool) -> InputRecord {
        const BLOCK_VALUE: usize = 1;
        const BLOCK_BIT: u32 = 62;
        let key = if pad { Key::Press } else { Key::Hold };
        let mut records = message(counter, &[key]);
        records[0].slots.values[BLOCK_VALUE] = 1 << BLOCK_BIT;
        records.remove(0)
    }

    /// Live 2026-11-18: the other player saw no block when a keyboard player blocked with the
    /// spear on his back; retail starts the weapon's block from a sheath
    /// ([`SimWorld::attack_input`]).
    #[test]
    fn a_block_press_draws_the_selected_weapon_for_keys_and_pads() {
        for (device, pad) in [("keys", false), ("pad", true)] {
            let mut world = caster_at(
                MOB_X + SWORD_REACH_M,
                crate::combat::test_support::TEST_SWORD_STANCE,
            );
            world.attack_input(&connection(1), &[block_press(1, pad)], NOW);
            assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1), "{device}");
            assert!(
                world.player_swings.is_empty(),
                "{device}: a block, no swing"
            );
        }
    }

    #[test]
    fn a_held_block_draws_nothing_after_the_weapon_is_put_away() {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        world.attack_input(&connection(1), &[block_press(1, false)], NOW);
        assert_eq!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_1),
            "the press drew"
        );
        let put_away = world
            .world
            .get_mut::<Player>(entity)
            .and_then(|mut player| player.gear.as_mut().map(|gear| gear.sheathe(NOW, 0)));
        assert_eq!(put_away, Some(true));
        world.tick_hands(NOW, SERVER_TIME);
        assert_eq!(drawn(&world), None, "put away");
        world.attack_input(&connection(1), &[block_press(2, false)], NOW);
        assert_eq!(drawn(&world), None, "the block was held: no new press");
    }

    #[test]
    fn a_weapon_key_in_an_attack_waits_for_its_end() {
        const NONE: (Option<u32>, bool) = (None, false);
        let mut held = None;
        assert_eq!(held_weapon_keys(&mut held, false, (Some(1), false)), (Some(1), false));
        assert_eq!(held_weapon_keys(&mut held, true, (Some(1), false)), NONE, "held");
        assert_eq!(held_weapon_keys(&mut held, true, NONE), NONE, "still held");
        assert_eq!(held_weapon_keys(&mut held, true, (None, true)), NONE, "the newer press");
        assert_eq!(held_weapon_keys(&mut held, false, NONE), (None, true), "at the end");
        assert_eq!(held_weapon_keys(&mut held, false, NONE), NONE, "once");
        held_weapon_keys(&mut held, true, (Some(0), false));
        assert_eq!(
            held_weapon_keys(&mut held, false, (Some(1), false)),
            (Some(1), false),
            "a press after the end replaces the held one"
        );
        assert_eq!(held_weapon_keys(&mut held, false, NONE), NONE);
    }

    #[test]
    fn a_weapon_key_in_a_hit_reaction_draws_its_weapon() {
        // Live 2026-11-26 00:22: a player pressed a weapon key in a hit reaction; the client
        // changed its weapon, the server did not, and the ability keys used the wrong weapon.
        // Retail: 46 of 55 such presses changed the own paperdoll before the reaction ended.
        const WEAPON_1_VALUE: usize = 0;
        const WEAPON_1_BIT: u32 = 9;
        const REACTION_MS: u64 = 800;
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .reaction = Some(crate::world::hit_reaction::PlayerReaction {
            free_ms: NOW + REACTION_MS,
        });
        let mut records = message(1, &[Key::Idle]);
        records[0].slots.values[WEAPON_1_VALUE] = 1 << WEAPON_1_BIT;
        assert!(
            world.attack_input(&connection(1), &records, NOW).is_empty(),
            "no attack starts in a reaction"
        );
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1));
    }

    #[test]
    fn the_sheathe_key_draws_the_selected_weapon() {
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        world.attack_input(&connection(1), &sheathe_message(), NOW);
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1));
    }

    /// A sword fight with the sword drawn: the world, the player and the sword's put-away time.
    fn drawn_sword() -> (SimWorld, Entity, u64) {
        /// `Sheathe_UpperBody` `From_1H_Melee_Sword` of `player.adb`: `sheathe_weapon` at 0.4 s.
        const SWORD_SHEATHE_MS: u64 = 400;
        let mut world = caster_at(
            MOB_X + SWORD_REACH_M,
            crate::combat::test_support::TEST_SWORD_STANCE,
        );
        let entity = world.by_connection[&connection(1)];
        let player = world.world.get_mut::<Player>(entity);
        assert!(
            player
                .and_then(|mut player| player.gear.as_mut().map(|gear| gear.draw_to_attack(1)))
                .expect("gear")
        );
        assert_eq!(sword().sheathe_ms, Some(SWORD_SHEATHE_MS));
        (world, entity, SWORD_SHEATHE_MS)
    }

    #[test]
    fn the_sheathe_key_puts_the_drawn_weapon_away_at_the_marker_of_its_stance() {
        let (mut world, _, marker_ms) = drawn_sword();
        world.attack_input(&connection(1), &sheathe_message(), NOW);
        world.tick_hands(NOW + marker_ms - 1, SERVER_TIME);
        assert_eq!(
            drawn(&world),
            Some(slot::MAIN_HAND_OPTION_1),
            "in the hand until the marker"
        );
        world.tick_hands(NOW + marker_ms, SERVER_TIME);
        assert_eq!(drawn(&world), None, "put away at the marker");
    }

    #[test]
    fn deep_water_puts_the_drawn_weapon_away_at_the_marker() {
        /// Above the swim floor: wading, not swimming.
        const WADE_M: f32 = 0.5;
        let (mut world, entity, marker_ms) = drawn_sword();
        let at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let swim = swim_floor(world.settings.ocean_level_m);
        world.sheathe_in_deep_water(
            entity,
            Position {
                z: swim + WADE_M,
                ..at
            },
            NOW,
        );
        world.tick_hands(NOW + marker_ms, SERVER_TIME);
        assert_eq!(drawn(&world), Some(slot::MAIN_HAND_OPTION_1), "not deep");
        let later = NOW + marker_ms;
        world.sheathe_in_deep_water(entity, Position { z: swim, ..at }, later);
        world.tick_hands(later + marker_ms, SERVER_TIME);
        assert_eq!(drawn(&world), None, "put away while swimming");
    }

    /// A fight whose player died at `NOW`.
    fn dead_fight() -> SimWorld {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        world.take_messages();
        world
    }

    #[test]
    fn a_request_after_the_wait_respawns() {
        let mut world = dead_fight();
        assert!(
            world
                .request_respawn(&connection(1), None, NOW + MIN_RESPAWN_MS)
                .is_ok()
        );
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
    }

    /// Retail `20261002-184508-050`: mana 80.15 at the 4299 (record 565486), 100 in the alive
    /// vitals after the 1938 (records 565982, 566000).
    #[test]
    fn a_respawn_fills_the_mana() {
        let mut world = dead_fight();
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .abilities
            .mana
            .current = 80.15;
        world
            .request_respawn(&connection(1), None, NOW + MIN_RESPAWN_MS)
            .expect("respawn");
        let mana = world.world.get::<Player>(entity).expect("player").abilities.mana;
        assert!((mana.current - mana.max).abs() < f32::EPSILON);
    }

    #[test]
    fn a_request_too_soon_is_refused() {
        let mut world = dead_fight();
        assert_eq!(
            world.request_respawn(&connection(1), None, NOW + MIN_RESPAWN_MS - 1),
            Err(RespawnRefusal::TooSoon)
        );
        assert!(health_of(&mut world, 1).is_dead());
    }

    #[test]
    fn a_request_while_alive_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.request_respawn(&connection(1), None, NOW),
            Err(RespawnRefusal::NotDead)
        );
        assert_eq!(
            world.request_respawn(&connection(7), None, NOW),
            Err(RespawnRefusal::NotInWorld)
        );
    }

    #[test]
    fn a_second_request_does_not_respawn_twice() {
        let mut world = dead_fight();
        let later = NOW + MIN_RESPAWN_MS;
        world
            .request_respawn(&connection(1), None, later)
            .expect("respawn");
        world.apply_hit(1, mob(), SWORD_HIT, 0, later);
        assert_eq!(
            world.request_respawn(&connection(1), None, later),
            Err(RespawnRefusal::NotDead)
        );
        assert_eq!(
            health_of(&mut world, 1).current(),
            TEST_PLAYER_HEALTH - SWORD_HIT,
            "no refill"
        );
    }

    /// The Syndicate and the Marauders (`FactionData`).
    const SYNDICATE: u8 = 1;
    const MARAUDERS: u8 = 2;

    /// Puts the PvP flag on player `number`, a member of `faction`.
    fn flag_of(world: &mut SimWorld, number: u64, faction: u8) {
        let entity = world.player_by_number(number).expect("player");
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        player.pvp_flagged = true;
        player.faction.faction = faction;
    }

    /// Puts the PvP flag on player `number`: player 1 is of the Syndicate, the others of the
    /// Marauders.
    fn flag(world: &mut SimWorld, number: u64) {
        let faction = if number == 1 { SYNDICATE } else { MARAUDERS };
        flag_of(world, number, faction);
    }

    /// Retail `duel_capture`: the two players of a duel can hurt each other from the end of
    /// its countdown, with no PvP flag; the one whose health reaches 0 goes down, stands up
    /// with its whole health 3 s later, and both leave the duel 8 s after its end.
    #[test]
    fn a_duel_lets_its_two_players_fight_and_the_loser_stands_up() {
        const PLAYER_2: u64 = 2;
        const COUNTDOWN_MS: u64 = 6_000;
        const STAND_UP_MS: u64 = 3_000;
        const LEAVE_MS: u64 = 8_000;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        let first = world.player_by_number(1).expect("player");
        let second = world.player_by_number(PLAYER_2).expect("player");
        assert!(world.start_duel(first, second));
        assert!(!world.start_duel(first, second), "one duel at a time");
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget),
            "no hit in the countdown"
        );
        world.server_ms += COUNTDOWN_MS;
        world.tick_duels();
        assert!(world.pvp_foes(first, second) && world.pvp_foes(second, first));
        let outcome = world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW)
            .expect("a duel hit");
        assert!(matches!(outcome, AttackOutcome::Hit { .. }), "{outcome:?}");
        let max = health_of(&mut world, PLAYER_2).max();
        world
            .world
            .get_mut::<Vitals>(second)
            .expect("vitals")
            .health = Health::at(1, max);
        world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW + 1_000)
            .expect("the last hit");
        let vitals = *world.world.get::<Vitals>(second).expect("vitals");
        assert!(
            vitals.downed() && vitals.dead_since_ms.is_none(),
            "down, not dead"
        );
        assert!(!world.pvp_foes(first, second), "the duel ended");
        assert!(world.duels.dueling(1), "the players are still in the mode");
        world.server_ms += STAND_UP_MS;
        world.tick_duels();
        let vitals = *world.world.get::<Vitals>(second).expect("vitals");
        assert!(!vitals.fallen());
        assert_eq!(vitals.health.current(), max, "its whole health");
        world.server_ms += LEAVE_MS - STAND_UP_MS;
        world.tick_duels();
        assert!(!world.duels.dueling(1) && !world.duels.dueling(PLAYER_2));
        assert!(world.start_duel(first, second), "a new duel can start");
    }

    #[test]
    fn flagged_players_of_one_faction_are_no_foes() {
        const PLAYER_2: u64 = 2;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag_of(&mut world, 1, SYNDICATE);
        flag_of(&mut world, PLAYER_2, SYNDICATE);
        let attacker = world.player_by_number(1).expect("player");
        assert!(world.foe_places(attacker).is_empty(), "one faction");
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
        flag_of(&mut world, PLAYER_2, MARAUDERS);
        let foes = world.foe_places(attacker);
        assert_eq!(foes.len(), 1, "the other faction is a foe");
        assert_eq!(foes[0].0, PLAYER_2);
        assert_eq!(
            world.attack_places(attacker).len(),
            world.target_places().len() + 1,
            "an attack meets the mobs and the foe"
        );
    }

    /// Undying (T390): an attack meets a foe at each place where it stood in the look-back, as it
    /// meets a mob ([`super::mob_trail`]): the attacker's client shows the foe a little behind.
    #[test]
    fn an_attack_meets_a_foe_where_it_stood_in_the_look_back() {
        const PLAYER_2: u64 = 2;
        const RAN_M: f32 = 1.2;
        const PAST_LOOK_BACK_MS: u64 = 300;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag_of(&mut world, 1, SYNDICATE);
        flag_of(&mut world, PLAYER_2, MARAUDERS);
        let attacker = world.player_by_number(1).expect("player");
        let foe = world.player_by_number(PLAYER_2).expect("player");
        let old = world
            .world
            .get::<Body>(foe)
            .expect("body")
            .motion
            .position();
        world
            .player_trails
            .record(NOW, [(PLAYER_2, old)].into_iter());
        let ran = Position {
            x: old.x + RAN_M,
            ..old
        };
        let limits = world.settings.limits;
        world.world.get_mut::<Body>(foe).expect("body").motion =
            nw_sim_core::Motion::new(ran, NOW, &limits);
        let met = |world: &mut SimWorld, at: Position| {
            world
                .attack_places(attacker)
                .iter()
                .any(|(number, place, _)| *number == PLAYER_2 && *place == at)
        };
        assert!(met(&mut world, ran), "where it is");
        assert!(met(&mut world, old), "where it stood");
        world
            .player_trails
            .record(NOW + PAST_LOOK_BACK_MS, [(PLAYER_2, ran)].into_iter());
        assert!(!met(&mut world, old), "past the look-back");
    }

    /// Undying (T390): a PvP hit logs where its target is and the nearest place of its look-back
    /// trail, both from the attacker, to tell a hit the look-back met from one on the body.
    #[test]
    fn a_pvp_hit_logs_where_its_target_is_and_stood() {
        const PLAYER_2: u64 = 2;
        const RAN_M: f32 = 1.2;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag(&mut world, 1);
        flag(&mut world, PLAYER_2);
        let foe = world.player_by_number(PLAYER_2).expect("player");
        let old = world
            .world
            .get::<Body>(foe)
            .expect("body")
            .motion
            .position();
        world
            .player_trails
            .record(NOW, [(PLAYER_2, old)].into_iter());
        let ran = Position {
            x: old.x + RAN_M,
            ..old
        };
        let limits = world.settings.limits;
        world.world.get_mut::<Body>(foe).expect("body").motion =
            nw_sim_core::Motion::new(ran, NOW, &limits);
        let lines = super::super::mob_shot::tests::lines_of(|| {
            world
                .hit(&connection(1), PLAYER_2, LIGHT, None, NOW)
                .expect("a PvP hit");
        });
        let line = lines
            .iter()
            .find(|line| line.contains("pvp hit places"))
            .unwrap_or_else(|| panic!("a pvp hit places line: {lines:?}"));
        let field = |name: &str| -> f32 {
            let start = line.find(&format!(" {name}=Some(")).expect(name) + name.len() + 7;
            line[start..]
                .split(')')
                .next()
                .and_then(|value| value.parse().ok())
                .expect(name)
        };
        assert!(
            (field("current_m") - field("look_back_m") - RAN_M).abs() < 0.01,
            "{line}"
        );
    }

    /// Anti-cheat notes 2026-11-28, step 5: a hit on a player has the ceiling of a hit on a
    /// mob; before, a PvP hit (a weapon's or an ability's) went through unchecked.
    #[test]
    fn a_pvp_hit_above_its_ceiling_is_clamped_and_flagged() {
        use nw_content::attribute_bonuses::AttributeBonuses;
        use nw_content::passive_abilities::PassiveAbilities;
        const PLAYER_2: u64 = 2;
        const PASSIVE: &str = "Passive_Test_StackedPastEveryRetailOne";
        /// A passive `BaseDamage` far past every retail modifier sum.
        const BASE_DAMAGE: f64 = 50.0;
        let rows: [nw_content::generated::AbilityData; 1] =
            [serde_json::from_value(serde_json::json!({
                "ability_id": PASSIVE,
                "on_hit": true,
                "base_damage": BASE_DAMAGE,
                "damage_table_row": LIGHT,
            }))
            .expect("row")];
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        flag(&mut world, 1);
        flag(&mut world, PLAYER_2);
        let plain = world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW)
            .expect("a plain PvP hit");
        let AttackOutcome::Hit { amount: plain, .. } = plain else {
            panic!("a hit: {plain:?}");
        };
        assert!(
            world.take_audit_rows(NOW).is_empty(),
            "a plain hit flags nothing"
        );
        let mut content = (*world.content).clone();
        content.attribute_bonuses = AttributeBonuses::build([(0, 0, PASSIVE.to_owned())], []);
        content.passive_abilities = PassiveAbilities::build(&rows, []);
        world.content = Arc::new(content);
        let later = NOW + INTERVAL_MS;
        let before = health_of(&mut world, PLAYER_2).current();
        world
            .attack(&connection(1), PLAYER_2, LIGHT, later)
            .expect("a stacked PvP hit");
        let after = health_of(&mut world, PLAYER_2).current();
        let unclamped = f64::from(plain) * (1.0 + BASE_DAMAGE);
        assert!(
            f64::from(before) < unclamped && after > 0,
            "clamped below the kill: {before} to {after}, unclamped about {unclamped}"
        );
        let rows = world.take_audit_rows(later);
        assert!(
            rows.iter()
                .any(|row| (row.command.as_str(), row.target.as_str())
                    == ("damage", "above_ceiling")),
            "flagged: {rows:?}"
        );
    }

    #[test]
    fn a_flagged_player_hurts_another_flagged_player_with_the_rolled_hit() {
        const PLAYER_2: u64 = 2;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget),
            "no PvP without the flag"
        );
        flag(&mut world, 1);
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget),
            "an unflagged target is no target"
        );
        flag(&mut world, PLAYER_2);
        let outcome = world
            .attack(&connection(1), PLAYER_2, LIGHT, NOW)
            .expect("a PvP hit");
        let AttackOutcome::Hit { amount, .. } = outcome else {
            panic!("a hit: {outcome:?}");
        };
        assert!(amount > 1, "the weapon's damage, not one point: {amount}");
        assert_eq!(
            health_of(&mut world, PLAYER_2).current(),
            TEST_PLAYER_HEALTH - amount
        );
        let messages = world.take_messages();
        let to = |who: u64| {
            messages
                .iter()
                .filter(|out| out.connection == connection(who))
                .count()
        };
        assert_eq!(to(1), 1, "the attacker gets its 2071");
        assert_eq!(to(PLAYER_2), 1, "the target gets its 3601");
        assert_eq!(
            world.attack(&connection(1), PLAYER_2, LIGHT, NOW + 1),
            Err(AttackRefusal::TooFast),
            "the attack interval applies"
        );
    }

    /// `C10A_Q6_KillPlayers` waits for game event `PlayerKill`: a flagged player's kill of a
    /// foe counts it for the killer, not for the one killed.
    #[test]
    fn a_player_s_kill_of_a_foe_is_the_killer_s_player_kill_event() {
        use crate::objectives::{TaskBook, TaskRow};
        use crate::player_content::{ObjectiveRow, QuestBook};
        const PLAYER_2: u64 = 2;
        const QUEST: &str = "C10A_Q6_Citadel";
        const KILLS: &str = "C10A_Q6_KillPlayers";
        const NEEDED: i64 = 3;
        /// Past the death's door delay, past the attack interval.
        const LATER_MS: u64 = 10_000;
        const TRIES: u64 = 4;
        let mut world = fight();
        join(&mut world, PLAYER_2, MOB_X + 3.0);
        let content = Arc::make_mut(&mut world.content);
        content.quests = QuestBook::build(
            [ObjectiveRow {
                id: QUEST.to_owned(),
                root: "root".to_owned(),
                ..ObjectiveRow::default()
            }],
            TaskBook::new(vec![
                TaskRow {
                    task_id: "root".to_owned(),
                    kind: "ConsecutiveTaskContainer".to_owned(),
                    sub_tasks: vec![KILLS.to_owned()],
                    ..TaskRow::default()
                },
                TaskRow {
                    task_id: KILLS.to_owned(),
                    kind: "TaskGameEvent".to_owned(),
                    kill_enemy_type: Some(PLAYER_KILL_EVENT.to_owned()),
                    target_qty: Some(NEEDED),
                    ..TaskRow::default()
                },
            ]),
        );
        for number in [1, PLAYER_2] {
            world.accept_quest(number, QUEST, None, NOW).expect("quest");
        }
        flag(&mut world, 1);
        flag(&mut world, PLAYER_2);
        let target = world.player_by_number(PLAYER_2).expect("player");
        let max = health_of(&mut world, PLAYER_2).max();
        world
            .world
            .get_mut::<Vitals>(target)
            .expect("vitals")
            .health = Health::at(1, max);
        let killed = (0..TRIES).any(|index| {
            matches!(
                world.attack(&connection(1), PLAYER_2, LIGHT, NOW + index * LATER_MS),
                Ok(AttackOutcome::Killed { .. })
            )
        });
        assert!(killed, "the foe died");
        let kills = |world: &SimWorld, number: u64| {
            world
                .quests_of_player(number)
                .iter()
                .find(|quest| quest.def.id == QUEST)
                .and_then(|quest| {
                    quest
                        .run
                        .progress()
                        .into_iter()
                        .find(|task| task.task == lowercase_crc32(&KILLS.to_lowercase()))
                })
                .map(|task| task.progress)
        };
        assert_eq!(kills(&world, 1), Some(1), "the killer's kill");
        assert_eq!(kills(&world, PLAYER_2), None, "no kill for the one killed");
    }

    /// Two flagged players 3 m apart whose light row shakes by power level `power_level`
    /// for a `HitStun` of `hit_stun` frames, with the great sword's reaction rows in every
    /// stance ([`crate::world::hit_reaction::test_support::with_reactions`]).
    fn pvp_fight(power_level: u32, hit_stun: u32) -> SimWorld {
        let mut source = crate::combat::test_support::test_source();
        for row in source
            .attacks
            .iter_mut()
            .filter(|row| row.damage_id == LIGHT)
        {
            row.power_level = power_level;
            row.hit_stun = hit_stun;
        }
        let mut world = fight();
        world.combat.data = Arc::new(crate::world::hit_reaction::test_support::with_reactions(
            test_data_of(source),
        ));
        join(&mut world, PVP_TARGET, MOB_X + 3.0);
        flag(&mut world, 1);
        flag(&mut world, PVP_TARGET);
        world
    }

    /// The target of [`pvp_fight`].
    const PVP_TARGET: u64 = 2;

    /// The hit reaction that holds player `number`.
    fn reaction_of_player(
        world: &mut SimWorld,
        number: u64,
    ) -> Option<crate::world::hit_reaction::PlayerReaction> {
        let entity = world.player_by_number(number).expect("player");
        world.world.get::<Vitals>(entity).expect("vitals").reaction
    }

    #[test]
    fn a_players_hit_shakes_a_player_by_its_rows_power_level_and_a_held_block_stops_it() {
        const STAGGER_LEVEL: u32 = 2;
        const STUN_FRAMES: u32 = 18;
        let mut world = pvp_fight(STAGGER_LEVEL, STUN_FRAMES);
        assert!(matches!(
            world.attack(&connection(1), PVP_TARGET, LIGHT, NOW),
            Ok(AttackOutcome::Hit { .. })
        ));
        assert!(
            reaction_of_player(&mut world, PVP_TARGET).is_some(),
            "a level 2 hit staggers the target"
        );
        assert!(
            reaction_of_player(&mut world, 1).is_none(),
            "not the attacker"
        );
        let mut calm = pvp_fight(0, 0);
        assert!(matches!(
            calm.attack(&connection(1), PVP_TARGET, LIGHT, NOW),
            Ok(AttackOutcome::Hit { .. })
        ));
        assert!(
            reaction_of_player(&mut calm, PVP_TARGET).is_none(),
            "a level 0 hit does not"
        );
        let mut blocked = pvp_fight(STAGGER_LEVEL, STUN_FRAMES);
        blocked.attack_input(&connection(PVP_TARGET), &[block_held()], NOW);
        assert_eq!(
            blocked.attack(&connection(1), PVP_TARGET, LIGHT, NOW),
            Ok(AttackOutcome::Missed),
            "the held block takes the whole hit"
        );
        assert_eq!(
            health_of(&mut blocked, PVP_TARGET).current(),
            TEST_PLAYER_HEALTH
        );
        assert!(reaction_of_player(&mut blocked, PVP_TARGET).is_none());
    }

    #[test]
    fn a_refused_attack_sends_no_hit_message() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 4.5);
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, NOW),
            Err(AttackRefusal::OutOfReach)
        );
        world.apply_hit(mob(), 9, LETHAL, 0, NOW);
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::TargetDead)
        );
        assert!(world.take_messages().is_empty());
    }

    #[test]
    fn a_dead_player_cannot_attack() {
        let mut world = fight();
        assert!(matches!(
            world.apply_hit(1, mob(), LETHAL, 0, NOW),
            Some(AttackOutcome::Killed { .. })
        ));
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::Dead)
        );
    }

    #[test]
    fn an_unknown_target_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.attack(&connection(1), mob_entity(99), LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
        assert_eq!(
            world.attack(&connection(7), mob(), LIGHT, NOW),
            Err(AttackRefusal::NotInWorld)
        );
    }

    #[test]
    fn a_returning_mob_is_refused() {
        // Past its leash the test tree walks home under `ResetAI` (as DistanceLeash).
        const PAST_LEASH_M: f32 = crate::mob_ai::test_support::TEST_LEASH_M + 5.0;
        let mut world = fight();
        world.mobs.get_mut(mob()).expect("mob").position.x += PAST_LEASH_M;
        join(&mut world, 2, MOB_X + PAST_LEASH_M + 1.0);
        tick(&mut world, NOW + TICK_MS);
        assert_eq!(world.mobs.state(mob()), Some(MobState::Return));
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, NOW + TICK_MS),
            Err(AttackRefusal::Returning)
        );
    }

    #[test]
    fn an_attack_not_of_the_weapon_is_refused() {
        let mut world = fight();
        assert_eq!(
            world.attack(&connection(1), mob(), "Spoon_Attack", NOW),
            Err(AttackRefusal::NotWeaponAttack)
        );
    }

    #[test]
    fn an_attack_out_of_reach_is_refused() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 4.5);
        join(&mut world, 3, MOB_X + 3.9);
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, NOW),
            Err(AttackRefusal::OutOfReach)
        );
        assert!(
            world.attack(&connection(3), mob(), LIGHT, NOW).is_ok(),
            "reach plus margin"
        );
    }

    #[test]
    fn attacks_faster_than_the_interval_are_refused() {
        let mut world = fight();
        assert!(world.attack(&connection(1), mob(), LIGHT, NOW).is_ok());
        assert_eq!(
            world.attack(
                &connection(1),
                mob(),
                LIGHT,
                NOW + INTERVAL_MS - PACE_SLACK_MS - 1
            ),
            Err(AttackRefusal::TooFast)
        );
        assert!(
            world
                .attack(&connection(1), mob(), LIGHT, NOW + INTERVAL_MS - PACE_SLACK_MS)
                .is_ok()
        );
    }

    /// Undying (skillb): a sword in the hand keeps the sword's interval, not the config's 400 ms:
    /// retail's fastest sword C1 -> C2 gap (271 ms, ledger 1561433680520413355) lands, a hit
    /// under the sword's floor is refused.
    #[test]
    fn a_sword_in_the_hand_keeps_the_sword_interval() {
        const RETAIL_FASTEST_MS: u64 = 271;
        let mut world = fight();
        let held = {
            let entity = world.player_by_number(1).expect("player");
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            let gear = player.gear.insert(gear::tests::gear_with_staff());
            gear.main_weapon().expect("a weapon").0.to_owned()
        };
        let mut source = crate::combat::test_support::test_source();
        let sword_id = source.weapons[0].0.clone();
        source.item_stats.push((held, sword_id));
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        let sword_ms = world.combat.attack_intervals[&nw_content::player_attacks::stance_key(
            crate::combat::test_support::TEST_SWORD_STANCE,
        )];
        assert!(sword_ms < INTERVAL_MS);
        assert!(world.attack(&connection(1), mob(), LIGHT, NOW).is_ok());
        let second = NOW + RETAIL_FASTEST_MS;
        assert!(
            world.attack(&connection(1), mob(), LIGHT, second).is_ok(),
            "retail's fastest sword gap"
        );
        assert_eq!(
            world.attack(
                &connection(1),
                mob(),
                LIGHT,
                second + sword_ms - PACE_SLACK_MS - 1
            ),
            Err(AttackRefusal::TooFast)
        );
    }

    /// Undying (T390): live 2026-12-03 06:34:25, build 0012: a bot's sword C2 hit landed 370 ms
    /// after its C1 hit (due 400 ms apart, each landing at the first tick after its due time)
    /// and was refused as too fast.
    #[test]
    fn a_hit_a_tick_under_the_interval_after_the_last_lands() {
        let mut world = close_fight();
        let first = swing(&mut world, 1, facing(FACING_WEST), AttackKind::Light, NOW);
        assert!(matches!(first.as_slice(), [Ok(_)]), "{first:?}");
        let second = swing(
            &mut world,
            1,
            facing(FACING_WEST),
            AttackKind::Light,
            NOW + INTERVAL_MS - TICK_MS,
        );
        assert!(matches!(second.as_slice(), [Ok(_)]), "{second:?}");
    }

    #[test]
    fn a_player_cannot_attack_a_player() {
        let mut world = fight();
        join(&mut world, 2, MOB_X + 1.0);
        assert_eq!(
            world.attack(&connection(1), 2, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
        assert_eq!(
            world.attack(&connection(1), 1, LIGHT, NOW),
            Err(AttackRefusal::UnknownTarget)
        );
    }

    /// Player `number` hits the mob every interval from `from` until it dies; returns the time
    /// of the killing hit and the number of hits.
    fn kill(world: &mut SimWorld, number: u64, from: u64) -> (u64, u32) {
        let mut now = from;
        for hits in 1..=MOB_HEALTH {
            match world
                .attack(&connection(number), mob(), LIGHT, now)
                .expect("hit")
            {
                AttackOutcome::Killed { target } => {
                    assert_eq!(target, mob());
                    return (now, hits);
                }
                AttackOutcome::Hit { amount, .. } => assert_eq!(amount, SWORD_HIT),
                other => panic!("a hit on a local mob, not {other:?}"),
            }
            now += INTERVAL_MS;
        }
        panic!("the mob never died");
    }

    #[test]
    fn a_player_kills_a_mob_and_it_respawns() {
        let mut world = fight();
        let (killed_at, hits) = kill(&mut world, 1, NOW);
        assert_eq!(hits, MOB_HEALTH.div_ceil(SWORD_HIT));
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, killed_at + INTERVAL_MS),
            Err(AttackRefusal::TargetDead)
        );
        tick(&mut world, killed_at + MOB_RESPAWN_MS - 1);
        assert!(mob_health(&mut world).is_dead());
        tick(&mut world, killed_at + MOB_RESPAWN_MS);
        assert_eq!(mob_health(&mut world).current(), MOB_HEALTH);
    }

    /// `OnExecuted` (18 rows): retail's `OnKill` perk effects came a median 139 ms after an own
    /// kill (7,983 of 9,253 within 1 s). The killing hit fires the row; the hits before do not.
    #[test]
    fn the_killing_hit_fires_the_executed_passives() {
        let mut world = fight();
        holding(&mut world, &[stamina_passive("on_executed")]);
        let entity = world.player_by_number(1).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .stamina
            .blocked_hit(STAMINA_SPENT);
        let mut now = NOW;
        while mob_health(&mut world).current() > SWORD_HIT {
            let before = player_stamina(&mut world, 1);
            world
                .attack(&connection(1), mob(), LIGHT, now)
                .expect("hit");
            assert!(
                (player_stamina(&mut world, 1) - before).abs() < 1e-3,
                "no kill yet"
            );
            now += INTERVAL_MS;
        }
        let before = player_stamina(&mut world, 1);
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, now),
            Ok(AttackOutcome::Killed { target: mob() })
        );
        #[allow(clippy::cast_precision_loss, reason = "ten points")]
        let back = STAMINA_POINTS as f32;
        assert!((player_stamina(&mut world, 1) - before - back).abs() < 1e-3);
    }

    #[test]
    fn hits_on_a_dying_mob_kill_it_once() {
        let mut world = fight();
        join(&mut world, 2, MOB_X - 2.0);
        let mut now = NOW;
        while mob_health(&mut world).current() > SWORD_HIT {
            world
                .attack(&connection(1), mob(), LIGHT, now)
                .expect("hit");
            now += INTERVAL_MS;
        }
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, now),
            Ok(AttackOutcome::Killed { target: mob() })
        );
        assert_eq!(
            world.attack(&connection(2), mob(), LIGHT, now),
            Err(AttackRefusal::TargetDead)
        );
        assert_eq!(
            world.apply_hit(mob(), 2, SWORD_HIT, 0, now),
            None,
            "a late remote hit too"
        );
    }

    #[test]
    fn a_mob_kills_a_player_who_then_respawns_at_a_respawn_point_not_where_it_died() {
        let mut world = fight();
        let mut deaths = Vec::new();
        let mut now = NOW;
        while deaths.is_empty() && now < NOW + 60_000 {
            deaths = tick(&mut world, now).deaths;
            now += TICK_MS;
        }
        assert_eq!(deaths.len(), 1, "killed once");
        assert_eq!(deaths[0].connection, connection(1));
        assert_eq!(deaths[0].position.x, MOB_X + 2.0, "saved where it died");
        let died_at = now - TICK_MS;
        let later = died_at + LONG_AFTER_MS;
        tick(&mut world, later);
        assert!(
            health_of(&mut world, 1).is_dead(),
            "no respawn without a request"
        );
        // The client named no point: the known respawn point nearest the death.
        let at = world
            .request_respawn(&connection(1), None, later)
            .expect("respawn");
        assert_eq!(health_of(&mut world, 1).current(), TEST_PLAYER_HEALTH);
        let entity = world.player_by_number(1).expect("player");
        let body = world.world.get::<Body>(entity).expect("body");
        assert_eq!(body.motion.position(), at);
        let nearest = nearest_respawn_point([MOB_X + 2.0, 0.0, 0.0]);
        assert_eq!([at.x, at.y, at.z], nearest, "not where it died");
        assert!(world.world.get::<Player>(entity).expect("player").moved);
    }

    /// A retail respawn point (FFA_LightningStrikeDeath).
    const CHOSEN_POINT: u64 = 14_639_843_741_699_618_923;

    #[test]
    fn a_respawn_goes_to_the_point_the_client_chose() {
        /// Where the player died: within the reach of the point.
        const OFF_POINT_M: f32 = RESPAWN_REACH_M - 100.0;
        let mut world = dead_fight();
        let [x, y, z] = respawn_point(CHOSEN_POINT).expect("point");
        let entity = world.player_by_number(1).expect("player");
        let died_at = Position {
            x: x + OFF_POINT_M,
            y,
            z,
        };
        world.place_player(entity, died_at, None, Placement::Stand, NOW);
        let at = world
            .request_respawn(&connection(1), Some(CHOSEN_POINT), NOW + MIN_RESPAWN_MS)
            .expect("respawn");
        assert_eq!([at.x, at.y, at.z], [x, y, z]);
    }

    #[test]
    fn a_respawn_point_far_from_the_death_place_is_not_taken() {
        let mut world = dead_fight();
        let entity = world.player_by_number(1).expect("player");
        let died_at = world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position();
        let [x, y, _] = respawn_point(CHOSEN_POINT).expect("point");
        assert!(
            died_at.horizontal_distance(Position { x, y, z: died_at.z }) > RESPAWN_REACH_M,
            "the test's death place is far from the point"
        );
        let at = world
            .request_respawn(&connection(1), Some(CHOSEN_POINT), NOW + MIN_RESPAWN_MS)
            .expect("respawn");
        assert_eq!(
            [at.x, at.y, at.z],
            nearest_respawn_point([died_at.x, died_at.y, died_at.z]),
            "the point nearest the death instead"
        );
        assert!(
            world.take_audit_rows(NOW + MIN_RESPAWN_MS).is_empty(),
            "one try is no flag"
        );
    }

    #[test]
    fn a_dead_player_cannot_move() {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let next = Position {
            x: MOB_X + 2.5,
            y: 10.0,
            z: 50.0,
        };
        assert_eq!(
            world.move_to(&connection(1), next, NOW + 100),
            Err(MoveError::Dead)
        );
    }

    #[test]
    fn a_dead_player_is_forgotten_by_mobs() {
        let mut world = fight();
        world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("hit");
        tick(&mut world, NOW + TICK_MS);
        assert_eq!(world.mobs.target(mob()), Some(1), "its attacker");
        world.apply_hit(1, mob(), LETHAL, 0, NOW + TICK_MS);
        tick(&mut world, NOW + 2 * TICK_MS);
        assert_eq!(world.mobs.target(mob()), None);
        assert_eq!(world.mobs.state(mob()), Some(MobState::Idle));
    }

    #[test]
    fn a_death_is_saved_at_once() {
        let mut world = fight();
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let deaths = tick(&mut world, NOW + TICK_MS).deaths;
        assert_eq!(deaths.len(), 1);
        assert_eq!(deaths[0].connection, connection(1));
        assert!(
            tick(&mut world, NOW + 2 * TICK_MS).deaths.is_empty(),
            "once"
        );
    }

    fn sim_b() -> BusId {
        slot("sim-b").id
    }

    /// A mob ghost of sim-b at `x`.
    fn mob_ghost(x: f32, health: u32, returning: bool) -> Ghost {
        Ghost {
            entity: mob(),
            position: Point {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob: Some(MobGhost {
                health,
                max_health: MOB_HEALTH,
                returning,
                vitals_id: 0,
                category_id: 0,
                level: 0,
            }),
            player: None,
        }
    }

    /// A world of sim-a with player 1 just west of the border.
    fn border() -> SimWorld {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 1.5);
        world
    }

    #[test]
    fn an_attack_on_a_ghost_goes_to_its_owner() {
        let mut world = border();
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 1.0, MOB_HEALTH, false)],
            NOW,
        );
        let outcome = world
            .attack(&connection(1), mob(), LIGHT, NOW)
            .expect("remote hit");
        let AttackOutcome::Remote(remote) = outcome else {
            panic!("not remote: {outcome:?}");
        };
        assert_eq!(remote.owner, sim_b());
        assert_eq!((remote.hit.target, remote.hit.attacker), (mob(), 1));
        assert_eq!(remote.hit.amount, SWORD_HIT);
        assert_eq!(remote.hit.attacker_sim, slot("sim-a").id);
    }

    #[test]
    fn a_ghost_mob_is_checked_like_a_local_one() {
        let mut world = border();
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 1.0, MOB_HEALTH, true)],
            NOW,
        );
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::Returning)
        );
        world.set_ghosts(&sim_b(), vec![mob_ghost(BORDER_X + 1.0, 0, false)], NOW);
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::TargetDead)
        );
        world.set_ghosts(
            &sim_b(),
            vec![mob_ghost(BORDER_X + 9.0, MOB_HEALTH, false)],
            NOW,
        );
        assert_eq!(
            world.attack(&connection(1), mob(), LIGHT, NOW),
            Err(AttackRefusal::OutOfReach)
        );
    }

    #[test]
    fn a_mob_hits_a_ghost_player_through_its_sim() {
        /// The coefficient of the test mob's damage row: a ghost player takes it too.
        const ROW_FACTOR: f64 = 3.0;
        let mut world = world_with_spawns(vec![test_spawn(BORDER_X - 1.0)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        let mut source = crate::combat::test_support::test_source();
        for row in &mut source.attacks {
            if row.damage_id == crate::mob_ai::test_support::TEST_MOB_ROW {
                row.coefficient = ROW_FACTOR;
            }
        }
        world.combat.data = Arc::new(test_data_of(source));
        let player = Ghost {
            entity: 9,
            position: Point {
                x: BORDER_X + 1.0,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: None,
        };
        // The test tree's damage window comes this long into its attack.
        let window_ticks = (crate::mob_ai::test_support::TEST_HIT_S * 1000.0) as u64 / TICK_MS + 2;
        let mut remote = None;
        for tick_number in 0..window_ticks {
            let now = NOW + tick_number * TICK_MS;
            world.set_ghosts(&sim_b(), vec![player], now);
            remote = tick(&mut world, now)
                .mob_hits
                .into_iter()
                .find_map(|outcome| match outcome {
                    AttackOutcome::Remote(remote) => Some(remote),
                    _ => None,
                });
            if remote.is_some() {
                break;
            }
        }
        let remote = remote.expect("the mob hit the ghost player");
        assert_eq!(remote.owner, sim_b());
        assert_eq!((remote.hit.target, remote.hit.attacker), (9, mob()));
        let share = world.worn_armor_share(9, mob(), DamageCategory::Physical);
        let unscaled = (crate::combat::test_support::TEST_LEVEL_DAMAGE * (1.0 - share)).round();
        assert_eq!(
            f64::from(remote.hit.amount),
            (unscaled * ROW_FACTOR).round(),
            "the same hit as on a player of this sim"
        );
    }

    #[test]
    fn a_hit_for_a_mob_of_a_lost_cell_is_dropped() {
        let mut world = world_with_spawns(vec![test_spawn(MOB_X)]);
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        world.set_table(&table(&["sim-b", "sim-a"])).expect("table");
        assert_eq!(world.apply_hit(mob(), 1, SWORD_HIT, 0, NOW), None);
    }

    #[test]
    fn a_hit_on_a_dead_mob_is_dropped() {
        let mut world = fight();
        world.apply_hit(mob(), 1, LETHAL, 0, NOW);
        assert_eq!(world.apply_hit(mob(), 1, SWORD_HIT, 0, NOW), None);
    }

    /// Ground at one height everywhere.
    struct Flat;

    impl nw_sim_core::Ground for Flat {
        fn height_at(&self, _: f32, _: f32) -> Option<f32> {
            Some(STRESS_HEIGHT)
        }
    }

    const STRESS_HEIGHT: f32 = 50.0;
    const STRESS_FIGHTS: u32 = 1000;
    /// Fights along one row, this far apart: a mob sees the players of its neighbours too.
    const STRESS_SPACING_M: f32 = 14.0;
    const STRESS_TICKS: u64 = 1800;
    const STRESS_THREADS: usize = 4;
    const STRESS_MOB_RESPAWN_MS: u64 = 5_000;
    const STRESS_VISIBLE: usize = 47;
    const ONE_TICK_MS: f64 = 33.0;
    const P99: f64 = 0.99;

    /// M6-A spec section 12.2: run with
    /// `cargo test --release -p sim fight_stress -- --ignored --nocapture`.
    #[test]
    #[ignore = "release-mode stress test of the M6-A exit"]
    fn fight_stress_keeps_ticks_under_one_tick() {
        let mut combat = test_combat();
        combat.mob_respawn_ms = STRESS_MOB_RESPAWN_MS;
        let x_of = |fight: u32| STRESS_SPACING_M * (1.0 + fight as f32);
        combat.spawns = (0..STRESS_FIGHTS)
            .map(|fight| test_spawn(x_of(fight)))
            .collect();
        let mut world = SimWorld::new(
            WorldSettings {
                tick_threads: STRESS_THREADS,
                ..crate::world::tests::settings(STRESS_VISIBLE, STRESS_FIGHTS * 2)
            },
            crate::login::WorldIds::random(0).expect("ids"),
            std::sync::Arc::new(Flat),
            slot("sim-a"),
            combat,
            std::sync::Arc::default(),
        );
        world.set_table(&table(&["sim-a"])).expect("table");
        for fight in 0..STRESS_FIGHTS {
            join(&mut world, u64::from(fight) + 1, x_of(fight) + 2.0);
        }
        let mut next_attack = vec![NOW; STRESS_FIGHTS as usize];
        let mut times: Vec<f64> = Vec::new();
        let (mut hits, mut kills, mut respawns) = (0_u64, 0_u64, 0_u64);
        for tick_number in 0..STRESS_TICKS {
            let now = NOW + tick_number * TICK_MS;
            let started = std::time::Instant::now();
            for fight in 0..STRESS_FIGHTS {
                if next_attack[fight as usize] > now {
                    continue;
                }
                next_attack[fight as usize] = now + INTERVAL_MS;
                let attacker = connection(u64::from(fight) + 1);
                match world.attack(&attacker, mob_entity(fight), LIGHT, now) {
                    Ok(AttackOutcome::Killed { .. }) => kills += 1,
                    Ok(_) => hits += 1,
                    Err(AttackRefusal::Dead) => {
                        respawns += u64::from(world.request_respawn(&attacker, None, now).is_ok());
                    }
                    Err(_) => {}
                }
            }
            world.tick(now, 0).expect("tick");
            world.take_messages();
            times.push(started.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(f64::total_cmp);
        let at = |share: f64| times[((times.len() - 1) as f64 * share) as usize];
        let (p50, p99, max) = (at(0.5), at(P99), times[times.len() - 1]);
        println!(
            "fight stress: {STRESS_FIGHTS} fights, {STRESS_TICKS} ticks, {hits} hits, {kills} kills, {respawns} respawns; tick ms p50 {p50:.2}, p99 {p99:.2}, max {max:.2}"
        );
        assert!(kills > 0, "mobs died and respawned");
        assert!(p99 < ONE_TICK_MS, "tick p99 {p99:.2} ms");
    }

    #[test]
    fn a_dead_player_is_not_handed_off() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + 50.0);
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        assert!(
            tick(&mut world, NOW).handoffs.is_empty(),
            "it stays until its respawn"
        );
        world
            .request_respawn(&connection(1), None, NOW + MIN_RESPAWN_MS)
            .expect("respawn");
        // The respawn is a server move of three states. The handoff waits until that move
        // has gone out. The nearest known point is still past this sim's margin.
        /// The spawn card can take the first tick, then the move is three states.
        const SERVER_MOVE_TICKS: u64 = 4;
        let respawned = NOW + MIN_RESPAWN_MS;
        assert!(
            tick(&mut world, respawned).handoffs.is_empty(),
            "the server move goes before the handoff"
        );
        let mut handed_off = 0;
        for step in 1..=SERVER_MOVE_TICKS {
            handed_off = tick(&mut world, respawned + step).handoffs.len();
        }
        assert_eq!(handed_off, 1);
    }

    #[test]
    fn a_hit_on_a_frozen_player_is_dropped() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + 50.0);
        let offer = tick(&mut world, NOW).handoffs[0].offer.clone();
        assert_eq!(
            world.apply_hit(1, mob(), LETHAL, 0, NOW),
            None,
            "the offer has its health"
        );
        assert_eq!(health_of(&mut world, 1).current(), offer.health);
    }

    #[test]
    fn a_dead_player_is_no_ghost() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X - 50.0);
        assert_eq!(tick(&mut world, NOW).ghosts[0].1.len(), 1);
        world.apply_hit(1, mob(), LETHAL, 0, NOW);
        let ghosts = tick(&mut world, NOW + TICK_MS).ghosts;
        assert!(
            ghosts.iter().all(|(_, entities)| entities.is_empty()),
            "{ghosts:?}"
        );
    }

    #[test]
    fn a_handoff_keeps_the_players_health() {
        let mut world = world_with_spawns(Vec::new());
        world.set_table(&table(&["sim-a", "sim-b"])).expect("table");
        join(&mut world, 1, BORDER_X + 50.0);
        world.apply_hit(1, mob(), SWORD_HIT, 0, NOW);
        let offer = tick(&mut world, NOW).handoffs[0].offer.clone();
        assert_eq!(offer.health, TEST_PLAYER_HEALTH - SWORD_HIT);
        let mut next = world_with_spawns(Vec::new());
        next.take(&offer, NOW, SERVER_TIME).expect("take");
        assert_eq!(
            health_of(&mut next, 1).current(),
            TEST_PLAYER_HEALTH - SWORD_HIT
        );
    }

    #[test]
    fn food_in_the_quick_slot_is_eaten_as_from_the_bag() {
        // Live 2026-10-29: the light ration (`FoodHealthRecoveryT1`, `MannequinTag` `Eat`, no
        // heal) in quick slot 1 gave no buff and stayed. Here flint stands in for the food.
        use nw_content::item_rules::{
            ConsumableRow, EffectRow, ItemRuleRow, ItemRuleSource, ItemRules,
        };
        const FOOD: &str = gear::tests::FLINT;
        const RATIONS: u32 = 2;
        let mut world = fight_at(MOB_X);
        Arc::make_mut(&mut world.content).item_rules = ItemRules::build(ItemRuleSource {
            items: vec![ItemRuleRow {
                item_id: FOOD.to_owned(),
                stats_ref: None,
                consume_on_use: true,
                not_droppable: false,
                nonremovable: false,
            }],
            consumables: vec![ConsumableRow {
                id: FOOD.to_owned(),
                add_status_effects: Some("FoodRecoveryT1".to_owned()),
                potency: Some(1.0),
                duration_override_s: Some(0.0),
                cooldown_id: None,
                cooldown_s: None,
                disabled_in_combat: false,
                use_tag: Some("Eat".to_owned()),
                mount_only: false,
                required_inactive_limit: None,
                remove_categories: None,
            }],
            effects: vec![EffectRow {
                status_id: "FoodRecoveryT1".to_owned(),
                base_duration_s: Some(1_200.0),
                tick_s: Some(2.0),
                delay_s: None,
                health: Some(10.0),
                health_share: Some(0.0),
                stamina: None,
                remove_on_death: true,
                has_fx: false,
            }],
        });
        let kits = gear::tests::kits();
        let mut gear = Gear::starter(&kits, gear::tests::CHARACTER, Some(gear::tests::BACKSTORY))
            .expect("gear");
        gear.renew(
            kits.item(FOOD).expect("food"),
            (RATIONS, slot::QUICK_SLOT_1),
            0,
            ItemReason::GmGive,
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        world.drink(1, slot::QUICK_SLOT_1, NOW, SERVER_TIME);
        let rations: u32 = world
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref())
            .map(Gear::carried)
            .unwrap_or_default()
            .iter()
            .filter(|stack| stack.item_id == FOOD)
            .map(|stack| stack.quantity)
            .sum();
        assert_eq!(rations, RATIONS - 1, "one ration eaten");
    }

    /// The test potions in quick slot 1 of player 1.
    const POTIONS: u32 = 2;

    /// A fight whose player 1 has [`POTIONS`] healing potions in quick slot 1, their class
    /// `disabled` or not.
    fn potion_world(disabled: bool) -> (SimWorld, Entity) {
        const HEAL_EFFECT: &str = "TestHeal";
        let mut source = crate::combat::test_support::test_source();
        source.consumables.push(nw_content::combat::ConsumableRow {
            id: gear::tests::POTION.to_owned(),
            cooldown_s: 1,
            cooldown_id: gear::tests::POTION.to_owned(),
            status_effects: HEAL_EFFECT.to_owned(),
            use_tag: String::new(),
        });
        source.heals.push((HEAL_EFFECT.to_owned(), 1.0, 0.0));
        let mut world = fight_at(MOB_X);
        world.combat = committed().combat_settings(
            Arc::new(test_data_of(source)),
            Arc::from([]),
            crate::combat::tests::test_mob_ai(),
        );
        if disabled {
            Arc::make_mut(&mut world.content)
                .disabled_items
                .insert(gear::tests::POTION.to_lowercase());
        }
        let kits = gear::tests::kits();
        let mut gear = Gear::starter(&kits, gear::tests::CHARACTER, Some(gear::tests::BACKSTORY))
            .expect("gear");
        gear.renew(
            kits.item(gear::tests::POTION).expect("potion"),
            (POTIONS, slot::QUICK_SLOT_1),
            0,
            ItemReason::GmGive,
        );
        let entity = world.by_connection[&connection(1)];
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        (world, entity)
    }

    #[test]
    fn a_potion_of_a_disabled_class_is_not_drunk() {
        for (disabled, left) in [(false, POTIONS - 1), (true, POTIONS)] {
            let (mut world, entity) = potion_world(disabled);
            world.drink(1, slot::QUICK_SLOT_1, NOW, SERVER_TIME);
            let potions: u32 = world
                .world
                .get::<Player>(entity)
                .and_then(|player| player.gear.as_ref())
                .map(Gear::carried)
                .unwrap_or_default()
                .iter()
                .filter(|stack| stack.item_id == gear::tests::POTION)
                .map(|stack| stack.quantity)
                .sum();
            assert_eq!(potions, left, "disabled: {disabled}");
        }
    }

    /// Retail `newchar-linux-2026-09-12`: the potion's 608 at 517.215 s, the health 548.35 to
    /// 865.59 at 517.231 s, and no 4298 in the whole ledger.
    #[test]
    fn a_drunk_potion_heals_with_its_visual_script_and_no_heal_number() {
        const HURT: u32 = 500;
        let (mut world, entity) = potion_world(false);
        let health = |world: &SimWorld| {
            world
                .world
                .get::<Vitals>(entity)
                .expect("vitals")
                .health
                .current()
        };
        let max = health(&world);
        world
            .world
            .get_mut::<Vitals>(entity)
            .expect("vitals")
            .health
            .take(HURT);
        let _ = world.take_messages();
        world.drink(1, slot::QUICK_SLOT_1, NOW, SERVER_TIME);
        assert!(health(&world) > max - HURT, "healed");
        let messages = messages_to(&world.take_messages(), 1);
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, ServerMessage::AdjustFxScripts(_)))
        );
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, ServerMessage::OnHealed(_))),
            "no heal number"
        );
    }

    /// Undying: a sim border carries the keys, the combo, the grit and the records read: the
    /// block stays up, a held key is no new press, and no record is read twice.
    #[test]
    fn a_crossing_keeps_the_keys_and_the_records_read() {
        const AT_MS: u64 = 50_000;
        let mut old = super::Vitals::new(super::Health::full(100), true);
        old.hold_block(true, false);
        old.keys.down = true;
        old.keys.blocking = true;
        old.keys.combo = Some(ComboState {
            step: 2,
            kind: AttackKind::Heavy,
            started_ms: AT_MS - 300,
        });
        old.last_attack_ms = Some(AT_MS - 300);
        old.lock_target = Some(77);
        old.dodge_held = true;
        let carried = old.carried_keys(AT_MS);
        // Another sim's clock: only the ages cross.
        let mut new = super::Vitals::new(super::Health::full(100), true);
        new.continue_keys(&carried, Some(41), 9_000);
        assert_eq!(new.carried_keys(9_000), carried);
        assert!(new.keys.blocking && new.keys.down, "the block and the attack key stay down");
        assert_eq!(new.input_counter, Some(41));
        assert_eq!(new.weapon_key_counter, Some(41));
        assert!(!old.crossing_busy(AT_MS), "a held block holds no handoff");
    }
}
