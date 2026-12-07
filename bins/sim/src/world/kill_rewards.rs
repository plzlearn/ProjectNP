// SPDX-License-Identifier: AGPL-3.0-or-later
//! The experience of a mob kill (progression note, section 7; [`nw_content::kill_rewards`]):
//! the killer's character experience, the mastery of the weapon in its hand and, by a share,
//! the mastery of its other worn weapon, each times the remote config's multiplier of its
//! progression and the share the killer's held effects add to it (`Token_Weapon_1`; Observed,
//! `Playthrough_Part_02` 1505.5 s with the token held: a kill of raw 15.0000006 (f32 25 x 0.6)
//! gave the held sword 64 = 16 x 2 x 2 and the other weapon 12 = ceil(2.25) x 2 x 2), and the
//! kill's meta achievement counters and season stats. The raw experience takes the level gap
//! to the killer's shown (one-based) level; the character gains the raw rounded down, at least
//! one point, times the multiplier and its territory experience share, rounded down once
//! (Observed over 2,213 retail kills, findings `2026-11-13-kill-xp-rounding.md`; the same
//! kill gave the character +33 = floor(15 x 2 x 1.122853) at 5 territory experience points).
//!
//! The kill also fires its game event ([`nw_content::kill_rewards`]): its coins, the standing of
//! the territory the killer is in, its azoth, umbral shards and item, and its entry in the
//! killer's game event log ([`super::game_event_log`]).
//!
//! In a catacombs run and an expedition every player of the instance gets the kill's game
//! event, with the share of [`kill_share`] in its entry (Observed, 62 group, expedition and
//! catacomb ledgers: Amrine expedition, 73 mob deaths and 73 entries with five players, each
//! share 1.0; `CATACOMBS5` 39 entries of share 0.7 with two players, then 28 of 0.6 after the
//! third joined at 902 s; a solo run 1.0). The share does not scale what the event gives
//! (Observed: the fodder kills gave 4 souls at 0.6 and at 0.7). Elsewhere only the killer gets
//! it. Character and weapon experience stay the killer's (Inferred: no ledger shows a group
//! member below the level cap; the Amrine player was at the cap).
//!
//! In the open world a kill credits every player of this sim that hit the mob in the credit time
//! for the credit's share of its health and stands in the credit range ([`KillCredits`]; the
//! killer always): each gets the character and weapon experience and the game event, times the
//! credit modifier of their count ([`nw_content::kill_rewards::event_credit`]; Observed, two
//! players 0.7 of the raw experience, 0.8 of the coins and 0.7 of the standing, findings
//! `2026-11-13-kill-xp-rounding.md`). Inferred: the meta achievement and season counters stay the
//! killer's, and an instance kill keeps the run share above, not the credit modifier.
//!
//! A quest kill and the loot bags of a kill are the killer's and each player's that its credit
//! takes ([`SimWorld::kill_credit_takers`]), in an instance and in the open world (Observed in
//! an expedition, [`SimWorld::drop_loot`]; Observed: the "Loot" modifier of the event credit
//! data is 1.0 for each count of credited players, so each credited player has loot; Inferred:
//! the open world credits a quest kill and a bag as it credits the experience above).
//!
//! Undying (T354): a player of another sim that hits a mob of this sim from across the border
//! counts for its credit as a player of this sim does ([`KillCredits::note_remote`]); it stands
//! in the credit range when its ghost does. Its sim hears of the kill ([`nw_bus::KillCredit`])
//! and gives it the experience, game event, quest kill and loot bag
//! ([`SimWorld::kill_credit_in`]). The players of this sim are credited when the killer is on
//! the other sim too. A tutorial mob's character experience comes from the tutorial's own order
//! (its `KillExperience`); its masteries come from here.

use std::collections::HashMap;
use std::sync::Arc;

use bevy_ecs::entity::Entity;
use nw_bus::BusId;
use nw_content::instances::InstanceKind;
use nw_content::kill_rewards::{
    CREDIT_HEALTH_SHARE, CREDIT_RANGE_M, CREDIT_TIME_LIMIT_MS, CreditModifier, KillGameEvent,
    character_points, event_credit, held_weapon_points, other_weapon_points,
};
use nw_content::rewards::Reward;
use nw_messages::paperdoll::slot;

use super::game_event_log::{GrantedEvent, UMBRAL_CURRENCY, WHOLE_SHARE};
use super::gear::{Gear, ItemReason};
use super::meta_achievements::MetaEvent;
use super::quest_objects::{gain_experience, grant};
use super::seasons::SeasonEvent;
use super::status_effects::GainKind;
use super::tradeskill::{AZOTH_CURRENCY, ONE_FIRING, progression_gain};
use super::wallet::CoinReason;
use super::{Body, Player, Position, SimWorld};
use crate::player_content::PlayerContent;

/// One firing of a gain.
const ONCE: u32 = 1;
/// The share of a kill's game event of each player of a catacombs run, by the run's players
/// (one, two, three; module text, Observed).
const CATACOMB_KILL_SHARES: [f32; 3] = [1.0, 0.7, 0.6];

/// One player's hits on one mob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CreditHits {
    /// The player's entity number.
    player: u64,
    /// The health its hits took since its credit began.
    damage: u64,
    /// When it last hit (sim ms).
    last_ms: u64,
}

impl CreditHits {
    /// The hits still credit at `now_ms`: the last is no older than the credit time.
    fn fresh(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_ms) <= CREDIT_TIME_LIMIT_MS
    }
}

/// The players' hits on each mob that may credit them for its kill (module text), by the mob's
/// entity number.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct KillCredits {
    hits: HashMap<u64, Vec<CreditHits>>,
    /// Undying (T354): the sim of each player of another sim that hit a mob here.
    remote: HashMap<u64, BusId>,
    /// Undying (T354): where each of them stood at its last hit, by its own sim's word
    /// ([`nw_bus::Hit::attacker_at`], centimetres).
    remote_at: HashMap<u64, [i32; 3]>,
    /// Undying (T386): when the next walk over every mob's hits drops the stale ones.
    next_prune_ms: u64,
    /// Undying (T386): when the last kill took its hits (sim ms).
    last_take_ms: u64,
    /// Undying (T386): a walk dropped hits since the players of other sims were last checked.
    pruned: bool,
}

/// Undying (T354): what a kill's rewards read of its mob, here or on the mob's sim.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct KilledMob {
    /// The mob's entity number.
    pub(super) entity: u64,
    /// crc32 of its vitals id.
    pub(super) vitals: u32,
    /// Its spawn category.
    pub(super) category: Option<u32>,
    /// Its level.
    pub(super) level: u32,
    /// Its corpse and its spawn point, when known.
    pub(super) places: Option<(Position, Position)>,
}

impl KillCredits {
    /// Undying (T354): player `player` of sim `sim` hits a mob here from across the border.
    fn note_remote(&mut self, player: u64, sim: &BusId) {
        if self.remote.get(&player) != Some(sim) {
            self.remote.insert(player, sim.clone());
        }
    }

    /// Player `player` hit mob `mob` for `amount` at `now_ms`; a player whose last hit is older
    /// than the credit time starts over (Inferred).
    fn note(&mut self, mob: u64, player: u64, amount: u32, now_ms: u64) {
        let hits = self.hits.entry(mob).or_default();
        match hits.iter_mut().find(|hits| hits.player == player) {
            // Undying (T386): a stale hit a walk on every kill would have dropped starts over at
            // the end, as it did then.
            Some(old) if self.last_take_ms.saturating_sub(old.last_ms) > CREDIT_TIME_LIMIT_MS => {
                hits.retain(|hits| hits.player != player);
                hits.push(CreditHits {
                    player,
                    damage: u64::from(amount),
                    last_ms: now_ms,
                });
            }
            Some(hits) => {
                if now_ms.saturating_sub(hits.last_ms) > CREDIT_TIME_LIMIT_MS {
                    hits.damage = 0;
                }
                hits.damage = hits.damage.saturating_add(u64::from(amount));
                hits.last_ms = now_ms;
            }
            None => hits.push(CreditHits {
                player,
                damage: u64::from(amount),
                last_ms: now_ms,
            }),
        }
    }

    /// The players whose hits on mob `mob` of `max_health` credit them at `now_ms`, in the
    /// order they first hit; the hits stay.
    fn credited(&self, mob: u64, max_health: u32, now_ms: u64) -> Vec<u64> {
        let needed = f64::from(max_health) * f64::from(CREDIT_HEALTH_SHARE);
        self.hits
            .get(&mob)
            .into_iter()
            .flatten()
            .filter(|hits| hits.fresh(now_ms) && damage_amount(hits.damage) >= needed)
            .map(|hits| hits.player)
            .collect()
    }

    /// [`KillCredits::credited`], then the mob's hits go, and so do every mob's hits older than
    /// the credit time. Undying (T386): the walk over every mob runs once per credit time, not
    /// on every kill; a stale hit counts for nothing either way.
    fn take(&mut self, mob: u64, max_health: u32, now_ms: u64) -> Vec<u64> {
        let credited = self.credited(mob, max_health, now_ms);
        self.hits.remove(&mob);
        self.last_take_ms = self.last_take_ms.max(now_ms);
        if now_ms >= self.next_prune_ms {
            self.hits.retain(|_, hits| {
                hits.retain(|hits| hits.fresh(now_ms));
                !hits.is_empty()
            });
            self.next_prune_ms = now_ms.saturating_add(CREDIT_TIME_LIMIT_MS);
            self.pruned = true;
        }
        credited
    }

    /// Undying (T354): the players of other sims with no hits left are forgotten. Undying
    /// (T386): only after a walk dropped stale hits; each hit across the border notes its
    /// player again.
    fn forget_idle_remote(&mut self) {
        if std::mem::take(&mut self.pruned) && !self.remote.is_empty() {
            let hits = &self.hits;
            self.remote
                .retain(|player, _| hits.values().flatten().any(|hit| hit.player == *player));
            let remote = &self.remote;
            self.remote_at
                .retain(|player, _| remote.contains_key(player));
        }
    }
}

/// A damage total as a float (far below 2^53).
#[allow(
    clippy::cast_precision_loss,
    reason = "a damage total is far below 2^53"
)]
fn damage_amount(damage: u64) -> f64 {
    damage as f64
}

/// The share of a kill's game event in an instance of `kind` with `players` players (module
/// text): a catacombs run's share of its players (a run holds three at most; Inferred: more
/// keep the share of three), a whole share elsewhere.
fn kill_share(kind: Option<InstanceKind>, players: usize) -> f32 {
    match kind {
        Some(InstanceKind::Catacombs) => CATACOMB_KILL_SHARES
            .get(players.saturating_sub(1))
            .or(CATACOMB_KILL_SHARES.last())
            .copied()
            .unwrap_or(WHOLE_SHARE),
        _ => WHOLE_SHARE,
    }
}

impl SimWorld {
    /// Mob `mob` died by a hit of player `killer` (entity number): an Outpost Rush match hears
    /// it ([`super::outpost_rush_boss`]), an expedition scores a named kill
    /// ([`SimWorld::expedition_mob_killed`]), the killer gains the kill's character and weapon
    /// mastery experience and its game event, and its meta achievements count the kill.
    pub(super) fn reward_kill(&mut self, mob: u64, killer: u64) {
        self.outpost_rush_mob_killed(mob, killer);
        self.expedition_mob_killed(mob);
        let Some(facts) = self.killed_mob(mob) else {
            return;
        };
        let (vitals, mob_level) = (facts.vitals, facts.level);
        let content = Arc::clone(&self.content);
        let kind = self.instance_kind();
        let tutorial_mob = self.mobs.owner(mob).is_some();
        let killer_entity = self.player_by_number(killer);
        if matches!(
            kind,
            Some(InstanceKind::Catacombs | InstanceKind::Expedition)
        ) {
            let Some(entity) = killer_entity else {
                return;
            };
            self.kill_credits.hits.remove(&mob);
            let credit = event_credit(1);
            self.give_kill_experience(entity, vitals, mob_level, credit, tutorial_mob);
            if let Some(fired) = content.kill_rewards.kill_event(vitals, mob_level) {
                let takers = self.kill_event_takers(kind, (entity, killer));
                let share = kill_share(kind, takers.len());
                for (taker, number) in takers {
                    self.give_kill_event(taker, number, &fired, share);
                }
            }
        } else if self.is_credit_player(killer) {
            // Undying (T354): the killer and the hitters of every sim; this sim's get it here.
            let credited = self.credited_numbers(mob, killer);
            let credit = event_credit(credited.len());
            let fired = content
                .kill_rewards
                .kill_event(vitals, mob_level)
                .map(|fired| credit.event(&fired));
            for &number in &credited {
                let Some(taker) = self.player_by_number(number) else {
                    continue;
                };
                self.give_kill_experience(taker, vitals, mob_level, credit, tutorial_mob);
                if let Some(fired) = &fired {
                    self.give_kill_event(taker, number, fired, WHOLE_SHARE);
                }
            }
            if !tutorial_mob {
                self.credit_other_sims(&facts, &credited, killer);
            }
            self.kill_credits.forget_idle_remote();
        }
        if let Some(entity) = killer_entity {
            self.count_kill(entity, vitals, mob_level);
        }
    }

    /// The kill's meta achievement and season counters of killer `entity` (module text).
    fn count_kill(&mut self, entity: Entity, vitals: u32, mob_level: u32) {
        let content = Arc::clone(&self.content);
        let (vitals_id, categories) = content
            .kill_types
            .of(vitals)
            .map(|(id, categories)| (id, categories.to_vec()))
            .unwrap_or_default();
        self.meta_event(
            entity,
            MetaEvent::Kill {
                categories: &categories,
            },
        );
        let weapon = self
            .world
            .get::<Player>(entity)
            .and_then(|player| player.gear.as_ref()?.main_weapon())
            .and_then(|(item, _)| content.kill_rewards.weapon_mastery(item));
        self.season_event(
            entity,
            SeasonEvent::Kill {
                vitals_id,
                categories: &categories,
                level: mob_level,
                weapon,
            },
        );
    }

    /// Undying (T354): what the rewards of a kill of mob `mob` here read of it; `None` for a
    /// mob that is not here.
    pub(super) fn killed_mob(&self, mob: u64) -> Option<KilledMob> {
        Some(KilledMob {
            entity: mob,
            vitals: self.mobs.vitals_of(mob)?,
            category: self.mobs.category_of(mob),
            level: self.mobs.level(mob).unwrap_or_default(),
            places: self.mobs.places(mob),
        })
    }

    /// Undying (T354): player `attacker` of sim `sim` hit mob `mob` here from across the border:
    /// its hits count for the kill's credit.
    pub(super) fn note_remote_attacker(&mut self, mob: u64, attacker: u64, sim: &BusId) {
        if *sim != self.me.id && self.mobs.get(mob).is_some() {
            self.kill_credits.note_remote(attacker, sim);
        }
    }

    /// Undying (T354): player `attacker` of sim `sim` stood at `at` when it hit mob `mob` here:
    /// its place for the credit range while no ghost of it is seen.
    pub(super) fn note_remote_place(&mut self, mob: u64, attacker: u64, sim: &BusId, at: [i32; 3]) {
        if *sim != self.me.id && self.mobs.get(mob).is_some() {
            self.kill_credits.remote_at.insert(attacker, at);
        }
    }

    /// Undying (T354): the credit of the kill of `facts` by `killer` for the players of other
    /// sims among `credited` (every credited player), one message per sim
    /// ([`SimWorld::take_kill_credits`]). Only an open-world sim credits across the border.
    fn credit_other_sims(&mut self, facts: &KilledMob, credited: &[u64], killer: u64) {
        let Some((corpse, spawn)) = facts.places else {
            return;
        };
        if self.cells.is_none() || self.is_tutorial() {
            return;
        }
        let mut by_sim: std::collections::BTreeMap<BusId, Vec<u64>> =
            std::collections::BTreeMap::new();
        for &number in credited {
            if self.player_by_number(number).is_none()
                && let Some(sim) = self.kill_credits.remote.get(&number)
            {
                by_sim.entry(sim.clone()).or_default().push(number);
            }
        }
        let count = u32::try_from(credited.len()).unwrap_or(u32::MAX);
        for (sim, players) in by_sim {
            let credit = nw_bus::KillCredit {
                from: self.me.id.clone(),
                mob: facts.entity,
                vitals_id: facts.vitals,
                category_id: facts.category,
                level: facts.level,
                corpse: corpse.into(),
                spawn: spawn.into(),
                credited: count,
                killer: players.contains(&killer).then_some(killer),
                players,
            };
            self.kill_credits_out.push((sim, credit));
        }
    }

    /// Undying (T354): the kill credits for other sims since the last call.
    pub fn take_kill_credits(&mut self) -> Vec<(BusId, nw_bus::KillCredit)> {
        std::mem::take(&mut self.kill_credits_out)
    }

    /// Undying (T354): another sim's kill of its mob credits players of this sim (module
    /// text): each gets the experience and game event under the kill's credit modifier, the
    /// quest kill and its own loot bag at the corpse; the killer counts the kill.
    pub fn kill_credit_in(&mut self, credit: &nw_bus::KillCredit, now_ms: u64) {
        if credit.from == self.me.id {
            return;
        }
        let facts = KilledMob {
            entity: credit.mob,
            vitals: credit.vitals_id,
            category: credit.category_id,
            level: credit.level,
            places: Some((Position::from(credit.corpse), Position::from(credit.spawn))),
        };
        let content = Arc::clone(&self.content);
        let modifier = event_credit(usize::try_from(credit.credited).unwrap_or(usize::MAX));
        let fired = content
            .kill_rewards
            .kill_event(facts.vitals, facts.level)
            .map(|fired| modifier.event(&fired));
        for &number in &credit.players {
            let Some(entity) = self.player_by_number(number) else {
                continue;
            };
            tracing::debug!(player = number, mob = credit.mob, from = %credit.from, "kill credit from another sim");
            self.give_kill_experience(entity, facts.vitals, facts.level, modifier, false);
            if let Some(fired) = &fired {
                self.give_kill_event(entity, number, fired, WHOLE_SHARE);
            }
            self.quest_kill_of(&facts, &[number], now_ms);
            self.drop_loot_for(&facts, number, now_ms);
            if credit.killer == Some(number) {
                self.count_kill(entity, facts.vitals, facts.level);
            }
        }
    }
}

impl SimWorld {
    /// Player `attacker` (entity number) hit mob `mob` for `amount`: the hit counts for its
    /// credit of the mob's kill (module text). A hit of a mob or of a player of another sim
    /// counts for nothing; Undying (T354): a player of another sim counts
    /// ([`SimWorld::note_remote_attacker`]).
    pub(super) fn note_mob_damage(&mut self, mob: u64, attacker: u64, amount: u32) {
        if amount == 0
            || (self.player_by_number(attacker).is_none()
                && !self.kill_credits.remote.contains_key(&attacker))
        {
            return;
        }
        let now_ms = self.last_now_ms;
        self.kill_credits.note(mob, attacker, amount, now_ms);
    }

    /// The players a kill of mob `mob` by player `killer` (entity number) credits (module
    /// text): the killer, then each other player whose hits credit it and that stands in the
    /// credit range of the mob. The hits go.
    fn credited_numbers(&mut self, mob: u64, killer: u64) -> Vec<u64> {
        let (max_health, at) = self.credit_mob(mob);
        let hitters = self.kill_credits.take(mob, max_health, self.last_now_ms);
        self.in_credit_range(hitters, killer, at)
    }

    /// The players a kill of mob `mob` by player `killer` (entity number) credits for its quest
    /// kill and its loot bags (module text): the killer and each other player whose hits credit
    /// it and that stands in the credit range. The hits stay for the kill's rewards.
    pub(super) fn kill_credit_takers(&mut self, mob: u64, killer: u64) -> Vec<u64> {
        if !self.is_credit_player(killer) {
            return vec![killer];
        }
        let (max_health, at) = self.credit_mob(mob);
        let hitters = self
            .kill_credits
            .credited(mob, max_health, self.last_now_ms);
        self.in_credit_range(hitters, killer, at)
    }

    /// The full health and the place of mob `mob` for its kill credit (no mob: no health and
    /// no place).
    fn credit_mob(&self, mob: u64) -> (u32, Option<Position>) {
        let (max_health, at) = self
            .mobs
            .get(mob)
            .map(|mob| (mob.health.max(), mob.position))
            .unzip();
        (max_health.unwrap_or_default(), at)
    }

    /// The killer `killer` (entity number), then each other player of `hitters` (entity
    /// numbers) that stands in the credit range of the mob's place `at`: a player of this sim,
    /// or (Undying, T354) one of another sim whose ghost is here.
    fn in_credit_range(
        &mut self,
        hitters: Vec<u64>,
        killer: u64,
        at: Option<Position>,
    ) -> Vec<u64> {
        let mut credited = vec![killer];
        for number in hitters {
            if number == killer {
                continue;
            }
            let in_range = self.credit_place(number).is_some_and(|position| {
                at.is_some_and(|at| {
                    let (dx, dy, dz) = (position.x - at.x, position.y - at.y, position.z - at.z);
                    (dx * dx + dy * dy + dz * dz).sqrt() <= CREDIT_RANGE_M
                })
            });
            if in_range {
                credited.push(number);
            }
        }
        credited
    }

    /// Undying (T354): whether `number` is a player that a kill credits: one of this sim, or one
    /// of another sim that hit a mob here. A mob or a siege area kill credits nobody.
    fn is_credit_player(&mut self, number: u64) -> bool {
        self.player_by_number(number).is_some() || self.kill_credits.remote.contains_key(&number)
    }

    /// Where player `number` stands for a kill credit: its body here, else (Undying, T354) its
    /// ghost from the sim it hit from.
    fn credit_place(&mut self, number: u64) -> Option<Position> {
        if let Some(entity) = self.player_by_number(number) {
            return self
                .world
                .get::<Body>(entity)
                .map(|body| body.motion.position());
        }
        let sim = self.kill_credits.remote.get(&number)?;
        self.ghosts
            .get(sim)
            .and_then(|ghosts| {
                ghosts
                    .entities
                    .iter()
                    .find(|ghost| ghost.entity == number && ghost.player.is_some())
            })
            .map(|ghost| ghost.position)
            .or_else(|| {
                let at = self.kill_credits.remote_at.get(&number)?;
                Some(Position::from(nw_bus::Hit::point_of_cm(*at)))
            })
    }

    /// Player `entity` gets the character and weapon experience of a kill of a mob of vitals
    /// type `vitals` and level `mob_level` under the credit modifier `credit`: a tutorial mob
    /// gives no character experience here (module text).
    fn give_kill_experience(
        &mut self,
        entity: Entity,
        vitals: u32,
        mob_level: u32,
        credit: CreditModifier,
        tutorial_mob: bool,
    ) {
        let content = Arc::clone(&self.content);
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let player = &mut *player;
        let player_level = content.progression.shown_level_of(player.experience);
        let raw = content
            .kill_experience
            .of(mob_level)
            .and_then(|base| {
                content
                    .kill_rewards
                    .raw_experience(vitals, base, mob_level, player_level)
            })
            .map(|raw| credit.raw_experience(raw));
        if let Some(raw) = raw
            && !tutorial_mob
        {
            gain_experience(player, character_points(raw), &content.gameplay.xp);
        }
        let raw = raw.unwrap_or_default();
        for (mastery_id, points) in mastery_gains(&content, player.gear.as_ref(), raw) {
            let Some(mastery) = content.progression.mastery(&mastery_id) else {
                continue;
            };
            let multiplier = content.gameplay.xp.progression(&mastery_id)
                * player.status_effects.gain_scale(
                    &content.status_effects,
                    &mastery_id,
                    GainKind::Progression,
                );
            player.masteries.gain(
                mastery,
                progression_gain(f64::from(points), ONCE, multiplier),
            );
        }
    }

    /// The players that get the game event of a kill by `killer` (entity, number) on a sim of
    /// the instance kind `kind` (module text): every player of a catacombs run or an
    /// expedition, else the killer alone.
    fn kill_event_takers(
        &mut self,
        kind: Option<InstanceKind>,
        killer: (Entity, u64),
    ) -> Vec<(Entity, u64)> {
        if !matches!(
            kind,
            Some(InstanceKind::Catacombs | InstanceKind::Expedition)
        ) {
            return vec![killer];
        }
        let mut query = self.world.query::<(Entity, &Player)>();
        query
            .iter(&self.world)
            .map(|(entity, player)| (entity, player.number))
            .collect()
    }

    /// Player `entity` (`number`) gets the game event `fired` of a kill with the share `share`
    /// in its entry: its coins, the standing of the territory it is in, its azoth and umbral
    /// shards (each to its cap), its item, and its entry in the log.
    fn give_kill_event(&mut self, entity: Entity, number: u64, fired: &KillGameEvent, share: f32) {
        let content = Arc::clone(&self.content);
        let event = fired.event.as_str();
        if fired.coins > 0
            && let Some(mut player) = self.world.get_mut::<Player>(entity)
        {
            let wallet = Reward {
                coins: fired.coins,
                ..Reward::default()
            };
            grant(&mut player, (&wallet, CoinReason::Loot), &content.gameplay);
        }
        if fired.standing > 0.0
            && let Some(territory) = self.current_territory(number)
        {
            let (kind, points) = (GainKind::Standing, fired.standing);
            self.gain_categorical(number, event, &territory, kind, points, ONE_FIRING);
        }
        let currencies = [
            (AZOTH_CURRENCY, GainKind::Azoth, fired.azoth),
            (UMBRAL_CURRENCY, GainKind::Progression, fired.umbral),
        ];
        for (id, kind, points) in currencies
            .into_iter()
            .filter(|(_, _, points)| *points > 0.0)
        {
            self.gain_categorical(number, event, id, kind, points, ONE_FIRING);
        }
        let items = fired
            .item
            .clone()
            .map(|item| self.give_loot_listed(number, vec![item], ItemReason::Loot, self.server_ms))
            .unwrap_or_default();
        let granted = GrantedEvent {
            share,
            coins: fired.coins,
            standing: fired.standing,
            azoth: fired.azoth,
            umbral: fired.umbral,
            items,
            ..GrantedEvent::of(event)
        };
        self.log_game_event(number, &granted);
    }
}

/// The weapon mastery points of a kill of raw experience `raw` by a player wearing `gear`
/// (before the multipliers): the weapon in the hand gains [`held_weapon_points`], each other
/// worn main-hand weapon of another mastery [`other_weapon_points`].
fn mastery_gains(content: &PlayerContent, gear: Option<&Gear>, raw: f32) -> Vec<(String, u32)> {
    let Some(gear) = gear else {
        return Vec::new();
    };
    if raw <= 0.0 {
        return Vec::new();
    }
    let rewards = &content.kill_rewards;
    let held = gear
        .main_weapon()
        .and_then(|(item, _)| rewards.weapon_mastery(item))
        .map(str::to_owned);
    let mut gains: Vec<(String, u32)> = held
        .iter()
        .map(|mastery| (mastery.clone(), held_weapon_points(raw)))
        .collect();
    for option in slot::MAIN_HAND_OPTION_1..=slot::MAIN_HAND_OPTION_3 {
        let Some(mastery) = gear
            .worn_item(option)
            .and_then(|item| rewards.weapon_mastery(item))
        else {
            continue;
        };
        if gains
            .iter()
            .any(|(known, _)| known.eq_ignore_ascii_case(mastery))
        {
            continue;
        }
        gains.push((mastery.to_owned(), other_weapon_points(raw)));
    }
    gains
}

#[cfg(test)]
mod tests {
    use nw_content::combat::{CombatData, CombatRows, MobType};
    use nw_content::kill_rewards::{
        CreatureMods, KILL_EVENT, KillEventRow, KillLevel, KillRewards, MobRow,
    };
    use nw_content::progression::Progression;
    use nw_content::rewards::KillExperience;
    use nw_content::status_effects::{
        EffectSourceRow, RewardMods, StatusEffectRules, StatusEffectSource,
    };
    use nw_formats::objectstream::lowercase_crc32;
    use nw_messages::{MemberState, ReplicatedList};
    use nw_world::records::VitalsSpawn;

    use super::*;
    use crate::mobs::mob_entity;
    use crate::world::gear::tests::{STAFF, SWORD, gear_with_staff};
    use crate::world::tests::{
        MANY, MAX_PLAYERS, NOW, SERVER_TIME, admit_at, settings, table, world_with_combat,
        world_with_spawns,
    };

    const PLAYER: u64 = 41;
    const SWORD_MASTERY: &str = "SwordAbilityTable";
    const STAFF_MASTERY: &str = "LifeMagicAbilityTable";
    const LEGION: &str = "Legion_Legionnaire_FTUE";
    /// Retail `RewardData` level 1 `KillExperience`.
    const LEVEL_ONE_KILL: i64 = 10;
    /// Retail `RewardModifierData` `Solo`.
    const SOLO: CreatureMods = CreatureMods {
        experience: 1.0,
        currency: 1.0,
        standing: 5.0,
        azoth: 1.0,
    };
    /// Retail `RewardData` level 1 `KillCurrency` and `KillAzoth`.
    const LEVEL_ONE: KillLevel = KillLevel {
        currency: 100.0,
        azoth: 5.0,
    };
    /// Retail `javelin.xp-multipliers` of the character and of each weapon mastery.
    const RETAIL_MULTIPLIER: f64 = 2.0;
    /// The weapon experience boost (build 25810808 `Token_Weapon_1`).
    const TOKEN: &str = "Token_Weapon_1";

    fn content() -> PlayerContent {
        PlayerContent {
            progression: Progression::build(
                [(0, 0), (1, 150)],
                [(0, 10), (1, 50), (2, 70)],
                [(SWORD_MASTERY, 3), (STAFF_MASTERY, 3)],
            ),
            kill_experience: KillExperience::build([(1, LEVEL_ONE_KILL)]),
            kill_rewards: KillRewards::build(
                [MobRow {
                    vitals_id: LEGION,
                    creature_type: Some("Solo"),
                    no_exp_no_coin: None,
                    kill_event_override: None,
                }],
                [],
                [("Solo", SOLO)],
                [],
                [(SWORD, SWORD_MASTERY), (STAFF, STAFF_MASTERY)],
                [(1, LEVEL_ONE)],
                [(
                    KILL_EVENT,
                    KillEventRow {
                        azoth: true,
                        ..KillEventRow::default()
                    },
                )],
            ),
            ..PlayerContent::default()
        }
    }

    #[test]
    fn the_held_weapon_gains_the_kill_and_the_other_a_share() {
        let content = content();
        let gear = gear_with_staff();
        let held = gear
            .main_weapon()
            .and_then(|(item, _)| content.kill_rewards.weapon_mastery(item))
            .expect("a weapon in the hand")
            .to_owned();
        let other = if held == SWORD_MASTERY {
            STAFF_MASTERY
        } else {
            SWORD_MASTERY
        };
        // Retail newchar 2026-09-18, first island kill: the held greatsword 10 and the worn
        // blunderbuss 2 before the multiplier 2.
        assert_eq!(
            mastery_gains(&content, Some(&gear), 10.0),
            [(held.clone(), 10), (other.to_owned(), 2)]
        );
        // A kill of raw 5.5 (a `Solo-` mob): 6 and 1.
        assert_eq!(
            mastery_gains(&content, Some(&gear), 5.5),
            [(held, 6), (other.to_owned(), 1)]
        );
        assert!(mastery_gains(&content, Some(&gear), 0.0).is_empty());
        assert!(mastery_gains(&content, None, 10.0).is_empty());
    }

    /// Retail shares of a kill's game event: a catacombs run's 1.0, 0.7 and 0.6 for one, two
    /// and three players (the share of three above); an expedition and the open world 1.0.
    #[test]
    fn the_kill_share_follows_the_run_players() {
        let catacombs = Some(InstanceKind::Catacombs);
        let shares: Vec<f32> = (1..=4)
            .map(|players| kill_share(catacombs, players))
            .collect();
        assert_eq!(shares, [1.0, 0.7, 0.6, 0.6]);
        assert_eq!(kill_share(Some(InstanceKind::Expedition), 5), WHOLE_SHARE);
        assert_eq!(kill_share(None, 1), WHOLE_SHARE);
    }

    /// Retail `CATACOMBS5`: with two players in the run, each gets the kill's entry with the
    /// share 0.7 and the whole coins; on the open world only the killer gets it.
    #[test]
    fn a_run_kill_gives_every_player_the_event_with_the_run_share() {
        use crate::world::catacombs::tests::{PLAYER as KILLER, admit_run_player, arrived_run};
        const OTHER: u64 = KILLER + 1;
        const COINS: u64 = 40;
        const TWO_PLAYER_SHARE: f32 = 0.7;
        let (mut world, _) = arrived_run();
        admit_run_player(&mut world, OTHER);
        let kind = world.instance_kind();
        assert_eq!(kind, Some(InstanceKind::Catacombs));
        let killer = world.player_by_number(KILLER).expect("killer");
        let takers = world.kill_event_takers(kind, (killer, KILLER));
        assert_eq!(takers.len(), 2, "both players of the run");
        let share = kill_share(kind, takers.len());
        let fired = KillGameEvent {
            event: KILL_EVENT.to_owned(),
            coins: COINS,
            ..KillGameEvent::default()
        };
        for (entity, number) in takers {
            world.give_kill_event(entity, number, &fired, share);
        }
        for number in [KILLER, OTHER] {
            let entity = world.player_by_number(number).expect("player");
            let mut log = world
                .world
                .get::<Player>(entity)
                .expect("player")
                .game_events
                .clone();
            let member = log.take_member(1).expect("the kill's entry");
            let MemberState::GameEvents(state) = member.state else {
                panic!("a game event member");
            };
            let Some(ReplicatedList::Full(list)) = state.game_events else {
                panic!("the first entry goes in full");
            };
            let entry = list.elements.last().expect("an entry");
            assert_eq!(entry.event, lowercase_crc32(KILL_EVENT));
            let coins = u32::try_from(COINS).expect("coins");
            assert_eq!((entry.amount_a, entry.value_a), (TWO_PLAYER_SHARE, coins));
        }
        assert_eq!(
            world.kill_event_takers(None, (killer, KILLER)),
            [(killer, KILLER)],
            "the open world's killer alone"
        );
    }

    #[test]
    fn a_kill_takes_the_shown_level_gap_the_least_points_and_the_territory_share() {
        use nw_content::character_points::{
            territory_experience_point_crc, territory_experience_share, territory_pool_crc,
        };
        /// A critter (`RewardModifierData` `Critter`: experience 0, a reward all the same).
        const CRITTER: &str = "Turkey";
        /// Retail territory 12 and 5 `TB_GainXP` points (`Playthrough_Part_02`).
        const TERRITORY: u16 = 12;
        const TERRITORY_POINTS: u16 = 5;
        /// Retail `LevelDisparityData`: -10 cuts kill experience by 40 %.
        const GAPS: [(i64, f64); 2] = [(-10, -0.4), (3, 0.0)];
        /// Level 10 (zero-based; shown 11) starts at 1,000 experience in this table.
        const LEVEL_TEN: u32 = 1_000;
        const LEVEL_STEP: i64 = 100;
        let mut world = world_with_spawns(
            [LEGION, CRITTER]
                .into_iter()
                .map(|vitals| VitalsSpawn {
                    vitals_id: lowercase_crc32(vitals),
                    level: 1,
                    position: [0.0, 10.0, 50.0],
                    ..VitalsSpawn::default()
                })
                .collect(),
        );
        let mut content = content();
        content.progression = Progression::build(
            (0..=10).map(|level| (level, level * LEVEL_STEP)),
            [(0, 10), (1, 50), (2, 70)],
            [(SWORD_MASTERY, 3), (STAFF_MASTERY, 3), ("12", 3)],
        );
        content.kill_rewards = KillRewards::build(
            [
                MobRow {
                    vitals_id: LEGION,
                    creature_type: Some("Solo"),
                    no_exp_no_coin: None,
                    kill_event_override: None,
                },
                MobRow {
                    vitals_id: CRITTER,
                    creature_type: Some("Critter"),
                    no_exp_no_coin: None,
                    kill_event_override: None,
                },
            ],
            [],
            [("Solo", SOLO), ("Critter", CreatureMods::default())],
            GAPS,
            [],
            [(1, LEVEL_ONE)],
            [],
        );
        content.gameplay.xp.character = RETAIL_MULTIPLIER;
        world.content = Arc::new(content);
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(PLAYER).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .experience = LEVEL_TEN;
        let gained = |world: &mut SimWorld, mob: u64| {
            let before = world
                .world
                .get::<Player>(entity)
                .expect("player")
                .experience;
            world.reward_kill(mob, PLAYER);
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .experience
                - before
        };
        // Retail `Playthrough_Part_03` 5863.2 s: the gap is to the shown level 11, -10, so the
        // level 1 mob gives floor(10 x 0.6) = 6 points, x 2 (the zero-based level 10 would be
        // -9: no cut, 20).
        assert_eq!(gained(&mut world, mob_entity(0)), 12);
        // A critter gives the least point (retail `Turkey` +2).
        assert_eq!(gained(&mut world, mob_entity(1)), 2);
        // In territory 12 with 5 experience points: floor(6 x 2 x 1.122853) = 13.
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.masteries = std::mem::take(&mut player.masteries).with_territory_points(&[(
                territory_pool_crc("12"),
                territory_experience_point_crc(),
                TERRITORY_POINTS,
            )]);
        }
        world.territory_changed(entity, TERRITORY, true);
        let share = world
            .world
            .get::<Player>(entity)
            .expect("player")
            .territory_experience_share;
        assert!((share - territory_experience_share(TERRITORY_POINTS)).abs() < f64::EPSILON);
        assert_eq!(gained(&mut world, mob_entity(0)), 13);
        assert_eq!(gained(&mut world, mob_entity(1)), 2);
    }

    /// A player that hits the test mob along with the killer [`PLAYER`].
    const HELPER: u64 = PLAYER + 1;
    /// A player out of the credit range of the test mob.
    const FAR: u64 = PLAYER + 2;
    /// Out of the credit range of the mob at x 0.
    const FAR_X: f32 = 500.0;

    /// A sim with one live Legion mob (its health and place from the combat rows) and the
    /// players `players` (entity number, x) admitted; the mob and the damage of one credit.
    fn world_with_a_credit_mob(players: &[(u64, f32)]) -> (SimWorld, u64, u32) {
        /// The level of the spawn: the level of the content's kill rows.
        const LEGION_LEVEL: u32 = 1;
        // The credit reads the live mob's health and place: the combat rows give the spawn's
        // type and level (the test level's row), and the sim owns its cell.
        let mut source = crate::combat::test_support::test_source();
        let level = source
            .levels
            .first()
            .map(|(_, row)| *row)
            .expect("the test level");
        source.base_types.push((LEGION.to_owned(), MobType::PLAIN));
        source.levels.push((LEGION_LEVEL, level));
        let mut combat = crate::combat::tests::test_combat();
        combat.data = Arc::new(CombatData::build(source, &CombatRows::default()).expect("rows"));
        combat.spawns = vec![VitalsSpawn {
            vitals_id: lowercase_crc32(LEGION),
            level: LEGION_LEVEL,
            position: [0.0, 10.0, 50.0],
            ..VitalsSpawn::default()
        }]
        .into();
        let limit = u32::try_from(players.len())
            .expect("a few players")
            .max(MAX_PLAYERS);
        let mut world = world_with_combat(settings(MANY, limit), combat);
        world.set_table(&table(&["sim-a"])).expect("table");
        let mut content = content();
        content.gameplay.xp.character = RETAIL_MULTIPLIER;
        world.content = Arc::new(content);
        for &(number, x) in players {
            world
                .admit(&admit_at(number, x, true), NOW, SERVER_TIME)
                .expect("admit");
        }
        let mob = mob_entity(0);
        let credit = world.mobs.get(mob).expect("mob").health.max().div_ceil(100);
        (world, mob, credit)
    }

    #[test]
    fn a_kill_that_two_players_hit_gives_each_the_shared_credit() {
        /// Raw 10 x 0.7 = 7 points, x 2; alone 10 x 2.
        const SHARED: u32 = 14;
        const ALONE: u32 = 20;
        /// 100 coins x 0.8.
        const SHARED_COINS: u64 = 80;
        let (mut world, mob, credit) =
            world_with_a_credit_mob(&[(PLAYER, 0.0), (HELPER, 1.0), (FAR, FAR_X)]);
        for number in [PLAYER, HELPER, FAR] {
            world.note_mob_damage(mob, number, credit);
        }
        let state = |world: &mut SimWorld, number: u64| {
            let entity = world.player_by_number(number).expect("player");
            let player = world.world.get::<Player>(entity).expect("player");
            (player.experience, player.coins)
        };
        let coins = state(&mut world, HELPER).1;
        world.reward_kill(mob, PLAYER);
        assert_eq!(state(&mut world, PLAYER).0, SHARED);
        assert_eq!(state(&mut world, HELPER), (SHARED, coins + SHARED_COINS));
        assert_eq!(state(&mut world, FAR).0, 0, "out of the credit range");
        // The kill took the hits: the next kill credits its killer alone.
        world.reward_kill(mob, PLAYER);
        assert_eq!(state(&mut world, PLAYER).0, SHARED + ALONE);
        // Hits older than the credit time credit nothing.
        world.note_mob_damage(mob, HELPER, credit);
        world.last_now_ms += CREDIT_TIME_LIMIT_MS + 1;
        world.reward_kill(mob, PLAYER);
        assert_eq!(state(&mut world, PLAYER).0, SHARED + 2 * ALONE);
        assert_eq!(state(&mut world, HELPER).0, SHARED);
    }

    /// Undying (T354): a player of the sim next door, which hits from across the border.
    const REMOTE: u64 = PLAYER + 5;

    fn sim_b() -> BusId {
        BusId::try_from("sim-b".to_owned()).expect("id")
    }

    /// The ghost of [`REMOTE`] at `x`, from sim-b.
    fn remote_ghost(world: &mut SimWorld, x: f32) {
        let ghost = nw_bus::Ghost {
            entity: REMOTE,
            position: nw_bus::Point {
                x,
                y: 10.0,
                z: 50.0,
            },
            mob: None,
            player: Some(crate::world::replica::tests::source().ghost()),
        };
        world.set_ghosts(&sim_b(), vec![ghost], NOW);
    }

    /// The experience and coins of player `number`.
    fn state(world: &mut SimWorld, number: u64) -> (u32, u64) {
        let entity = world.player_by_number(number).expect("player");
        let player = world.world.get::<Player>(entity).expect("player");
        (player.experience, player.coins)
    }

    /// Undying (T354): an open world encounter's event goes to the sim of each player whose
    /// ghost stands in its area, not to one outside it; that sim gives it to its player.
    #[test]
    fn an_encounter_event_reaches_the_players_of_the_other_sim_in_its_area() {
        const EVENT: &str = "Event_Breach_Reward";
        let (mut world, _, _) = world_with_a_credit_mob(&[(PLAYER, 0.0)]);
        let at = Position::from(nw_bus::Point {
            x: 0.0,
            y: 10.0,
            z: 50.0,
        });
        let reward = nw_bus::EventCreditKind::Reward;
        remote_ghost(&mut world, 40.0);
        world.credit_event_across(at, 30.0, EVENT, reward);
        assert!(world.take_event_credits().is_empty(), "outside the area");
        remote_ghost(&mut world, 20.0);
        world.credit_event_across(at, 30.0, EVENT, reward);
        let sent = world.take_event_credits();
        assert_eq!(sent.len(), 1);
        let (sim, credit) = &sent[0];
        assert_eq!(*sim, sim_b());
        assert_eq!(
            (credit.players.as_slice(), credit.kind),
            (&[REMOTE][..], reward)
        );
        world.take_stat_events();
        let mut credit = credit.clone();
        credit.players = vec![PLAYER];
        world.event_credit_in(&credit, NOW);
        assert!(
            world.take_stat_events().is_empty(),
            "a sim takes no credit from itself"
        );
        credit.from = sim_b();
        world.event_credit_in(&credit, NOW);
        let fired = world.take_stat_events();
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].game_mode, EVENT);
    }

    /// Undying (T354): a player of the other sim that hit the mob shares the kill's credit, and
    /// its sim hears of it; the players here keep the shared credit.
    #[test]
    fn a_hitter_of_the_other_sim_shares_the_kill_and_its_sim_hears_of_it() {
        /// Raw 10 x 0.7 = 7 points, x 2.
        const SHARED: u32 = 14;
        let (mut world, mob, credit) = world_with_a_credit_mob(&[(PLAYER, 0.0)]);
        remote_ghost(&mut world, 1.0);
        world.note_remote_attacker(mob, REMOTE, &sim_b());
        world.note_mob_damage(mob, REMOTE, credit);
        world.note_mob_damage(mob, PLAYER, credit);
        assert_eq!(world.kill_credit_takers(mob, PLAYER), [PLAYER, REMOTE]);
        world.reward_kill(mob, PLAYER);
        assert_eq!(state(&mut world, PLAYER).0, SHARED, "two players share");
        let sent = world.take_kill_credits();
        assert_eq!(sent.len(), 1);
        let (sim, kill) = &sent[0];
        assert_eq!(*sim, sim_b());
        assert_eq!(kill.players, [REMOTE]);
        assert_eq!((kill.credited, kill.killer), (2, None));
        assert_eq!(kill.vitals_id, lowercase_crc32(LEGION));
        assert_eq!(kill.from, world.me.id);
        assert!(world.take_kill_credits().is_empty(), "taken once");
    }

    /// Undying (T354): a killing hit from the other sim still credits the hitters here, and the
    /// killer's sim hears that its player killed it.
    #[test]
    fn a_kill_from_the_other_sim_credits_the_hitters_here() {
        const SHARED: u32 = 14;
        let (mut world, mob, credit) = world_with_a_credit_mob(&[(PLAYER, 0.0)]);
        remote_ghost(&mut world, 1.0);
        world.note_mob_damage(mob, PLAYER, credit);
        world.note_remote_attacker(mob, REMOTE, &sim_b());
        world.note_mob_damage(mob, REMOTE, credit);
        world.reward_kill(mob, REMOTE);
        assert_eq!(state(&mut world, PLAYER).0, SHARED);
        let sent = world.take_kill_credits();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1.killer, Some(REMOTE));
    }

    /// Undying (T354): a hitter of the other sim whose ghost is out of the credit range, or that
    /// has no ghost here, gets nothing.
    #[test]
    fn a_hitter_of_the_other_sim_out_of_range_gets_nothing() {
        let (mut world, mob, credit) = world_with_a_credit_mob(&[(PLAYER, 0.0)]);
        remote_ghost(&mut world, FAR_X);
        world.note_remote_attacker(mob, REMOTE, &sim_b());
        world.note_mob_damage(mob, REMOTE, credit);
        world.reward_kill(mob, PLAYER);
        assert_eq!(state(&mut world, PLAYER).0, 20, "the killer alone");
        assert!(world.take_kill_credits().is_empty());
        world.set_ghosts(&sim_b(), Vec::new(), NOW);
        world.note_remote_attacker(mob, REMOTE, &sim_b());
        world.note_mob_damage(mob, REMOTE, credit);
        world.reward_kill(mob, PLAYER);
        assert!(world.take_kill_credits().is_empty(), "no ghost, no credit");
    }

    /// Undying (T354): a musket player of the other sim 110 m from the mob, past the ghost range
    /// (100 m), has no ghost here: the place its hit carries puts it in the credit range.
    #[test]
    fn a_musket_hit_from_beyond_the_ghost_range_gets_the_kill_credit() {
        const MUSKET_M: f32 = 110.0;
        let (mut world, mob, credit) = world_with_a_credit_mob(&[(PLAYER, 0.0)]);
        let hit = nw_bus::Hit {
            target: mob,
            attacker: REMOTE,
            attacker_sim: sim_b(),
            amount: credit,
            threat: 1,
            block_stamina_milli: None,
            ranged: true,
            unblockable: false,
            power_level: 0,
            hit_stun: 0,
            stagger_milli: 0,
            breakout_milli: 0,
            attacker_at: Some(nw_bus::Hit::cm_of(nw_bus::Point {
                x: MUSKET_M,
                y: 10.0,
                z: 50.0,
            })),
        };
        world.remote_player_hit(&hit, NOW);
        world.note_mob_damage(mob, PLAYER, credit);
        assert_eq!(world.kill_credit_takers(mob, PLAYER), [PLAYER, REMOTE]);
        world.reward_kill(mob, PLAYER);
        let sent = world.take_kill_credits();
        assert_eq!(sent.len(), 1, "the musket player's sim hears of the kill");
        assert_eq!(sent[0].1.players, [REMOTE]);
    }

    /// Undying (T354): the kill credit of another sim gives this sim's player the shared
    /// experience and coins; a credit of this sim's own id or for a player not here does nothing.
    #[test]
    fn a_kill_credit_from_the_other_sim_rewards_its_player_here() {
        const SHARED: u32 = 14;
        /// 100 coins x 0.8.
        const SHARED_COINS: u64 = 80;
        let (mut world, _, _) = world_with_a_credit_mob(&[(PLAYER, 0.0)]);
        let before = state(&mut world, PLAYER);
        let place = nw_bus::Point {
            x: 1.0,
            y: 10.0,
            z: 50.0,
        };
        let mut kill = nw_bus::KillCredit {
            from: sim_b(),
            mob: mob_entity(7),
            vitals_id: lowercase_crc32(LEGION),
            category_id: None,
            level: 1,
            corpse: place,
            spawn: place,
            credited: 2,
            players: vec![PLAYER, PLAYER + 9],
            killer: Some(PLAYER),
        };
        world.kill_credit_in(&kill, NOW);
        assert_eq!(state(&mut world, PLAYER), (SHARED, before.1 + SHARED_COINS));
        kill.from = world.me.id.clone();
        world.kill_credit_in(&kill, NOW);
        assert_eq!(
            state(&mut world, PLAYER).0,
            SHARED,
            "its own credit is no credit"
        );
    }

    /// A quest kill counts for the killer and each hitting player in the credit range, not for a
    /// player with no hits.
    #[test]
    fn a_quest_kill_counts_for_the_killer_and_each_hitting_player_in_range() {
        const IDLE: u64 = PLAYER + 3;
        let (mut world, mob, credit) =
            world_with_a_credit_mob(&[(PLAYER, 0.0), (HELPER, 1.0), (FAR, FAR_X), (IDLE, 2.0)]);
        for number in [PLAYER, HELPER, FAR] {
            world.note_mob_damage(mob, number, credit);
        }
        assert_eq!(
            world.kill_credit_takers(mob, PLAYER),
            [PLAYER, HELPER],
            "the killer and the hitting player; not the far one, not the idle one"
        );
        assert_eq!(
            world.kill_credit_takers(mob, HELPER),
            [HELPER, PLAYER],
            "another player's kill counts for the first that hit too"
        );
        world.reward_kill(mob, PLAYER);
        assert_eq!(
            world.kill_credit_takers(mob, PLAYER),
            [PLAYER],
            "the kill's rewards took the hits"
        );
    }

    #[test]
    fn hits_below_the_credit_share_of_the_health_credit_nothing() {
        const MOB: u64 = 7;
        const MAX_HEALTH: u32 = 1_000;
        const ONE_PERCENT: u32 = 10;
        let mut credits = KillCredits::default();
        credits.note(MOB, 1, ONE_PERCENT - 1, 0);
        credits.note(MOB, 2, ONE_PERCENT / 2, 0);
        credits.note(MOB, 2, ONE_PERCENT / 2, 1);
        credits.note(MOB + 1, 3, ONE_PERCENT, 0);
        assert_eq!(credits.take(MOB, MAX_HEALTH, 1), [2]);
        assert!(credits.hits.contains_key(&(MOB + 1)), "a fresh hit stays");
        assert_eq!(credits.take(MOB, MAX_HEALTH, 1), Vec::<u64>::new());
        credits.take(MOB, MAX_HEALTH, CREDIT_TIME_LIMIT_MS + 1);
        assert!(credits.hits.is_empty(), "every stale hit goes");
    }

    /// Undying (T386): the hits as they were kept when every kill walked every mob's hits.
    #[derive(Default)]
    struct EveryKillWalk(HashMap<u64, Vec<CreditHits>>);

    impl EveryKillWalk {
        fn note(&mut self, mob: u64, player: u64, amount: u32, now_ms: u64) {
            let hits = self.0.entry(mob).or_default();
            match hits.iter_mut().find(|hits| hits.player == player) {
                Some(hits) => {
                    if now_ms.saturating_sub(hits.last_ms) > CREDIT_TIME_LIMIT_MS {
                        hits.damage = 0;
                    }
                    hits.damage = hits.damage.saturating_add(u64::from(amount));
                    hits.last_ms = now_ms;
                }
                None => hits.push(CreditHits {
                    player,
                    damage: u64::from(amount),
                    last_ms: now_ms,
                }),
            }
        }

        fn take(&mut self, mob: u64, max_health: u32, now_ms: u64) -> Vec<u64> {
            let needed = f64::from(max_health) * f64::from(CREDIT_HEALTH_SHARE);
            let credited = self
                .0
                .remove(&mob)
                .into_iter()
                .flatten()
                .filter(|hits| hits.fresh(now_ms) && damage_amount(hits.damage) >= needed)
                .map(|hits| hits.player)
                .collect();
            self.0.retain(|_, hits| {
                hits.retain(|hits| hits.fresh(now_ms));
                !hits.is_empty()
            });
            credited
        }
    }

    #[test]
    fn walking_the_hits_once_per_credit_time_credits_as_every_kill_did() {
        const MAX_HEALTH: u32 = 1_000;
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        let mut credits = KillCredits::default();
        let mut reference = EveryKillWalk::default();
        let mut now_ms = 0;
        let mut kills = 0;
        for _ in 0..200_000 {
            now_ms += next(CREDIT_TIME_LIMIT_MS / 8);
            let mob = next(6);
            if next(4) == 0 {
                assert_eq!(
                    credits.take(mob, MAX_HEALTH, now_ms),
                    reference.take(mob, MAX_HEALTH, now_ms),
                    "kill {kills} at {now_ms}"
                );
                kills += 1;
            } else {
                let player = next(5);
                let amount = u32::try_from(next(12)).expect("small");
                credits.note(mob, player, amount, now_ms);
                reference.note(mob, player, amount, now_ms);
            }
        }
        assert!(kills > 10_000, "the sequence kills often");
    }

    #[test]
    fn the_unnamed_retail_progression_0x2915fb5d_is_the_flail_mastery() {
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let rewards = KillRewards::from_tables(&bundle.tables);
        assert_eq!(
            rewards.weapon_mastery("1hFlailT5"),
            Some("FlailAbilityTable")
        );
        assert_eq!(lowercase_crc32("FlailAbilityTable"), 0x2915_fb5d);
        // Retail `levelling_weapon_up` rec 1954: the flail in the hand +72, the worn greatsword
        // +12, under the retail weapon multiplier 2.
        let raw = 35.5;
        assert_eq!(held_weapon_points(raw) * 2, 72);
        assert_eq!(other_weapon_points(raw) * 2, 12);
    }

    #[test]
    fn a_kill_gives_experience_and_masteries() {
        let mut world = world_with_spawns(vec![VitalsSpawn {
            vitals_id: lowercase_crc32(LEGION),
            level: 1,
            position: [0.0, 10.0, 50.0],
            ..VitalsSpawn::default()
        }]);
        let mut content = content();
        content.gameplay.xp.character = RETAIL_MULTIPLIER;
        content.gameplay.xp.progression = [
            (SWORD_MASTERY.to_lowercase(), RETAIL_MULTIPLIER),
            (STAFF_MASTERY.to_lowercase(), RETAIL_MULTIPLIER),
        ]
        .into();
        world.content = Arc::new(content);
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(PLAYER).expect("player");
        world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear_with_staff());
        let coins_before = world.world.get::<Player>(entity).expect("player").coins;
        let mob = mob_entity(0);
        world.reward_kill(mob, PLAYER);
        let player = world.world.get::<Player>(entity).expect("player");
        // Retail: character +20, the held weapon +20, the other +4.
        assert_eq!(player.experience, 20);
        // The kill's `KillEvent`: its coins in the wallet and its entry in the log.
        assert_eq!(player.coins - coins_before, 100);
        let mut log = player.game_events.clone();
        let member = log.take_member(1).expect("the kill's entry");
        let MemberState::GameEvents(state) = member.state else {
            panic!("a game event member");
        };
        let Some(ReplicatedList::Full(list)) = state.game_events else {
            panic!("the first entry goes in full");
        };
        let entry = &list.elements[0];
        assert_eq!(entry.event, lowercase_crc32(KILL_EVENT));
        assert_eq!((entry.value_a, entry.standing, entry.value_f), (100, 5, 5));
        let gained: Vec<u32> = [SWORD_MASTERY, STAFF_MASTERY]
            .iter()
            .map(|id| {
                let mastery = world.content.progression.mastery(id).expect("mastery");
                player.masteries.experience(mastery)
            })
            .collect();
        assert!(gained == [20, 4] || gained == [4, 20], "{gained:?}");
        // `Token_Weapon_1` (cut to the two masteries) doubles both.
        let mut content = (*world.content).clone();
        content.status_effects = StatusEffectRules::build(StatusEffectSource {
            effects: vec![EffectSourceRow {
                status_id: TOKEN.to_owned(),
                lightweight: true,
                rewards: RewardMods {
                    progression: vec![
                        (SWORD_MASTERY.to_lowercase(), 1.0),
                        (STAFF_MASTERY.to_lowercase(), 1.0),
                    ],
                    ..RewardMods::default()
                },
                ..EffectSourceRow::default()
            }],
            ..StatusEffectSource::default()
        });
        world.content = Arc::new(content);
        {
            let rules = world.content.status_effects.clone();
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            assert!(
                player
                    .status_effects
                    .add_by_id(&rules, TOKEN, 1.0, PLAYER, 0)
            );
        }
        world.reward_kill(mob, PLAYER);
        let player = world.world.get::<Player>(entity).expect("player");
        let doubled: Vec<u32> = [SWORD_MASTERY, STAFF_MASTERY]
            .iter()
            .map(|id| {
                let mastery = world.content.progression.mastery(id).expect("mastery");
                player.masteries.experience(mastery)
            })
            .collect();
        assert!(
            doubled == [20 + 40, 4 + 8] || doubled == [4 + 8, 20 + 40],
            "{doubled:?}"
        );
        world.reward_kill(mob, PLAYER + 1);
        let player = world.world.get::<Player>(entity).expect("player");
        assert_eq!(
            player.experience, 40,
            "the token leaves the character's experience alone, and a killer that is not here \
             gets nothing"
        );
    }
}
