// SPDX-License-Identifier: AGPL-3.0-or-later
//! Quest NPCs (beach-quests note, sections 2 and 3). The quest givers of the start beach
//! (Aelstrom, Urda, Grace) are actors of the client's level data: the server never cards them.
//! The client picks what an NPC offers from the player's achievements; the server answers a talk
//! (interaction kind 63) and takes the accept of a quest (3772) and the turn-in of a finished one
//! (794).

use bevy_ecs::entity::Entity;
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::{ConversationClientMsg, InteractionRequest};

use super::{Player, SimWorld, gather_answer, send_now};
use crate::player_content::requirement_met;

/// The status of an accepted talk.
const TALK_ACCEPTED: u8 = 1;
/// The name a talk's answer carries: retail `@01_Reese` for Aelstrom and `@7507_Swap` for Urda
/// (Inferred: the client takes the NPC from its own level data and does not read it, so one name
/// serves every NPC).
const TALK_NAME: &[u8] = b"@01_Reese";
/// The mark before an NPC id in a talk request's name (`@12_JeongIseul`).
pub(super) const NPC_NAME_MARK: char = '@';

impl SimWorld {
    /// Player `number` (`entity`) talks to an NPC that the request names `name` (`@` and the
    /// NPC id: `@12_JeongIseul`) at `now_ms`: the talk is accepted at once (3743 kind 63 status
    /// 1), and it is a talk with that NPC for the player's quests (`TaskConversationState`). The
    /// client opens the conversation from its own data and ends it with its cancel (2473);
    /// retail sends no 3746.
    pub(super) fn talk(
        &mut self,
        entity: Entity,
        number: u64,
        request: InteractionRequest,
        name: &[u8],
        now_ms: u64,
    ) {
        let Some(player) = self.world.get::<Player>(entity) else {
            return;
        };
        tracing::debug!(player = number, target = ?request.target, "talk");
        let answer = gather_answer(number, request, TALK_ACCEPTED, TALK_NAME);
        send_now(&mut self.combat_messages, &player.connection, &[answer]);
        let play = self.interaction_play(request.kind);
        self.play_interaction(entity, play);
        let npc = String::from_utf8_lossy(name);
        let npc = npc.trim_start_matches(NPC_NAME_MARK).trim_end_matches('\0');
        if !npc.is_empty() {
            self.quest_event(number, crate::objectives::Event::Talked(npc), now_ms);
            self.update_quest_tracker(number);
        }
    }

    /// Player `number` (`entity`) accepts the quest whose lowercase id has the CRC-32
    /// `objective` at `now_ms`: it starts when an NPC would offer it, that is when the player
    /// has the achievements of its `RequiredAchievementID` (the archetype variants of a quest
    /// differ only there).
    pub(super) fn accept_objective(
        &mut self,
        entity: Entity,
        number: u64,
        objective: u32,
        now_ms: u64,
    ) {
        let Some(def) = self.content.quests.quest_by_crc(objective) else {
            tracing::debug!(player = number, objective, "accept of an unknown quest");
            return;
        };
        let rules = &self.achievement_rules;
        let offered = self.world.get::<Player>(entity).is_some_and(|player| {
            def.requirement.as_deref().is_none_or(|requirement| {
                requirement_met(requirement, |id| player.flow.has_achievement(rules, id))
            })
        });
        if !offered {
            tracing::debug!(player = number, quest = %def.id, "accept of a quest not offered");
            return;
        }
        match self.accept_quest(number, &def.id, None, now_ms) {
            Ok(()) => tracing::info!(player = number, quest = %def.id, "quest accepted"),
            Err(refusal) => {
                tracing::debug!(player = number, quest = %def.id, %refusal, "accept refused");
            }
        }
    }

    /// Player `number` (`entity`) turns in the quest whose lowercase id has the CRC-32
    /// `objective`: when it is one of the player's running quests and its tasks are done, the tracker
    /// shows it completed, the player gets its rewards and gives back the items it brought. The
    /// game mode schedule refresh (6426) goes with a level up, not with the turn-in (retail
    /// Playthrough_Part_01 to 09: 0 of 85 turn-ins without a level up had one). The
    /// client asks only at the quest's NPC (`NpcDestinationId`); the 794 names no NPC, only the
    /// objective. Whether retail checks the NPC or its distance is Unknown: no capture holds a
    /// refused 794, and the NPC's place (world file `npcData`) and the reach of its interact
    /// volume (the master NPC slice's 3 m cylinder, which slice variants may override with
    /// `InteractOverride_Radius`) are not checked against a retail turn-in yet.
    pub(super) fn turn_in(&mut self, entity: Entity, number: u64, objective: u32) {
        let Some(quest) = self
            .quests_of_player(number)
            .iter()
            .find(|quest| lowercase_crc32(&quest.def.id) == objective)
        else {
            tracing::debug!(player = number, objective, "turn-in of a quest not active");
            return;
        };
        if !quest.run.finished() {
            tracing::debug!(player = number, quest = %quest.def.id, "turn-in before its end");
            return;
        }
        let tasks = quest.run.progress();
        let id = quest.def.id.clone();
        if let Some(mut player) = self.world.get_mut::<Player>(entity)
            && let Some(journal) = player.quest.as_mut()
        {
            journal.update(&id, tasks, true);
        }
        self.complete_quest(number, &id);
    }
}

impl SimWorld {
    /// A conversation call of the player of `connection` at `now_ms` (conversation-notify note,
    /// section 1). Retail sends no answer message. A picked topic (3158) sets the topic's
    /// `AchievementUnlock` ([`Self::topic_picked`]); each topic the client names as finished
    /// (5397) completes a `TaskConversationTopic` of that id in the player's quests or tutorial.
    pub fn conversation_call(
        &mut self,
        connection: &nw_bus::ConnectionRef,
        call: ConversationClientMsg,
        now_ms: u64,
    ) {
        let topics = match call {
            ConversationClientMsg::RequestTopic { topic, .. } => {
                self.topic_picked(connection, topic);
                return;
            }
            ConversationClientMsg::FinishedTopics { topics, .. } => topics,
        };
        let Some(number) = self
            .by_connection
            .get(connection)
            .and_then(|entity| self.world.get::<Player>(*entity))
            .map(|player| player.number)
        else {
            return;
        };
        for topic in topics {
            let event = crate::objectives::Event::TopicFinished(topic);
            match self.tutorials.get_mut(&number) {
                Some(run) => {
                    let orders = run.event(event, &mut self.mobs, now_ms);
                    self.carry_out(number, orders, now_ms);
                }
                None => self.quest_event(number, event, now_ms),
            }
        }
    }
}

impl SimWorld {
    /// The player of `connection` picked conversation topic `topic` (3158, CRC-32 of its id):
    /// its `AchievementUnlock` goes on in the next bundle. Retail set it 32 to 36 ms after the
    /// pick, not at the 5397 (`12a_msq_15` records 4889/4893 and 23822/23824, `12a_msq_12`
    /// 19774/19778, `12a_msq_10` 33917/33919, `12-8_demonstorm` 9311/9313). Not in the
    /// tutorial: no tutorial topic has one.
    fn topic_picked(&mut self, connection: &nw_bus::ConnectionRef, topic: u32) {
        let Some(achievement) = self.content.topic_unlocks.get(&topic) else {
            return;
        };
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        if self.tutorials.contains_key(&player.number) {
            return;
        }
        player
            .flow
            .set_achievement(&self.achievement_rules, achievement);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nw_content::achievements::AchievementIndexes;
    use nw_messages::{AchievementBits, FacetHeader};

    use super::*;
    use crate::player_content::PlayerContent;
    use crate::world::level_flow::AchievementRules;
    use crate::world::tests::{NOW, SERVER_TIME, admit_at, connection, world_with_spawns};

    const PLAYER: u64 = 4;
    /// Retail `12a_msq_12_camptutorial`: the pick of this topic (record 19774) and its unlock
    /// (record 19778): achievement index 4793, byte 599 bit 1.
    const TOPIC: &str = "12_02_MSQ_12_SerPayneBennett";
    const UNLOCK: &str = "12A_PayneTalk02";
    const UNLOCK_BIT: u32 = 4793;
    const UNLOCK_BYTE: u32 = 599;
    const UNLOCK_MASK: u8 = 0b10;
    /// A topic of the same quest with no unlock (`12A_MSQ_12` turn-in talk).
    const PLAIN_TOPIC: &str = "12A_MSQ_19_RegentJinJae";

    fn talker() -> (SimWorld, Entity) {
        let mut world = world_with_spawns(Vec::new());
        let indexes = AchievementIndexes::build([(UNLOCK.to_owned(), UNLOCK_BIT)]);
        world.achievement_rules = AchievementRules::of(&indexes, &[]);
        world.content = Arc::new(PlayerContent {
            topic_unlocks: [(lowercase_crc32(TOPIC), UNLOCK.to_owned())].into(),
            achievements: indexes,
            ..PlayerContent::default()
        });
        world
            .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
            .expect("admit");
        let entity = world.player_by_number(PLAYER).expect("player");
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .flow
            .take_achievement_changes();
        (world, entity)
    }

    fn pick(topic: &str) -> ConversationClientMsg {
        ConversationClientMsg::RequestTopic {
            header: FacetHeader {
                target: 0,
                entity: PLAYER,
            },
            topic: lowercase_crc32(topic),
        }
    }

    #[test]
    fn a_picked_topic_sets_its_achievement_unlock_in_the_next_change() {
        let (mut world, entity) = talker();
        world.conversation_call(&connection(PLAYER), pick(TOPIC), NOW);
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        let state = player.flow.take_achievement_changes().expect("a change");
        let Some(AchievementBits::Changes(changes)) = state.bits else {
            panic!("a change, not a full state");
        };
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].byte, UNLOCK_BYTE);
        assert_eq!(changes[0].value & UNLOCK_MASK, UNLOCK_MASK);
        assert!(
            player
                .flow
                .has_achievement(&world.achievement_rules, UNLOCK)
        );
    }

    #[test]
    fn a_topic_without_an_unlock_or_a_finish_sets_nothing() {
        let (mut world, entity) = talker();
        world.conversation_call(&connection(PLAYER), pick(PLAIN_TOPIC), NOW);
        let finished = ConversationClientMsg::FinishedTopics {
            header: FacetHeader {
                target: 0,
                entity: PLAYER,
            },
            topics: vec![lowercase_crc32(TOPIC)],
        };
        world.conversation_call(&connection(PLAYER), finished, NOW);
        let mut player = world.world.get_mut::<Player>(entity).expect("player");
        assert!(player.flow.take_achievement_changes().is_none());
    }

    /// The pinned content has the five unlocks the recordings show, at their retail bits.
    #[test]
    fn the_content_has_the_recorded_topic_unlocks() {
        let bundle =
            nw_content::ContentBundle::load(&nw_content::layout::repo_layout()).expect("bundle");
        let unlocks = crate::player_content::topic_unlocks(&bundle.tables);
        let indexes = AchievementIndexes::from_tables(&bundle.tables);
        for (topic, achievement, bit) in [
            ("12_02_MSQ_12_SerPayneBennett", "12A_PayneTalk02", 4793),
            ("12_03_MSQ_10_Lochnir_Explains", "12A_LochnirTalk01", 4794),
            ("12_11_MSQ_15_GraceOMalley", "12A_Grace15", 4832),
            ("12_12_MSQ_15_GraceOMalleyPre", "12A_Grace15A", 8633),
            ("01_Grace_Goodbye_MB", "01_Grace_Goodbye_MB", 8903),
        ] {
            let unlock = unlocks.get(&lowercase_crc32(topic)).map(String::as_str);
            assert_eq!(unlock, Some(achievement), "{topic}");
            assert_eq!(indexes.index(achievement), Some(bit), "{achievement}");
        }
        assert_eq!(unlocks.len(), 12, "the twelve rows with an unlock");
    }
}
