// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: emotes as the other players see them (emotes study 2026-12-04,
//! `reports/recordings/emotes.md`). The retail client names an emote only in its chat line
//! (1291, channel 6); the server then started the emote's sequence in the player's own state
//! (`13=1d`), which the players around got as its remote state, 83 ms (median) before the line
//! itself.

use bevy_ecs::entity::Entity;

use super::attack::Vitals;
use super::{Player, SimWorld};

impl SimWorld {
    /// The emote line `line` of player `entity` at `now_ms`: the emote it names plays when the
    /// table has its sequence ([`super::slayer::SlayerTrack::emoted`]). Undying (T203): not for
    /// a dead player, nor one riding, swimming, in the air or in its own attack
    /// ([`super::slayer::SlayerTrack::may_emote`]); the line still goes to chat.
    pub(super) fn emote_line(&mut self, entity: Entity, line: &str, now_ms: u64) {
        let Some(emote) = self.content.emote_lines.emote(line) else {
            tracing::debug!("emote line of no known emote");
            return;
        };
        let Some(play) = self.combat.data.player_sequences().emote(emote).cloned() else {
            tracing::debug!(emote, "emote without a sequence");
            return;
        };
        let dead = self
            .world
            .get::<Vitals>(entity)
            .is_some_and(|vitals| vitals.health.current() == 0);
        if let Some(mut player) = self.world.get_mut::<Player>(entity) {
            if dead || !player.slayer.may_emote() {
                tracing::debug!(player = player.number, emote, dead, "emote not played");
                return;
            }
            tracing::debug!(player = player.number, emote, "emote");
            player
                .slayer
                .emoted(play.sequence, now_ms, play.length_ms, play.walks);
        }
    }
}
