// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (dng-amrine): `content-tool dungeon-trace`: the level entity traffic of one capture
//! ledger as TSV lines, to set a dungeon run beside the server's script.
//!
//! - `P t x y z`: the own player's place, at most once a second.
//! - `S t ctx/interest MOB vitals_crc level x y z` or `S t ctx/interest ASSET asset x y z`: a card.
//! - `D t ctx/interest`: a mob's health reached 0 (first time).
//! - `X t ctx/interest`: the interest stopped.
//! - `U t ctx/interest component class state`: a member of an entity that is no mob, or a
//!   mob's member of a class without a reader (class `-`: a known state, in Debug form).
//! - `O t ctx/interest objectives`: an objectives state that changed.
//! - `M t dir type_index bytes head`: a message that is no bundle (input and pings left out).

use std::collections::HashMap;
use std::fmt::Write as _;

use nw_capture::{CLIENT_TO_SERVER, Decoder, SERVER_TO_CLIENT, ledger_records};
use nw_messages::{
    BodyCodec, InputPosition, LEVEL_INFO_CHANGED_MSG_TYPE_INDEX, LOCAL_PLAYER_INTEREST, MemberState,
    ObjectivesState, POS_REL_CHILD, REPLICATED_STATE_BUNDLE_TYPE_INDEX, ReplicatedStateBundle,
};

use crate::ai_trace::{ReadGroup, TraceStats, payload_groups_keeping};

/// Messages left out of the `M` lines: input, time syncs and pings.
const NOISE: [u64; 3] = [1589, 335, 349];
/// Interval of the own place lines, ms.
const PLACE_EVERY_MS: u64 = 1_000;
/// The longest state text kept.
const STATE_CHARS: usize = 400;
/// Head bytes of a message line.
const HEAD_BYTES: usize = 48;

#[derive(Default)]
struct Entity {
    mob: bool,
    dead: bool,
    objectives: String,
}

/// The trace lines of the ledger `bytes`. Records after a bad record are not read.
pub fn dungeon_trace(bytes: &[u8]) -> Vec<String> {
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    let mut first_ms = None;
    let mut live: HashMap<(u64, u16), Entity> = HashMap::new();
    let mut place_ms = 0_u64;
    let mut pos10: Option<InputPosition> = None;
    let mut rel = [0_u8; 3];
    let mut stats = TraceStats::default();
    for record in ledger_records(bytes) {
        let Ok(record) = record else {
            break;
        };
        let t = record.time_ms - *first_ms.get_or_insert(record.time_ms);
        let output = decoder.record(&record);
        if output.new_connection {
            live.retain(|(context, _), _| *context != record.context);
        }
        for delivered in &output.envelopes {
            let body = &delivered.envelope.body;
            let Some(type_index) = delivered.envelope.type_index() else {
                continue;
            };
            let dir = if record.direction == CLIENT_TO_SERVER {
                "c"
            } else {
                "s"
            };
            if type_index != REPLICATED_STATE_BUNDLE_TYPE_INDEX {
                if type_index == LEVEL_INFO_CHANGED_MSG_TYPE_INDEX {
                    live.clear();
                }
                if !NOISE.contains(&type_index) {
                    let head: String = body
                        .iter()
                        .take(HEAD_BYTES)
                        .map(|b| format!("{b:02x}"))
                        .collect();
                    out.push(format!(
                        "M\t{t}\t{dir}\t{type_index}\t{}\t{head}",
                        body.len()
                    ));
                }
                continue;
            }
            if record.direction != SERVER_TO_CLIENT {
                continue;
            }
            let Ok(bundle) = ReplicatedStateBundle::decode(body) else {
                continue;
            };
            if let Some(block) = &bundle.index_block {
                let stops = usize::try_from(block.stop_count).unwrap_or(usize::MAX);
                for interest in block.indexes.iter().take(stops) {
                    if live.remove(&(record.context, *interest)).is_some() {
                        out.push(format!("X\t{t}\t{}/{interest}", record.context));
                    }
                }
            }
            for group in payload_groups_keeping(&bundle.payload, &mut stats) {
                let slot = (record.context, group.interest);
                if group.interest == LOCAL_PLAYER_INTEREST {
                    for member in &group.members {
                        match &member.state {
                            MemberState::Alc(state) => {
                                pos10 = state.pos10.or(pos10);
                                for (child, bytes) in state.slot0_children().unwrap_or_default() {
                                    if child == POS_REL_CHILD
                                        && let Ok(r) = <[u8; 3]>::try_from(bytes.as_slice())
                                    {
                                        rel = r;
                                    }
                                }
                            }
                            MemberState::Objectives(state) => {
                                objectives(&mut out, t, slot, &mut live, state);
                            }
                            _ => {}
                        }
                    }
                    if let Some(anchor) = pos10
                        && t >= place_ms
                    {
                        place_ms = t + PLACE_EVERY_MS;
                        let [dx, dy, dz] = rel.map(nw_messages::offset_metres);
                        out.push(format!(
                            "P\t{t}\t{:.1}\t{:.1}\t{:.1}",
                            anchor.x + dx,
                            anchor.y + dy,
                            anchor.z() + dz
                        ));
                    }
                    continue;
                }
                spawn_line(&mut out, t, slot, &group, &mut live);
                let Some(entity) = live.get_mut(&slot) else {
                    continue;
                };
                for member in &group.members {
                    let line = match &member.state {
                        MemberState::Vitals(state) => {
                            let health = state.slot_0.and_then(|slot| slot.health_amount);
                            if entity.mob && !entity.dead && health.is_some_and(|h| h <= 0.0) {
                                entity.dead = true;
                                out.push(format!("D\t{t}\t{}/{}", slot.0, slot.1));
                            }
                            continue;
                        }
                        MemberState::Objectives(state) => {
                            let text = trimmed(format!("{state:?}"));
                            if text != entity.objectives {
                                entity.objectives.clone_from(&text);
                                out.push(format!("O\t{t}\t{}/{}\t{text}", slot.0, slot.1));
                            }
                            continue;
                        }
                        MemberState::GdeMetadata(_) | MemberState::Alc(_) => continue,
                        MemberState::Recorded { class, body } => {
                            let hex: String = body.iter().map(|b| format!("{b:02x}")).collect();
                            format!("{class}\t{}", trimmed(hex))
                        }
                        _ if entity.mob => continue,
                        other => format!("-\t{}", trimmed(format!("{other:?}"))),
                    };
                    out.push(format!(
                        "U\t{t}\t{}/{}\t{}\t{line}",
                        slot.0, slot.1, member.component
                    ));
                }
            }
        }
    }
    out
}

/// An objectives state of the own player's group: a line when it changed.
fn objectives(
    out: &mut Vec<String>,
    t: u64,
    slot: (u64, u16),
    live: &mut HashMap<(u64, u16), Entity>,
    state: &ObjectivesState,
) {
    let entity = live.entry(slot).or_default();
    let text = trimmed(format!("{state:?}"));
    if text != entity.objectives {
        entity.objectives.clone_from(&text);
        out.push(format!("O\t{t}\t{}/{}\t{text}", slot.0, slot.1));
    }
}

fn trimmed(mut text: String) -> String {
    if text.len() > STATE_CHARS {
        let mut cut = STATE_CHARS;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    text
}

/// A card in `group` starts an entity at `slot` and writes its line.
fn spawn_line(
    out: &mut Vec<String>,
    t: u64,
    slot: (u64, u16),
    group: &ReadGroup,
    live: &mut HashMap<(u64, u16), Entity>,
) {
    let Some(card) = group.members.iter().find_map(|member| match &member.state {
        MemberState::GdeMetadata(card) => Some(card),
        _ => None,
    }) else {
        return;
    };
    let vitals = group.members.iter().find_map(|member| match &member.state {
        MemberState::Vitals(state) => state.slot_0,
        _ => None,
    });
    let place = group
        .members
        .iter()
        .find_map(|member| match &member.state {
            MemberState::Position(state) => state.position,
            _ => None,
        })
        .map_or_else(
            || "-\t-\t-".to_owned(),
            |p| format!("{:.1}\t{:.1}\t{:.1}", p.x, p.y, p.z()),
        );
    let mut line = format!("S\t{t}\t{}/{}\t", slot.0, slot.1);
    let vitals_id = vitals.and_then(|v| v.vitals_id);
    if let Some(id) = vitals_id {
        let level = vitals.and_then(|v| v.vitals_level).unwrap_or_default();
        let _ = write!(line, "MOB\t{id}\t{level}\t{place}");
    } else {
        let asset = card
            .asset
            .map_or_else(|| "-".to_owned(), |asset| hex::encode(asset.id));
        let _ = write!(line, "ASSET\t{asset}\t{place}");
    }
    out.push(line);
    live.insert(
        slot,
        Entity {
            mob: vitals_id.is_some(),
            ..Entity::default()
        },
    );
}
