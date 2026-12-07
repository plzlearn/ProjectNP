// SPDX-License-Identifier: AGPL-3.0-or-later
//! Event notification counts (conversation-notify note, section 2). Retail keeps per character
//! how often each notification was shown and sends the whole map (3236 `SyncNotifications`): in
//! the login burst, before the level info, when the character has any; after each notification
//! the server sends (3233, 3234), with its count one higher; and after each one the client
//! reports it showed itself (3239 `NotificationSent`, 67 of 67 answered in 18 to 90 ms). The
//! counts save with the progression (world migration 0022).

use bevy_ecs::entity::Entity;
use nw_bus::ConnectionRef;
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::{NotificationCount, SendNotificationMsg, ServerMessage, SyncNotificationsMsg};

use super::{Player, SimWorld, send_now};

/// The camp tutorial pop-up at a built camp (`javelindata_notifications` `Place_Camp`:
/// `MaxDisplayCount` 1, `TrackDisplayCount` 1). Retail sent it at the build with count 1
/// (`12a_msq_12_camptutorial` 292.868 s, `Playthrough_Part_01` 3328.094 s) and not at the
/// later builds of `Playthrough_Part_05` and `_18`.
pub(super) const PLACE_CAMP: &str = "Place_Camp";
pub(super) const PLACE_CAMP_MAX_SHOWN: u32 = 1;
/// The pop-up at a dropped item (`New_Items_Dropped`, no `MaxDisplayCount`). Retail
/// `drop_equipped_item`: 51 ms after the 826, count 1 to 2.
pub(super) const NEW_ITEMS_DROPPED: &str = "New_Items_Dropped";

/// How many times each notification was shown to a player, in the order it first was.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ShownNotifications {
    counts: Vec<NotificationCount>,
}

impl ShownNotifications {
    /// The counts a join or a handoff carried: (notification, times shown).
    pub(super) fn of(carried: &[(u32, u32)]) -> Self {
        Self {
            counts: carried
                .iter()
                .map(|&(notification, count)| NotificationCount {
                    notification,
                    count,
                })
                .collect(),
        }
    }

    /// Counts one more showing of `notification`: the whole map after it.
    pub(super) fn shown(&mut self, notification: u32) -> Vec<NotificationCount> {
        match self
            .counts
            .iter_mut()
            .find(|count| count.notification == notification)
        {
            Some(count) => count.count = count.count.saturating_add(1),
            None => self.counts.push(NotificationCount {
                notification,
                count: 1,
            }),
        }
        self.counts.clone()
    }

    /// How many times `notification` was shown.
    pub(super) fn count(&self, notification: u32) -> u32 {
        self.counts
            .iter()
            .find(|count| count.notification == notification)
            .map_or(0, |count| count.count)
    }

    /// The counts as a save and a handoff carry them, ascending by notification.
    pub(super) fn carried(&self) -> Vec<(u32, u32)> {
        let mut carried: Vec<(u32, u32)> = self
            .counts
            .iter()
            .map(|count| (count.notification, count.count))
            .collect();
        carried.sort_unstable();
        carried
    }

    /// The login map of player `number`: `None` when it was shown none (retail sends a new
    /// character no 3236).
    pub(super) fn login_sync(&self, number: u64) -> Option<ServerMessage> {
        (!self.counts.is_empty()).then(|| {
            ServerMessage::SyncNotifications(SyncNotificationsMsg::to(number, self.counts.clone()))
        })
    }
}

impl SimWorld {
    /// Shows notification `id` to player `entity` (3233) with the whole map, its count one
    /// higher (3236), unless it was shown `max_shown` times already.
    pub(super) fn send_notification(&mut self, entity: Entity, id: &str, max_shown: Option<u32>) {
        let notification = lowercase_crc32(id);
        let Some((connection, messages)) =
            self.world.get_mut::<Player>(entity).and_then(|mut player| {
                if max_shown.is_some_and(|max| player.notifications.count(notification) >= max) {
                    return None;
                }
                let shown = ServerMessage::SendNotification(SendNotificationMsg::to(
                    player.number,
                    notification,
                ));
                let sync = player.notification_sync(notification);
                Some((player.connection.clone(), [shown, sync]))
            })
        else {
            return;
        };
        send_now(&mut self.combat_messages, &connection, &messages);
    }

    /// The client of `connection` showed `notification` itself (3239): one more showing, and the
    /// whole map back (3236).
    pub fn notification_sent(&mut self, connection: &ConnectionRef, notification: u32) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let Some(sync) = self
            .world
            .get_mut::<Player>(entity)
            .map(|mut player| player.notification_sync(notification))
        else {
            return;
        };
        send_now(&mut self.combat_messages, connection, &[sync]);
    }
}

impl Player {
    /// Counts one more showing of `notification`: the 3236 with the whole map.
    pub(super) fn notification_sync(&mut self, notification: u32) -> ServerMessage {
        let counts = self.notifications.shown(notification);
        ServerMessage::SyncNotifications(SyncNotificationsMsg::to(self.number, counts))
    }
}

#[cfg(test)]
mod tests {
    use nw_formats::objectstream::lowercase_crc32;

    use super::*;

    /// The retail CRC of `CharmSlotRequestsSucceeded` (notifications note).
    const RETAIL_SLOTTED: u32 = 0x1e06_e356;

    #[test]
    fn a_count_rises_per_showing_and_the_whole_map_goes() {
        let mut shown = ShownNotifications::default();
        assert_eq!(
            shown.shown(RETAIL_SLOTTED),
            [NotificationCount {
                notification: RETAIL_SLOTTED,
                count: 1,
            }]
        );
        shown.shown(lowercase_crc32("Enter_Sanctuary"));
        let counts = shown.shown(RETAIL_SLOTTED);
        assert_eq!(counts.len(), 2);
        assert_eq!(counts[0].count, 2);
        assert_eq!(counts[1].count, 1);
    }

    #[test]
    fn saved_counts_come_back_and_go_on_rising() {
        let sanctuary = lowercase_crc32("Enter_Sanctuary");
        let mut carried = vec![(sanctuary, 1), (RETAIL_SLOTTED, 11)];
        carried.sort_unstable();
        let mut shown = ShownNotifications::of(&carried);
        assert_eq!(shown.carried(), carried);
        shown.shown(RETAIL_SLOTTED);
        let mut expected = vec![(sanctuary, 1), (RETAIL_SLOTTED, 12)];
        expected.sort_unstable();
        assert_eq!(shown.carried(), expected);
        assert!(shown.login_sync(1).is_some());
        assert!(
            ShownNotifications::default().login_sync(1).is_none(),
            "a new character gets no map"
        );
    }

    mod sends {
        use super::super::{NEW_ITEMS_DROPPED, PLACE_CAMP, PLACE_CAMP_MAX_SHOWN};
        use super::*;
        use crate::world::tests::{NOW, SERVER_TIME, admit_at, world_with_spawns};

        const PLAYER: u64 = 7;
        /// The retail CRCs of the two (3233 bodies of `12a_msq_12_camptutorial` and
        /// `drop_equipped_item`).
        const RETAIL_PLACE_CAMP: u32 = 0x0b21_32dc;
        const RETAIL_NEW_ITEMS_DROPPED: u32 = 0xf586_b35b;

        fn count(world: &SimWorld, entity: Entity, notification: u32) -> u32 {
            world
                .world
                .get::<Player>(entity)
                .expect("player")
                .notifications
                .count(notification)
        }

        #[test]
        fn place_camp_goes_once_and_a_drop_every_time() {
            assert_eq!(lowercase_crc32(PLACE_CAMP), RETAIL_PLACE_CAMP);
            assert_eq!(lowercase_crc32(NEW_ITEMS_DROPPED), RETAIL_NEW_ITEMS_DROPPED);
            let mut world = world_with_spawns(Vec::new());
            world
                .admit(&admit_at(PLAYER, 0.0, true), NOW, SERVER_TIME)
                .expect("admit");
            let entity = world.player_by_number(PLAYER).expect("player");
            for _ in 0..2 {
                world.send_notification(entity, PLACE_CAMP, Some(PLACE_CAMP_MAX_SHOWN));
                world.send_notification(entity, NEW_ITEMS_DROPPED, None);
            }
            assert_eq!(
                count(&world, entity, RETAIL_PLACE_CAMP),
                1,
                "Playthrough_Part_05: not again"
            );
            assert_eq!(count(&world, entity, RETAIL_NEW_ITEMS_DROPPED), 2);
        }
    }
}
