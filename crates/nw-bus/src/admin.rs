// SPDX-License-Identifier: AGPL-3.0-or-later
//! GM commands from the admin tool to the sim that owns the target (admin studio spec section
//! 8.1), request/reply on [`crate::subject::sim_admin`].

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::id::BusId;
use crate::message::{Point, StaffHolds};

/// One GM command.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdminCommand {
    /// Id of the request, as in the audit log.
    pub request: Uuid,
    /// The account that gave the command; `None` in local mode.
    pub actor: Option<Uuid>,
    /// What to do.
    pub action: AdminAction,
}

/// What a GM command does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AdminAction {
    /// Moves the player with this entity number to `to`.
    TeleportPlayer {
        /// The player's entity number (as in the sim snapshot).
        entity: u64,
        /// Where to, in metres.
        to: Point,
    },
    /// Saves the player and closes its connection.
    Kick {
        /// The player.
        entity: u64,
    },
    /// Saves and closes the connection of every player of an account on the sim (a ban):
    /// [`AdminReply::Done`] when one was here, [`AdminReply::NotMine`] when none was.
    KickAccount {
        /// The account (global database).
        account: Uuid,
    },
    /// Undying (T084): from the director, before a fresh login of `character` on `connection`.
    /// A sim that holds the character on another connection kicks and saves it; it answers
    /// [`AdminReply::Done`] once its saves of the character are in the database,
    /// [`AdminReply::NotMine`] when it had nothing of the character.
    TakeOverCharacter {
        /// The character that logs in.
        character: Uuid,
        /// The connection of the new login.
        connection: crate::message::ConnectionRef,
    },
    /// Fills the player's health; brings a dead player back.
    Heal {
        /// The player.
        entity: u64,
    },
    /// Takes all of the player's health.
    Kill {
        /// The player.
        entity: u64,
    },
    /// Turns damage to the player off or on.
    GodMode {
        /// The player.
        entity: u64,
        /// True: no damage.
        on: bool,
    },
    /// Puts items into the player's bag.
    GiveItem {
        /// The player.
        entity: u64,
        /// The item id (`MasterItemDefinitions` `ItemID`).
        item: String,
        /// How many.
        quantity: u32,
    },
    /// Starts a quest for the player (one at a time; a done quest only when repeatable).
    StartQuest {
        /// The player.
        entity: u64,
        /// The objective id (`Objectives` `ObjectiveID`).
        objective: String,
    },
    /// Resets a quest of the player, running or done, so it can be taken again from its first
    /// step: its progress, its done mark and the achievements it set go.
    ResetQuest {
        /// The player.
        entity: u64,
        /// The objective id (`Objectives` `ObjectiveID`).
        objective: String,
    },
    /// Wears, for each item the player wears, the best item of its kind (the same item classes)
    /// at the highest gear score that item allows; each item taken off goes into the bag.
    GearUp {
        /// The player.
        entity: u64,
    },
    /// Takes every stack of an item from the player.
    TakeItem {
        /// The player.
        entity: u64,
        /// The item id.
        item: String,
    },
    /// Spawns `count` GM mobs of a mob type around a point.
    SpawnMobs {
        /// The vitals id (`VitalsBaseData` `VitalsID`).
        vitals: String,
        /// Their level.
        level: u32,
        /// Where, in metres.
        at: Point,
        /// How many.
        count: u32,
    },
    /// Removes GM mobs: these entities, or every GM mob of the sim when empty.
    DespawnMobs {
        /// The mobs; empty: all GM mobs here.
        entities: Vec<u64>,
    },
    /// Starts an event of the design data at a point (admin studio spec section 8.3).
    StartEvent {
        /// The event id.
        event: String,
        /// Its point, in metres.
        at: Point,
    },
    /// Stops a running event and removes its mobs.
    StopEvent {
        /// The event id.
        event: String,
    },
    /// The events running on the sim.
    ListEvents,
    /// Adds experience points to the player; its level follows them.
    GiveExperience {
        /// The player.
        entity: u64,
        /// How many points.
        amount: u32,
    },
    /// Sets the player's level: its experience becomes the start of that level.
    SetLevel {
        /// The player.
        entity: u64,
        /// The level, zero-based (the client shows level + 1).
        level: u32,
    },
    /// Adds experience to one weapon mastery of the player; its rank follows it.
    GiveMasteryExperience {
        /// The player.
        entity: u64,
        /// The `CategoricalProgressionData` id, for example `GreatSwordAbilityTable`.
        mastery: String,
        /// How many points.
        amount: u32,
    },
    /// Sets the rank of one weapon mastery of the player, or of every one.
    SetMasteryRank {
        /// The player.
        entity: u64,
        /// The `CategoricalProgressionData` id; `None` is every weapon mastery.
        mastery: Option<String>,
        /// The rank, zero-based (the client shows rank + 1); above the top it is the top.
        rank: u16,
    },
    /// Sets the player's coins.
    SetCoins {
        /// The player.
        entity: u64,
        /// The coins.
        coins: u64,
    },
    /// Sets the player's azoth; above the azoth cap it is the cap.
    SetAzoth {
        /// The player.
        entity: u64,
        /// The azoth.
        azoth: u32,
    },
    /// Gives the player's account Marks of Fortune, the store currency (a negative amount takes
    /// them; a wallet never goes below 0). The player's client gets the new wallet at once.
    GiveMarks {
        /// The player.
        entity: u64,
        /// How many Marks of Fortune.
        amount: i64,
    },
    /// Sends a staff warning to the player of a character as a system chat line:
    /// [`AdminReply::Done`] when it is on the sim, [`AdminReply::NotMine`] when not.
    WarnCharacter {
        /// The character (world database).
        character: Uuid,
        /// The warning.
        text: String,
    },
    /// Gives every player of an account on the sim these staff holds (they replace the holds
    /// it had): [`AdminReply::Done`] when one was here, [`AdminReply::NotMine`] when none was.
    SetHolds {
        /// The account (global database).
        account: Uuid,
        /// The holds.
        holds: StaffHolds,
    },
    /// Takes coins and items from the player of a character, all or nothing (a staff
    /// rollback): [`AdminReply::Failed`] when it holds too few, [`AdminReply::NotMine`] when it
    /// is not on the sim.
    TakeGoods {
        /// The character (world database).
        character: Uuid,
        /// Coins, hundredths.
        coins: u64,
        /// Item ids and counts, taken from the bag.
        items: Vec<(String, u32)>,
    },
    /// Undying: finishes a quest of the player as if it was played and turned in (a GM test
    /// shortcut): a quest not running starts first, the achievements of its unlock steps are set,
    /// and it gets its rewards, its achievement and its success event.
    FinishQuest {
        /// The player.
        entity: u64,
        /// The objective id (`Objectives` `ObjectiveID`).
        objective: String,
    },
}

/// Undying (T003/T089): a maintenance notice to every sim
/// ([`crate::subject::sims_maintenance`]), from a game master's `!maintenance` or the admin
/// tool's `maintenance` command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceNotice {
    /// Minutes until every player is saved and sent to the menu (0: now); `None` cancels a
    /// countdown and opens the logins again.
    pub minutes: Option<u32>,
    /// Text that goes with each announcement.
    pub text: Option<String>,
    /// Who asked (a character name or `admin`), for the logs.
    pub by: String,
}

/// Undying (T355): a game master's chat command that names a player who is not on the GM's sim,
/// to every sim ([`crate::subject::sims_gm_command`]), request/reply. The GM's sim checked the
/// rank; only the sim that holds the named player answers ([`GmForwardReply`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GmForward {
    /// The game master's character name, for the logs.
    pub game_master: String,
    /// The command line as typed, with its prefix.
    pub line: String,
}

/// Undying (T355): the answer of the sim that holds the player of a [`GmForward`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GmForwardReply {
    /// The sim that ran the command.
    pub sim: BusId,
    /// The answer lines for the game master.
    pub lines: Vec<String>,
    /// Where the named player is, when that sim is an open-world sim (`!tp <player>`).
    pub at: Option<Point>,
    /// Undying (T060): the layer of that open-world sim.
    #[serde(default)]
    pub layer: Option<u16>,
}

/// One running event of a sim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningEvent {
    /// The event id.
    pub event: String,
    /// Unix ms of its start.
    pub started_ms: u64,
    /// Its mobs alive now.
    pub mobs_alive: u32,
    /// Its waves still to spawn.
    pub waves_left: u32,
}

/// One block a running script passed (admin studio spec section 7.5, the run log).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptLogLine {
    /// Unix ms.
    pub time_ms: u64,
    /// The script id.
    pub script: String,
    /// The node id.
    pub node: String,
    /// The node's block.
    pub block: String,
    /// The run's player, when it has one.
    pub player: Option<u64>,
    /// What happened, when more than "passed".
    pub note: String,
}

/// Sim to admin: the run log lines of one tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptLog {
    /// The sim.
    pub sim: BusId,
    /// The lines in order.
    pub lines: Vec<ScriptLogLine>,
}

/// The sim's answer to an [`AdminCommand`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdminReply {
    /// Done.
    Done,
    /// Done; the GM mobs it spawned.
    Spawned {
        /// Their entity numbers.
        entities: Vec<u64>,
    },
    /// The target is not on this sim (it left, or moved to another sim).
    NotMine,
    /// The sim refused the command.
    Failed {
        /// Why, for the page and the audit log.
        reason: String,
    },
    /// The events running on the sim.
    Events {
        /// The events.
        running: Vec<RunningEvent>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{decode, encode};

    #[test]
    fn commands_and_replies_round_trip() {
        let command = AdminCommand {
            request: Uuid::from_u128(1),
            actor: Some(Uuid::from_u128(2)),
            action: AdminAction::TeleportPlayer {
                entity: 7,
                to: Point {
                    x: 1.0,
                    y: 2.0,
                    z: 3.0,
                },
            },
        };
        assert_eq!(
            decode::<AdminCommand>(&encode(&command).unwrap()).unwrap(),
            command
        );
        for action in [
            AdminAction::GiveExperience {
                entity: 7,
                amount: 500,
            },
            AdminAction::SetLevel {
                entity: 7,
                level: 59,
            },
            AdminAction::GiveMasteryExperience {
                entity: 7,
                mastery: "GreatSwordAbilityTable".to_owned(),
                amount: 20,
            },
            AdminAction::SetMasteryRank {
                entity: 7,
                mastery: None,
                rank: 19,
            },
            AdminAction::SetCoins {
                entity: 7,
                coins: 1_000_000,
            },
            AdminAction::SetAzoth {
                entity: 7,
                azoth: 2_500,
            },
            AdminAction::ResetQuest {
                entity: 7,
                objective: "12A_MSQ_20_CollectCrown".to_owned(),
            },
            AdminAction::FinishQuest {
                entity: 7,
                objective: "9401_BefriendHorse".to_owned(),
            },
            AdminAction::WarnCharacter {
                character: Uuid::from_u128(3),
                text: "stop spamming".to_owned(),
            },
            AdminAction::SetHolds {
                account: Uuid::from_u128(4),
                holds: StaffHolds {
                    chat_muted_until_ms: Some(1_800_000_000_000),
                    jailed_until_ms: None,
                },
            },
            AdminAction::TakeGoods {
                character: Uuid::from_u128(3),
                coins: 1_000,
                items: vec![("OreT1".to_owned(), 4)],
            },
        ] {
            let command = AdminCommand {
                action,
                ..command.clone()
            };
            assert_eq!(
                decode::<AdminCommand>(&encode(&command).unwrap()).unwrap(),
                command
            );
        }
        for reply in [
            AdminReply::Done,
            AdminReply::Spawned {
                entities: vec![1, 2],
            },
            AdminReply::Events {
                running: vec![RunningEvent {
                    event: "town_invasion".to_owned(),
                    started_ms: 5,
                    mobs_alive: 3,
                    waves_left: 1,
                }],
            },
            AdminReply::NotMine,
            AdminReply::Failed {
                reason: "off the level".to_owned(),
            },
        ] {
            assert_eq!(
                decode::<AdminReply>(&encode(&reply).unwrap()).unwrap(),
                reply
            );
        }
    }

    #[test]
    fn gm_forwards_and_their_replies_round_trip() {
        let forward = GmForward {
            game_master: "Ada".to_owned(),
            line: "!level 5 Bob".to_owned(),
        };
        assert_eq!(
            decode::<GmForward>(&encode(&forward).unwrap()).unwrap(),
            forward
        );
        let reply = GmForwardReply {
            sim: BusId::try_from("sim-2".to_owned()).unwrap(),
            lines: vec!["Done.".to_owned()],
            at: Some(Point {
                x: 9000.0,
                y: 4000.0,
                z: 120.0,
            }),
            layer: Some(2),
        };
        assert_eq!(
            decode::<GmForwardReply>(&encode(&reply).unwrap()).unwrap(),
            reply
        );
    }
}
