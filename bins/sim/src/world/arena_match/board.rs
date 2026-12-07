// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying(T250): the war board of an arena match, on the Outpost Rush board machinery
//! ([`crate::world::outpost_rush::board::Board`]) with the stats of
//! `PvPArenaWarboardStatDefinitions` ([`nw_content::warboard_stats::PVP_ARENA_TABLE`]).
//!
//! Observed: the client data has that table (`javelindata_pvparenawarboardaggregates.datasheet`
//! in the game data bundle). Inferred (no retail arena capture holds a board push): the arena
//! board goes like the Outpost Rush one (header, team lists, 839 each second, end push before
//! the ended state); it counts damage to foe participants, heals, blocks, deaths, kills and
//! assists. The arena hazards' damage is not counted (it is not on the wire).

use bevy_ecs::entity::Entity;
use nw_content::warboard_stats as stat;
use nw_messages::wire::RAW_ID_LEN;

use super::super::SimWorld;
use super::ENDED;

impl SimWorld {
    /// `amount` of stat `slot` for participant `number` of the running arena match.
    fn note_arena_stat(&mut self, number: u64, slot: u8, amount: u32) {
        let content = std::sync::Arc::clone(&self.content);
        let Some(running) = self.arena_matches.running.as_mut() else {
            return;
        };
        if running.state == ENDED {
            return;
        }
        running
            .board
            .note(number, slot, amount, false, &content.arena_board);
    }

    /// The team of participant `number` of the running arena match.
    fn arena_team_of(&self, number: u64) -> Option<u8> {
        self.arena_matches
            .running
            .as_ref()
            .and_then(|running| running.of(number))
            .map(|participant| participant.team)
    }

    /// A hit of `amount` by `attacker` on `target`: `DamageToPlayers` for a foe participant,
    /// and the hit for an assist.
    pub(in crate::world) fn arena_board_hit(&mut self, target: u64, attacker: u64, amount: u32) {
        let (Some(team), Some(target_team)) =
            (self.arena_team_of(attacker), self.arena_team_of(target))
        else {
            return;
        };
        if team == target_team {
            return;
        }
        let now_ms = self.server_ms;
        if let Some(running) = self.arena_matches.running.as_mut() {
            running.board.note_hit(attacker, target, now_ms);
        }
        self.note_arena_stat(attacker, stat::DAMAGE_TO_PLAYERS, amount);
    }

    /// A heal of `amount` by `healer` on `target`: `HealingDoneToSelf` or, for a team mate,
    /// `HealingDoneToAllies`.
    pub(in crate::world) fn arena_board_healed(&mut self, healer: u64, target: u64, amount: u32) {
        let Some(team) = self.arena_team_of(healer) else {
            return;
        };
        let slot = if healer == target {
            stat::HEALING_DONE_TO_SELF
        } else if self.arena_team_of(target) == Some(team) {
            stat::HEALING_DONE_TO_ALLIES
        } else {
            return;
        };
        self.note_arena_stat(healer, slot, amount);
    }

    /// A block of participant `blocker` stopped `amount` of damage.
    pub(in crate::world) fn arena_board_blocked(&mut self, blocker: u64, amount: u32) {
        if self.arena_team_of(blocker).is_some() {
            self.note_arena_stat(blocker, stat::DAMAGE_BLOCKED, amount);
        }
    }

    /// Participant `target` died to `killer`: its `Deaths`, a foe killer's `PlayerKills` and
    /// the killer's team mates' `PlayerAssists` (a hit in the assist window).
    pub(super) fn arena_board_death(&mut self, target: u64, killer: u64) {
        let Some(target_team) = self.arena_team_of(target) else {
            return;
        };
        let now_ms = self.server_ms;
        self.note_arena_stat(target, stat::DEATHS, 1);
        let killer_team = self
            .arena_team_of(killer)
            .filter(|team| *team != target_team);
        let assisters: Vec<u64> = match self.arena_matches.running.as_mut() {
            Some(running) => running.board.take_assisters(target, killer, now_ms),
            None => return,
        };
        let Some(killer_team) = killer_team else {
            return;
        };
        self.note_arena_stat(killer, stat::PLAYER_KILLS, 1);
        for assister in assisters {
            if self.arena_team_of(assister) == Some(killer_team) {
                self.note_arena_stat(assister, stat::PLAYER_ASSISTS, 1);
            }
        }
    }

    /// Player `number` (`entity`, `character`) of `team` joined the match: the board pushes.
    pub(super) fn arena_board_join(
        &mut self,
        number: u64,
        entity: Entity,
        character: [u8; RAW_ID_LEN],
        team: u8,
    ) {
        let content = std::sync::Arc::clone(&self.content);
        let now_ms = self.server_ms;
        let Some(running) = self.arena_matches.running.as_mut() else {
            return;
        };
        let pushes = running.board.join(
            number,
            entity,
            character,
            team,
            now_ms,
            &content.arena_board,
        );
        self.send_outpost_rush_board(pushes);
    }

    /// The 839s that are due.
    pub(super) fn flush_arena_board(&mut self) {
        let content = std::sync::Arc::clone(&self.content);
        let now_ms = self.server_ms;
        let Some(running) = self.arena_matches.running.as_mut() else {
            return;
        };
        let pushes = running.board.flush(now_ms, &content.arena_board);
        self.send_outpost_rush_board(pushes);
    }

    /// The end push, just before the ended state.
    pub(super) fn close_arena_board(&mut self) {
        let content = std::sync::Arc::clone(&self.content);
        let Some(running) = self.arena_matches.running.as_mut() else {
            return;
        };
        let pushes = running.board.close(&content.arena_board);
        self.send_outpost_rush_board(pushes);
    }

    /// Player `number` asked for the board (3206): the full pair; `false` when it plays no
    /// arena match here.
    pub(in crate::world) fn arena_board_enabled(&mut self, number: u64) -> bool {
        let content = std::sync::Arc::clone(&self.content);
        let Some(pair) = self
            .arena_matches
            .running
            .as_ref()
            .and_then(|running| running.board.full_for(number, &content.arena_board))
        else {
            return false;
        };
        self.send_outpost_rush_board(vec![pair]);
        true
    }
}

#[cfg(test)]
mod tests {
    use nw_content::warboard_stats::SCORE;

    use super::super::tests::{FIRST, SECOND, START_MS, arena_sim, tick_at};
    use super::super::{PREGAME_MS, ROUND_ENDED};
    use super::*;
    use crate::world::outpost_rush::board::tests::rules;

    /// The arena test sim with the board's test rules, in its first round.
    fn board_sim() -> SimWorld {
        let mut world = arena_sim();
        let mut content = (*world.content).clone();
        content.arena_board = rules();
        world.content = std::sync::Arc::new(content);
        tick_at(&mut world, START_MS + PREGAME_MS);
        world
    }

    fn value(world: &SimWorld, number: u64, slot: u8) -> u32 {
        world
            .arena_matches
            .running
            .as_ref()
            .expect("the match")
            .board
            .value(number, slot)
    }

    #[test]
    fn both_players_are_on_the_board_and_get_it_on_ask() {
        let mut world = board_sim();
        assert!(world.arena_board_enabled(FIRST));
        assert!(world.arena_board_enabled(SECOND));
        assert!(!world.arena_board_enabled(99), "no participant");
    }

    #[test]
    fn hits_on_a_foe_count_and_a_kill_scores() {
        let mut world = board_sim();
        world.arena_board_hit(SECOND, FIRST, 400);
        world.arena_board_hit(FIRST, FIRST, 50);
        assert_eq!(value(&world, FIRST, stat::DAMAGE_TO_PLAYERS), 400);
        assert_eq!(value(&world, FIRST, stat::TOTAL_DAMAGE_DEALT), 400);
        world.arena_board_blocked(SECOND, 30);
        world.arena_death(SECOND, FIRST);
        let running = world.arena_matches.running.as_ref().expect("the match");
        assert_eq!(running.state, ROUND_ENDED, "the round still ends");
        assert_eq!(value(&world, SECOND, stat::DEATHS), 1);
        assert_eq!(value(&world, FIRST, stat::PLAYER_KILLS), 1);
        // 400 * 0.005 + 50 for the kill.
        assert_eq!(value(&world, FIRST, SCORE), 52);
    }

    #[test]
    fn a_heal_counts_for_self_and_the_board_closes_at_the_end() {
        let mut world = board_sim();
        world.arena_board_healed(FIRST, FIRST, 120);
        assert_eq!(value(&world, FIRST, stat::HEALING_DONE_TO_SELF), 0, "no rule");
        world.close_arena_board();
        world.arena_board_hit(SECOND, FIRST, 400);
        assert_eq!(
            value(&world, FIRST, stat::DAMAGE_TO_PLAYERS),
            0,
            "nothing counts after the end push"
        );
    }

    #[test]
    fn the_open_world_hit_hook_reaches_the_arena_board() {
        let mut world = board_sim();
        world.outpost_rush_hit(SECOND, FIRST, 200);
        assert_eq!(value(&world, FIRST, stat::DAMAGE_TO_PLAYERS), 200);
    }
}
