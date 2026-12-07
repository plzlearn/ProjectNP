// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (move1): the movement of one recorded retail player as another player sees it, retail
//! against ours. The input messages of the recorded player go through the sim at their ledger
//! times (move, then attack keys, as `server.rs` reads a client input), with the ticks and half
//! ticks of the loop; a second player standing near it (moved along when it falls behind) gets
//! the states the relay sends. Each of its states is matched by its record counter with the own
//! state retail sent for the same record (retail numbers every own state with the record's
//! counter, ours with the counter plus [`OWN_STATE_LEAD`]; retail sent the same state to the
//! others, the slot 1 footing left out: movement study 2026-12-04, `movement.md`).
//!
//! Run (on the real open world, `NW_CONTENT_DIR` set):
//! 1. `content-tool move-trace --places LEDGER > retail.tsv`
//! 2. `NW_MOVE_LEDGER=LEDGER NW_MOVE_RETAIL=retail.tsv cargo test -p sim --release --lib
//!    --features local-data move_replay -- --ignored --nocapture`
//!
//! Several at once: `NW_MOVE_RUNS=runs.tsv`, one line per replay: ledger, retail trace, and
//! optionally from ms, to ms, output file and `air-lunges` (tab-separated, absolute paths).
//! `air-lunges` (or `NW_MOVE_AIR_LUNGES` set) replays with T106's old air attack motion.
//!
//! Optional: `NW_MOVE_CONTEXT` (the connection; default: the one with most input messages),
//! `NW_MOVE_FROM_MS`/`NW_MOVE_TO_MS` (ledger ms window), `NW_MOVE_OUT` (per-record tsv: counter,
//! retail ms, our ms, retail x y z, our x y z, horizontal error, retail and our child 13 and
//! floor bit), `NW_MOVE_LATE_EVERY`/`NW_MOVE_LATE_MS` (every n-th message that much late).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use nw_capture::{CLIENT_TO_SERVER, Decoder, ledger_records};
use nw_messages::{
    BodyCodec, ClientInputMsg, InputPosition, InputRecord, MemberState,
    RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX, Reader, SlotRead,
};
use nw_sim_core::{Ground, Position};

use super::loop_measure::RealLevel;
use super::members::OWN_STATE_LEAD;
use super::tests::{admit_at, connection};
use super::{Body, Outgoing, Placement, Player, REPLICATION_CHANNEL, ServerMessage, SimWorld, Vitals};

/// Sim clock of the first ledger ms.
const START_MS: u64 = 1_000_000;
/// Server time (ms since 2000-01-01) at sim ms 0.
const SERVER_BASE_MS: u64 = 850_000_000_000;
/// The half tick after each tick (`server.rs`, `world/remote_now.rs`).
const HALF_MS: u64 = crate::config::TICK_MS / 2;
/// A step of retail's own place longer than this between two states is a server move, m.
const SERVER_MOVE_M: f32 = 8.0;
/// The observer is moved back beside the player past this distance, m.
const FOLLOW_M: f32 = 30.0;
/// The observer stands this far east of the player, m.
const BESIDE_M: f32 = 3.0;
/// A state step this long is a jump the eye sees, m ...
const JUMP_STEP_M: f32 = 0.5;
/// ... when it is faster than this over its stamp gap, m/s (a dodge rolls at about 9 m/s).
const JUMP_SPEED_MPS: f32 = 12.0;
/// Child 41's floor bit (`RemoteMoveFlags`).
const FLOOR_BIT: u8 = 0x10;
/// Child 13's dodge state.
const DODGE: u64 = 7;
/// After its last dodge state, the states a dodge's end is looked at in.
const DODGE_TAIL: u16 = 4;

/// One state of the player as an observer (ours) or its own client (retail) got it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Seen {
    /// The record counter of its number.
    counter: u16,
    /// When it arrived, ledger ms.
    at_ms: u64,
    /// Its stamp, ms (`None`: not known yet).
    stamp_ms: Option<u64>,
    place: Option<Position>,
    /// Child 13 as last sent.
    state: Option<u64>,
    /// It carried child 14 (an action's start).
    starts: bool,
    /// Child 41's floor bit as last sent.
    floor: Option<bool>,
}

/// The stamp and place of one entity's ALC states.
#[derive(Default)]
struct Track {
    id: [Option<u8>; 2],
    time: [Option<u8>; 2],
    anchor_us: Option<u64>,
    pos10: Option<InputPosition>,
    state: Option<u64>,
    floor: Option<bool>,
}

impl Track {
    /// Reads `alc`: its number, stamp, place, state and floor bit.
    fn read(&mut self, alc: &nw_messages::AlcState) -> Option<(u16, Option<u64>, Option<Position>, bool)> {
        self.pos10 = alc.pos10.or(self.pos10);
        let children = alc.slot0_children().ok()?;
        let mut starts = false;
        for (child, bytes) in &children {
            let first = bytes.first().copied();
            match *child {
                0 => self.id[1] = first,
                1 => self.time[1] = first,
                25 => self.id[0] = first,
                26 => self.time[0] = first,
                40 => self.anchor_us = <[u8; 8]>::try_from(bytes.as_slice()).ok().map(u64::from_be_bytes),
                13 => self.state = Reader::new(bytes).prefixed().ok(),
                14 => starts = true,
                41 => self.floor = first.map(|flags| flags & FLOOR_BIT != 0),
                _ => {}
            }
        }
        let id = u16::from_be_bytes([self.id[0]?, self.id[1]?]);
        let stamp = match (self.anchor_us, self.time) {
            (Some(anchor), [Some(high), Some(low)]) => {
                Some(anchor / 1_000 + u64::from(u16::from_be_bytes([high, low])))
            }
            _ => None,
        };
        let place = alc.place(self.pos10).map(|at| Position { x: at.x, y: at.y, z: at.z() });
        Some((id, stamp, place, starts))
    }
}

/// The input messages of `context` in `ledger`, (ledger ms, records newest first), and the
/// context: the one with most messages when `context` is `None`.
fn input_messages(ledger: &[u8], context: Option<u64>) -> (u64, Vec<(u64, Vec<InputRecord>)>) {
    let mut decoder = Decoder::new();
    let mut first_ms = None;
    let mut by_context: HashMap<u64, Vec<(u64, Vec<InputRecord>)>> = HashMap::new();
    for record in ledger_records(ledger) {
        let Ok(record) = record else {
            break;
        };
        let time_ms = record.time_ms - *first_ms.get_or_insert(record.time_ms);
        let output = decoder.record(&record);
        if record.direction != CLIENT_TO_SERVER {
            continue;
        }
        for delivered in &output.envelopes {
            if delivered.envelope.type_index() != Some(RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX) {
                continue;
            }
            if let Ok(message) = ClientInputMsg::decode(&delivered.envelope.body) {
                by_context
                    .entry(record.context)
                    .or_default()
                    .push((time_ms, message.records));
            }
        }
    }
    let context = context.unwrap_or_else(|| {
        by_context
            .iter()
            .max_by_key(|(_, messages)| messages.len())
            .map_or(0, |(context, _)| *context)
    });
    (context, by_context.remove(&context).unwrap_or_default())
}

/// Retail's own states of `context` from a `move-trace --places` file, first of each number.
fn retail_states(trace: &str, context: u64) -> BTreeMap<u64, Seen> {
    let mut states = BTreeMap::new();
    let mut last: Option<Seen> = None;
    let (mut state, mut floor) = (None, None);
    let context = context.to_string();
    for line in trace.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["O", ctx, _, time, _, id, stamp, _, _, _, _, _, _, c13, c14, rest @ ..]
                if *ctx == context =>
            {
                state = c13.parse::<u64>().ok().or(state);
                if let Some(c41) = rest.get(5).and_then(|v| u8::from_str_radix(v, 16).ok()) {
                    floor = Some(c41 & FLOOR_BIT != 0);
                }
                last = id.parse::<u16>().ok().map(|counter| Seen {
                    counter,
                    at_ms: time.parse().unwrap_or(0),
                    stamp_ms: stamp.parse().ok(),
                    place: None,
                    state,
                    starts: *c14 != "-",
                    floor,
                });
            }
            ["P", ctx, _, id, x, y, z] if *ctx == context => {
                let Some(mut seen) = last.take() else { continue };
                if id.parse::<u16>().ok() != Some(seen.counter) {
                    continue;
                }
                seen.place = match (x.parse(), y.parse(), z.parse()) {
                    (Ok(x), Ok(y), Ok(z)) => Some(Position { x, y, z }),
                    _ => None,
                };
                states.entry(unwrapped(&states, seen.counter)).or_insert(seen);
            }
            _ => {}
        }
    }
    states
}

/// `counter` unwrapped past the 16-bit wrap, next to the largest number of `states` (the first
/// number goes at 0x1_0000, so a little older ones fit below it).
fn unwrapped(states: &BTreeMap<u64, Seen>, counter: u16) -> u64 {
    let Some(&last) = states.keys().next_back() else {
        return 0x1_0000 + u64::from(counter);
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, reason = "16-bit wrap")]
    let ahead = i64::from(counter.wrapping_sub(last as u16) as i16);
    last.saturating_add_signed(ahead)
}

/// The 10th, 50th and 90th percentiles and the largest of `values`.
fn spread(values: &mut [f32]) -> String {
    if values.is_empty() {
        return "n=0".into();
    }
    values.sort_by(f32::total_cmp);
    let at = |share: f32| {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "an index"
        )]
        let index = ((values.len() - 1) as f32 * share).round() as usize;
        values[index]
    };
    format!(
        "n={} p10/50/90/99 {:.3}/{:.3}/{:.3}/{:.3} max {:.3}",
        values.len(),
        at(0.1),
        at(0.5),
        at(0.9),
        at(0.99),
        values[values.len() - 1]
    )
}

/// Cadence, steps and jumps of the new states of `states`, for a summary line.
fn steps_line(states: &BTreeMap<u64, Seen>) -> String {
    let (mut gaps, mut steps, mut number_steps) = (Vec::new(), Vec::new(), BTreeMap::new());
    let (mut long, mut jumps) = (0, 0);
    for (&a, &b) in states.keys().zip(states.keys().skip(1)) {
        let (x, y) = (&states[&a], &states[&b]);
        *number_steps.entry((b - a).min(4)).or_insert(0_u32) += 1;
        #[allow(clippy::cast_precision_loss, reason = "ms gaps")]
        gaps.push(y.at_ms.saturating_sub(x.at_ms) as f32);
        let (Some(p), Some(q)) = (x.place, y.place) else { continue };
        let step = p.horizontal_distance(q);
        steps.push(step);
        if step > JUMP_STEP_M {
            long += 1;
            #[allow(clippy::cast_precision_loss, reason = "ms gaps")]
            let gap_s = y.stamp_ms.zip(x.stamp_ms).map(|(b, a)| b.saturating_sub(a) as f32 / 1_000.0);
            if gap_s.is_none_or(|gap| gap <= 0.0 || step / gap > JUMP_SPEED_MPS) {
                jumps += 1;
            }
        }
    }
    format!(
        "arrival gap ms {}\n    number steps (4 = 4+) {number_steps:?}\n    step m {}\n    steps > {JUMP_STEP_M} m: {long}, of them faster than {JUMP_SPEED_MPS} m/s over their stamps: {jumps}",
        spread(&mut gaps),
        spread(&mut steps)
    )
}

/// The dodges of `states` (runs of child 13 = 7): (first number, length m from the place before
/// to the last place in its tail, ms from start to its first state after, step back m: farthest
/// along minus the last place along).
fn dodges(states: &BTreeMap<u64, Seen>) -> Vec<(u64, f32, u64, f32)> {
    let keys: Vec<u64> = states.keys().copied().collect();
    let mut out = Vec::new();
    let mut index = 1;
    while index < keys.len() {
        let is_dodge = |i: usize| states[&keys[i]].state == Some(DODGE);
        if !is_dodge(index) || is_dodge(index - 1) {
            index += 1;
            continue;
        }
        let start = index;
        while index < keys.len() && is_dodge(index) {
            index += 1;
        }
        let tail_end = (index + usize::from(DODGE_TAIL)).min(keys.len());
        let Some(from) = states[&keys[start - 1]].place else { continue };
        let places: Vec<Position> = keys[start..tail_end].iter().filter_map(|k| states[k].place).collect();
        let Some(&last) = places.last() else { continue };
        let length = from.horizontal_distance(last);
        let (dx, dy) = (last.x - from.x, last.y - from.y);
        let along = |p: &Position| {
            if length > f32::EPSILON { ((p.x - from.x) * dx + (p.y - from.y) * dy) / length } else { 0.0 }
        };
        let farthest = places.iter().map(along).fold(0.0_f32, f32::max);
        let after_ms = keys
            .get(index)
            .map_or(0, |k| states[k].at_ms.saturating_sub(states[&keys[start]].at_ms));
        out.push((keys[start], length, after_ms, farthest - along(&last)));
    }
    out
}

/// The air actions of `states`: a start (child 14) while the floor bit is clear, with the
/// horizontal distance from its state to the landing (the first state with the floor bit).
fn air_actions(states: &BTreeMap<u64, Seen>) -> Vec<(u64, f32, u64)> {
    let keys: Vec<u64> = states.keys().copied().collect();
    let mut out = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        let seen = &states[key];
        if !seen.starts || seen.floor != Some(false) || seen.state == Some(DODGE) {
            continue;
        }
        let Some(from) = seen.place else { continue };
        let Some(landed) = keys[i..].iter().find(|k| states[*k].floor == Some(true)) else {
            continue;
        };
        let Some(to) = states[landed].place else { continue };
        out.push((*key, from.horizontal_distance(to), states[landed].at_ms - seen.at_ms));
    }
    out
}

/// The ALC states of the player numbered `number` in the replication bundles `out` of
/// `viewer` (whose slots `world` holds), read into `track`.
fn observe(world: &SimWorld, out: &[Outgoing], viewer: &nw_bus::ConnectionRef, number: u64, track: &mut Track, at_ms: u64, seen: &mut BTreeMap<u64, Seen>) {
    let Some(entity) = world.by_connection.get(viewer) else { return };
    let Some(interest) = world
        .world
        .get::<Player>(*entity)
        .and_then(|player| player.slots.assigned().get(&number).copied())
    else {
        return;
    };
    for bytes in out
        .iter()
        .filter(|out| out.connection == *viewer && out.channel == REPLICATION_CHANNEL)
        .flat_map(|out| &out.envelopes)
    {
        let Ok(envelope) = nw_reflect::Envelope::decode(bytes) else { continue };
        let Some(Ok(ServerMessage::Bundle(bundle))) = ServerMessage::from_envelope(&envelope) else {
            continue;
        };
        let Ok(read) = SlotRead::of(&bundle) else { continue };
        for update in read.updates.into_iter().filter(|update| update.interest == interest) {
            for member in update.members {
                let MemberState::Alc(alc) = member.state else { continue };
                let Some((id, stamp_ms, place, starts)) = track.read(&alc) else { continue };
                let counter = id.wrapping_sub(OWN_STATE_LEAD);
                let key = unwrapped(seen, counter);
                let entry = seen.entry(key).or_insert(Seen {
                    counter,
                    at_ms,
                    stamp_ms,
                    place,
                    state: track.state,
                    starts,
                    floor: track.floor,
                });
                entry.starts |= starts;
            }
        }
    }
}

/// One replay: the ledger, retail's trace of it, the ms window and the per-record output.
struct Run {
    ledger: String,
    retail: String,
    from_ms: u64,
    to_ms: u64,
    out: Option<String>,
    /// An attack started in the air runs its ground root motion, as before T106's fix.
    air_lunges: bool,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The replays asked for: the lines of the file `NW_MOVE_RUNS` (ledger, retail trace, and
/// optionally from ms, to ms, output, tab-separated), else `NW_MOVE_LEDGER` with its options.
/// Paths are absolute (the level's load moves to the repository root).
fn runs() -> Vec<Run> {
    if let Some(list) = env("NW_MOVE_RUNS") {
        return std::fs::read_to_string(list)
            .expect("runs file")
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                Run {
                    ledger: fields[0].to_owned(),
                    retail: fields.get(1).expect("retail trace").to_string(),
                    from_ms: fields.get(2).and_then(|v| v.parse().ok()).unwrap_or(0),
                    to_ms: fields.get(3).and_then(|v| v.parse().ok()).unwrap_or(u64::MAX),
                    out: fields.get(4).map(|v| (*v).to_owned()),
                    air_lunges: fields.iter().skip(5).any(|flag| *flag == "air-lunges"),
                }
            })
            .collect();
    }
    vec![Run {
        ledger: env("NW_MOVE_LEDGER").expect("NW_MOVE_LEDGER or NW_MOVE_RUNS"),
        retail: env("NW_MOVE_RETAIL").expect("NW_MOVE_RETAIL"),
        from_ms: env("NW_MOVE_FROM_MS").and_then(|v| v.parse().ok()).unwrap_or(0),
        to_ms: env("NW_MOVE_TO_MS").and_then(|v| v.parse().ok()).unwrap_or(u64::MAX),
        out: env("NW_MOVE_OUT"),
        air_lunges: env("NW_MOVE_AIR_LUNGES").is_some(),
    }]
}

#[test]
#[ignore = "a replay of retail ledgers on the real open world: set NW_MOVE_RUNS or NW_MOVE_LEDGER"]
fn move_replay_of_a_recorded_player() {
    let runs = runs();
    let level = RealLevel::load();
    for run in &runs {
        replay(&level, run);
    }
}

/// Replays `run` on a fresh world of `level` and prints the comparison.
#[allow(clippy::print_stdout, clippy::too_many_lines, reason = "a report")]
fn replay(level: &RealLevel, run: &Run) {
    let ledger_path = &run.ledger;
    let retail_path = &run.retail;
    let (from_ms, to_ms) = (run.from_ms, run.to_ms);
    let ledger = std::fs::read(ledger_path).expect("ledger");
    let (context, mut messages) = input_messages(&ledger, env("NW_MOVE_CONTEXT").and_then(|v| v.parse().ok()));
    messages.retain(|(at, _)| (from_ms..=to_ms).contains(at));
    // Late packets: every `NW_MOVE_LATE_EVERY`-th message comes `NW_MOVE_LATE_MS` late (the ledger
    // times are the client's sends; the server sees them with the network's jitter).
    let late_every: usize = env("NW_MOVE_LATE_EVERY").and_then(|v| v.parse().ok()).unwrap_or(0);
    let late_ms: u64 = env("NW_MOVE_LATE_MS").and_then(|v| v.parse().ok()).unwrap_or(0);
    if late_every > 0 {
        for (index, (at, _)) in messages.iter_mut().enumerate() {
            if index % late_every == 0 {
                *at += late_ms;
            }
        }
        messages.sort_by_key(|(at, _)| *at);
    }
    let trace = std::fs::read_to_string(retail_path).expect("retail trace");
    let mut retail = retail_states(&trace, context);
    retail.retain(|_, seen| (from_ms..=to_ms).contains(&seen.at_ms));
    println!("ledger {ledger_path} context {context}: {} input messages, {} retail own states", messages.len(), retail.len());
    let first_place = retail
        .values()
        .find(|seen| seen.at_ms >= messages.first().map_or(0, |(at, _)| *at))
        .and_then(|seen| seen.place)
        .expect("a retail own place");
    let mut world = level.quiet_world();
    let sim = |ledger_ms: u64| START_MS + ledger_ms;
    let server = |now: u64| SERVER_BASE_MS + now;
    let first_ms = messages.first().map_or(0, |(at, _)| *at);
    let (a, b) = (connection(1), connection(2));
    for (number, place) in [
        (1, first_place),
        (2, Position { x: first_place.x + BESIDE_M, ..first_place }),
    ] {
        let mut admit = admit_at(number, place.x, true);
        admit.position = nw_bus::Point { x: place.x, y: place.y, z: place.z };
        world.admit(&admit, sim(first_ms), server(sim(first_ms))).expect("admit");
        let entity = world.player_by_number(number).expect("player");
        world.world.get_mut::<Vitals>(entity).expect("vitals").spawned = true;
    }
    let (mover, viewer) = (world.by_connection[&a], world.by_connection[&b]);
    {
        let mut player = world.world.get_mut::<Player>(mover).expect("player");
        player.tracked.set_air_attack_lunges(run.air_lunges);
    }
    println!("air attacks lunge (as before T106): {}", run.air_lunges);
    let mut track = Track::default();
    let mut ours: BTreeMap<u64, Seen> = BTreeMap::new();
    let mut next_tick = sim(first_ms);
    let mut half_due = false;
    let mut retail_moves = retail.values().filter_map(|seen| seen.place.map(|p| (seen.at_ms, p))).peekable();
    let mut retail_last: Option<Position> = None;
    let mut server_moves = 0;
    let last_ms = messages.last().map_or(0, |(at, _)| *at) + 1_000;
    let mut inputs = messages.into_iter().peekable();
    loop {
        let input_at = inputs.peek().map(|(at, _)| sim(*at));
        let event_at = if half_due { next_tick - crate::config::TICK_MS + HALF_MS } else { next_tick };
        if input_at.is_some_and(|at| at < event_at) {
            let (at, records) = inputs.next().expect("peeked");
            // Retail's server moves (a teleport, a fast travel) move ours too.
            while let Some((_, place)) = retail_moves.next_if(|(t, _)| *t <= at) {
                if retail_last.is_some_and(|last| last.horizontal_distance(place) > SERVER_MOVE_M) {
                    server_moves += 1;
                    world.place_player(mover, place, None, Placement::Drop, sim(at));
                }
                retail_last = Some(place);
            }
            let _ = world.move_from_input(&a, &records, sim(at));
            let _ = world.attack_input(&a, &records, sim(at));
            continue;
        }
        if event_at > sim(last_ms) {
            break;
        }
        let out = if half_due {
            half_due = false;
            world.states_now(event_at, server(event_at)).expect("half tick")
        } else {
            next_tick += crate::config::TICK_MS;
            half_due = true;
            // The observer stays in view.
            let at = |entity| world.world.get::<Body>(entity).map(|body| body.motion.position());
            if let (Some(p), Some(o)) = (at(mover), at(viewer))
                && p.horizontal_distance(o) > FOLLOW_M
            {
                let beside = Position { x: p.x + BESIDE_M, ..p };
                let z = world.ground.floor_at(beside.x, beside.y, beside.z + 2.0).unwrap_or(beside.z);
                world.place_player(viewer, Position { z, ..beside }, None, Placement::Stand, event_at);
            }
            world.tick(event_at, server(event_at)).expect("tick").messages
        };
        observe(&world, &out, &b, 1, &mut track, event_at - START_MS, &mut ours);
    }
    // Ours by counter, matched to retail's by the counter's low 16 bits near the same time.
    let retail_by_counter: HashMap<u16, u64> = retail.iter().map(|(k, s)| (s.counter, *k)).collect();
    let mut errors = Vec::new();
    let mut errors_by: BTreeMap<&str, Vec<f32>> = BTreeMap::new();
    let mut table = String::new();
    for seen in ours.values() {
        let Some(r) = retail_by_counter.get(&seen.counter).map(|k| &retail[k]) else { continue };
        let (Some(p), Some(q)) = (seen.place, r.place) else { continue };
        let error = p.horizontal_distance(q);
        errors.push(error);
        let phase = match (r.state, r.floor) {
            (_, Some(false)) => "air",
            (Some(DODGE), _) => "dodge",
            (Some(0x1a | 0x1b), _) => "move",
            (Some(0x1f), _) => "idle",
            _ => "other",
        };
        errors_by.entry(phase).or_default().push(error);
        let _ = writeln!(
            table,
            "{}\t{}\t{}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{:.3}\t{error:.3}\t{:?}\t{:?}\t{:?}\t{:?}",
            seen.counter, r.at_ms, seen.at_ms, q.x, q.y, q.z, p.x, p.y, p.z, r.state, seen.state, r.floor, seen.floor
        );
    }
    if let Some(out) = &run.out {
        std::fs::write(out, table).expect("out");
    }
    println!("server moves of retail followed: {server_moves}");
    println!("RETAIL own states (what retail relayed):\n    {}", steps_line(&retail));
    println!("OURS observer states:\n    {}", steps_line(&ours));
    println!("place error ours vs retail by record, m: {}", spread(&mut errors));
    for (phase, values) in &mut errors_by {
        println!("    {phase}: {}", spread(values));
    }
    // Retail's attack starts in the air (and its other air starts), ours at the same records:
    // the path over the next 500 ms (T106).
    let ours_by_counter: HashMap<u16, u64> = ours.iter().map(|(k, s)| (s.counter, *k)).collect();
    let path_500 = |states: &BTreeMap<u64, Seen>, from: u64| {
        let start_ms = states[&from].at_ms;
        let places: Vec<Position> = states
            .range(from..)
            .take_while(|(_, s)| s.at_ms <= start_ms + 500)
            .filter_map(|(_, s)| s.place)
            .collect();
        places.windows(2).map(|w| w[0].horizontal_distance(w[1])).sum::<f32>()
    };
    let (mut retail_paths, mut our_paths) = (Vec::new(), Vec::new());
    for (start, _, _) in air_actions(&retail) {
        let seen = &retail[&start];
        if !matches!(seen.state, Some(8 | 10)) {
            continue;
        }
        let Some(&ours_at) = ours_by_counter.get(&seen.counter) else { continue };
        let (r, o) = (path_500(&retail, start), path_500(&ours, ours_at));
        println!("    air attack at counter {}: retail {r:.2} m, ours {o:.2} m in 500 ms", seen.counter);
        retail_paths.push(r);
        our_paths.push(o);
    }
    println!("air attack starts (13 = 8 or 10) path in 500 ms: RETAIL {}", spread(&mut retail_paths));
    println!("    OURS at the same records {}", spread(&mut our_paths));
    for (name, states) in [("RETAIL", &retail), ("OURS", &ours)] {
        let list = dodges(states);
        let mut lengths: Vec<f32> = list.iter().map(|d| d.1).collect();
        #[allow(clippy::cast_precision_loss, reason = "ms")]
        let mut times: Vec<f32> = list.iter().map(|d| d.2 as f32).collect();
        let mut backs: Vec<f32> = list.iter().map(|d| d.3).collect();
        println!(
            "{name} dodges {}: length m {}\n    ms to next state {}\n    step back m {}",
            list.len(),
            spread(&mut lengths),
            spread(&mut times),
            spread(&mut backs)
        );
        for (start, length, ms, back) in list.iter().take(40) {
            let counter = states[start].counter;
            println!("    dodge at counter {counter}: {length:.2} m, {ms} ms, back {back:.2} m");
        }
        let air = air_actions(states);
        let mut slides: Vec<f32> = air.iter().map(|a| a.1).collect();
        println!("{name} starts in the air {}: to landing m {}", air.len(), spread(&mut slides));
        for (start, slide, ms) in air.iter().take(20) {
            println!("    air start at counter {}: {slide:.2} m to landing in {ms} ms", states[start].counter);
        }
    }
}
