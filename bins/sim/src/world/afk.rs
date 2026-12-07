// SPDX-License-Identifier: AGPL-3.0-or-later
//! The AFK rule ([`nw_content::afk_modes`]): a player that stands still for the warn time of
//! its rule gets a warning (2139) with the seconds left, a player that moves the rule's
//! distance after a warning gets the message that takes it back, and a player that stands
//! still for the disconnect time is removed (the server loop sends it the AFK rejection 1630
//! and closes its connection). The rule is the one of the sim's game mode (an instance), or the
//! default one (the open world).
//!
//! Observed (retail 2139): the warning and its end. Observed (client `FUN_146455c70` and
//! `lyshineui/popup/uierrors.luac`): the rejection 1630 with reason 13 is the client error
//! `Errors::aoi_afk_kicked`, whose popup is `@mm_rejected_Client_Kicked_AFK`; no kick 271 reason
//! gives it (`FUN_146447430`). Inferred: only a move ends the still time (the rule's column is
//! `ResetMinMove`; no capture shows a player who acts without moving); no capture holds an AFK
//! removal. Inferred: a change of the rule (an arena's pregame `3v3Arena` to its round
//! `3v3ArenaRound`) starts the still time again, so the warning comes before the removal under
//! the new rule too (every retail arena round warning carried the row's full 15 s left; no
//! capture holds a removal without a warning).
//!
//! Undying (owner request): the AFK kick ([`crate::config::AfkKick`], `afk_kick_minutes`). A
//! player with no real input for that long is removed the same way, after the same warning
//! 2139 `afk_warn_minutes` before. Real input is a change of its keys or sticks in its input
//! (1589; an idle client still sends 20 records a second with no key held, Observed in the
//! traces of `1516987938510999642_sitting_and_lying_down`), a move of [`IDLE_MOVE_M`], or a
//! client request from [`USER_ACTIONS`] (chat, trades, crafts, menus); keep-alives, time
//! syncs and the client's own periodic requests are not. The idle time stands still while the
//! player loads, is frozen for a handoff, or watches a cutscene, and a handoff carries it
//! ([`nw_bus::HandoffOffer::afk_idle_ms`]). It runs where it is shorter than the game data's
//! rule: the open world (the retail `Default` row removes after 24 hours), not an expedition
//! or arena round. Game masters are exempt by default.

use nw_content::afk_modes::AfkMode;
use nw_messages::client_input::{InputRecord, InputSlots};
use nw_bus::ConnectionRef;
use nw_messages::{AfkWarningMsg, ServerMessage};
use nw_sim_core::Position;

use super::{Body, Player, SimWorld, Vitals, send_now};
use crate::config::AfkKick;

const MS_PER_SECOND: f32 = 1_000.0;
/// Undying: a move this far from where the idle time started is real input, in metres.
const IDLE_MOVE_M: f32 = 1.0;
/// Undying: the most of one step that counts as idle time (a late tick counts no more).
const MAX_IDLE_STEP_MS: u64 = 5_000;
/// Undying: the longest a cutscene holds the idle time; a client that never says the end
/// does not keep its player in for ever.
const CUTSCENE_HOLD_MAX_MS: u64 = 20 * 60_000;
/// Cutscene starts: `PlayerCutscene` `NotifyCinematicStarted` (6606) and
/// `OnClientCutsceneStarted` (6706), Observed in the recordings (`ledger-index.tsv`).
const CUTSCENE_STARTS: [u64; 2] = [6606, 6706];
/// Cutscene ends: `NotifyCinematicEnded` (6542) and `OnClientCutsceneEnded` (6705).
const CUTSCENE_ENDS: [u64; 2] = [6542, 6705];
/// Undying: the client requests that only a player's own action sends (sorted), by the names
/// of the retail recordings (`reports/recordings/ledger-index.tsv`, c2s). Left out on purpose:
/// what clients sent on their own in most ledgers (3639 `RequestGetGuilds`, 6676, 6745, 6483
/// anti-cheat, 4150, 6416, 1094, 998, voice chat tokens, settings syncs at login, 2617, 2473),
/// and turret input streams (4145, 4273).
const USER_ACTIONS: &[u64] = &[
    118,  // Guilds RespondToGuildInvite
    122,  // P2PTrade UpdateOfferedCoin
    186,  // Ability MasteryTreeRespec
    388,  // Unstuck
    495,  // P2PTrade ConfirmTrade
    502,  // Player ReturnToMainWorld
    541,  // Groups SwapRaidMembers
    544,  // PlayerHousing EnterPlot
    695,  // PlayerHousing InteractWithHousingItemEnded
    696,  // Guilds EditGuildIcon
    742,  // Camping SetCampSkinId
    794,  // Conversation CompleteObjective
    826,  // ItemDrop DropPaperdollItem
    832,  // Contracts SearchContracts
    926,  // PlayerArena ForfeitArena
    946,  // PlayerArena TeleportIntoDungeon
    1015, // Chat SetChatMute
    1066, // GameModeParticipant LeaveQueueForGameMode
    1112, // ProgressionPoint AssignPoolPoints
    1185, // Social SearchPlayers
    1291, // Chat SendChatMessage
    1435, // PlayerHousing RemoveItem
    1437, // P2PTrade UpdateOfferedItems
    1461, // PlayerTrade EquipItem
    1502, // Attribute SpendAttributePoints
    1507, // Builder CancelPlacingStructure
    1600, // Social ReportPlayer
    1676, // TerritoryInteractor MovePlayer
    1733, // Crafting InitiateSalvage
    1814, // Objectives AddObjectiveFromRecipe
    1838, // ItemDrop DropInventoryItems
    1871, // TerritoryInteractor SwapPlayers
    1892, // TerritoryInteractor KickPlayer
    1938, // Player RequestRespawn
    1960, // Groups GetGroupFinderGroupList
    1998, // PlayerHousing ResetCooldown
    2149, // PlayerHousing ExitPlot
    2212, // Contracts CompleteContractRequest
    2224, // Crafting InitiatePaperdollDye
    2236, // Builder PlaceStructure
    2252, // Groups LeaveGroup
    2309, // Fishing ApplyBaitAction
    2385, // GameModeParticipant LeaveQueueForAllGameModes
    2407, // Groups RequestPing
    2409, // Attribute RefundSpentPoints
    2422, // Groups SetRaidMemberPermission
    2461, // ObjectiveInteractor ObjectiveCompletionRequest
    2474, // Social SetTitle
    2485, // Guilds RemoveGuildMember
    2507, // Social SetChattingState
    2525, // Faction TogglePvpFlag
    2549, // ItemRepair SetLockState
    2591, // Guilds SetGuildMemberRank
    2646, // Builder BuildDefensiveStructure
    2701, // Ability ChangeMappedAbility
    2719, // ActionList RequestSpreadshot
    2728, // Waypoints SetWaypoint
    2738, // TerritoryInteractor PayUpkeepCost
    2762, // TerritoryInteractor Signup
    2767, // TerritoryInteractor SignupList
    2771, // TerritoryInteractor SignupCount
    2772, // TerritoryInteractor Roster
    2779, // TerritoryInteractor AddPlayerToRoster
    2781, // TerritoryInteractor RemovePlayerFromRoster
    2782, // TerritoryInteractor SetPlayerPermissions
    2784, // TerritoryInteractor Leave
    2791, // TerritoryInteractor RemoteInteract
    2799, // Social SetSocialBlock
    2801, // PlayerTrade GiveItem
    2857, // Ability ApplyAbilityPoints
    2917, // Container ServerUseItem
    2939, // PlayerTrade TakeAllItems
    2942, // PlayerTrade TakeItem
    2945, // PlayerTrade TakeItemsByClass
    2946, // PlayerTrade GiveItemsByClass
    2950, // PlayerTrade UnequipItem
    2972, // Contracts CreateContractRequest
    2975, // Contracts LookupContracts
    2997, // Crafting SetCraftingDetails
    2999, // Crafting CancelCrafting
    3008, // ItemRepair UpgradeItemGearScore
    3081, // PlayerHousing TaxesDue
    3158, // Conversation ConversationTopicFromClient
    3161, // Faction SetFaction
    3245, // Groups DeclineGroupFinderApplicationInvite
    3277, // PlayerHousing PlaceNewItem
    3309, // GameModeParticipant LeaveGameMode
    3348, // Guilds EditGuildMOTD
    3404, // PlayerGenericInvite SendNewInvite
    3406, // PlayerGenericInvite ReplyToInvite
    3492, // Groups GroupInvite
    3495, // Groups ReplyToGroupInvite
    3501, // Groups MoveRaidMember
    3543, // Guilds LeaveGuild
    3611, // Guilds CreateGuild
    3612, // Guilds CreateGuildInvite
    3614, // Guilds EditGuildName
    3615, // Guilds SetGuildSiegeWindow
    3618, // Guilds DepositGuildTreasuryFunds
    3620, // Guilds WithdrawGuildTreasuryFunds
    3621, // Guilds SetGuildTreasuryWithdrawalLimit
    3632, // Guilds GuildNameAvailability
    3633, // Guilds ListGuildsByName
    3635, // Guilds ListGuildsByMembers
    3638, // Guilds ListGuildsByClaims
    3700, // PlayerHousing BuyHome
    3701, // PlayerHousing AbandonHome
    3712, // PlayerHousing FastTravelHome
    3713, // PlayerHousing FastTravelTerritoryLandmark
    3716, // PlayerHousing PayTaxes
    3717, // PlayerHousing InteractingPlotAdditionalInfo
    3723, // PlayerHousing MoveItem
    3730, // PlayerHousing InteractWithHousingItem
    3741, // ObjectiveInteractor PurchaseItemRequest
    3772, // Conversation AcceptObjective
    3816, // ObjectiveInteractor ObjectiveSelectionRequest
    3818, // ObjectiveInteractor PvpMissionSelectionRequest
    3819, // ObjectiveInteractor CommunityGoalSelectionRequest
    3836, // Objectives AbandonSingleObjective
    3895, // Paperdoll ServerEquipItem
    3896, // Paperdoll ServerUnequipItem
    3900, // Paperdoll ServerSwapItems
    3938, // ItemDrop DropInventoryItemsByClass
    4040, // ProgressionPoint SpendTerritoryStandingPoint
    4124, // Chat ClearChatMuteFromClient
    4126, // Chat SetLanguageEnum
    4144, // Social ClearNewTitles
    4202, // P2PTrade LockInOffer
    4252, // P2PTrade CancelTrade
    4274, // PlayerTurret FireProjectile
    4751, // Social SetPronounType
    4865, // MusicalPerformance StartPerformance
    4867, // MusicalPerformance SetCurrentSong
    4879, // MusicalPerformance SetCurrentSongSheet
    4881, // MusicalPerformance LeavePerformance
    4891, // MusicalPerformance CreatePerformance
    4892, // MusicalPerformance ValidateInput
    4910, // RewardTrack ResetRewardTrack
    4932, // RewardTrack PurchaseReward
    5022, // MusicalPerformance SetCurrentReward
    5037, // PlayerArena RemoteEnterDungeon
    5039, // PlayerArena RemoteInteract
    5091, // MusicalPerformance SetClientReady
    5107, // Entitlement ClaimEntitlement
    5233, // MusicalPerformance EndPostShow
    5235, // WhisperPlayer StartWhisper
    5302, // Paperdoll SetPreviewActive
    5390, // Groups ChooseRole
    5397, // Conversation FinishedConversationTopicsFromClient
    5417, // MusicalPerformance AbortCurrentSong
    5427, // Paperdoll RemoveAllItemsFromLoadout
    5442, // Paperdoll SwitchToLoadout
    5443, // Paperdoll RemoveItemFromAllLoadouts
    5487, // Paperdoll RenameLoadout
    5490, // PlayerHousing RemoveAllFurniture
    5542, // Paperdoll SavePaperdollToLoadout
    5579, // Paperdoll AddItemToLoadouts
    5611, // SeasonsRewards RedeemSeasonsReward
    5619, // Mount ChangeMount
    5645, // SeasonsRewards ActivitiesStampSquare
    5647, // SeasonsRewards ActivitiesNewCard
    5648, // SeasonsRewards ActivitiesReroll
    5692, // Transmog EnableItemSkin
    5693, // Transmog DisableItemSkin
    5741, // GameModeParticipant AcceptMatchmakingServiceMatch
    5751, // Mount DismissMount
    5818, // StatusEffects TokenDebit
    5972, // Mount RenameMount
    5978, // Paperdoll SetHidingSkinOnSlot
    6024, // Crafting InitiateSalvageByClass
    6026, // Crafting InitiateMountDye
    6188, // Crafting SalvageItemsInInventory
    6254, // GameModeParticipant JoinQueueForActivities
    6272, // GameModeParticipant SetMatchmakingRole
    6322, // GameModeParticipant JoinQueueForRandomActivities
    6420, // PlayerAppearance PurchaseAppearanceChange
    6533, // Social FriendStatusChangeFromClient
    6824, // GameModeParticipant SetReadiedUpStatus
    7044, // GlobalStorage SearchStorage
];
/// The rule of a 3v3 arena round (states 3 and 5 of the match, [`super::arena_match`]):
/// Observed, the four retail warnings of an arena (`3v3` 528.310 s, 554.441 s, 587.641 s in a
/// round, `arena-4165c8761c29c499` 27.047 s in an overtime) carried 15.0 s left, the row's 30 -
/// 15; outside a round the game mode's row `3v3Arena` holds.
const ARENA_ROUND_ROW: &str = "3v3ArenaRound";

/// What the AFK rule knows of one player.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct AfkWatch {
    /// Where its still time started, and when (sim ms); `None` until its first tick.
    still: Option<(Position, u64)>,
    /// Its client holds a warning.
    warned: bool,
    /// The rule of its last tick; `None` until its first tick.
    rule: Option<AfkMode>,
    /// Undying: its idle time for the AFK kick.
    idle: IdleWatch,
}

/// Undying: what the AFK kick knows of one player ([`AfkKick`]).
#[derive(Debug, Clone, Default, PartialEq)]
struct IdleWatch {
    /// Its time without real input, as of its last step.
    idle_ms: u64,
    /// Sim ms of its last step; `None` before its first.
    last_ms: Option<u64>,
    /// Real input came since its last step.
    acted: bool,
    /// The keys and sticks of its newest input record.
    keys: Option<InputSlots>,
    /// Where its idle time started.
    anchor: Option<Position>,
    /// When the cutscene it watches started.
    cutscene_since_ms: Option<u64>,
    /// Its client holds a warning.
    warned: bool,
}

impl IdleWatch {
    /// Notes the input records `records`: a change of the keys or sticks is real input. The
    /// first record only sets what the keys are (a handoff keeps the idle time it carries).
    fn note_input(&mut self, records: &[InputRecord]) {
        for record in records {
            match &self.keys {
                Some(keys) if *keys == record.slots => {}
                Some(_) => {
                    self.acted = true;
                    self.keys = Some(record.slots.clone());
                }
                None => self.keys = Some(record.slots.clone()),
            }
        }
    }

    /// Notes a client message of type `type_index` at sim ms `now_ms`.
    fn note_message(&mut self, type_index: u64, now_ms: u64) {
        if CUTSCENE_STARTS.contains(&type_index) {
            self.cutscene_since_ms = Some(now_ms);
        } else if CUTSCENE_ENDS.contains(&type_index) {
            self.cutscene_since_ms = None;
        } else if USER_ACTIONS.binary_search(&type_index).is_ok() {
            self.acted = true;
        }
    }

    /// Follows the player at `at` at sim ms `now_ms` under `kick`; `held` (loading or frozen
    /// for a handoff) stops its idle time.
    fn step(&mut self, kick: AfkKick, at: Position, held: bool, now_ms: u64) -> AfkStep {
        let elapsed_ms = match self.last_ms.replace(now_ms) {
            None => {
                // A carried idle time still gets the full warning time.
                self.idle_ms = self.idle_ms.min(kick.warn_ms);
                self.anchor = Some(at);
                0
            }
            Some(last_ms) => {
                let moved = self.anchor.is_none_or(|from| {
                    let (east, north, up) = (at.x - from.x, at.y - from.y, at.z - from.z);
                    (east * east + north * north + up * up).sqrt() >= IDLE_MOVE_M
                });
                if std::mem::take(&mut self.acted) || moved {
                    self.anchor = Some(at);
                    self.idle_ms = 0;
                    return if std::mem::take(&mut self.warned) {
                        AfkStep::Clear
                    } else {
                        AfkStep::Nothing
                    };
                }
                now_ms.saturating_sub(last_ms).min(MAX_IDLE_STEP_MS)
            }
        };
        let watching = self
            .cutscene_since_ms
            .is_some_and(|since| now_ms.saturating_sub(since) < CUTSCENE_HOLD_MAX_MS);
        if held || watching {
            return AfkStep::Nothing;
        }
        self.idle_ms = self.idle_ms.saturating_add(elapsed_ms);
        if self.idle_ms >= kick.kick_ms {
            // A removal that fails (the player is on its way out) is not asked for again.
            self.idle_ms = 0;
            self.warned = false;
            AfkStep::Remove
        } else if self.idle_ms >= kick.warn_ms && !self.warned {
            self.warned = true;
            AfkStep::Warn((kick.kick_ms - self.idle_ms) as f32 / MS_PER_SECOND)
        } else {
            AfkStep::Nothing
        }
    }
}

/// What a tick of the rule does for one player.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AfkStep {
    Nothing,
    /// Warn it: this many seconds are left.
    Warn(f32),
    /// Take the warning back.
    Clear,
    /// Remove it.
    Remove,
}

impl AfkWatch {
    /// Undying: the watch of a player that comes with `idle_ms` of idle time (a handoff).
    pub(super) fn carried(idle_ms: u64) -> Self {
        Self {
            idle: IdleWatch {
                idle_ms,
                ..IdleWatch::default()
            },
            ..Self::default()
        }
    }

    /// Undying: its idle time for the AFK kick, for a handoff to carry.
    pub(super) fn idle_ms(&self) -> u64 {
        self.idle.idle_ms
    }

    /// Follows the player at `at` at sim ms `now_ms` under `rule`.
    fn step(&mut self, rule: AfkMode, at: Position, now_ms: u64) -> AfkStep {
        let rule_changed = self.rule.replace(rule) != Some(rule);
        let moved = rule_changed
            || self.still.is_none_or(|(from, _)| {
                let (east, north, up) = (at.x - from.x, at.y - from.y, at.z - from.z);
                (east * east + north * north + up * up).sqrt() >= rule.reset_min_move_m
            });
        if moved {
            self.still = Some((at, now_ms));
            return if std::mem::take(&mut self.warned) {
                AfkStep::Clear
            } else {
                AfkStep::Nothing
            };
        }
        let still_ms = self
            .still
            .map_or(0, |(_, since_ms)| now_ms.saturating_sub(since_ms));
        if still_ms >= rule.disconnect_ms {
            // A removal that fails (the player is on its way out) is not asked for again.
            self.still = None;
            self.warned = false;
            AfkStep::Remove
        } else if still_ms >= rule.warn_ms && !self.warned {
            self.warned = true;
            AfkStep::Warn((rule.disconnect_ms - still_ms) as f32 / MS_PER_SECOND)
        } else {
            AfkStep::Nothing
        }
    }
}

impl SimWorld {
    /// Runs the AFK rule for every player at sim ms `now_ms`.
    pub(super) fn tick_afk(&mut self, now_ms: u64) {
        let game_mode = self.instance_run.as_ref().map(|run| run.game_mode());
        let round = self
            .in_arena_round()
            .then(|| self.content.afk_modes.of_row(ARENA_ROUND_ROW))
            .flatten();
        let rule = round.or_else(|| self.content.afk_modes.of_game_mode(game_mode));
        // Undying: the AFK kick runs where it is shorter than the game data's rule.
        let kick = self
            .settings
            .afk_kick
            .filter(|kick| rule.is_none_or(|rule| kick.kick_ms < rule.disconnect_ms));
        if rule.is_none() && kick.is_none() {
            return;
        }
        let mut query = self.world.query::<(&mut Player, &Body, &Vitals)>();
        for (mut player, body, vitals) in query.iter_mut(&mut self.world) {
            let at = body.motion.position();
            let kick = kick.filter(|kick| !(kick.exempt_game_masters && player.game_master));
            let step = match (kick, rule) {
                (Some(kick), _) => {
                    let held = player.frozen || !vitals.spawned || player.arrived_ms.is_some();
                    player.afk.idle.step(kick, at, held, now_ms)
                }
                (None, Some(rule)) => player.afk.step(rule, at, now_ms),
                (None, None) => continue,
            };
            let message = match step {
                AfkStep::Nothing => continue,
                AfkStep::Warn(seconds_left) => AfkWarningMsg::warning(player.number, seconds_left),
                AfkStep::Clear => AfkWarningMsg::cleared(player.number),
                AfkStep::Remove => {
                    tracing::info!(player = player.number, "player stood still too long");
                    self.afk_removals.push(player.number);
                    continue;
                }
            };
            send_now(
                &mut self.combat_messages,
                &player.connection,
                &[ServerMessage::AfkWarning(message)],
            );
        }
    }

    /// Undying: the input records `records` of the player on `connection` (1589) for its AFK
    /// kick.
    pub fn afk_input(&mut self, connection: &ConnectionRef, records: &[InputRecord]) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let now_ms = self.last_now_ms;
        let acted = self.world.get_mut::<Player>(entity).and_then(|mut player| {
            player.afk.idle.note_input(records);
            player.afk.idle.acted.then_some(player.number)
        });
        // Undying earn store: real input counts as active play.
        if let Some(number) = acted {
            self.earn_acted(number, now_ms);
        }
    }

    /// Undying: a client message of type `type_index` from the player on `connection` at sim
    /// ms `now_ms`, for its AFK kick.
    pub fn afk_heard(&mut self, connection: &ConnectionRef, type_index: u64, now_ms: u64) {
        let Some(&entity) = self.by_connection.get(connection) else {
            return;
        };
        let acted = self.world.get_mut::<Player>(entity).and_then(|mut player| {
            player.afk.idle.note_message(type_index, now_ms);
            player.afk.idle.acted.then_some(player.number)
        });
        if let Some(number) = acted {
            self.earn_acted(number, now_ms);
        }
    }

    /// The players the AFK rule removes: the server loop kicks each.
    pub fn take_afk_removals(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.afk_removals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The retail `Expedition` row.
    const RULE: AfkMode = AfkMode {
        warn_ms: 180_000,
        disconnect_ms: 300_000,
        reset_min_move_m: 1.0,
    };
    const START_MS: u64 = 10_000;
    const HERE: Position = Position {
        x: 100.0,
        y: 200.0,
        z: 30.0,
    };

    #[test]
    fn a_still_player_is_warned_once_then_removed() {
        let mut watch = AfkWatch::default();
        assert_eq!(watch.step(RULE, HERE, START_MS), AfkStep::Nothing);
        assert_eq!(
            watch.step(RULE, HERE, START_MS + RULE.warn_ms - 1),
            AfkStep::Nothing
        );
        // Retail: 120 s left at the warning of an expedition.
        assert_eq!(
            watch.step(RULE, HERE, START_MS + RULE.warn_ms),
            AfkStep::Warn(120.0)
        );
        assert_eq!(
            watch.step(RULE, HERE, START_MS + RULE.warn_ms + 1),
            AfkStep::Nothing
        );
        assert_eq!(
            watch.step(RULE, HERE, START_MS + RULE.disconnect_ms),
            AfkStep::Remove
        );
    }

    #[test]
    fn a_move_of_the_rule_distance_takes_the_warning_back() {
        let mut watch = AfkWatch::default();
        watch.step(RULE, HERE, START_MS);
        let warned_ms = START_MS + RULE.warn_ms;
        assert!(matches!(
            watch.step(RULE, HERE, warned_ms),
            AfkStep::Warn(_)
        ));
        // Less than the rule's distance is no move.
        let near = Position {
            x: HERE.x + 0.5,
            ..HERE
        };
        assert_eq!(watch.step(RULE, near, warned_ms + 1), AfkStep::Nothing);
        let away = Position {
            x: HERE.x + 1.0,
            ..HERE
        };
        assert_eq!(watch.step(RULE, away, warned_ms + 2), AfkStep::Clear);
        // The still time starts again at the new place.
        assert_eq!(
            watch.step(RULE, away, warned_ms + 2 + RULE.warn_ms - 1),
            AfkStep::Nothing
        );
    }

    #[test]
    fn a_shorter_rule_warns_with_its_full_time_before_it_removes() {
        // The retail `3v3ArenaRound` row: warn at 15 s, remove at 30 s.
        const ROUND_RULE: AfkMode = AfkMode {
            warn_ms: 15_000,
            disconnect_ms: 30_000,
            reset_min_move_m: 1.0,
        };
        let mut watch = AfkWatch::default();
        watch.step(RULE, HERE, START_MS);
        // A pregame of 90 s stood still, then the round's rule.
        let round_ms = START_MS + 90_000;
        assert_eq!(watch.step(ROUND_RULE, HERE, round_ms), AfkStep::Nothing);
        assert_eq!(
            watch.step(ROUND_RULE, HERE, round_ms + ROUND_RULE.warn_ms),
            AfkStep::Warn(15.0)
        );
        assert_eq!(
            watch.step(ROUND_RULE, HERE, round_ms + ROUND_RULE.disconnect_ms),
            AfkStep::Remove
        );
    }

    /// Undying: a kick after 60 s idle with a warning 10 s before.
    const KICK: AfkKick = AfkKick {
        kick_ms: 60_000,
        warn_ms: 50_000,
        exempt_game_masters: true,
    };
    const STEP_MS: u64 = 1_000;

    /// The steps that did something from `from_ms` to `to_ms`, one each second.
    fn idle_steps(
        watch: &mut IdleWatch,
        held: bool,
        from_ms: u64,
        to_ms: u64,
    ) -> Vec<(u64, AfkStep)> {
        (from_ms..=to_ms)
            .step_by(STEP_MS as usize)
            .map(|now_ms| (now_ms, watch.step(KICK, HERE, held, now_ms)))
            .filter(|(_, step)| *step != AfkStep::Nothing)
            .collect()
    }

    fn record(keys: u64) -> InputRecord {
        InputRecord {
            slots: InputSlots {
                count: 1,
                values: vec![keys],
                ..InputSlots::default()
            },
            ..InputRecord::default()
        }
    }

    #[test]
    fn an_idle_player_is_warned_then_kicked_and_idle_input_records_do_not_count() {
        let mut watch = IdleWatch::default();
        watch.note_input(&[record(0)]);
        let mut steps = Vec::new();
        for now_ms in (START_MS..=START_MS + KICK.kick_ms).step_by(STEP_MS as usize) {
            // The client's 20 records a second with no key held.
            watch.note_input(&[record(0), record(0)]);
            steps.push((now_ms, watch.step(KICK, HERE, false, now_ms)));
        }
        steps.retain(|(_, step)| *step != AfkStep::Nothing);
        assert_eq!(
            steps,
            vec![
                (START_MS + KICK.warn_ms, AfkStep::Warn(10.0)),
                (START_MS + KICK.kick_ms, AfkStep::Remove),
            ]
        );
    }

    #[test]
    fn a_key_press_or_a_user_request_takes_the_warning_back() {
        let mut watch = IdleWatch::default();
        watch.note_input(&[record(0)]);
        let warned_ms = START_MS + KICK.warn_ms;
        assert_eq!(
            idle_steps(&mut watch, false, START_MS, warned_ms),
            vec![(warned_ms, AfkStep::Warn(10.0))]
        );
        watch.note_input(&[record(1)]);
        assert_eq!(
            watch.step(KICK, HERE, false, warned_ms + STEP_MS),
            AfkStep::Clear
        );
        // A periodic request (3639 `RequestGetGuilds`) is no input; a chat line (1291) is.
        watch.note_message(3639, warned_ms);
        assert_eq!(watch.idle_ms, 0);
        let later_ms = warned_ms + STEP_MS + KICK.warn_ms;
        assert_eq!(
            idle_steps(&mut watch, false, warned_ms + 2 * STEP_MS, later_ms),
            vec![(later_ms, AfkStep::Warn(10.0))]
        );
        watch.note_message(1291, later_ms);
        assert_eq!(
            watch.step(KICK, HERE, false, later_ms + STEP_MS),
            AfkStep::Clear
        );
    }

    #[test]
    fn a_move_counts_and_a_small_shift_does_not() {
        let mut watch = IdleWatch::default();
        watch.step(KICK, HERE, false, START_MS);
        let near = Position {
            x: HERE.x + 0.5,
            ..HERE
        };
        watch.step(KICK, near, false, START_MS + 5_000);
        assert_eq!(watch.idle_ms, 5_000);
        let away = Position {
            x: HERE.x + IDLE_MOVE_M,
            ..HERE
        };
        watch.step(KICK, away, false, START_MS + 10_000);
        assert_eq!(watch.idle_ms, 0);
    }

    #[test]
    fn loading_a_handoff_freeze_and_a_cutscene_stop_the_idle_time() {
        let mut watch = IdleWatch::default();
        watch.step(KICK, HERE, false, START_MS);
        // Ten minutes loading or frozen.
        assert!(idle_steps(&mut watch, true, START_MS + STEP_MS, START_MS + 600_000).is_empty());
        assert_eq!(watch.idle_ms, 0);
        // A cutscene: no idle time until it ends.
        watch.note_message(CUTSCENE_STARTS[0], START_MS + 600_000);
        let ended_ms = START_MS + 1_200_000;
        assert!(idle_steps(&mut watch, false, START_MS + 601_000, ended_ms).is_empty());
        watch.note_message(CUTSCENE_ENDS[0], ended_ms);
        assert_eq!(
            idle_steps(&mut watch, false, ended_ms + STEP_MS, ended_ms + KICK.warn_ms),
            vec![(ended_ms + KICK.warn_ms, AfkStep::Warn(10.0))]
        );
    }

    #[test]
    fn a_cutscene_that_never_ends_holds_the_idle_time_only_so_long() {
        let mut watch = IdleWatch::default();
        watch.step(KICK, HERE, false, START_MS);
        watch.note_message(CUTSCENE_STARTS[1], START_MS);
        let free_ms = START_MS + CUTSCENE_HOLD_MAX_MS;
        assert!(idle_steps(&mut watch, false, START_MS + STEP_MS, free_ms - STEP_MS).is_empty());
        assert_eq!(
            idle_steps(&mut watch, false, free_ms, free_ms + KICK.warn_ms),
            vec![(free_ms + KICK.warn_ms - STEP_MS, AfkStep::Warn(10.0))]
        );
    }

    #[test]
    fn a_handoff_carries_the_idle_time_and_still_gives_the_full_warning() {
        // 30 s idle on the sender: 20 s more here to the warning.
        let mut watch = AfkWatch::carried(30_000);
        // The first record on the taker only sets the keys.
        watch.idle.note_input(&[record(0)]);
        assert_eq!(
            idle_steps(&mut watch.idle, false, START_MS, START_MS + KICK.kick_ms),
            vec![
                (START_MS + 20_000, AfkStep::Warn(10.0)),
                (START_MS + 30_000, AfkStep::Remove),
            ]
        );
        // Carried past the warning: the warning comes at once with its full time.
        let mut late = AfkWatch::carried(59_000);
        assert_eq!(
            idle_steps(&mut late.idle, false, START_MS, START_MS + 20_000),
            vec![
                (START_MS, AfkStep::Warn(10.0)),
                (START_MS + 10 * STEP_MS, AfkStep::Remove),
            ]
        );
    }

    #[test]
    fn a_late_tick_counts_at_most_its_cap() {
        let mut watch = IdleWatch::default();
        watch.step(KICK, HERE, false, START_MS);
        watch.step(KICK, HERE, false, START_MS + 40_000);
        assert_eq!(watch.idle_ms, MAX_IDLE_STEP_MS);
    }

    #[test]
    fn the_user_actions_are_sorted_and_hold_no_periodic_request() {
        assert!(USER_ACTIONS.windows(2).all(|pair| pair[0] < pair[1]));
        for periodic in [349, 998, 1094, 2473, 2617, 3639, 4150, 6416, 6483, 6676, 6745] {
            assert!(!USER_ACTIONS.contains(&periodic), "{periodic}");
        }
    }
}
