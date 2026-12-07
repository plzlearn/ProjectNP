// SPDX-License-Identifier: AGPL-3.0-or-later
//! `content-tool move-trace`: the movement of players in one capture ledger as tab lines, for the
//! movement study. No positions go out: steps, speeds, distances, angles, times and state
//! children only.
//!
//! - `R`: an ALC state of another player (a slot whose card names the player slice).
//! - `O`: an own ALC state (interest 1, component 16).
//! - `I`: an own client input record (type 1589), each read once.
//! - `P` (with `--places` only): the own place of an `O` line: context, arrival ms, state number,
//!   x, y, z (m), for the sim's movement replay (`bins/sim/src/world/move_replay.rs`).
//!
//! State columns: context, interest, arrival ms, bundle number, state number, stamp ms from the
//! entity's first stamp, horizontal step m, vertical step m, stamp gap ms, yaw degrees, distance
//! to the own player m, the slot-0 children sent, then children 13, 14, 15, 16, 18, 31, 37, 41,
//! 42, 43, 44 (hex, `-` when not sent) and slot 1 children 0 and 1.

use std::collections::HashMap;
use std::fmt::Write as _;

use nw_capture::{CLIENT_TO_SERVER, Decoder, SERVER_TO_CLIENT, ledger_records};
use nw_messages::{
    BodyCodec, ClientInputMsg, LEVEL_INFO_CHANGED_MSG_TYPE_INDEX, LOCAL_PLAYER_INTEREST,
    MemberState, PLAYER_SLICE_ASSET, RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX,
    REPLICATED_STATE_BUNDLE_TYPE_INDEX, Reader, ReplicatedStateBundle,
};

use crate::ai_trace::{TraceStats, payload_groups, quat_yaw};

const OWN_ALC_COMPONENT: u64 = 16;
const KEPT: [usize; 11] = [13, 14, 15, 16, 18, 31, 37, 41, 42, 43, 44];
const COUNTER_HALF_RANGE: u16 = 0x8000;

#[derive(Default)]
struct Track {
    id_abs: Option<u8>,
    id_rel: Option<u8>,
    time_abs: Option<u8>,
    time_rel: Option<u8>,
    anchor_us: Option<u64>,
    pos10: Option<[f32; 3]>,
    rel: [u8; 3],
    first_stamp: Option<u64>,
    last_stamp: Option<u64>,
    last_at: Option<[f32; 3]>,
}

fn slot1_footing(bytes: &[u8], children: &[(usize, Vec<u8>)]) -> (String, String) {
    let none = || ("-".to_owned(), "-".to_owned());
    let Some(&mask) = bytes.first() else { return none() };
    if mask & 2 == 0 {
        return none();
    }
    let mut at = 1;
    if mask & 1 != 0 {
        let mut reader = Reader::new(&bytes[1..]);
        if reader.wide_prefixed().is_err() {
            return none();
        }
        at = bytes.len() - reader.remaining() + children.iter().map(|(_, b)| b.len()).sum::<usize>();
    }
    let Some(rest) = bytes.get(at..) else { return none() };
    let mut reader = Reader::new(rest);
    let Ok(present) = reader.wide_prefixed() else { return none() };
    let mut out = none();
    if present & 1 != 0 {
        out.0 = reader.u8().map_or("?".into(), |v| format!("{v:02x}"));
    }
    if present & 2 != 0 {
        out.1 = reader.u8().map_or("?".into(), |v| format!("{v:02x}"));
    }
    out
}

impl Track {
    fn apply(&mut self, pos10: Option<[f32; 3]>, children: &[(usize, Vec<u8>)]) {
        self.pos10 = pos10.or(self.pos10);
        for (child, bytes) in children {
            match *child {
                0 => self.id_rel = bytes.first().copied(),
                1 => self.time_rel = bytes.first().copied(),
                25 => self.id_abs = bytes.first().copied(),
                26 => self.time_abs = bytes.first().copied(),
                10 => {
                    if let Ok(rel) = <[u8; 3]>::try_from(bytes.as_slice()) {
                        self.rel = rel;
                    }
                }
                40 => {
                    self.anchor_us = <[u8; 8]>::try_from(bytes.as_slice())
                        .ok()
                        .map(u64::from_be_bytes);
                }
                _ => {}
            }
        }
    }

    fn at(&self) -> Option<[f32; 3]> {
        let anchor = self.pos10?;
        let [dx, dy, dz] = self.rel.map(nw_messages::offset_metres);
        Some([anchor[0] + dx, anchor[1] + dy, anchor[2] + dz])
    }

    fn stamp_ms(&self) -> Option<u64> {
        let offset = u64::from(u16::from_be_bytes([self.time_abs?, self.time_rel?]));
        Some(self.anchor_us? / 1000 + offset)
    }
}

struct Walk {
    out: String,
    players: HashMap<(u64, u16), Track>,
    own: HashMap<u64, Track>,
    bundle: u64,
    stats: TraceStats,
    places: bool,
}

impl Walk {
    #[allow(clippy::too_many_arguments)]
    fn state(
        &mut self,
        kind: char,
        context: u64,
        interest: u16,
        time_ms: u64,
        state: &nw_messages::AlcState,
    ) {
        let Ok(children) = state.slot0_children() else {
            return;
        };
        let own_at = self.own.get(&context).and_then(Track::at);
        let track = if kind == 'O' {
            self.own.entry(context).or_default()
        } else {
            self.players.entry((context, interest)).or_default()
        };
        track.apply(
            state.pos10.map(|p| [p.x, p.y, p.z()]),
            &children,
        );
        let at = track.at();
        let stamp = track.stamp_ms();
        let first = stamp.map(|s| *track.first_stamp.get_or_insert(s));
        let gap = match (stamp, track.last_stamp) {
            (Some(s), Some(l)) => format!("{}", s as i64 - l as i64),
            _ => "-".into(),
        };
        let (dxy, dz, heading) = match (at, track.last_at) {
            (Some(a), Some(l)) => (
                format!("{:.3}", (a[0] - l[0]).hypot(a[1] - l[1])),
                format!("{:.3}", a[2] - l[2]),
                format!("{:.1}", (a[1] - l[1]).atan2(a[0] - l[0]).to_degrees()),
            ),
            _ => ("-".into(), "-".into(), "-".into()),
        };
        if stamp.is_some() {
            track.last_stamp = stamp;
        }
        if at.is_some() {
            track.last_at = at;
        }
        let id = match (track.id_abs, track.id_rel) {
            (Some(a), Some(r)) => format!("{}", u16::from_be_bytes([a, r])),
            _ => "-".into(),
        };
        let dist = match (kind, at, own_at) {
            ('R', Some(a), Some(o)) => format!("{:.1}", (a[0] - o[0]).hypot(a[1] - o[1])),
            _ => "-".into(),
        };
        let yaw = children
            .iter()
            .find(|(c, _)| *c == 11)
            .and_then(|(_, b)| quat_yaw(b))
            .map_or("-".into(), |y| format!("{:.1}", y.to_degrees()));
        let sent: Vec<String> = children.iter().map(|(c, _)| c.to_string()).collect();
        let _ = write!(
            self.out,
            "{kind}\t{context}\t{interest}\t{time_ms}\t{}\t{id}\t{}\t{dxy}\t{dz}\t{gap}\t{yaw}\t{dist}\t{}",
            self.bundle,
            match (stamp, first) {
                (Some(s), Some(f)) => (s - f).to_string(),
                _ => "-".into(),
            },
            sent.join(","),
        );
        for child in KEPT {
            let value = children
                .iter()
                .find(|(c, _)| *c == child)
                .map_or("-".into(), |(_, b)| {
                    if matches!(child, 13 | 15 | 16 | 18) {
                        Reader::new(b).prefixed().map_or("?".into(), |v| v.to_string())
                    } else {
                        hex::encode(b)
                    }
                });
            let _ = write!(self.out, "\t{value}");
        }
        let (ground, water) = slot1_footing(&state.bytes, &children);
        let _ = writeln!(self.out, "\t{ground}\t{water}\t{heading}");
        if self.places
            && kind == 'O'
            && let Some([x, y, z]) = at
        {
            let _ = writeln!(
                self.out,
                "P\t{context}\t{time_ms}\t{id}\t{x:.3}\t{y:.3}\t{z:.3}"
            );
        }
    }

    fn bundle(&mut self, context: u64, time_ms: u64, body: &[u8]) {
        let Ok(bundle) = ReplicatedStateBundle::decode(body) else {
            return;
        };
        self.bundle += 1;
        if let Some(block) = &bundle.index_block {
            let stops = usize::try_from(block.stop_count).unwrap_or(usize::MAX);
            for interest in block.indexes.iter().take(stops) {
                self.players.remove(&(context, *interest));
            }
        }
        for group in payload_groups(&bundle.payload, &mut self.stats) {
            let card = group.members.iter().find_map(|m| match &m.state {
                MemberState::GdeMetadata(card) => card.asset,
                _ => None,
            });
            let slot = (context, group.interest);
            if group.interest != LOCAL_PLAYER_INTEREST {
                match card {
                    Some(asset) if asset == PLAYER_SLICE_ASSET => {
                        self.players.insert(slot, Track::default());
                        let _ = writeln!(self.out, "C\t{context}\t{}\t{time_ms}", group.interest);
                    }
                    Some(_) => {
                        self.players.remove(&slot);
                    }
                    None => {}
                }
            }
            for member in &group.members {
                let MemberState::Alc(state) = &member.state else {
                    continue;
                };
                if group.interest == LOCAL_PLAYER_INTEREST {
                    if member.component == OWN_ALC_COMPONENT {
                        self.state('O', context, group.interest, time_ms, state);
                    }
                } else if self.players.contains_key(&slot) {
                    self.state('R', context, group.interest, time_ms, state);
                }
            }
        }
    }
}

/// The trace lines of the ledger `bytes`; with `places`, the own places too (`P` lines).
pub fn trace(bytes: &[u8], places: bool) -> String {
    let mut walk = Walk {
        out: String::new(),
        players: HashMap::new(),
        own: HashMap::new(),
        bundle: 0,
        stats: TraceStats::default(),
        places,
    };
    let mut decoder = Decoder::new();
    let mut first_ms = None;
    let mut last_counter: Option<u16> = None;
    for record in ledger_records(bytes) {
        let Ok(record) = record else {
            break;
        };
        let time_ms = record.time_ms - *first_ms.get_or_insert(record.time_ms);
        let output = decoder.record(&record);
        if output.new_connection {
            walk.players.retain(|(c, _), _| *c != record.context);
            walk.own.remove(&record.context);
            let _ = writeln!(walk.out, "N\t{}\t{time_ms}", record.context);
        }
        for delivered in &output.envelopes {
            let body = &delivered.envelope.body;
            let Some(type_index) = delivered.envelope.type_index() else {
                continue;
            };
            if record.direction == CLIENT_TO_SERVER {
                if type_index != RECEIVE_INPUT_FROM_CLIENT_TYPE_INDEX {
                    continue;
                }
                let Ok(message) = ClientInputMsg::decode(body) else {
                    continue;
                };
                let mut frame: Option<f32> = None;
                let frames: Vec<Option<f32>> = message
                    .records
                    .iter()
                    .map(|r| {
                        frame = r.bit_5.or(frame);
                        frame
                    })
                    .collect();
                for (input, frame) in message.records.iter().zip(frames).rev() {
                    let counter = input.u16_after_mask;
                    let newer = last_counter.is_none_or(|last| {
                        let ahead = counter.wrapping_sub(last);
                        ahead != 0 && ahead < COUNTER_HALF_RANGE
                    });
                    if !newer {
                        continue;
                    }
                    last_counter = Some(counter);
                    let keys = input.move_keys();
                    let b = |v: bool| u8::from(v);
                    let slayer = input
                        .slayer_input()
                        .map_or("-".into(), |s| format!("{:x}/{}", s.state, s.sequence));
                    let stick = input
                        .left_stick()
                        .map_or("-".into(), |[r, f]| format!("{r:.2},{f:.2}"));
                    let _ = writeln!(
                        walk.out,
                        "I\t{}\t{time_ms}\t{counter}\t{}{}{}{}\t{}\t{}{}\t{}\t{}\t{}{}\t{stick}\t{slayer}\t{}\t{}",
                        record.context,
                        b(keys.forward),
                        b(keys.back),
                        b(keys.left),
                        b(keys.right),
                        b(keys.jump),
                        b(input.walk_toggle_pressed()),
                        b(input.walk_held()),
                        b(input.dodging()),
                        b(input.blocking()),
                        b(input.crouch_toggle_pressed()),
                        b(input.prone_toggle_pressed()),
                        frame.map_or("-".into(), |f| format!("{:.4}", f)),
                        b(input.attack_key().pressed),
                    );
                }
                continue;
            }
            if record.direction != SERVER_TO_CLIENT {
                continue;
            }
            match type_index {
                REPLICATED_STATE_BUNDLE_TYPE_INDEX => walk.bundle(record.context, time_ms, body),
                LEVEL_INFO_CHANGED_MSG_TYPE_INDEX => {
                    walk.players.clear();
                    walk.own.clear();
                    let _ = writeln!(walk.out, "L\t{}\t{time_ms}", record.context);
                }
                _ => {}
            }
        }
    }
    walk.out
}
