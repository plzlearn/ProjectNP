// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying: game modes the operator keeps closed (`closed_modes` in `config/sim.toml`): the
//! arena, Outpost Rush, capture the flag, the catacombs, raids, soul trials, season trials and
//! elite trials. Only new entries are refused, on the open-world sim; a player inside a running
//! instance plays on and leaves as before.
//!
//! - A queue join (6254) gets 1234 and a 4970 with reason `MatchmakingFailed` (Read: the client's
//!   social screen then shows `@ui_outpost_rush_signup_failtryagain`, "Failed to join the queue.
//!   Please try again later.").
//! - An entry (5037 or the entrance's interaction 72) gets 6776 `ScheduledNotAvailable` (Read:
//!   the dungeon screen shows `@ui_dungeon_activate_failure` with the mode's postfix, "Failed to
//!   open Elite Trial." and the like).
//! - Both get the owner's line as a system chat line (`closed_mode_message`): the client shows no
//!   server text in a popup (Inferred from the notification table and the client scripts).

use bevy_ecs::entity::Entity;
use nw_content::instances::InstanceMode;

use super::{Player, SimWorld};

impl SimWorld {
    /// Whether game mode `mode` is closed here.
    pub(super) fn mode_closed(&self, mode: &InstanceMode) -> bool {
        self.settings
            .closed_modes
            .holds(mode, &self.content.instances)
    }

    /// Whether game mode `crc` is closed here.
    pub(super) fn mode_crc_closed(&self, crc: u32) -> bool {
        self.content
            .instances
            .by_crc(crc)
            .is_some_and(|mode| self.mode_closed(mode))
    }

    /// Sends player `entity` the closed-mode line as a system chat line.
    pub(super) fn tell_mode_closed(&mut self, entity: Entity) {
        if self.settings.closed_mode_message.is_empty() {
            return;
        }
        let Some(connection) = self
            .world
            .get::<Player>(entity)
            .map(|player| player.connection.clone())
        else {
            return;
        };
        let line = self.settings.closed_mode_message.to_owned();
        self.answer_gm_chat(&connection, vec![line]);
    }
}

#[cfg(test)]
mod tests {
    use nw_content::instances::{InstanceCatalog, InstanceKind};
    use nw_formats::objectstream::lowercase_crc32;
    use nw_messages::social::{ChatChannel, ChatPush, SocialPush};
    use nw_messages::{
        ActivateResponse, ArenaClientMsg, ArenaServerMsg, FacetHeader, GameModeClientMsg,
        GameModeServerMsg, LeftGameModeQueueMsg, QueueActivity, ServerMessage,
    };
    use nw_reflect::Envelope;

    use super::*;
    use crate::config::{CLOSED_MODE_MESSAGE, ClosedMode, ClosedModes};
    use crate::world::queue::{ARENA_ACTIVITY, participant_header};
    use crate::world::tests::{NOW, connection, join, world_with_spawns};

    const PLAYER: u64 = 61;
    /// Bytes of the social header before a push's arguments.
    const SOCIAL_HEADER_LEN: usize = 16;

    /// A test mode `id` of `kind` with its own CRC.
    fn mode(id: &str, kind: InstanceKind) -> InstanceMode {
        InstanceMode {
            crc: lowercase_crc32(id),
            ..crate::world::instances::tests::mode(id, &format!("nw_{id}"), kind)
        }
    }

    /// A world with the arena, a raid, a soul trial and an expedition, `closed` closed, and the
    /// player in it.
    fn world(closed: &[ClosedMode]) -> SimWorld {
        let raid = mode("RaidCutlassKeys00", InstanceKind::RaidTrial);
        let raid_crc = raid.crc;
        let mut world = world_with_spawns(Vec::new());
        world.content = std::sync::Arc::new(crate::player_content::PlayerContent {
            instances: InstanceCatalog::build([
                crate::world::arena_match::tests::arena(),
                raid,
                mode("QuestIsabella", InstanceKind::SoloTrial),
                mode("DungeonAmrine", InstanceKind::Expedition),
            ])
            .with_trial_marks(&[], &[raid_crc]),
            ..crate::player_content::PlayerContent::default()
        });
        world.settings.closed_modes = ClosedModes::of(closed);
        join(&mut world, PLAYER, 100.0);
        world
    }

    /// The game messages and the chat lines (body, channel) the player got.
    fn received(world: &mut SimWorld) -> (Vec<ServerMessage>, Vec<(String, u32)>) {
        let (mut game, mut chat) = (Vec::new(), Vec::new());
        let outgoing = world.take_messages();
        for bytes in outgoing
            .iter()
            .filter(|out| out.connection == connection(PLAYER))
            .flat_map(|out| &out.envelopes)
        {
            let envelope = Envelope::decode(bytes).expect("envelope");
            let index = envelope.type_index().expect("type");
            let args = envelope.body.get(SOCIAL_HEADER_LEN..).unwrap_or_default();
            if let Some(Ok(SocialPush::Chat(ChatPush::Batch(lines)))) =
                SocialPush::decode_args(index, args)
            {
                chat.extend(lines.into_iter().map(|line| (line.body, line.channel)));
            } else if let Some(Ok(message)) = ServerMessage::from_envelope(&envelope) {
                game.push(message);
            }
        }
        (game, chat)
    }

    fn join_arena(world: &mut SimWorld) -> FacetHeader {
        let header = participant_header(PLAYER);
        world.game_mode_call(
            &connection(PLAYER),
            GameModeClientMsg::JoinQueueForActivities {
                header,
                activities: vec![QueueActivity {
                    activity: ARENA_ACTIVITY,
                    extra: 1,
                    flag: 0,
                }],
            },
        );
        header
    }

    /// Asks to enter `crc` from afar (5039, then 5037).
    fn enter(world: &mut SimWorld, crc: u32) -> FacetHeader {
        let header = FacetHeader::of(nw_messages::PLAYER_ARENA_FACET, PLAYER);
        let who = connection(PLAYER);
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteInteract {
                header,
                game_mode: crc,
            },
            NOW,
        );
        world.arena_call(
            &who,
            ArenaClientMsg::RequestRemoteEnterDungeon { header, flag: 0 },
            NOW,
        );
        header
    }

    fn owner_line() -> Vec<(String, u32)> {
        vec![(CLOSED_MODE_MESSAGE.to_owned(), ChatChannel::System.wire())]
    }

    /// A closed queue answers 1234, a failed 4970 of the mode and the owner's line.
    #[test]
    fn a_closed_queue_refuses_with_a_failed_leave_and_the_owner_line() {
        let mut world = world(&ClosedMode::ALL);
        let header = join_arena(&mut world);
        let arena = lowercase_crc32("Arena3v3");
        let (game, chat) = received(&mut world);
        assert_eq!(
            game,
            [
                ServerMessage::GameMode(GameModeServerMsg::QueueGroupRemoved { header }),
                ServerMessage::LeftGameModeQueue(LeftGameModeQueueMsg::failed(header, arena)),
            ]
        );
        assert_eq!(chat, owner_line());
    }

    /// With the arena alone open, its join goes to the role pick, with no line.
    #[test]
    fn an_open_queue_still_starts_its_role_pick() {
        let others: Vec<ClosedMode> = ClosedMode::ALL
            .into_iter()
            .filter(|group| *group != ClosedMode::Arena)
            .collect();
        let mut world = world(&others);
        let header = join_arena(&mut world);
        let (game, chat) = received(&mut world);
        assert_eq!(
            game,
            [ServerMessage::GameMode(
                GameModeServerMsg::direct_role_selection(header, ARENA_ACTIVITY, 1)
            )]
        );
        assert!(chat.is_empty());
    }

    /// A closed raid or soul trial is not asked of the director: 6776 `ScheduledNotAvailable`
    /// and the owner's line. An expedition still opens.
    #[test]
    fn a_closed_trial_entry_is_refused_and_an_expedition_still_opens() {
        for id in ["RaidCutlassKeys00", "QuestIsabella"] {
            let mut world = world(&ClosedMode::ALL);
            let header = enter(&mut world, lowercase_crc32(id));
            assert!(world.take_instance_requests().is_empty(), "{id}");
            let (game, chat) = received(&mut world);
            assert!(
                game.contains(&ServerMessage::Arena(ArenaServerMsg::ActivateResult {
                    header,
                    response: ActivateResponse::ScheduledNotAvailable,
                })),
                "{id}: {game:?}"
            );
            assert_eq!(chat, owner_line(), "{id}");
        }
        let mut world = world(&ClosedMode::ALL);
        enter(&mut world, lowercase_crc32("DungeonAmrine"));
        let requests = world.take_instance_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1.game_mode, "DungeonAmrine");
        assert!(received(&mut world).1.is_empty());
    }

    /// Each trial group closes on its own: with soul trials open, the raid stays closed and
    /// the soul trial is asked of the director.
    #[test]
    fn trial_groups_close_on_their_own() {
        let mut world = world(&[ClosedMode::Raids]);
        enter(&mut world, lowercase_crc32("QuestIsabella"));
        assert_eq!(world.take_instance_requests().len(), 1);
        world.take_messages();
        let mut world = world_raid_only_open();
        enter(&mut world, lowercase_crc32("RaidCutlassKeys00"));
        assert_eq!(world.take_instance_requests().len(), 1);
    }

    /// Every group closed but the raids.
    fn world_raid_only_open() -> SimWorld {
        let others: Vec<ClosedMode> = ClosedMode::ALL
            .into_iter()
            .filter(|group| *group != ClosedMode::Raids)
            .collect();
        world(&others)
    }

    /// An empty line sends no chat; the refusal stays.
    #[test]
    fn an_empty_line_sends_no_chat() {
        let mut world = world(&ClosedMode::ALL);
        world.settings.closed_mode_message = "";
        join_arena(&mut world);
        let (game, chat) = received(&mut world);
        assert_eq!(game.len(), 2);
        assert!(chat.is_empty());
    }
}
