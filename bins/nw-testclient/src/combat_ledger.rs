// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T390): the combat registration ledger of the `hunt` bots. With
//! `UNDYING_COMBAT_LEDGER=<file>` every bot writes one line per event to that file, stamped
//! with the wall clock (µs since 1970, the clock of the sim logs on the same machine):
//!
//! - `me <own number>`: the bot's own entity number, as the other bots of this process number it;
//! - `press <counter>` / `release <counter>`: an attack key record it sent;
//! - `own <started> <state> <sequence>`: a slayer start of its own state (child 14, with 13 and
//!   15; `-` when absent);
//! - `seen <entity> <started> <state> <sequence>`: a slayer start of another player it sees;
//! - `dealt`: a 2071 for its hit; `taken <attacker> <damage>`: a 3601 for a hit it took;
//! - `card <entity> <asset>`: a card it saw (the slice asset in hex; a mob shot's projectile
//!   entity among them, which the sim logs as "mob shot entity spawned").
//!
//! `combat_bots.py` (reports/combat) joins it with the sim log. `UNDYING_COMBAT_MOVING=1`
//! makes a bot step sideways at each swing; `UNDYING_COMBAT_KIT` holds GM chat lines,
//! split at `;`, each bot says once before it hunts (`!gearup`). `UNDYING_COMBAT_PASSIVE=1`
//! makes a bot walk up to its mob and stand there without a swing (the mob side of the test);
//! then it also writes `rec <counter>` once per [`REC_EVERY`] records (the sim log names the
//! player of each record, so the run's script finds which player each bot is) and
//! `mob <entity> <start> <fragment> <action> <x> <y>` for each new FullBody entry of a mob it
//! sees (the state number it starts in, the fragment and action indexes plus 1, where the mob is).
//! `UNDYING_COMBAT_SPAM=held` or `=bare` makes a bot click as a player spams the attack key:
//! press, one record, release, every attack interval (100 ms with the run script's spam
//! mode), with the held bit in the middle record or without it (the owner's client sent none
//! in 66 of 166 presses, live 2026-12-03); a spamming bot stays on its mob.

use std::fs::File;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use nw_messages::AlcState;
use nw_messages::client_input::FrameKey;
use nw_messages::wire::Reader;

/// The ledger file.
pub const LEDGER_ENV: &str = "UNDYING_COMBAT_LEDGER";
/// `1`: swing while moving.
pub const MOVING_ENV: &str = "UNDYING_COMBAT_MOVING";
/// GM chat lines each bot says once before it hunts, split at `;`.
pub const KIT_ENV: &str = "UNDYING_COMBAT_KIT";
/// `1`: stand by the mob, no swing.
pub const PASSIVE_ENV: &str = "UNDYING_COMBAT_PASSIVE";
/// Undying (T390): `1`: a duel in turns: one bot stands and swings while the other runs
/// across its front, then they swap ([`duel_run`]).
pub const DUEL_RUN_ENV: &str = "UNDYING_DUEL_RUN";
/// Undying (T390): `held` or `bare`: click as a spamming player ([`spam_frames`]).
pub const SPAM_ENV: &str = "UNDYING_COMBAT_SPAM";
/// Undying (T390): a spam click with the held bit between its press and its release.
const HELD_CLICK: [&[FrameKey]; 3] = [
    &[FrameKey::AttackPress],
    &[FrameKey::AttackHeld],
    &[FrameKey::AttackRelease],
];
/// Undying (T390): a spam click without the held bit (the owner's `P.R`).
const BARE_CLICK: [&[FrameKey]; 3] = [&[FrameKey::AttackPress], &[], &[FrameKey::AttackRelease]];
/// A passive bot notes one record counter in this many.
pub const REC_EVERY: u16 = 30;
/// The mob state's `scopeInfoBlob` child: its byte count, then its entries (FullBody first).
const SCOPE_INFO_CHILD: usize = 33;

/// The slayer state child (13), its start's record number (14) and its sequence (15).
const STATE_CHILD: usize = 13;
const STARTED_CHILD: usize = 14;
const SEQUENCE_CHILD: usize = 15;
/// Undying (T390): the same three children of the second slot.
const SECOND_CHILDREN: [usize; 3] = [16, 17, 18];

static LEDGER: OnceLock<Option<Mutex<File>>> = OnceLock::new();

fn ledger() -> Option<&'static Mutex<File>> {
    LEDGER
        .get_or_init(|| {
            std::env::var_os(LEDGER_ENV)
                .and_then(|path| File::create(path).ok())
                .map(Mutex::new)
        })
        .as_ref()
}

/// Whether the ledger is on.
pub fn enabled() -> bool {
    ledger().is_some()
}

/// Whether bots swing while moving.
pub fn moving() -> bool {
    std::env::var(MOVING_ENV).is_ok_and(|value| value == "1")
}

/// Undying (T390): whether duel bots fight in turns ([`DUEL_RUN_ENV`]).
pub fn duel_run() -> bool {
    std::env::var(DUEL_RUN_ENV).is_ok_and(|value| value == "1")
}

/// Whether bots stand by their mobs without a swing.
pub fn passive() -> bool {
    std::env::var(PASSIVE_ENV).is_ok_and(|value| value == "1")
}

/// Undying (T390): the frames of one spam click, `None` when bots do not spam.
pub fn spam_frames() -> Option<&'static [&'static [FrameKey]]> {
    match std::env::var(SPAM_ENV).ok()?.as_str() {
        "held" => Some(&HELD_CLICK),
        "bare" => Some(&BARE_CLICK),
        _ => None,
    }
}

/// The first scope entry (FullBody) of a mob state `alc`: the state number it started in, its
/// fragment and its action (indexes plus 1); `None` when the state sends no entries.
pub fn mob_entry(alc: &AlcState) -> Option<(u16, u64, u64)> {
    let children = alc.slot0_children().ok()?;
    let (_, blob) = children
        .iter()
        .find(|(child, _)| *child == SCOPE_INFO_CHILD)?;
    let mut reader = Reader::new(blob);
    let length = reader.prefixed().ok()?;
    if length == 0 {
        return None;
    }
    let start = reader.u16().ok()?;
    let fragment = reader.prefixed().ok()?;
    let action = reader.prefixed().ok()?;
    Some((start, fragment, action))
}

/// The GM chat lines each bot says before it hunts.
pub fn kit_lines() -> Vec<String> {
    std::env::var(KIT_ENV)
        .map(|lines| {
            lines
                .split(';')
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The wall clock, µs since 1970.
pub fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_micros()).unwrap_or(u64::MAX))
}

/// Undying (T390): the ledger lines of what `view` saw since the last call: the cards, the mob
/// entries (a passive bot's), the own and seen slayer starts, the 3601s taken and the 2071s dealt
/// (`dealt_noted`: the 2071 count already written). It takes every list of the view, so none
/// grows in a bot whose ledger is off.
pub fn view_lines(view: &mut crate::view::CombatView, dealt_noted: &mut u64) -> Vec<String> {
    let seen = view.take_slayer_seen();
    let taken = view.take_taken_seen();
    let mob_entries = view.take_mob_entries_seen();
    let cards = view.take_cards_seen();
    let dealt = view.hits_dealt();
    let before = std::mem::replace(dealt_noted, dealt);
    let mut lines = Vec::new();
    for (entity, asset) in cards {
        let asset: String = asset.iter().map(|byte| format!("{byte:02x}")).collect();
        lines.push(format!("card\t{}\t{asset}", or_dash(entity)));
    }
    if passive() {
        for (mob, (start, fragment, action), at) in mob_entries {
            let (x, y) = at.map_or((f32::NAN, f32::NAN), |at| (at.x, at.y));
            lines.push(format!(
                "mob\t{mob}\t{start}\t{fragment}\t{action}\t{x:.2}\t{y:.2}"
            ));
        }
    }
    for (player, start) in seen {
        let (state, sequence) = (or_dash(start.state), or_dash(start.sequence));
        lines.push(match player {
            // Undying (T390): a second-slot start (a cast) is `own2` / `seen2`.
            None if start.second => format!("own2\t{}\t{state}\t{sequence}", start.started),
            None => format!("own\t{}\t{state}\t{sequence}", start.started),
            Some(player) if start.second => {
                format!("seen2\t{player}\t{}\t{state}\t{sequence}", start.started)
            }
            Some(player) => format!("seen\t{player}\t{}\t{state}\t{sequence}", start.started),
        });
    }
    for (attacker, damage) in taken {
        lines.push(format!("taken\t{}\t{damage}", or_dash(attacker)));
    }
    for _ in before..dealt {
        lines.push("dealt".to_owned());
    }
    lines
}

/// Undying (T390): writes [`view_lines`] of bot `bot`, when the ledger is on.
pub fn note_view(bot: usize, view: &mut crate::view::CombatView, dealt_noted: &mut u64) {
    let lines = view_lines(view, dealt_noted);
    if enabled() {
        for line in lines {
            note(bot, format_args!("{line}"));
        }
    }
}

/// Undying (T390): the ledger lines of the newest record `counter` of an input frame: `rec`
/// (a passive bot's, once per [`REC_EVERY`]), `press` and `release` of the attack key.
pub fn record_lines(counter: u16, pressed: bool, released: bool) -> Vec<String> {
    let mut lines = Vec::new();
    if passive() && counter.is_multiple_of(REC_EVERY) {
        lines.push(format!("rec\t{counter}"));
    }
    if pressed {
        lines.push(format!("press\t{counter}"));
    }
    if released {
        lines.push(format!("release\t{counter}"));
    }
    lines
}

/// Undying (T390): writes [`record_lines`] of bot `bot` for the input frame `input`.
pub fn note_input(bot: usize, input: &nw_messages::client_input::ClientInputMsg) {
    if !enabled() {
        return;
    }
    if let Some(newest) = input.records.first() {
        let lines = record_lines(
            newest.u16_after_mask,
            newest.attack_pressed(),
            newest.attack_released(),
        );
        for line in lines {
            note(bot, format_args!("{line}"));
        }
    }
}

/// Writes one line of bot `bot`, when the ledger is on.
pub fn note(bot: usize, line: std::fmt::Arguments<'_>) {
    if let Some(file) = ledger()
        && let Ok(mut file) = file.lock()
    {
        // A lost line is a gap in a test ledger, not a reason to stop the bot.
        let _ = writeln!(file, "{}\t{bot}\t{line}", wall_us());
    }
}

/// One slayer start an ALC body carries: its state (child 13), the record number it started in
/// (child 14) and its sequence (child 15); or the same of the second slot (children 16 to 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlayerStart {
    /// Child 13: the state.
    pub state: Option<u64>,
    /// Child 14: the record number plus 128 it started in.
    pub started: u16,
    /// Child 15: the sequence.
    pub sequence: Option<u64>,
    /// Undying (T390): from the second slot (children 16 to 18: a staff's or gauntlet's cast).
    pub second: bool,
}

/// Undying (T390): the slayer starts of `alc`, the first slot's, then the second's.
pub fn slayer_starts(alc: &AlcState) -> Vec<SlayerStart> {
    [
        ([STATE_CHILD, STARTED_CHILD, SEQUENCE_CHILD], false),
        (SECOND_CHILDREN, true),
    ]
    .into_iter()
    .filter_map(|(children, second)| slot_start(alc, children, second))
    .collect()
}

/// The slayer start of `alc` in the slot of the children `[state, started, sequence]` (`second`:
/// the second slot's): `None` when it sends no started child.
fn slot_start(
    alc: &AlcState,
    [state_child, started_child, sequence_child]: [usize; 3],
    second: bool,
) -> Option<SlayerStart> {
    let children = alc.slot0_children().ok()?;
    let child = |index: usize| {
        children
            .iter()
            .find(|(child, _)| *child == index)
            .map(|(_, bytes)| bytes.as_slice())
    };
    let started = Reader::new(child(started_child)?).u16().ok()?;
    let prefixed = |index: usize| child(index).and_then(|bytes| Reader::new(bytes).prefixed().ok());
    Some(SlayerStart {
        state: prefixed(state_child),
        started,
        sequence: prefixed(sequence_child),
        second,
    })
}

/// `value` or `-`.
pub fn or_dash(value: Option<u64>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

#[cfg(test)]
mod tests {
    use nw_messages::alc::{AlcStamp, SlotChange, UpperSlots};

    use super::*;

    /// Undying (T390): a staff's or gauntlet's cast starts in the second slot (children 16 to
    /// 18): the ledger takes it as a start of its own. Before, it read child 13 to 15 alone, and
    /// run 1203-115003 (life staff) showed no attack start for 211 of 211 taps although the sim
    /// sent the cast (`16=33 18=934`) at each press.
    #[test]
    fn a_second_slot_cast_is_a_slayer_start() {
        const STARTED: u16 = 200;
        const CAST_STATE: u64 = 33;
        const HEAL_PRESS: u64 = 934;
        let stamp = AlcStamp {
            id: STARTED,
            anchor_us: 0,
            offset_ms: 0,
        };
        let alc = AlcState::own_step(stamp, None, None, false, None, None, None)
            .expect("a state")
            .with_upper_slots(UpperSlots {
                second: SlotChange {
                    state: Some(CAST_STATE),
                    started: Some(STARTED),
                    sequence: Some(HEAL_PRESS),
                },
                ..UpperSlots::default()
            })
            .expect("slots");
        assert_eq!(
            slayer_starts(&alc),
            vec![SlayerStart {
                state: Some(CAST_STATE),
                started: STARTED,
                sequence: Some(HEAL_PRESS),
                second: true,
            }]
        );
    }
}
