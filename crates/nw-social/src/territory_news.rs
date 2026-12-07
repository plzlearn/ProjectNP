// SPDX-License-Identifier: AGPL-3.0-or-later
//! The territory lines of the system chat (1886 `ReceiveLocalizedSystemChatMessage`): a war
//! declared, an influence race window started and ended.
//!
//! Observed (every 1886 of the captures, 65 lines in 56 ledgers): each is a system line
//! ([`ChatMessage::system`]) whose body is a localization key, with its parameters.
//! - `ui_war_declared_chat_notification` (49 lines) on the War channel, with the parameters
//!   `guild1`, `territoryName` (the territory's name key) and `guild2` in that order (49 of 49).
//!   It comes when the lottery is drawn: within 0.11 s before the new war shows in the war data
//!   for 37 of the 39 lines whose war a ledger saw appear. It reaches players anywhere: 39 of
//!   the 43 new wars a ledger saw came with it. Inferred: `guild1` is the attacker, `guild2`
//!   the defender (the text "{guild1} has declared war on {guild2}").
//! - `ui_influence_race_started` (7) and `ui_influence_race_ended_faction<N>` (9) on the System
//!   channel with `territoryName`: at the start of the race window, 2,700 s before the conflict
//!   slot (`raid_group_influence_race`: 2,700.004 s apart), and at the slot (9 of 9 within 0.1 s
//!   of the race entry's change), N the owner's faction (9 of 9, with or without an attacking
//!   faction). Only 7 of 89 window starts and 7 of 70 slots a ledger saw came with a line, and the
//!   ledgers with one were in that territory by their names: Inferred, the players in the
//!   territory hear them. No capture holds `ui_influence_race_ended_nowinner`.

use std::collections::BTreeMap;

use nw_db::{RACE_WINDOW_MS, TerritoryConflict};
use nw_messages::social::SocialPush;
use nw_messages::social::chat::{ChatChannel, ChatMessage, ChatPush};
use uuid::Uuid;

use crate::effects::Effect;
use crate::world::SocialWorld;

/// The CRC-32 of the parameter name `guild1`.
const GUILD1: u32 = 0xc2ad_d5aa;
/// The CRC-32 of the parameter name `territoryName`.
const TERRITORY_NAME: u32 = 0xf951_eee8;
/// The CRC-32 of the parameter name `guild2`.
const GUILD2: u32 = 0x5ba4_8410;
/// The key of a declared war.
const WAR_DECLARED: &str = "@ui_war_declared_chat_notification";
/// The key of a started race window.
const RACE_STARTED: &str = "@ui_influence_race_started";
/// The key of an ended race, before the owner's faction.
const RACE_ENDED: &str = "@ui_influence_race_ended_faction";
/// A race line this late is dropped (the service was down when it was due).
const LINE_LATE_MS: u64 = 60_000;

/// The name key (`NameLocalizationKey` of `TerritoryDefinitions`) of each claim territory.
const NAME_KEYS: [(u16, &str); 13] = [
    (2, "@Brightwood"),
    (4, "@Everfall"),
    (5, "@Reekwater"),
    (6, "@Windsward"),
    (8, "@Queensport"),
    (10, "@CutlassKeys"),
    (11, "@Mourningdale"),
    (12, "@MonarchsBluffs"),
    (13, "@WeaversFen"),
    (14, "@Edengrove"),
    (15, "@RestlessShore"),
    (16, "@BrimstoneSands"),
    (17, "@Dunwood"),
];

/// The name key of claim territory `territory`.
fn name_key(territory: u16) -> Option<&'static str> {
    NAME_KEYS
        .iter()
        .find(|(id, _)| *id == territory)
        .map(|(_, key)| *key)
}

/// A race line due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaceLine {
    /// The race window of the territory started.
    Started(u16),
    /// The race of the territory ended at its slot; the owner's faction.
    Ended(u16, u8),
}

/// The race windows a service saw start, to tell when they start and end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RaceNews {
    /// The slot of each running window, by territory.
    windows: BTreeMap<u16, u64>,
}

impl RaceNews {
    /// The race lines due at Unix ms `now_ms` from `conflicts` and the owners' factions
    /// `owners` (territory, faction): a window that started, a window whose slot came.
    pub fn step(
        &mut self,
        conflicts: &[TerritoryConflict],
        owners: &[(u16, u8)],
        now_ms: u64,
    ) -> Vec<RaceLine> {
        let mut lines = Vec::new();
        for conflict in conflicts {
            let slot = conflict.next_slot_ms;
            let start = slot.saturating_sub(RACE_WINDOW_MS);
            if slot == 0 || now_ms < start || now_ms >= slot {
                continue;
            }
            if self.windows.insert(conflict.territory, slot) != Some(slot)
                && now_ms - start < LINE_LATE_MS
            {
                lines.push(RaceLine::Started(conflict.territory));
            }
        }
        let ended: Vec<(u16, u64)> = self
            .windows
            .iter()
            .filter(|(_, slot)| now_ms >= **slot)
            .map(|(territory, slot)| (*territory, *slot))
            .collect();
        for (territory, slot) in ended {
            self.windows.remove(&territory);
            let owner = owners.iter().find(|(id, _)| *id == territory);
            if let Some((_, faction)) = owner
                && now_ms - slot < LINE_LATE_MS
            {
                lines.push(RaceLine::Ended(territory, *faction));
            }
        }
        lines
    }
}

/// The system line `key` on `channel` with `parameters`.
fn system_line(channel: ChatChannel, key: String, parameters: Vec<(u32, String)>) -> SocialPush {
    SocialPush::Chat(ChatPush::LocalizedSystem {
        message: ChatMessage::system(channel, key),
        parameters,
    })
}

impl SocialWorld {
    /// Tells every online player that `attacker` declared war on `defender` for `territory`.
    pub(crate) fn tell_war_declared(&mut self, territory: u16, attacker: Uuid, defender: Uuid) {
        let name = |company: Uuid| {
            self.companies
                .get(&company)
                .map(|state| state.record.name.clone())
        };
        let (Some(key), Some(attacker), Some(defender)) =
            (name_key(territory), name(attacker), name(defender))
        else {
            return;
        };
        let everyone: Vec<Uuid> = self
            .people
            .iter()
            .filter(|(_, person)| person.online.is_some())
            .map(|(character, _)| *character)
            .collect();
        let line = system_line(
            ChatChannel::War,
            WAR_DECLARED.to_owned(),
            vec![
                (GUILD1, attacker),
                (TERRITORY_NAME, key.to_owned()),
                (GUILD2, defender),
            ],
        );
        self.push(&everyone, line);
    }

    /// Tells the players in each line's territory the race lines `lines`.
    pub fn race_lines(&mut self, lines: Vec<RaceLine>) -> Vec<Effect> {
        for line in lines {
            let (territory, key) = match line {
                RaceLine::Started(territory) => (territory, RACE_STARTED.to_owned()),
                RaceLine::Ended(territory, faction) => {
                    (territory, format!("{RACE_ENDED}{faction}"))
                }
            };
            let Some(name) = name_key(territory) else {
                continue;
            };
            let here: Vec<Uuid> = self
                .people
                .iter()
                .filter(|(_, person)| {
                    person
                        .online
                        .as_ref()
                        .is_some_and(|online| online.territories.contains(&territory))
                })
                .map(|(character, _)| *character)
                .collect();
            let push = system_line(
                ChatChannel::System,
                key,
                vec![(TERRITORY_NAME, name.to_owned())],
            );
            self.push(&here, push);
        }
        std::mem::take(&mut self.out)
    }
}

#[cfg(test)]
mod tests {
    use nw_messages::social::chat::RECEIVE_LOCALIZED_SYSTEM_MESSAGE_TYPE_INDEX;

    use super::*;
    use crate::world::tests::{character, join, player, pushes, sim, world};

    /// A made-up conflict slot.
    const SLOT_MS: u64 = 1_781_973_903_663;
    const CUTLASS_KEYS: u16 = 10;

    fn race(next_slot_ms: u64) -> TerritoryConflict {
        TerritoryConflict {
            territory: CUTLASS_KEYS,
            influence: [0; 3],
            race_start_ms: SLOT_MS - 49_500_000,
            conflict_faction: 0,
            conflict_start_ms: 0,
            lottery_end_ms: 0,
            war_dec_faction: 0,
            next_slot_ms,
        }
    }

    /// Retail (`raid_group_influence_race`): the start line at the window start, the end line
    /// with the owner's faction 2,700 s later.
    #[test]
    fn the_race_lines_come_at_the_window_start_and_at_the_slot() {
        let mut news = RaceNews::default();
        let owners = [(CUTLASS_KEYS, 2)];
        let start = SLOT_MS - RACE_WINDOW_MS;
        assert!(news.step(&[race(SLOT_MS)], &owners, start - 1).is_empty());
        assert_eq!(
            news.step(&[race(SLOT_MS)], &owners, start + 4),
            [RaceLine::Started(CUTLASS_KEYS)]
        );
        assert!(
            news.step(&[race(SLOT_MS)], &owners, start + 5_000)
                .is_empty()
        );
        // At the slot the next slot is the next day's, with or without a conflict.
        let next = SLOT_MS + 86_400_000;
        assert_eq!(
            news.step(&[race(next)], &owners, SLOT_MS + 4),
            [RaceLine::Ended(CUTLASS_KEYS, 2)]
        );
        assert!(
            news.step(&[race(next)], &owners, SLOT_MS + 5_000)
                .is_empty()
        );
    }

    #[test]
    fn a_late_window_start_has_no_line_but_its_end_has() {
        let mut news = RaceNews::default();
        let owners = [(CUTLASS_KEYS, 3)];
        assert!(
            news.step(&[race(SLOT_MS)], &owners, SLOT_MS - 600_000)
                .is_empty()
        );
        assert_eq!(
            news.step(&[race(SLOT_MS + 86_400_000)], &owners, SLOT_MS + 1),
            [RaceLine::Ended(CUTLASS_KEYS, 3)]
        );
    }

    #[test]
    fn the_players_in_the_territory_hear_the_race_lines() {
        let mut world = world();
        join(&mut world, 1, "Ann", "sim-a");
        let mut here = player(2, "Bob", "sim-a");
        here.territories = vec![CUTLASS_KEYS];
        world.input(
            &sim("sim-a"),
            nw_bus::SocialInput::Joined(here),
            crate::world::tests::NOW_MS,
        );
        let effects = world.race_lines(vec![RaceLine::Ended(CUTLASS_KEYS, 2)]);
        let heard = pushes(&effects, RECEIVE_LOCALIZED_SYSTEM_MESSAGE_TYPE_INDEX);
        assert_eq!(heard.len(), 1);
        assert_eq!(heard[0].0, [character(2)]);
        let SocialPush::Chat(ChatPush::LocalizedSystem {
            message,
            parameters,
        }) = &heard[0].1
        else {
            panic!("a system line");
        };
        assert_eq!(message.channel, ChatChannel::System.wire());
        assert_eq!(message.body, "@ui_influence_race_ended_faction2");
        assert_eq!(parameters, &[(TERRITORY_NAME, "@CutlassKeys".to_owned())]);
    }
}
