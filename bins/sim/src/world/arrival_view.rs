// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (move1, T374): players that come back from a match into the open world see each
//! other move with their animations. Live 2026-12-02 (owner, two clients): after both left
//! Outpost Rush, each saw the other slide with no animation until a relog. The sim that takes
//! them back has run for long (the slayer clock fix of build 0012 was for that); each arrives
//! by a handoff that enters the level, one after the other, and each must get the other's card
//! with its movement and then its movement states (child 13), the run included.

use std::sync::Arc;

use nw_bus::ConnectionRef;
use nw_messages::{InputPosition, InputRecord, LookDir, MemberState, Reader, SlotRead};
use nw_sim_core::test_support::FlatGround;
use nw_sim_core::{CharacterInput, Intent, Position};

use super::tests::{
    BORDER_X, MANY, MAX_PLAYERS, NOW, OCEAN_LEVEL_M, SERVER_TIME, connection, join, settings,
    slot, table, tick, world,
};
use super::{Outgoing, Player, REPLICATION_CHANNEL, ServerMessage, SimWorld, WorldIds, attack};

/// The taker's uptime when the first player comes back (the live sim had run for hours).
const LATE_MS: u64 = 3_000_000;
/// The second player comes back this long after the first.
const SECOND_AFTER_MS: u64 = 1_500;
/// The floor of the test level.
const GROUND_M: f32 = 50.0;
/// Child 13 of a keyboard run (`13=1a`, movement study).
const RUN_STATE: u64 = 0x1a;
/// The record and tick step, ms.
const STEP_MS: u64 = attack::INPUT_RECORD_MS as u64;
/// The slot values of a retail record that holds no key, and one that holds forward (clean
/// running capture; as `world::tests`).
const STANDING_SLOTS: [u64; 10] = [0, 0, 0, 0, 0, 0, 0, 0x0402_0000_0800_0000, 0x0200_0000_0000_0000, 0];
const FORWARD_SLOTS: [u64; 10] = [
    0x0800_0000_4000,
    0,
    0,
    0,
    0,
    0,
    0x1_0000_0000,
    0x0402_0000_0800_0000,
    0x0200_0000_4000_0000,
    0,
];
const BOOM_M: f32 = 4.0;
const VIEW: LookDir = LookDir { yaw: 0.0, pitch: 0.3 };

/// Input record `counter` of a client whose camera looks along [`VIEW`] from [`BOOM_M`] behind
/// its body at `body`, moving at `velocity` (as `world::tests::camera_record`).
fn record(counter: u16, body: Position, velocity: [f32; 2], slots: [u64; 10]) -> InputRecord {
    use nw_sim_core::camera_check::{CAMERA_LAG_S, CAMERA_RISE_M, SHOULDER_RIGHT_M};
    let (sin, cos) = VIEW.yaw.sin_cos();
    let level = BOOM_M * VIEW.pitch.cos();
    let camera = InputPosition::from_metres(
        body.x + level * sin + SHOULDER_RIGHT_M * cos - CAMERA_LAG_S * velocity[0],
        body.y - level * cos + SHOULDER_RIGHT_M * sin - CAMERA_LAG_S * velocity[1],
        body.z + CAMERA_RISE_M + BOOM_M * VIEW.pitch.sin(),
    )
    .expect("finite");
    InputRecord {
        u16_after_mask: counter,
        bit_5: Some(f32::from(attack::INPUT_RECORD_MS) / 1_000.0),
        bit_6: Some([VIEW.yaw, VIEW.pitch]),
        bit_7: Some(camera),
        slots: nw_messages::client_input::InputSlots {
            count: 19,
            values: slots.to_vec(),
            bytes: [128; 4],
        },
        ..InputRecord::default()
    }
}

/// What `viewer` got of player `number` in `out`: whether a card came, and the child 13 values.
fn seen_of(world: &SimWorld, out: &[Outgoing], viewer: &ConnectionRef, number: u64) -> (bool, Vec<u64>) {
    let (mut card, mut states) = (false, Vec::new());
    let Some(interest) = world
        .by_connection
        .get(viewer)
        .and_then(|entity| world.world.get::<Player>(*entity))
        .and_then(|player| player.slots.assigned().get(&number).copied())
    else {
        return (card, states);
    };
    for bytes in out
        .iter()
        .filter(|out| out.connection == *viewer && out.channel == REPLICATION_CHANNEL)
        .flat_map(|out| &out.envelopes)
    {
        let envelope = nw_reflect::Envelope::decode(bytes).expect("envelope");
        let Some(Ok(ServerMessage::Bundle(bundle))) = ServerMessage::from_envelope(&envelope) else {
            continue;
        };
        for update in SlotRead::of(&bundle).expect("read").updates {
            if update.interest != interest {
                continue;
            }
            card |= update.card.is_some();
            for member in update.members {
                let MemberState::Alc(alc) = member.state else { continue };
                for (child, value) in alc.slot0_children().expect("children") {
                    if child == 13
                        && let Ok(state) = Reader::new(&value).prefixed()
                    {
                        states.push(state);
                    }
                }
            }
        }
    }
    (card, states)
}

/// One player's client: its body as the client moves it, and its record counter.
struct Client {
    connection: ConnectionRef,
    body: nw_sim_core::Character,
    counter: u16,
}

impl Client {
    /// The client's next record at `now`, running from `run.0` to `run.1` (ms after the first
    /// arrival), else standing.
    fn next(&mut self, since_ms: u64, run: (u64, u64)) -> InputRecord {
        let runs = (run.0..run.1).contains(&since_ms);
        self.body.step(
            CharacterInput {
                intent: Intent::of_keys(runs, false, false, false),
                yaw: VIEW.yaw,
                dt_s: f32::from(attack::INPUT_RECORD_MS) / 1_000.0,
            },
            &FlatGround(GROUND_M),
            OCEAN_LEVEL_M,
        );
        self.counter += 1;
        let slots = if runs { FORWARD_SLOTS } else { STANDING_SLOTS };
        record(self.counter, self.body.position(), self.body.velocity(), slots)
    }
}

#[test]
fn players_back_from_a_match_see_each_other_run_with_animations() {
    // Both leave a sim at once: their offers enter the open world level, as an instance return.
    let mut old = world();
    old.set_table(&table(&["sim-a", "sim-b"])).expect("table");
    join(&mut old, 1, BORDER_X + 50.0);
    join(&mut old, 2, BORDER_X + 53.0);
    let mut offers = Vec::new();
    for step in 0..10 {
        offers.extend(tick(&mut old, NOW + step * STEP_MS).handoffs.into_iter().map(|start| start.offer));
    }
    offers.sort_by_key(|offer| offer.entity);
    assert_eq!(offers.len(), 2, "both handed over");
    let mut new = SimWorld::new(
        settings(MANY, MAX_PLAYERS),
        WorldIds::random(0).expect("ids"),
        Arc::new(FlatGround(GROUND_M)),
        slot("sim-b"),
        crate::combat::tests::test_combat(),
        Arc::default(),
    );
    new.set_table(&table(&["sim-a", "sim-b"])).expect("table");
    let start = NOW + LATE_MS;
    let server = |now: u64| SERVER_TIME + now;
    let mut clients: Vec<Option<Client>> = vec![None, None];
    // Player 1 runs over player 2's arrival and again later; player 2 runs after it settled.
    let runs = [(1_000, 4_200), (5_000, 6_500), (6_800, 7_800)];
    let runs_of = |index: usize, since: u64| {
        if index == 1 {
            runs[1]
        } else if since < 4_500 {
            runs[0]
        } else {
            runs[2]
        }
    };
    // (card, states seen in each run window) of viewer 2 of player 1, and of viewer 1 of 2.
    let mut seen: [(bool, Vec<(u64, u64)>); 2] = [(false, Vec::new()), (false, Vec::new())];
    let mut since = 0;
    while since < 9_000 {
        let now = start + since;
        for (index, offer) in offers.iter().enumerate() {
            let arrives = if index == 0 { 0 } else { SECOND_AFTER_MS };
            if since >= arrives && clients[index].is_none() {
                let mut offer = offer.clone();
                offer.enter_level = true;
                new.take(&offer, now, server(now)).expect("take");
                let at = Position::from(offer.position);
                clients[index] = Some(Client {
                    connection: offer.connection.clone(),
                    body: nw_sim_core::Character::new(Position { z: GROUND_M, ..at }),
                    counter: 0,
                });
            }
        }
        for (index, client) in clients.iter_mut().enumerate() {
            let Some(client) = client else { continue };
            // The client is in game once its own card came: its time request.
            new.heard_from(&client.connection);
            let record = client.next(since, runs_of(index, since));
            let _ = new.move_from_input(&client.connection, &[record], now);
        }
        let mut out = tick(&mut new, now).messages;
        out.extend(new.states_now(now + STEP_MS / 2, server(now + STEP_MS / 2)).expect("half"));
        for (viewer, number) in [(2_u64, 1_u64), (1, 2)] {
            let (card, states) = seen_of(&new, &out, &connection(viewer), number);
            let mine = &mut seen[usize::try_from(number - 1).expect("index")];
            mine.0 |= card;
            mine.1.extend(states.into_iter().map(|state| (since, state)));
        }
        since += STEP_MS;
    }
    for (number, (card, states)) in (1_u64..).zip(&seen) {
        assert!(card, "player {number}'s card reached the other: {states:?}");
        let index = usize::try_from(number - 1).expect("index");
        let windows: Vec<(u64, u64)> = if index == 0 {
            vec![(SECOND_AFTER_MS, runs[0].1), runs[2]]
        } else {
            vec![runs[1]]
        };
        for (from, until) in windows {
            assert!(
                states
                    .iter()
                    .any(|(at, state)| (from..until + 300).contains(at) && *state == RUN_STATE),
                "player {number}'s run from {from} ms showed no run state to the other: {states:?}"
            );
        }
        assert!(
            states.iter().any(|(at, state)| *at > until_of(index) && *state != RUN_STATE),
            "player {number}'s stop showed: {states:?}"
        );
    }
}

/// The end of the last run of player `index`, ms after the first arrival.
const fn until_of(index: usize) -> u64 {
    if index == 0 { 7_800 } else { 6_500 }
}
