// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T390): the blunderbuss shot of a hunt bot. A blunderbuss fires through its own
//! request (2719 `RequestSpreadshot`): the client names the targets its pellets hit, and the
//! server checks each against the shot's range and aim cone. The attack key alone swings the
//! melee option, so a bot that only clicked fired nothing (run 1203-130236: 0 mob hurts in 303
//! taps). With [`SPREAD_SHOT_ENV`] = `1` a bot sends one shot at its mob with a click, no sooner
//! than [`SHOT_GAP`] after its last.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nw_messages::facet::component;
use nw_messages::{
    FacetHeader, SpreadHit, SpreadshotRequestMsg, WorldPosition, direction_of, facet_entity,
    raw_id_of_entity,
};
use nw_sim_core::Position;

/// `1`: a hunt bot fires its blunderbuss with each click.
pub const SPREAD_SHOT_ENV: &str = "UNDYING_COMBAT_SPREADSHOT";
/// The least time between two shots: the hip fire's `CanTransition` marker, 0.767 s
/// (`player_blunderbuss.adb`), which the server holds a shot to; a shot sooner is refused and
/// counted against the player.
pub const SHOT_GAP: Duration = Duration::from_millis(800);
/// Pellets of a shot (retail shots have 6 or 8).
const PELLETS: usize = 6;
/// A pellet that hit the first listed target; its second byte is the distance (below 0xfe).
const HIT_PELLET: [u8; 2] = [0x00, 0x10];
/// The muzzle above the feet, in metres.
const MUZZLE_M: f32 = 1.4;
/// A mob nearer than this to the feet gives no aim, in metres (heights are sent in steps).
const MIN_AIM_M: f32 = 0.1;
/// 2000-01-01 in Unix seconds: the epoch of the request's hit times.
const EPOCH_2000_S: u64 = 946_684_800;

/// Whether bots fire a blunderbuss ([`SPREAD_SHOT_ENV`]).
pub fn enabled() -> bool {
    std::env::var(SPREAD_SHOT_ENV).is_ok_and(|value| value == "1")
}

/// The shot of player `own` standing at `from` at mob `target` at `at`, in input frame `frame`:
/// every pellet names the mob, aimed from the feet to the mob (as the server's cone check
/// measures). `None` when the mob is where the player stands.
pub fn shot_at(
    own: u64,
    frame: u16,
    from: Position,
    target: u64,
    at: WorldPosition,
) -> Option<SpreadshotRequestMsg> {
    let to = [at.x - from.x, at.y - from.y, at.z() - from.z];
    let length = to.iter().map(|part| part * part).sum::<f32>().sqrt();
    if !(length.is_finite() && length >= MIN_AIM_M) {
        return None;
    }
    let [low, ..] = frame.to_le_bytes();
    Some(SpreadshotRequestMsg {
        header: FacetHeader::of(component::ACTION_LIST, own),
        frame,
        flag: 1,
        seed: low,
        origin: [from.x, from.y, from.z + MUZZLE_M],
        direction: direction_of(to.map(|part| part / length)),
        pellets: vec![HIT_PELLET; PELLETS],
        hits: vec![SpreadHit {
            raw_id: raw_id_of_entity(target),
            facet_entity: facet_entity(target),
            extra: 0,
        }],
        times: vec![time_us()],
    })
}

/// Microseconds since 2000-01-01 now.
fn time_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| u64::try_from(now.as_micros()).unwrap_or(u64::MAX))
        .saturating_sub(EPOCH_2000_S * 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shot_names_the_mob_with_every_pellet_and_aims_at_it() {
        const MOB: u64 = 17_179_906_313;
        let from = Position {
            x: 100.0,
            y: 200.0,
            z: 30.0,
        };
        let at = WorldPosition::from_metres(105.0, 200.0, 30.0).expect("place");
        let shot = shot_at(4_000, 7, from, MOB, at).expect("a shot");
        assert_eq!(shot.pellet_targets(), vec![MOB; PELLETS]);
        let [x, y, z] = shot.aim();
        assert!(
            (x - 1.0).abs() < 0.01 && y.abs() < 0.01 && z.abs() < 0.01,
            "{x} {y} {z}"
        );
        assert_eq!(shot.seed, 7);
        assert_eq!(shot.times.len(), 1);
        assert_eq!(shot.header, FacetHeader::of(component::ACTION_LIST, 4_000));
        assert!(
            shot_at(
                4_000,
                7,
                from,
                MOB,
                WorldPosition::from_metres(100.0, 200.0, 30.0).expect("place")
            )
            .is_none()
        );
    }
}
