// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying earn store: Marks of Fortune earned by playing (`[shop.earn]`, owner decision
//! 2026-12-06; no retail counterpart). A player earns
//!
//! - `active_marks` for each `active_minutes` of active play: time counts while it is spawned
//!   and gave real input (a change of its keys, a move of 1 m, a user action, as the AFK kick
//!   counts it, [`super::afk`]) within `idle_minutes`. The sim adds the time up and writes it
//!   every `save_minutes` and when the player leaves the sim (logout, handoff, layer change); the
//!   database keeps the part of an hour not yet paid, per account.
//! - `dungeon_marks` at an expedition's end (its last boss), `pvp_marks` at the end of an
//!   Outpost Rush or arena match and `war_marks` at a war's end, each player there once per run
//!   (event key `<kind>:<run id>` per account).
//! - `level_marks` once per account for each of `level_milestones` it reached (checked on its
//!   first tick on a sim, so a character already past one gets it then, and at each level up).
//!
//! Each write goes through the store loop ([`super::store_purchase::GrantKind::Earn`]) in one
//! transaction with its payment, so a crash, a second sim or a repeat never pays twice; the
//! player then gets its wallet in the entitlement state (3133) and a system chat line.

use std::collections::HashMap;

use nw_db::{DbError, Earned, PgPool, earn_active_time, earn_event, earn_milestones};
use nw_messages::facet::component;
use nw_messages::{FacetHeader, RAW_ID_LEN};
use uuid::Uuid;

use super::store_purchase::{GrantKind, StoreGrant};
use super::{Body, Player, Position, SimWorld, Vitals};

/// How often the clocks run, in sim ms.
const TICK_MS: u64 = 1_000;
/// The most of one step that counts (a late tick counts no more).
const MAX_STEP_MS: u64 = 5_000;
/// A move this far is real input, in metres (the AFK kick's [`super::afk`] distance).
const MOVE_M: f32 = 1.0;
const MS_PER_MINUTE: u64 = 60_000;

/// What an earn write pays for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EarnWhat {
    /// Active play of `add_ms`; a full `period_ms` pays.
    Active {
        /// Active play counted since the last write.
        add_ms: i64,
        /// Active play per payout.
        period_ms: i64,
    },
    /// An event, paid once per account.
    Event {
        /// Its key (`dungeon:<run id>`).
        key: String,
        /// Its chat text.
        what: &'static str,
    },
    /// Level milestones, each paid once per account.
    Milestones {
        /// The milestones reached.
        levels: Vec<i32>,
    },
}

/// One earn write: `marks` per period, event or milestone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarnWrite {
    /// What it pays for.
    pub what: EarnWhat,
    /// Marks of Fortune per unit.
    pub marks: i64,
}

impl EarnWrite {
    /// Writes it for `account` in the global database `global`.
    pub(super) async fn run(&self, global: &PgPool, account: Uuid) -> Result<Earned, DbError> {
        match &self.what {
            EarnWhat::Active { add_ms, period_ms } => {
                earn_active_time(global, account, *add_ms, *period_ms, self.marks).await
            }
            EarnWhat::Event { key, .. } => earn_event(global, account, key, self.marks).await,
            EarnWhat::Milestones { levels } => {
                earn_milestones(global, account, levels, self.marks).await
            }
        }
    }

    /// The chat line of `earned`.
    fn line(&self, earned: &Earned) -> String {
        let why = match &self.what {
            EarnWhat::Active { .. } => "for your time in Aeternum".to_owned(),
            EarnWhat::Event { what, .. } => format!("for {what}"),
            EarnWhat::Milestones { .. } => {
                let levels: Vec<String> = earned.levels.iter().map(ToString::to_string).collect();
                format!("for reaching level {}", levels.join(", "))
            }
        };
        format!("You earned {} Marks of Fortune {why}.", earned.marks)
    }
}

/// The active time of one player on this sim.
#[derive(Debug, Clone, Default, PartialEq)]
struct EarnClock {
    account: Uuid,
    /// Active play not yet written, ms.
    unsaved_ms: u64,
    /// Sim ms of its last tick.
    last_ms: Option<u64>,
    /// Sim ms until which it counts as active.
    active_until_ms: u64,
    /// Where it stood at its last move.
    anchor: Option<Position>,
    /// Sim ms of its last write.
    saved_ms: u64,
    /// The highest shown level checked for milestones (0: none yet).
    level: u32,
}

/// The earn clocks of this sim's players, by player number.
#[derive(Debug, Default)]
pub(super) struct EarnClocks {
    players: HashMap<u64, EarnClock>,
    next_ms: u64,
}

impl SimWorld {
    /// Player `number` gave real input at sim ms `now_ms`.
    pub(super) fn earn_acted(&mut self, number: u64, now_ms: u64) {
        let idle_ms = u64::from(self.content.shop.earn.idle_minutes) * MS_PER_MINUTE;
        let clock = self.economy.earn.players.entry(number).or_default();
        clock.active_until_ms = clock.active_until_ms.max(now_ms.saturating_add(idle_ms));
    }

    /// Runs the earn clocks at sim ms `now_ms`: active time, its writes and level milestones.
    pub(super) fn tick_earn(&mut self, now_ms: u64) {
        let earn = &self.content.shop.earn;
        if !earn.enabled || now_ms < self.economy.earn.next_ms {
            return;
        }
        self.economy.earn.next_ms = now_ms.saturating_add(TICK_MS);
        let content = std::sync::Arc::clone(&self.content);
        let earn = &content.shop.earn;
        let idle_ms = u64::from(earn.idle_minutes) * MS_PER_MINUTE;
        let save_ms = u64::from(earn.save_minutes.max(1)) * MS_PER_MINUTE;
        let period_ms = i64::from(earn.active_minutes.max(1)) * 60_000;
        let mut writes = Vec::new();
        let mut query = self.world.query::<(&Player, &Body, &Vitals)>();
        for (player, body, vitals) in query.iter(&self.world) {
            let clock = self.economy.earn.players.entry(player.number).or_default();
            clock.account = player.account;
            let at = body.motion.position();
            let moved = clock.anchor.is_some_and(|from| {
                let (east, north, up) = (at.x - from.x, at.y - from.y, at.z - from.z);
                (east * east + north * north + up * up).sqrt() >= MOVE_M
            });
            if moved || clock.anchor.is_none() {
                clock.anchor = Some(at);
            }
            if moved {
                clock.active_until_ms = clock.active_until_ms.max(now_ms.saturating_add(idle_ms));
            }
            let step = clock
                .last_ms
                .replace(now_ms)
                .map_or(0, |last| now_ms.saturating_sub(last).min(MAX_STEP_MS));
            let present = vitals.spawned && !player.frozen && player.arrived_ms.is_none();
            if earn.active_marks > 0 && present && now_ms < clock.active_until_ms {
                clock.unsaved_ms = clock.unsaved_ms.saturating_add(step);
            }
            if clock.saved_ms == 0 {
                clock.saved_ms = now_ms;
            }
            if clock.unsaved_ms > 0 && now_ms.saturating_sub(clock.saved_ms) >= save_ms {
                clock.saved_ms = now_ms;
                let add_ms = i64::try_from(std::mem::take(&mut clock.unsaved_ms)).unwrap_or(0);
                writes.push((
                    player.number,
                    player.account,
                    EarnWrite {
                        what: EarnWhat::Active { add_ms, period_ms },
                        marks: i64::from(earn.active_marks),
                    },
                ));
            }
            let shown = content.progression.shown_level_of(player.experience);
            if shown > clock.level {
                let first = clock.level == 0;
                let reached: Vec<i32> = earn
                    .level_milestones
                    .iter()
                    .filter(|level| **level <= shown && (first || **level > clock.level))
                    .filter_map(|level| i32::try_from(*level).ok())
                    .collect();
                clock.level = shown;
                if earn.level_marks > 0 && !reached.is_empty() {
                    writes.push((
                        player.number,
                        player.account,
                        EarnWrite {
                            what: EarnWhat::Milestones { levels: reached },
                            marks: i64::from(earn.level_marks),
                        },
                    ));
                }
            }
        }
        for (number, account, write) in writes {
            self.push_earn(number, account, write);
        }
    }

    /// Player `number` leaves this sim: its unsaved active time is written.
    pub(super) fn earn_left(&mut self, number: u64) {
        let Some(clock) = self.economy.earn.players.remove(&number) else {
            return;
        };
        let earn = &self.content.shop.earn;
        if !earn.enabled || clock.unsaved_ms == 0 || clock.account.is_nil() {
            return;
        }
        let write = EarnWrite {
            what: EarnWhat::Active {
                add_ms: i64::try_from(clock.unsaved_ms).unwrap_or(0),
                period_ms: i64::from(earn.active_minutes.max(1)) * 60_000,
            },
            marks: i64::from(earn.active_marks),
        };
        self.push_earn(number, clock.account, write);
    }

    /// Pays `marks` to each player of `players` (entities) for the event `kind` of this sim's
    /// run (`what` in the chat line); nothing outside an instance run.
    pub(super) fn earn_event(
        &mut self,
        players: &[bevy_ecs::prelude::Entity],
        kind: &str,
        marks: u32,
        what: &'static str,
    ) {
        if !self.content.shop.earn.enabled || marks == 0 {
            return;
        }
        let Some(run) = self.instance_run.as_ref().map(|run| run.id()) else {
            tracing::warn!(kind, "earn event outside an instance run: not paid");
            return;
        };
        let key = format!("{kind}:{run}");
        let paid: Vec<(u64, Uuid)> = players
            .iter()
            .filter_map(|entity| self.world.get::<Player>(*entity))
            .map(|player| (player.number, player.account))
            .collect();
        tracing::info!(key, players = paid.len(), marks, "earn event");
        for (number, account) in paid {
            let write = EarnWrite {
                what: EarnWhat::Event {
                    key: key.clone(),
                    what,
                },
                marks: i64::from(marks),
            };
            self.push_earn(number, account, write);
        }
    }

    /// Every player entity of this sim.
    pub(super) fn earn_everyone(&mut self) -> Vec<bevy_ecs::prelude::Entity> {
        self.by_connection.values().copied().collect()
    }

    /// Queues `write` for the account `account` of player `number`.
    fn push_earn(&mut self, number: u64, account: Uuid, write: EarnWrite) {
        let grant = StoreGrant::earn(
            number,
            account,
            write,
            FacetHeader::of(component::ENTITLEMENT, number),
            [0; RAW_ID_LEN],
        );
        self.economy.grants.push(grant);
    }

    /// The loop wrote `grant` (`answer`): the player, if it is still on this sim, gets its new
    /// wallet and a chat line when Marks were paid. A failed active time write is kept for the
    /// next one.
    pub(super) fn earned(&mut self, grant: &StoreGrant, answer: Result<Earned, DbError>) {
        let GrantKind::Earn(write) = &grant.kind else {
            return;
        };
        let earned = match answer {
            Ok(earned) => earned,
            Err(error) => {
                tracing::error!(%error, account = %grant.account, "Marks of Fortune not earned");
                if let EarnWhat::Active { add_ms, .. } = write.what
                    && let Some(clock) = self.economy.earn.players.get_mut(&grant.number)
                {
                    clock.unsaved_ms = clock
                        .unsaved_ms
                        .saturating_add(u64::try_from(add_ms).unwrap_or(0));
                }
                return;
            }
        };
        let Some(wallet) = earned.wallet.filter(|_| earned.marks > 0) else {
            return;
        };
        tracing::info!(account = %grant.account, marks = earned.marks, wallet = wallet.marks, "Marks of Fortune earned");
        let Some(entity) = self.player_by_number(grant.number) else {
            return;
        };
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if player.account != grant.account {
            return;
        }
        player.wallet_changed(wallet);
        let connection = player.connection.clone();
        self.answer_gm_chat(&connection, vec![write.line(&earned)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_time_is_written_each_save_period_and_when_the_player_leaves() {
        use std::sync::Arc;

        use nw_login::config::{EarnConfig, ShopConfig};

        use crate::player_content::PlayerContent;
        use crate::world::tests::{NOW, SERVER_TIME, admit_at, world_with_spawns};

        const PLAYER: u64 = 7;
        let mut world = world_with_spawns(Vec::new());
        world.content = Arc::new(PlayerContent {
            shop: ShopConfig {
                earn: EarnConfig {
                    save_minutes: 1,
                    ..EarnConfig::default()
                },
                ..ShopConfig::default()
            },
            ..PlayerContent::default()
        });
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(PLAYER).expect("player");
        if let Some(mut player) = world.world.get_mut::<Player>(entity) {
            player.arrived_ms = None;
            player.frozen = false;
        }
        if let Some(mut vitals) = world.world.get_mut::<Vitals>(entity) {
            vitals.spawned = true;
        }
        let account = world.world.get::<Player>(entity).expect("player").account;
        let active = |grants: Vec<StoreGrant>| -> Vec<i64> {
            grants
                .into_iter()
                .filter_map(|grant| match grant.kind {
                    GrantKind::Earn(EarnWrite {
                        what: EarnWhat::Active { add_ms, period_ms },
                        marks,
                    }) => {
                        assert_eq!((period_ms, marks, grant.account), (3_600_000, 5, account));
                        Some(add_ms)
                    }
                    _ => None,
                })
                .collect()
        };
        world.tick_earn(NOW);
        assert!(active(world.take_store_grants()).is_empty(), "idle: nothing");
        world.earn_acted(PLAYER, NOW);
        for second in 1..=60 {
            world.tick_earn(NOW + second * 1_000);
        }
        assert_eq!(active(world.take_store_grants()), [60_000], "a minute saved");
        for second in 61..=70 {
            world.tick_earn(NOW + second * 1_000);
        }
        assert!(active(world.take_store_grants()).is_empty());
        world.earn_left(PLAYER);
        assert_eq!(active(world.take_store_grants()), [10_000], "the rest at leaving");
        world.earn_left(PLAYER);
        assert!(world.take_store_grants().is_empty(), "written once");
    }

    #[test]
    fn an_earn_line_names_what_paid() {
        let earned = |marks, levels: Vec<i32>| Earned {
            marks,
            wallet: None,
            remainder_ms: 0,
            levels,
        };
        let hour = EarnWrite {
            what: EarnWhat::Active {
                add_ms: 1,
                period_ms: 1,
            },
            marks: 5,
        };
        assert_eq!(
            hour.line(&earned(5, Vec::new())),
            "You earned 5 Marks of Fortune for your time in Aeternum."
        );
        let levels = EarnWrite {
            what: EarnWhat::Milestones {
                levels: vec![10, 20],
            },
            marks: 100,
        };
        assert_eq!(
            levels.line(&earned(200, vec![10, 20])),
            "You earned 200 Marks of Fortune for reaching level 10, 20."
        );
    }
}
