// SPDX-License-Identifier: AGPL-3.0-or-later
//! The first server-side anti-cheat (anti-cheat notes 2026-11-28, build steps 1 and 2): the
//! world audit log of the GM commands this sim runs, and a flag score of each player from the
//! refusals that the server makes already.
//!
//! The score counts the refused actions that an honest client does not make in a row: moves
//! longer than the distance budget, moves that are not finite numbers, attacks faster than the
//! weapon allows, GM commands or GM calls without the game master rank, economy calls of a
//! player frozen for its handoff (a dupe try, [`super::economy`]), respawns at a public point far
//! from the death place, and storage chests opened far from their settlement; a chest that does
//! not exist at all flags at once. It does not count
//! the refusals that come from the level data or the network: a move off the ground (gaps in the
//! height data), out of the cell (a handoff edge) or older than the last one (packets that came
//! in a new order).
//!
//! Lag must not flag an honest player. A lagged client sends a burst of refused moves in one
//! second, then the server moves it back ([`super::REFUSED_RESYNC_MS`]). So refusals of one
//! source and reason count once in each [`COUNT_GAP_MS`], and the score goes down by
//! [`DECAY_PER_SECOND`]: a burst of some seconds stays far below [`FLAG_LEVEL`]; only refusals
//! that go on for half a minute or more get there. A GM command without the rank gets there at
//! once. A flag writes one audit row and one warn line, then no other row for
//! [`FLAG_ROW_INTERVAL_MS`]. A flag kicks and bans nobody: staff look at the rows.
//!
//! A teleport is a refused move that no lag makes ([`is_teleport`]): far longer than the whole
//! distance budget, and far faster than the speed limit over the server time since the last good
//! move. A lag stall that ends in one long move is slow over that time; the late moves of a
//! stall that come in one burst stay within some budgets of the last good place. One teleport
//! flags at once. The moves that were on their way when the server placed the player (a fast
//! travel, a respawn, a move back) are far from the new place: for [`PLACEMENT_GRACE_MS`] after
//! a server placement a long move counts as a move that is too fast, not as a teleport.
//!
//! The score lives on this sim only: a handoff starts the player again at zero.
//!
//! Undying (T270): honest play must not flag. A GM chat line of a player without the rank
//! (`!help`, typed by players and bots) is chat, counted like any refusal, never a flag at once.
//! The refusals that lag makes (moves too fast, attacks too fast or out of reach) add one point
//! a second together, not one each ([`Suspect::lag_prone`]), and none while the server itself ran
//! late ([`SERVER_STALL_MS`], [`STALL_GRACE_MS`]): its queued messages come in one burst. A login
//! and an arrival from another level are server placements. No flag kicks, bans or freezes:
//! there is no option for that, the flag is an audit row and a warn line only.

use std::collections::{BTreeMap, HashMap};

use bevy_ecs::entity::Entity;
use nw_db::{ChangeKind, EconomyChange, WorldAuditEntry, WorldAuditKind};
use nw_sim_core::combat::{PlayerAttack, player_hit};
use nw_sim_core::{Jump, MoveLimits, MoveRefusal};
use uuid::Uuid;

use super::gear::{Gear, ItemChange, ItemReason};
use super::wallet::{CoinChange, CoinReason};
use super::{Player, SimWorld};
use crate::combat::AttackRefusal;

/// No armor share: the ceiling of a hit is before the target's armor.
const NO_ARMOR: f64 = 0.0;
/// The score of one counted refusal.
const REFUSAL_POINTS: f32 = 1.0;
/// The score at which a player is flagged.
pub(super) const FLAG_LEVEL: f32 = 30.0;
/// The score that goes away in each second.
const DECAY_PER_SECOND: f32 = 0.1;
/// Refusals of one source and reason that come closer than this count once.
pub(super) const COUNT_GAP_MS: u64 = 1_000;
/// The shortest time between two flag rows of one player.
pub(super) const FLAG_ROW_INTERVAL_MS: u64 = 300_000;
/// A teleport is longer than this many whole distance budgets.
const TELEPORT_BUDGETS: f32 = 5.0;
/// A teleport is faster than this many times the speed limit over the time since the last
/// good move.
const TELEPORT_SPEED_FACTOR: f32 = 4.0;
/// For this long after a server placement a long move is no teleport.
pub(super) const PLACEMENT_GRACE_MS: u64 = 5_000;
/// Undying (T270): a gap between two ticks, or a message this long after the last tick, means
/// the server ran late (live logs 2026-12-02: `ticks ran late missed=7` to `missed=23`, 0.2 to
/// 0.8 s; one `!questplan` held a tick for 2 s).
pub(super) const SERVER_STALL_MS: u64 = 250;
/// Undying (T270): for this long after the server ran late, lag-prone refusals add nothing.
pub(super) const STALL_GRACE_MS: u64 = 3_000;
/// The highest modifier sum `M` (besides a crit's) that a hit's ceiling allows. Observed (package
/// 1 combat finding, 1,276 retail hits): the parts of `M` are the equip load (+0.15 at most),
/// +0.01 per base damage perk item and the attribute thresholds (+0.03 to +0.05 each), and hits
/// of characters past level 36 were 5 to 50 % above the model: about +0.9 in all. Inferred:
/// about twice that.
pub(super) const HIT_MODIFIER_CEILING: f64 = 2.0;
/// The highest scale of the status effects (`Dmg*`, `Abs*` of the target) that a hit's ceiling
/// allows. Inferred: the effects multiply the hit (their place in the retail sum is Unknown);
/// twice the hit holds every buff of a few tens of percent stacked.
pub(super) const HIT_EFFECTS_CEILING: f64 = 2.0;
/// The window of the damage rate check.
pub(super) const DPS_WINDOW_MS: u64 = 10_000;
/// How many ceiling hits per paced attack the damage on one target in one window may hold.
/// Inferred: a spread shot lands each of its pellets as a hit, and a second target of a swing
/// is not paced; ten times the paced rate is far above what any weapon deals.
const DPS_HITS_PER_ATTACK: f64 = 10.0;
/// How much one player's wallet may rise in one hour before it is flagged, hundredths of a coin.
/// Observed (probe `walletrate` of the tools repository, 2026-11-28, the own wallet of 225
/// retail ledgers): the rise in an hour was 12,704 at the median, 83,060 at the 90th percentile
/// and 1,616,168 at most in play (`arvaysa_gorgon_raid_3`, with a single rise of 1,500,000); two
/// ledgers rose 90,000,000 and 47,838,114 at once (`MSQ14-lv59`, a gathering ledger), Inferred
/// grants of a test server. Inferred: about three times the largest rise in play. A sale or a
/// trade raises a wallet too: the flag is for staff to look, not a sure cheat.
pub(super) const GOLD_PER_HOUR_FLAG: u64 = 5_000_000;
/// The window of the wallet check.
const HOUR_MS: u64 = 3_600_000;
/// How often the wallets are looked at.
const WALLET_SAMPLE_MS: u64 = 1_000;
/// The reason of a hit above its ceiling.
const ABOVE_CEILING: &str = "above_ceiling";
/// The reason of damage on one target far above the rate of the weapon.
const ABOVE_RATE: &str = "above_rate";
/// The reason of a respawn point or a storage chest too far away.
const OUT_OF_REACH: &str = "out_of_reach";
/// The reason of a storage chest that does not exist.
const NO_SUCH_CHEST: &str = "no_such_chest";
/// The reason of an economy call during a handoff.
const DURING_HANDOFF: &str = "during_handoff";
/// The reason of a teleport.
const TELEPORT: &str = "teleport";
/// Milliseconds per second, for the decay.
const MS_PER_SECOND: f32 = 1_000.0;
/// The reason of a GM command or GM call without the game master rank.
const NO_RANK: &str = "no_game_master_rank";
/// The result of a GM command that the sim ran.
pub(super) const ACCEPTED: &str = "accepted";
/// The result of a game master's GM command that does not read.
pub(super) const NOT_READ: &str = "refused: does not read";
/// The result of a flag row.
const FLAGGED: &str = "flagged";
/// The command of the audit row of a game master's GM call, and the source of a GM call
/// without the rank.
pub(super) const GM_CALL: &str = "gm_call";
/// The separator of the source and the reason in the counts of a flag row.
const KEY_SEPARATOR: char = ':';

/// A refused action that the flag score counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Suspect {
    /// A move that the movement checks refused.
    Move(MoveRefusal),
    /// A refused move that no lag makes ([`is_teleport`]).
    Teleport,
    /// An attack faster than the weapon allows.
    AttackTooFast,
    /// An attack on a target out of the weapon's reach.
    AttackOutOfReach,
    /// A hit above the ceiling of its weapon and gear ([`hit_ceiling`]): clamped to it.
    DamageCeiling,
    /// Damage on one target in one window far above what the weapon and gear can deal
    /// ([`DPS_WINDOW_MS`]).
    DamageRate,
    /// A wallet that rose far above normal play in one hour ([`GOLD_PER_HOUR_FLAG`]).
    GoldRate,
    /// An economy call of a player frozen for its handoff: its goods are on the next sim
    /// already, so a change here would be a dupe ([`super::economy`]).
    HandoffUse,
    /// A respawn at a public point far from the death place (`attack::RESPAWN_REACH_M`).
    FarRespawn,
    /// A storage chest opened far from its settlement (`item_calls`).
    FarStorage,
    /// A storage chest that the level and the player do not have (`item_calls`).
    UnknownStorage,
    /// A GM chat command of a player without the game master rank.
    GmChat,
    /// A GM call of the client of a player without the game master rank.
    GmCall,
}

impl Suspect {
    /// The system the refusal comes from: the command of a flag row.
    const fn source(self) -> &'static str {
        match self {
            Self::Move(_) | Self::Teleport => "move",
            Self::AttackTooFast | Self::AttackOutOfReach => "attack",
            Self::DamageCeiling | Self::DamageRate => "damage",
            Self::GoldRate => "wallet",
            Self::HandoffUse => "economy",
            Self::FarRespawn => "respawn",
            Self::FarStorage | Self::UnknownStorage => "storage",
            Self::GmChat => "gm_chat",
            Self::GmCall => GM_CALL,
        }
    }

    /// Why it was refused, with the metric labels of the refusals: the target of a flag row.
    const fn reason(self) -> &'static str {
        match self {
            Self::Move(refusal) => refusal.reason(),
            Self::Teleport => TELEPORT,
            Self::AttackTooFast => AttackRefusal::TooFast.reason(),
            Self::AttackOutOfReach => AttackRefusal::OutOfReach.reason(),
            Self::DamageCeiling => ABOVE_CEILING,
            Self::DamageRate | Self::GoldRate => ABOVE_RATE,
            Self::HandoffUse => DURING_HANDOFF,
            Self::FarRespawn | Self::FarStorage => OUT_OF_REACH,
            Self::UnknownStorage => NO_SUCH_CHEST,
            Self::GmChat | Self::GmCall => NO_RANK,
        }
    }

    /// Undying (T270): whether lag alone makes this refusal (late moves and attacks in one
    /// burst, a target the server sees elsewhere): such refusals share one count a second.
    const fn lag_prone(self) -> bool {
        matches!(
            self,
            Self::Move(MoveRefusal::TooFast) | Self::AttackTooFast | Self::AttackOutOfReach
        )
    }

    /// The score it adds; 0 for a refusal that the level data or the network can cause.
    const fn points(self) -> f32 {
        match self {
            // Undying (T270): a GM chat line without the rank stays chat; it counts, no flag.
            Self::Move(MoveRefusal::TooFast | MoveRefusal::NotFinite)
            | Self::AttackTooFast
            | Self::AttackOutOfReach
            | Self::FarRespawn
            | Self::FarStorage => REFUSAL_POINTS,
            Self::Move(
                MoveRefusal::OffGround | MoveRefusal::OutOfBounds | MoveRefusal::TimeWentBack,
            )
            | Self::GmChat => 0.0,
            Self::Teleport
            | Self::DamageCeiling
            | Self::DamageRate
            | Self::GoldRate
            | Self::HandoffUse
            | Self::UnknownStorage
            | Self::GmCall => FLAG_LEVEL,
        }
    }

    const fn key(self) -> SuspectKey {
        (self.source(), self.reason())
    }
}

/// The top hit of `attack` (the hit formula [`player_hit`] with a crit, [`HIT_MODIFIER_CEILING`]
/// and no armor), times [`HIT_EFFECTS_CEILING`]. Its weapon, gear score and attributes are the
/// server's own; the ceiling holds what they cannot: a sum of modifiers or effects that stacked
/// past every retail one.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a hit of some thousand points"
)]
pub(super) fn hit_ceiling(attack: &PlayerAttack) -> u32 {
    let top = player_hit(attack, true, HIT_MODIFIER_CEILING, NO_ARMOR).amount;
    (f64::from(top) * HIT_EFFECTS_CEILING).round() as u32
}

/// The rise of one player's wallet since the start of its hour.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WalletWatch {
    /// When the hour started (sim ms).
    start_ms: u64,
    /// The coins at the last look.
    last_coins: u64,
    /// The rises since the start of the hour.
    gained: u64,
    /// The rises since the start of the hour by their reason ([`CoinReason`]).
    gained_by: BTreeMap<CoinReason, u64>,
}

impl WalletWatch {
    /// A wallet of `coins` first seen at `now_ms`.
    const fn new(coins: u64, now_ms: u64) -> Self {
        Self {
            start_ms: now_ms,
            last_coins: coins,
            gained: 0,
            gained_by: BTreeMap::new(),
        }
    }

    /// Looks at the wallet of `coins` at `now_ms`, with the coin `changes` since the last look:
    /// the hour's rise and its rises by reason when it passed [`GOLD_PER_HOUR_FLAG`] (the hour
    /// then starts again). A fall is no rise.
    fn look(
        &mut self,
        coins: u64,
        changes: &[CoinChange],
        now_ms: u64,
    ) -> Option<(u64, BTreeMap<CoinReason, u64>)> {
        if now_ms.saturating_sub(self.start_ms) >= HOUR_MS {
            self.start_ms = now_ms;
            self.gained = 0;
            self.gained_by.clear();
        }
        self.gained = self
            .gained
            .saturating_add(coins.saturating_sub(self.last_coins));
        self.last_coins = coins;
        for change in changes.iter().filter(|change| change.delta > 0) {
            let gained = self.gained_by.entry(change.reason).or_default();
            *gained = gained.saturating_add(change.delta.unsigned_abs());
        }
        if self.gained <= GOLD_PER_HOUR_FLAG {
            return None;
        }
        let flagged = (self.gained, std::mem::take(&mut self.gained_by));
        *self = Self::new(coins, now_ms);
        Some(flagged)
    }
}

/// The key of the summed changes: the character, the kind (`coins`, `items`), the reason's
/// name and the item.
type ChangeKey = (Uuid, &'static str, &'static str, Option<String>);

/// How often the summed changes are written (Inferred: a minute keeps the rows few and the loss
/// of a stopped sim small).
const ECONOMY_WRITE_MS: u64 = 60_000;

/// Adds a change of `delta` to the gains or the losses of `sums`.
fn sum_change(sums: &mut (u64, u64), delta: i64) {
    let count = delta.unsigned_abs();
    if delta > 0 {
        sums.0 = sums.0.saturating_add(count);
    } else {
        sums.1 = sums.1.saturating_add(count);
    }
}

/// Adds the coin changes `changes` and the item changes `items` of `player` to the sums of
/// `anti_cheat` and, Undying (T083), to its reason log lines read at `at_unix_ms`.
fn record_changes(
    anti_cheat: &mut AntiCheat,
    at_unix_ms: u64,
    player: &Player,
    changes: &[CoinChange],
    items: &[ItemChange],
) {
    let character = player.character;
    let line = |kind: &'static str, reason: &'static str, item, delta, coins_after| {
        crate::reason_log::LedgerLine {
            at_unix_ms,
            character,
            account: player.account,
            name: player.name.clone(),
            kind,
            reason,
            item,
            delta,
            coins_after,
        }
    };
    // The coins after each change, from the coins after the last one.
    let mut after = player.coins;
    let mut coin_lines = Vec::with_capacity(changes.len());
    for change in changes.iter().rev() {
        let key = (
            character,
            ChangeKind::Coins.column(),
            change.reason.name(),
            None,
        );
        sum_change(anti_cheat.unwritten.entry(key).or_default(), change.delta);
        coin_lines.push(line(
            ChangeKind::Coins.column(),
            change.reason.name(),
            None,
            change.delta,
            Some(after),
        ));
        after = after.saturating_add_signed(change.delta.saturating_neg());
    }
    anti_cheat.ledger.extend(coin_lines.into_iter().rev());
    for change in items {
        let key = (
            character,
            ChangeKind::Items.column(),
            change.reason.name(),
            Some(change.item_id.clone()),
        );
        sum_change(anti_cheat.unwritten.entry(key).or_default(), change.delta);
        anti_cheat.ledger.push(line(
            ChangeKind::Items.column(),
            change.reason.name(),
            Some(change.item_id.clone()),
            change.delta,
            None,
        ));
    }
}

/// The item changes of one player in one hour, by reason: the counts it gained and lost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ItemWatch {
    /// When the hour started (sim ms).
    start_ms: u64,
    /// The counts gained and lost since then, by reason.
    by_reason: BTreeMap<ItemReason, (u64, u64)>,
}

impl ItemWatch {
    /// Adds `changes` at `now_ms`; an hour that ended starts again.
    fn add(&mut self, changes: &[ItemChange], now_ms: u64) {
        if now_ms.saturating_sub(self.start_ms) >= HOUR_MS {
            *self = Self {
                start_ms: now_ms,
                by_reason: BTreeMap::new(),
            };
        }
        for change in changes {
            sum_change(
                self.by_reason.entry(change.reason).or_default(),
                change.delta,
            );
        }
    }

    /// The hour's changes as a flag row shows them: by reason name, the counts gained and lost.
    fn view(&self) -> serde_json::Value {
        self.by_reason
            .iter()
            .map(|(reason, (gained, lost))| {
                (
                    reason.name().to_owned(),
                    serde_json::json!({ "gained": gained, "lost": lost }),
                )
            })
            .collect::<serde_json::Map<String, serde_json::Value>>()
            .into()
    }
}

/// The damage of one attacker on one target since the start of a window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DamageWindow {
    /// When the window started (sim ms).
    start_ms: u64,
    /// The damage since then.
    total: u64,
}

impl DamageWindow {
    /// Adds a hit of `amount` at `now_ms` with the ceiling `ceiling` of the attacker's attacks
    /// paced `interval_ms` apart: whether the window's damage is now above the most that rate
    /// deals ([`DPS_HITS_PER_ATTACK`]); a window above it starts again.
    #[allow(
        clippy::cast_precision_loss,
        reason = "some hundred thousand points in a window"
    )]
    fn add(&mut self, amount: u32, ceiling: u32, interval_ms: u64, now_ms: u64) -> bool {
        if now_ms.saturating_sub(self.start_ms) >= DPS_WINDOW_MS {
            *self = Self {
                start_ms: now_ms,
                total: 0,
            };
        }
        self.total = self.total.saturating_add(u64::from(amount));
        let attacks = (DPS_WINDOW_MS / interval_ms.max(1) + 1) as f64;
        let most = f64::from(ceiling) * attacks * DPS_HITS_PER_ATTACK;
        let above = self.total as f64 > most;
        if above {
            *self = Self {
                start_ms: now_ms,
                total: 0,
            };
        }
        above
    }
}

/// Whether the move `jump`, refused as too fast under `limits`, is a teleport: longer than
/// [`TELEPORT_BUDGETS`] whole budgets and faster than [`TELEPORT_SPEED_FACTOR`] times the speed
/// limit over the server time since the last good move.
#[allow(
    clippy::cast_precision_loss,
    reason = "the time since a good move is some minutes at most"
)]
pub(super) fn is_teleport(limits: &MoveLimits, jump: Jump) -> bool {
    let seconds = jump.elapsed_ms as f32 / MS_PER_SECOND;
    jump.cost_m > TELEPORT_BUDGETS * limits.max_budget_m()
        && jump.cost_m > TELEPORT_SPEED_FACTOR * limits.max_speed_mps * seconds
}

/// The source and the reason of a refusal.
type SuspectKey = (&'static str, &'static str);

/// What a flag reports.
#[derive(Debug, Clone, PartialEq)]
struct Flag {
    /// The score at the flag.
    points: f32,
    /// The counted refusals since the last flag row, by source and reason.
    counts: BTreeMap<SuspectKey, u32>,
}

/// The flag score of one player.
#[derive(Debug, Clone, Default)]
struct Score {
    /// The score at `updated_ms`.
    points: f32,
    /// When the score was last changed (sim ms).
    updated_ms: u64,
    /// When each source and reason was last counted.
    counted_ms: HashMap<SuspectKey, u64>,
    /// The counted refusals since the last flag row.
    counts: BTreeMap<SuspectKey, u32>,
    /// When the last flag row was written.
    flagged_ms: Option<u64>,
    /// When the server last placed the player.
    placed_ms: Option<u64>,
    /// Undying (T270): when a lag-prone refusal last added points.
    lag_scored_ms: Option<u64>,
}

impl Score {
    /// The score at `now_ms`, after the decay.
    #[allow(
        clippy::cast_precision_loss,
        reason = "a score stays some hours at most; f32 holds those milliseconds closely enough"
    )]
    fn points_at(&self, now_ms: u64) -> f32 {
        let seconds = now_ms.saturating_sub(self.updated_ms) as f32 / MS_PER_SECOND;
        (self.points - DECAY_PER_SECOND * seconds).max(0.0)
    }

    /// Counts `suspect` at `now_ms`; the flag when the score is at the flag level and no flag
    /// row was written in the last [`FLAG_ROW_INTERVAL_MS`].
    fn note(&mut self, suspect: Suspect, now_ms: u64) -> Option<Flag> {
        let suspect = if suspect == Suspect::Teleport && self.placed_lately(now_ms) {
            Suspect::Move(MoveRefusal::TooFast)
        } else {
            suspect
        };
        let key = suspect.key();
        if self
            .counted_ms
            .get(&key)
            .is_some_and(|counted| now_ms.saturating_sub(*counted) < COUNT_GAP_MS)
        {
            return None;
        }
        self.counted_ms.insert(key, now_ms);
        *self.counts.entry(key).or_default() += 1;
        // Undying (T270): the lag-prone refusals of one second add one point together.
        let points = if suspect.lag_prone() {
            if self
                .lag_scored_ms
                .is_some_and(|scored| now_ms.saturating_sub(scored) < COUNT_GAP_MS)
            {
                0.0
            } else {
                self.lag_scored_ms = Some(now_ms);
                suspect.points()
            }
        } else {
            suspect.points()
        };
        self.points = self.points_at(now_ms) + points;
        self.updated_ms = now_ms;
        let row_due = self
            .flagged_ms
            .is_none_or(|flagged| now_ms.saturating_sub(flagged) >= FLAG_ROW_INTERVAL_MS);
        if self.points < FLAG_LEVEL || !row_due {
            return None;
        }
        self.flagged_ms = Some(now_ms);
        Some(Flag {
            points: self.points,
            counts: std::mem::take(&mut self.counts),
        })
    }

    /// Whether the server placed the player in the [`PLACEMENT_GRACE_MS`] before `now_ms`.
    fn placed_lately(&self, now_ms: u64) -> bool {
        self.placed_ms
            .is_some_and(|placed| now_ms.saturating_sub(placed) < PLACEMENT_GRACE_MS)
    }

    /// Whether nothing is left to keep at `now_ms`: no score, no flag row in the interval and
    /// no placement in the grace.
    fn idle(&self, now_ms: u64) -> bool {
        self.points_at(now_ms) <= 0.0
            && self
                .flagged_ms
                .is_none_or(|flagged| now_ms.saturating_sub(flagged) >= FLAG_ROW_INTERVAL_MS)
            && !self.placed_lately(now_ms)
    }
}

/// The flag scores of this sim's players and the audit rows not written yet.
#[derive(Debug, Default)]
pub(super) struct AntiCheat {
    /// The scores by character.
    scores: HashMap<Uuid, Score>,
    /// The rows for [`SimWorld::take_audit_rows`].
    rows: Vec<WorldAuditEntry>,
    /// The newest sim time (ms) a refusal or a tick gave, for a call that has no time of its
    /// own ([`SimWorld::anti_cheat_ms`]).
    now_ms: u64,
    /// The wallet of each player of this sim, by character.
    wallets: HashMap<Uuid, WalletWatch>,
    /// The item changes of each player of this sim in its hour, by character.
    items: HashMap<Uuid, ItemWatch>,
    /// The coin and item changes since the last write, summed by character, kind, reason and
    /// item: what [`SimWorld::take_economy_changes`] gives (world migration 0054).
    unwritten: BTreeMap<ChangeKey, (u64, u64)>,
    /// Undying (T083): each change since the last [`SimWorld::take_ledger_lines`], in order.
    ledger: Vec<crate::reason_log::LedgerLine>,
    /// When the changes were last written (sim ms).
    written_ms: Option<u64>,
    /// When the wallets were last looked at (sim ms).
    wallets_seen_ms: Option<u64>,
    /// The damage of each attacker (character) on each target (entity number) in its window.
    damage: HashMap<(Uuid, u64), DamageWindow>,
    /// The last counted refusals of each player, for the proof of a report of it.
    pub(super) recent: super::report_proof::RecentRefusals,
    /// Undying (T270): the sim time of the last tick; `None` before the first.
    last_tick_ms: Option<u64>,
    /// Undying (T270): when the server last ran late ([`SERVER_STALL_MS`]).
    stalled_ms: Option<u64>,
}

impl AntiCheat {
    /// Undying (T270): notes a tick at `now_ms`; a gap of more than [`SERVER_STALL_MS`] since the
    /// last one means the server ran late.
    pub(super) fn tick(&mut self, now_ms: u64) {
        if self
            .last_tick_ms
            .is_some_and(|last| now_ms.saturating_sub(last) > SERVER_STALL_MS)
        {
            self.stalled_ms = Some(now_ms);
        }
        self.last_tick_ms = Some(now_ms);
    }

    /// Undying (T270): whether the server ran late in the [`STALL_GRACE_MS`] before `now_ms`, or
    /// is late now (a message more than [`SERVER_STALL_MS`] after the last tick). Without ticks
    /// (unit tests that drive calls only) it never is.
    fn server_ran_late(&mut self, now_ms: u64) -> bool {
        if self
            .last_tick_ms
            .is_some_and(|last| now_ms.saturating_sub(last) > SERVER_STALL_MS)
        {
            self.stalled_ms = Some(now_ms);
        }
        self.stalled_ms
            .is_some_and(|stalled| now_ms.saturating_sub(stalled) < STALL_GRACE_MS)
    }
}

impl SimWorld {
    /// Counts the refused action `suspect` of player `entity` at `now_ms`. When it makes a flag,
    /// queues a flag row with what `seen` gives (the refused action) and logs a warn line.
    pub(super) fn note_suspect(
        &mut self,
        entity: Entity,
        suspect: Suspect,
        seen: impl FnOnce() -> serde_json::Value,
        now_ms: u64,
    ) {
        self.anti_cheat.now_ms = self.anti_cheat.now_ms.max(now_ms);
        if suspect.points() <= 0.0 {
            return;
        }
        // Undying (T270): what the server queued while it ran late comes in one burst.
        if suspect.lag_prone() && self.anti_cheat.server_ran_late(now_ms) {
            return;
        }
        self.note_report_refusal(entity, suspect.source(), suspect.reason());
        let Some((number, character, account)) = self
            .world
            .get::<Player>(entity)
            .map(|player| (player.number, player.character, player.account))
        else {
            return;
        };
        let Some(flag) = self
            .anti_cheat
            .scores
            .entry(character)
            .or_default()
            .note(suspect, now_ms)
        else {
            return;
        };
        tracing::warn!(
            entity = number,
            %character,
            %account,
            source = suspect.source(),
            reason = suspect.reason(),
            score = flag.points,
            "player flagged: its refused actions look like a cheat"
        );
        let counts: serde_json::Map<String, serde_json::Value> = flag
            .counts
            .iter()
            .map(|((source, reason), count)| {
                (format!("{source}{KEY_SEPARATOR}{reason}"), (*count).into())
            })
            .collect();
        let items = self
            .anti_cheat
            .items
            .get(&character)
            .map_or(serde_json::Value::Null, ItemWatch::view);
        let detail = serde_json::json!({
            "score": flag.points,
            "counts": counts,
            "seen": seen(),
            "items_by_reason": items,
        });
        self.queue_audit(
            WorldAuditKind::Suspect,
            character,
            account,
            [suspect.source(), suspect.reason()],
            detail,
            FLAGGED,
        );
    }

    /// The sim time (ms) of the flag score for a call that has no time of its own: the newest
    /// that a tick or a refusal gave.
    pub(super) const fn anti_cheat_ms(&self) -> u64 {
        self.anti_cheat.now_ms
    }

    /// Checks the hit `amount` of player `entity` on `target` with the attack `attack`, whose
    /// attacks are paced `interval_ms` apart, at `now_ms`: a hit above [`hit_ceiling`] is
    /// clamped to it and flagged, and damage on the target far above the rate of the attack in
    /// one window ([`DPS_WINDOW_MS`]) is flagged. Gives the hit to apply.
    pub(super) fn checked_hit(
        &mut self,
        entity: Entity,
        target: u64,
        (attack, interval_ms): (&PlayerAttack, u64),
        amount: u32,
        now_ms: u64,
    ) -> u32 {
        let ceiling = hit_ceiling(attack);
        let amount = if amount > ceiling {
            self.note_suspect(
                entity,
                Suspect::DamageCeiling,
                || serde_json::json!({ "hit": amount, "ceiling": ceiling, "target": target }),
                now_ms,
            );
            ceiling
        } else {
            amount
        };
        let Some(character) = self
            .world
            .get::<Player>(entity)
            .map(|player| player.character)
        else {
            return amount;
        };
        let above = self
            .anti_cheat
            .damage
            .entry((character, target))
            .or_default()
            .add(amount, ceiling, interval_ms, now_ms);
        if above {
            self.note_suspect(
                entity,
                Suspect::DamageRate,
                || serde_json::json!({ "target": target, "ceiling": ceiling, "window_ms": DPS_WINDOW_MS }),
                now_ms,
            );
        }
        amount
    }

    /// Looks at the wallet of each player of this sim at `now_ms`, once each
    /// [`WALLET_SAMPLE_MS`], and flags a wallet that rose more than [`GOLD_PER_HOUR_FLAG`] in
    /// its hour. The wallet has many writers (loot, quests, sales, trades, crafting); its rise is
    /// read here, at one place, not at each of them.
    fn watch_wallets(&mut self, now_ms: u64) {
        if self
            .anti_cheat
            .wallets_seen_ms
            .is_some_and(|seen| now_ms.saturating_sub(seen) < WALLET_SAMPLE_MS)
        {
            return;
        }
        self.anti_cheat.wallets_seen_ms = Some(now_ms);
        let at_unix_ms = self.unix_ms();
        let mut query = self.world.query::<(Entity, &mut Player)>();
        let wallets: Vec<(Entity, Uuid, u64, Vec<CoinChange>)> = query
            .iter_mut(&mut self.world)
            .map(|(entity, mut player)| {
                let changes = player.take_coin_changes();
                let items = player
                    .gear
                    .as_mut()
                    .map(Gear::take_item_changes)
                    .unwrap_or_default();
                let character = player.character;
                self.anti_cheat
                    .items
                    .entry(character)
                    .or_default()
                    .add(&items, now_ms);
                record_changes(&mut self.anti_cheat, at_unix_ms, &player, &changes, &items);
                (entity, character, player.coins, changes)
            })
            .collect();
        self.anti_cheat
            .items
            .retain(|character, _| wallets.iter().any(|(_, here, ..)| here == character));
        let watches = &mut self.anti_cheat.wallets;
        watches.retain(|character, _| wallets.iter().any(|(_, here, ..)| here == character));
        let flagged: Vec<(Entity, u64, BTreeMap<CoinReason, u64>)> = wallets
            .iter()
            .filter_map(|(entity, character, coins, changes)| {
                let watch = watches
                    .entry(*character)
                    .or_insert_with(|| WalletWatch::new(*coins, now_ms));
                watch
                    .look(*coins, changes, now_ms)
                    .map(|(gained, by)| (*entity, gained, by))
            })
            .collect();
        for (entity, gained, by) in flagged {
            let by_reason: serde_json::Map<String, serde_json::Value> = by
                .into_iter()
                .map(|(reason, coins)| (reason.name().to_owned(), coins.into()))
                .collect();
            self.note_suspect(
                entity,
                Suspect::GoldRate,
                || {
                    serde_json::json!({
                        "gained": gained,
                        "window_ms": HOUR_MS,
                        "by_reason": by_reason,
                    })
                },
                now_ms,
            );
        }
    }

    /// Notes that the server placed player `entity` at `now_ms` (a warp or a move back): the
    /// moves on their way are no teleport for [`PLACEMENT_GRACE_MS`].
    pub(super) fn note_placement(&mut self, entity: Entity, now_ms: u64) {
        if let Some(character) = self
            .world
            .get::<Player>(entity)
            .map(|player| player.character)
        {
            self.anti_cheat
                .scores
                .entry(character)
                .or_default()
                .placed_ms = Some(now_ms);
        }
    }

    /// Queues the audit row of the GM command `command` with the words `target` that the game
    /// master `entity` sent, with its values `detail` and its result `result`.
    pub(super) fn record_gm_command(
        &mut self,
        entity: Entity,
        command: &str,
        target: &str,
        mut detail: serde_json::Value,
        result: &str,
    ) {
        let Some((character, account, name)) = self
            .world
            .get::<Player>(entity)
            .map(|player| (player.character, player.account, player.name.clone()))
        else {
            return;
        };
        // Undying: the row also names the game master and where it stood (T274).
        if let Some(fields) = detail.as_object_mut() {
            fields.insert("name".to_owned(), name.into());
            if let Some(at) = self
                .world
                .get::<super::Body>(entity)
                .map(|body| body.motion.position())
            {
                fields.insert("at".to_owned(), serde_json::json!([at.x, at.y, at.z]));
            }
        }
        self.queue_audit(
            WorldAuditKind::GmCommand,
            character,
            account,
            [command, target],
            detail,
            result,
        );
    }

    fn queue_audit(
        &mut self,
        kind: WorldAuditKind,
        character: Uuid,
        account: Uuid,
        [command, target]: [&str; 2],
        detail: serde_json::Value,
        result: &str,
    ) {
        let at_unix_ms = self.unix_ms();
        self.anti_cheat.rows.push(WorldAuditEntry {
            kind,
            at_unix_ms,
            account,
            character,
            command: command.to_owned(),
            target: target.to_owned(),
            detail,
            result: result.to_owned(),
        });
    }

    /// The coin and item changes of the players summed since the last write, for the database
    /// (world migration 0054, [`nw_db::insert_economy_changes`]): once each [`ECONOMY_WRITE_MS`]
    /// at `now_ms`, else nothing.
    pub fn take_economy_changes(&mut self, now_ms: u64) -> Vec<EconomyChange> {
        self.watch_wallets(now_ms);
        if self
            .anti_cheat
            .written_ms
            .is_some_and(|written| now_ms.saturating_sub(written) < ECONOMY_WRITE_MS)
        {
            return Vec::new();
        }
        self.anti_cheat.written_ms = Some(now_ms);
        let at_unix_ms = self.unix_ms();
        std::mem::take(&mut self.anti_cheat.unwritten)
            .into_iter()
            .map(
                |((character, kind, reason, item_id), (gained, lost))| EconomyChange {
                    at_unix_ms,
                    character,
                    kind: if kind == ChangeKind::Coins.column() {
                        ChangeKind::Coins
                    } else {
                        ChangeKind::Items
                    },
                    reason: reason.to_owned(),
                    item_id,
                    gained,
                    lost,
                },
            )
            .collect()
    }

    /// The audit rows since the last call, for the world database. Forgets the scores that
    /// have nothing left to keep at `now_ms`, and the refusals too old for a report.
    pub fn take_audit_rows(&mut self, now_ms: u64) -> Vec<WorldAuditEntry> {
        self.anti_cheat.now_ms = self.anti_cheat.now_ms.max(now_ms);
        self.watch_wallets(now_ms);
        self.anti_cheat
            .scores
            .retain(|_, score| !score.idle(now_ms));
        self.anti_cheat
            .damage
            .retain(|_, window| now_ms.saturating_sub(window.start_ms) < DPS_WINDOW_MS);
        let now_unix_ms = self.unix_ms();
        self.anti_cheat.recent.forget_old(now_unix_ms);
        std::mem::take(&mut self.anti_cheat.rows)
    }

    /// Undying (T083): the coin and item changes since the last call, one line each, for the
    /// reason log ([`crate::reason_log`]).
    pub fn take_ledger_lines(&mut self) -> Vec<crate::reason_log::LedgerLine> {
        std::mem::take(&mut self.anti_cheat.ledger)
    }

    /// Undying (T083): the changes of player `entity`, which leaves this sim, not read yet go
    /// into the sums and the reason log now; before, those of its last second were lost.
    pub(super) fn record_leaving_changes(&mut self, entity: Entity) {
        let at_unix_ms = self.unix_ms();
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return;
        };
        let changes = player.take_coin_changes();
        let items = player
            .gear
            .as_mut()
            .map(Gear::take_item_changes)
            .unwrap_or_default();
        record_changes(&mut self.anti_cheat, at_unix_ms, &player, &changes, &items);
    }
}

#[cfg(test)]
mod tests {
    use nw_sim_core::Position;

    use super::*;
    use crate::world::tests::{NOW, connection, join, world_with_spawns};
    use crate::world::{Body, Placement};

    const PLAYER: u64 = 7;
    /// A speed hack's step each move: under a teleport, over the speed limit.
    const HACK_STEP_M: f32 = 1.0;
    /// A jump of the test sim's limits (5 m/s, a 5 m budget) that no lag makes.
    const TELEPORT_M: f32 = 600.0;
    /// A long stall of the connection.
    const STALL_S: f32 = 60.0;
    const STALL_MS: u64 = 60_000;
    /// The late moves that a stall sends in one burst, and the step between two.
    const LATE_MOVES: u16 = 30;
    const STEP_M: f32 = 0.5;
    /// A retail-like run speed, margin and burst.
    const RUN_MPS: f32 = 3.25;
    const RUN_MARGIN: f32 = 3.0;
    const BURST_S: f32 = 8.0;

    /// The moves a client sends in each second (one each tick).
    const MOVES_PER_SECOND: u64 = 30;
    const MOVE_GAP_MS: u64 = COUNT_GAP_MS / MOVES_PER_SECOND;
    const TOO_FAST: Suspect = Suspect::Move(MoveRefusal::TooFast);
    /// A long lag burst: refused moves for this long.
    const BURST_MS: u64 = 5_000;
    /// A lag spike of a bad connection: refused moves for this long, then the move back
    /// ([`super::super::REFUSED_RESYNC_MS`]) and a second of refusals after it.
    const SPIKE_MS: u64 = 2_000;
    /// A bad connection has a lag spike this often, for an hour.
    const SPIKE_EVERY_MS: u64 = 30_000;
    const SPIKES_PER_HOUR: u64 = 3_600_000 / SPIKE_EVERY_MS;
    /// Refusals that go on for this long: past the flag level.
    const SUSTAINED_MS: u64 = 60_000;
    const START_MS: u64 = 10_000;

    /// Notes `suspect` each `gap_ms` from `from_ms` for `for_ms`; gives the flags.
    fn note_for(
        score: &mut Score,
        suspect: Suspect,
        from_ms: u64,
        for_ms: u64,
        gap_ms: u64,
    ) -> Vec<(u64, Flag)> {
        (from_ms..from_ms + for_ms)
            .step_by(usize::try_from(gap_ms).expect("gap"))
            .filter_map(|now_ms| score.note(suspect, now_ms).map(|flag| (now_ms, flag)))
            .collect()
    }

    #[test]
    fn the_score_decays_by_its_rate_and_never_below_zero() {
        let mut score = Score::default();
        assert!(score.note(TOO_FAST, START_MS).is_none());
        assert!(score.note(Suspect::FarRespawn, START_MS).is_none());
        assert!((score.points_at(START_MS) - 2.0 * REFUSAL_POINTS).abs() < f32::EPSILON);
        let five_seconds = START_MS + 5_000;
        let expected = 2.0 * REFUSAL_POINTS - 5.0 * DECAY_PER_SECOND;
        assert!((score.points_at(five_seconds) - expected).abs() < 1e-4);
        let much_later = START_MS + 3_600_000;
        assert!(score.points_at(much_later).abs() < f32::EPSILON);
        assert!(score.idle(much_later));
        assert!(!score.idle(START_MS));
    }

    #[test]
    fn a_lag_burst_counts_once_a_second_and_stays_under_the_flag_level() {
        let mut score = Score::default();
        let flags = note_for(&mut score, TOO_FAST, START_MS, BURST_MS, MOVE_GAP_MS);
        assert!(flags.is_empty(), "a lag burst is no flag");
        let points = score.points_at(START_MS + BURST_MS);
        assert!(points <= 5.0, "one point a second at most, got {points}");
        // A bad connection: a lag spike every half minute, each refused until the move back,
        // stays under the level for an hour.
        let mut bad_line = Score::default();
        let flags: Vec<_> = (0..SPIKES_PER_HOUR)
            .flat_map(|spike| {
                note_for(
                    &mut bad_line,
                    TOO_FAST,
                    START_MS + spike * SPIKE_EVERY_MS,
                    SPIKE_MS,
                    MOVE_GAP_MS,
                )
            })
            .collect();
        assert!(flags.is_empty(), "lag bursts do not add up to a flag");
    }

    #[test]
    fn one_refusal_and_refusals_that_the_network_makes_are_no_flag() {
        let mut score = Score::default();
        assert!(score.note(TOO_FAST, START_MS).is_none());
        for refusal in [
            MoveRefusal::OffGround,
            MoveRefusal::OutOfBounds,
            MoveRefusal::TimeWentBack,
        ] {
            assert!(Suspect::Move(refusal).points() <= 0.0, "{refusal:?}");
        }
    }

    #[test]
    fn sustained_refusals_flag_once_with_their_counts() {
        let mut score = Score::default();
        let flags = note_for(&mut score, TOO_FAST, START_MS, SUSTAINED_MS, MOVE_GAP_MS);
        assert_eq!(flags.len(), 1, "one flag row in the interval");
        let (at_ms, flag) = &flags[0];
        assert!(flag.points >= FLAG_LEVEL);
        let seconds = (at_ms - START_MS) / COUNT_GAP_MS;
        assert!(
            (30..40).contains(&seconds),
            "flagged after about half a minute, got {seconds} s"
        );
        let counted = u64::from(flag.counts[&TOO_FAST.key()]);
        assert_eq!(counted, seconds + 1, "one count a second");
    }

    #[test]
    fn a_flag_row_waits_for_its_interval_then_comes_again() {
        let mut score = Score::default();
        let ten_minutes = 2 * FLAG_ROW_INTERVAL_MS;
        let flags = note_for(&mut score, TOO_FAST, START_MS, ten_minutes, COUNT_GAP_MS);
        assert_eq!(flags.len(), 2, "one row per interval");
        assert!(flags[1].0 - flags[0].0 >= FLAG_ROW_INTERVAL_MS);
        let second: u32 = flags[1].1.counts.values().sum();
        assert_eq!(
            u64::from(second),
            FLAG_ROW_INTERVAL_MS / COUNT_GAP_MS,
            "the second row counts the refusals since the first"
        );
    }

    /// The test sim's player [`PLAYER`], joined at x 0, with its character and account.
    fn joined() -> (SimWorld, Entity, Uuid, Uuid) {
        let mut world = world_with_spawns(Vec::new());
        join(&mut world, PLAYER, 0.0);
        let entity = world.player_by_number(PLAYER).expect("player");
        let (character, account) = world
            .world
            .get::<Player>(entity)
            .map(|player| (player.character, player.account))
            .expect("player");
        (world, entity, character, account)
    }

    fn place(world: &SimWorld, entity: Entity) -> Position {
        world
            .world
            .get::<Body>(entity)
            .expect("body")
            .motion
            .position()
    }

    fn east_of(at: Position, metres: f32) -> Position {
        Position {
            x: at.x + metres,
            ..at
        }
    }

    /// Each row as its kind, command, target and result.
    fn read(rows: &[WorldAuditEntry]) -> Vec<(WorldAuditKind, &str, &str, &str)> {
        rows.iter()
            .map(|row| {
                (
                    row.kind,
                    row.command.as_str(),
                    row.target.as_str(),
                    row.result.as_str(),
                )
            })
            .collect()
    }

    #[test]
    fn a_speed_hack_on_the_sim_writes_one_flag_row_of_its_player() {
        let (mut world, entity, character, account) = joined();
        let mut rows = Vec::new();
        for now_ms in (NOW..NOW + SUSTAINED_MS).step_by(usize::try_from(MOVE_GAP_MS).expect("gap"))
        {
            let next = east_of(place(&world, entity), HACK_STEP_M);
            let _ = world.move_to(&connection(PLAYER), next, now_ms);
            rows.extend(world.take_audit_rows(now_ms));
        }
        assert_eq!(
            read(&rows),
            [(
                WorldAuditKind::Suspect,
                "move",
                MoveRefusal::TooFast.reason(),
                FLAGGED
            )],
            "one flag row"
        );
        let row = &rows[0];
        assert_eq!((row.character, row.account), (character, account));
        assert!(row.detail["counts"]["move:too_fast"].as_u64() > Some(30));
        assert!(row.detail["seen"]["x"].as_f64().is_some());
    }

    #[test]
    fn a_teleport_flags_at_once() {
        let (mut world, entity, _, _) = joined();
        let at = place(&world, entity);
        // Undying (T270): past the grace of the login's placement.
        let after = NOW + PLACEMENT_GRACE_MS;
        assert!(
            world
                .move_to(&connection(PLAYER), east_of(at, 1.0), after + MOVE_GAP_MS)
                .is_ok()
        );
        let far = east_of(at, TELEPORT_M);
        assert!(
            world
                .move_to(&connection(PLAYER), far, after + 2 * MOVE_GAP_MS)
                .is_err()
        );
        let rows = world.take_audit_rows(after + 2 * MOVE_GAP_MS);
        assert_eq!(
            read(&rows),
            [(WorldAuditKind::Suspect, "move", TELEPORT, FLAGGED)]
        );
    }

    #[test]
    fn a_lag_stall_that_ends_in_one_long_move_is_no_teleport() {
        let (mut world, entity, _, _) = joined();
        let limits = world.settings.limits;
        let at = place(&world, entity);
        // The client ran at the run speed through a long stall; the server got nothing.
        let stall_ms = NOW + STALL_MS;
        let ran_m = limits.max_speed_mps * STALL_S;
        assert!(
            ran_m > TELEPORT_BUDGETS * limits.max_budget_m(),
            "longer than a teleport"
        );
        assert!(
            world
                .move_to(&connection(PLAYER), east_of(at, ran_m), stall_ms)
                .is_err(),
            "longer than the budget"
        );
        // Its other late moves come in one burst, a step apart.
        let mut late_ms = stall_ms;
        for step in 1..=LATE_MOVES {
            late_ms += 1;
            let _ = world.move_to(
                &connection(PLAYER),
                east_of(at, ran_m + STEP_M * f32::from(step)),
                late_ms,
            );
        }
        assert!(world.take_audit_rows(late_ms).is_empty(), "no flag row");
    }

    #[test]
    fn the_moves_on_their_way_at_a_server_placement_are_no_teleport() {
        let (mut world, entity, _, _) = joined();
        let at = place(&world, entity);
        let travelled = east_of(at, TELEPORT_M);
        world.place_player(entity, travelled, None, Placement::Stand, NOW);
        // The client's move from before the fast travel comes after it.
        assert!(
            world
                .move_to(&connection(PLAYER), east_of(at, 1.0), NOW + MOVE_GAP_MS)
                .is_err()
        );
        assert!(world.take_audit_rows(NOW + MOVE_GAP_MS).is_empty());
        // After the grace the same jump is a teleport.
        let later = NOW + PLACEMENT_GRACE_MS + MOVE_GAP_MS;
        assert!(world.move_to(&connection(PLAYER), at, later).is_err());
        assert_eq!(
            read(&world.take_audit_rows(later)),
            [(WorldAuditKind::Suspect, "move", TELEPORT, FLAGGED)]
        );
    }

    #[test]
    fn a_teleport_is_far_longer_than_the_budget_and_far_faster_than_the_limit() {
        let limits = MoveLimits::new(RUN_MPS, RUN_MARGIN, BURST_S, 2.0, 64.0).expect("limits");
        let budget = limits.max_budget_m();
        let jump = |cost_m, elapsed_ms| Jump { cost_m, elapsed_ms };
        assert!(is_teleport(&limits, jump(budget * 10.0, 100)));
        assert!(
            !is_teleport(&limits, jump(budget * 3.0, 0)),
            "a burst of late moves"
        );
        let stall_ms = 60_000;
        assert!(
            !is_teleport(&limits, jump(limits.max_speed_mps * 60.0, stall_ms)),
            "a stall run at the limit"
        );
    }

    #[test]
    fn a_teleport_in_the_grace_counts_as_a_move_that_is_too_fast() {
        let mut placed = Score {
            placed_ms: Some(START_MS),
            ..Score::default()
        };
        assert!(placed.note(Suspect::Teleport, START_MS + 1).is_none());
        assert_eq!(placed.counts.get(&TOO_FAST.key()), Some(&1));
        assert!(!placed.idle(START_MS + 1), "the grace is kept");
        let mut score = Score::default();
        let flag = score.note(Suspect::Teleport, START_MS).expect("flag");
        assert_eq!(flag.counts[&Suspect::Teleport.key()], 1);
    }

    /// A test attack: 100 base damage, coefficient 1, a 1.5 crit.
    const ATTACK: PlayerAttack = PlayerAttack {
        base_damage: 100.0,
        coefficient: 1.0,
        scaling: 1.0,
        can_crit: true,
        crit_chance: 0.1,
        crit_multiplier: 1.5,
    };
    /// The attack interval of the test attack.
    const INTERVAL_MS: u64 = 500;

    #[test]
    fn the_ceiling_is_the_hit_formula_at_its_top_inputs() {
        let ceiling = hit_ceiling(&ATTACK);
        // 100 x (1 + 2 + 0.5) x 2 = 700.
        assert_eq!(ceiling, 700);
        let retail_top = player_hit(&ATTACK, true, 0.9, NO_ARMOR).amount;
        assert!(retail_top <= ceiling, "the top retail modifier sum fits");
    }

    #[test]
    fn paced_hits_at_the_ceiling_are_no_damage_rate_flag_and_a_flood_is_one() {
        let ceiling = hit_ceiling(&ATTACK);
        let mut window = DamageWindow::default();
        let paced = (START_MS..START_MS + DPS_WINDOW_MS).step_by(500);
        assert!(
            paced
                .clone()
                .all(|now_ms| !window.add(ceiling, ceiling, INTERVAL_MS, now_ms)),
            "every paced hit at its ceiling"
        );
        let mut flood = DamageWindow::default();
        let flags = (0..1_000)
            .filter(|step| flood.add(ceiling, ceiling, INTERVAL_MS, START_MS + step))
            .count();
        assert!(flags >= 1, "a flood of hits flags");
        assert!(flags < 1_000 / 10, "a flag starts the window again");
    }

    #[test]
    fn a_wallet_far_above_normal_play_in_an_hour_flags_and_normal_play_does_not() {
        let (mut world, entity, _, _) = joined();
        let set_coins = |world: &mut SimWorld, coins: u64, reason: CoinReason| {
            world
                .world
                .get_mut::<Player>(entity)
                .expect("player")
                .set_coins(coins, reason);
        };
        assert!(world.take_audit_rows(NOW).is_empty(), "the first look");
        // Item reason codes: what the player got in the hour shows in its flag rows.
        const LOOTED: u32 = 3;
        let flint = super::super::gear::tests::kits()
            .item(super::super::gear::tests::FLINT)
            .cloned()
            .expect("flint");
        {
            use super::super::gear::tests::{BACKSTORY, CHARACTER};
            let mut gear = Gear::starter(
                &super::super::gear::tests::kits(),
                CHARACTER,
                Some(BACKSTORY),
            )
            .expect("gear");
            assert!(gear.add(&flint, LOOTED, ItemReason::Loot));
            world.world.get_mut::<Player>(entity).expect("player").gear = Some(gear);
        }
        // A quest reward and a sale: normal play.
        set_coins(&mut world, GOLD_PER_HOUR_FLAG / 4, CoinReason::GameEvent);
        assert!(world.take_audit_rows(NOW + WALLET_SAMPLE_MS).is_empty());
        set_coins(&mut world, GOLD_PER_HOUR_FLAG * 2, CoinReason::Trade);
        let rows = world.take_audit_rows(NOW + 2 * WALLET_SAMPLE_MS);
        assert_eq!(
            read(&rows),
            [(WorldAuditKind::Suspect, "wallet", ABOVE_RATE, FLAGGED)]
        );
        // Anti-cheat notes 2026-11-28, reason codes: the row shows what raised the wallet.
        let by_reason = rows
            .iter()
            .find_map(|row| row.detail.pointer("/seen/by_reason").cloned())
            .expect("the rises by reason");
        assert_eq!(
            by_reason,
            serde_json::json!({
                "game_event": GOLD_PER_HOUR_FLAG / 4,
                "trade": GOLD_PER_HOUR_FLAG * 2 - GOLD_PER_HOUR_FLAG / 4,
            })
        );
        assert_eq!(
            rows.iter()
                .find_map(|row| row.detail.pointer("/items_by_reason/loot").cloned()),
            Some(serde_json::json!({ "gained": LOOTED, "lost": 0 })),
            "the items of its hour by reason"
        );
    }

    /// World migration 0054: the sim writes its players' coin and item changes summed by
    /// reason (and item) once a minute.
    #[test]
    fn the_changes_are_summed_by_reason_and_written_once_a_minute() {
        use super::super::gear::tests::{BACKSTORY, CHARACTER, FLINT, kits};
        const LOOT_COINS: u64 = 300;
        const SPENT: u64 = 100;
        const GATHERED: u32 = 4;
        let (mut world, entity, _, _) = joined();
        let character = world.world.get::<Player>(entity).expect("player").character;
        assert!(world.take_economy_changes(NOW).is_empty(), "nothing yet");
        let flint = kits().item(FLINT).cloned().expect("flint");
        let mut gear = Gear::starter(&kits(), CHARACTER, Some(BACKSTORY)).expect("gear");
        assert!(gear.add(&flint, GATHERED, ItemReason::Gather));
        {
            let mut player = world.world.get_mut::<Player>(entity).expect("player");
            player.gear = Some(gear);
            player.set_coins(LOOT_COINS, CoinReason::Loot);
            player.set_coins(LOOT_COINS - SPENT, CoinReason::Repair);
        }
        assert!(
            world.take_economy_changes(NOW + 1).is_empty(),
            "not before the minute"
        );
        let mut written: Vec<(&str, String, Option<String>, u64, u64)> = world
            .take_economy_changes(NOW + ECONOMY_WRITE_MS)
            .into_iter()
            .inspect(|change| assert_eq!(change.character, character))
            .map(|change| {
                (
                    change.kind.column(),
                    change.reason,
                    change.item_id,
                    change.gained,
                    change.lost,
                )
            })
            .collect();
        written.sort();
        assert_eq!(
            written,
            [
                ("coins", "loot".to_owned(), None, LOOT_COINS, 0),
                ("coins", "repair".to_owned(), None, 0, SPENT),
                (
                    "items",
                    "gather".to_owned(),
                    Some(FLINT.to_owned()),
                    u64::from(GATHERED),
                    0
                ),
            ]
        );
    }

    /// Undying (T083): each change is one reason log line with its balance, and the changes of
    /// a player's last second are kept when it leaves.
    #[test]
    fn each_change_is_a_reason_log_line_and_a_leave_keeps_the_last_ones() {
        const LOOT_COINS: u64 = 300;
        const SPENT: u64 = 100;
        let (mut world, entity, character, account) = joined();
        let before = world.world.get::<Player>(entity).expect("player").coins;
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .set_coins(LOOT_COINS, CoinReason::Loot);
        world.take_audit_rows(NOW);
        world
            .world
            .get_mut::<Player>(entity)
            .expect("player")
            .set_coins(LOOT_COINS - SPENT, CoinReason::Repair);
        // It leaves before the next look at the wallets.
        world.leave(&connection(PLAYER)).expect("left");
        let lines: Vec<(&str, i64, Option<u64>)> = world
            .take_ledger_lines()
            .into_iter()
            .inspect(|line| assert_eq!((line.character, line.account), (character, account)))
            .map(|line| (line.reason, line.delta, line.coins_after))
            .collect();
        let looted = i64::try_from(LOOT_COINS).expect("coins")
            - i64::try_from(before).expect("coins");
        assert_eq!(
            lines,
            [
                ("loot", looted, Some(LOOT_COINS)),
                ("repair", -100, Some(LOOT_COINS - SPENT)),
            ]
        );
        assert!(world.take_ledger_lines().is_empty(), "taken once");
    }

    #[test]
    fn a_wallet_hour_starts_again_and_a_fall_is_no_rise() {
        let mut watch = WalletWatch::new(1_000, START_MS);
        assert_eq!(watch.look(0, &[], START_MS + 1), None, "spent");
        assert_eq!(
            watch.look(GOLD_PER_HOUR_FLAG, &[], START_MS + 2),
            None,
            "the rise from 0"
        );
        assert_eq!(
            watch.look(GOLD_PER_HOUR_FLAG, &[], START_MS + HOUR_MS + 2),
            None,
            "a new hour"
        );
        assert_eq!(
            watch
                .look(2 * GOLD_PER_HOUR_FLAG + 1, &[], START_MS + HOUR_MS + 3)
                .map(|(gained, _)| gained),
            Some(GOLD_PER_HOUR_FLAG + 1)
        );
    }

    #[test]
    fn a_gm_call_without_the_rank_flags_at_once() {
        let mut score = Score::default();
        let flag = score.note(Suspect::GmCall, START_MS).expect("flag");
        assert_eq!(flag.counts[&(Suspect::GmCall.key())], 1);
        assert!(
            score
                .note(Suspect::GmCall, START_MS + COUNT_GAP_MS)
                .is_none(),
            "rate-limited"
        );
    }

    /// Undying (T270): the bots' `!help` (and a player's) of 2026-12-02 flagged at once.
    #[test]
    fn a_players_gm_chat_lines_are_no_flag() {
        let mut score = Score::default();
        // A line every five seconds for ten minutes: an eager player.
        let flags = note_for(&mut score, Suspect::GmChat, START_MS, 600_000, 5_000);
        assert!(flags.is_empty(), "chat lines that look like commands");
    }

    /// Undying (T270): one lag spike refuses moves, attacks and reaches in the same seconds.
    #[test]
    fn a_bad_connection_in_a_long_fight_stays_under_the_flag_level() {
        let mut score = Score::default();
        let mut flags = Vec::new();
        for spike in 0..SPIKES_PER_HOUR {
            let from = START_MS + spike * SPIKE_EVERY_MS;
            for suspect in [TOO_FAST, Suspect::AttackTooFast, Suspect::AttackOutOfReach] {
                flags.extend(note_for(&mut score, suspect, from, SPIKE_MS, MOVE_GAP_MS));
            }
        }
        assert!(flags.is_empty(), "an hour of lag spikes in a fight");
        assert!(score.points_at(START_MS + 3_600_000) < FLAG_LEVEL / 2.0);
        // Each kind is still counted for the report.
        assert!(score.counts.contains_key(&Suspect::AttackOutOfReach.key()));
    }

    /// Undying (T270): a server that ran late hands its queued moves and attacks in one burst.
    #[test]
    fn refusals_while_the_server_ran_late_add_nothing() {
        let mut anti = AntiCheat::default();
        assert!(!anti.server_ran_late(START_MS), "no tick yet");
        anti.tick(START_MS);
        anti.tick(START_MS + 33);
        assert!(!anti.server_ran_late(START_MS + 40), "on time");
        anti.tick(START_MS + 33 + 800);
        assert!(anti.server_ran_late(START_MS + 900), "a late tick");
        // Ticks on time again until the grace is over.
        let mut at = START_MS + 33 + 800;
        while at < START_MS + 33 + 800 + STALL_GRACE_MS {
            at += 33;
            anti.tick(at);
        }
        assert!(!anti.server_ran_late(START_MS + 33 + 800 + STALL_GRACE_MS + 10));
        // A message long after the last tick: the loop is behind right now.
        let behind = at + SERVER_STALL_MS + 1;
        assert!(anti.server_ran_late(behind));
    }

    /// Undying (T270): a speed hack still flags while the server runs on time.
    #[test]
    fn a_speed_hack_flags_on_a_ticking_sim() {
        let (mut world, entity, _, _) = joined();
        let mut rows = Vec::new();
        for now_ms in (NOW..NOW + SUSTAINED_MS).step_by(usize::try_from(MOVE_GAP_MS).expect("gap"))
        {
            world.anti_cheat.tick(now_ms);
            let next = east_of(place(&world, entity), HACK_STEP_M);
            let _ = world.move_to(&connection(PLAYER), next, now_ms);
            rows.extend(world.take_audit_rows(now_ms));
        }
        assert_eq!(rows.len(), 1, "one flag row");
        // The same hack while every tick ran late adds nothing.
        const LATE_STEP_M: f32 = 20.0;
        let (mut world, entity, _, _) = joined();
        for now_ms in (NOW..NOW + SUSTAINED_MS).step_by(500) {
            world.anti_cheat.tick(now_ms);
            let next = east_of(place(&world, entity), LATE_STEP_M);
            let _ = world.move_to(&connection(PLAYER), next, now_ms);
            assert!(world.take_audit_rows(now_ms).is_empty());
        }
    }

    /// Undying (T270): honest movement at the configured limits (3.25 m/s run, margin 3, an
    /// 8 s burst: 13 m/s) is never refused: a sprint, a dodge chain, a fall off a cliff and a
    /// mounted run.
    #[test]
    fn honest_movement_traces_are_never_refused() {
        let limits = MoveLimits::new(RUN_MPS, RUN_MARGIN, BURST_S, 2.0, 64.0).expect("limits");
        // No height data: the traces test the distance budget only.
        let ground = nw_sim_core::NoGround;
        let bounds = nw_sim_core::CellBounds {
            min_x: -10_000.0,
            min_y: -10_000.0,
            max_x: 10_000.0,
            max_y: 10_000.0,
        };
        // (m/s along x, metres dropped each second, seconds, the client's move gap in ms)
        let traces: [(&str, f32, f32, u64, u64); 5] = [
            ("sprint (retail about 6.5 m/s)", 6.5, 0.0, 120, 33),
            ("dodge chain (about 10 m/s)", 10.0, 0.0, 10, 33),
            ("fall off a cliff while running", 6.5, 40.0, 3, 33),
            ("mount at 11 m/s", 11.0, 0.0, 120, 100),
            ("sprint with a 2 s client hitch each 10 s", 6.5, 0.0, 120, 33),
        ];
        for (name, speed, drop, seconds, gap) in traces {
            let origin = Position {
                x: 0.0,
                y: 0.0,
                z: 0.0,
            };
            let mut motion = nw_sim_core::Motion::new(origin, START_MS, &limits);
            let mut refused = 0;
            let mut sent = 0;
            let end = START_MS + seconds * 1_000;
            let mut now = START_MS + gap;
            while now <= end {
                let t = (now - START_MS) as f32 / 1_000.0;
                let hitch = name.contains("hitch") && (now - START_MS) % 10_000 < 2_000;
                if !hitch {
                    let next = Position {
                        x: speed * t,
                        y: 0.0,
                        z: -drop * t,
                    };
                    sent += 1;
                    if motion.try_move(&limits, &ground, &bounds, next, now).is_err() {
                        refused += 1;
                    }
                }
                now += gap;
            }
            assert!(sent > 0);
            assert_eq!(refused, 0, "{name}");
        }
    }

    /// Undying (T270): the moves from the level before a login's place are no teleport.
    #[test]
    fn moves_on_their_way_at_a_login_are_no_teleport() {
        let (mut world, entity, _, _) = joined();
        let at = place(&world, entity);
        assert!(
            world
                .move_to(&connection(PLAYER), east_of(at, TELEPORT_M), NOW + MOVE_GAP_MS)
                .is_err()
        );
        assert!(world.take_audit_rows(NOW + MOVE_GAP_MS).is_empty());
    }

    /// Undying (T270): a flag is an audit row only: the player stays, moves and is not frozen.
    #[test]
    fn a_flag_neither_kicks_nor_freezes() {
        let (mut world, entity, _, _) = joined();
        let at = place(&world, entity);
        let later = NOW + PLACEMENT_GRACE_MS + MOVE_GAP_MS;
        let _ = world.move_to(&connection(PLAYER), east_of(at, TELEPORT_M), later);
        assert_eq!(world.take_audit_rows(later).len(), 1, "flagged");
        assert_eq!(world.player_by_number(PLAYER), Some(entity), "still here");
        assert!(!world.world.get::<Player>(entity).expect("player").frozen);
        let step = later + 1_000;
        assert!(
            world
                .move_to(&connection(PLAYER), east_of(at, 1.0), step)
                .is_ok(),
            "moves on"
        );
    }
}
