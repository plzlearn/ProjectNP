// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T370): where a player's body faces, by the retail recordings (own ALC child 11).
//! A still body keeps its facing while only the camera turns (ledger 1516426369221791866: a
//! 360-degree camera spin, child 11 stayed put). A block or an aim faces the camera (aim `16=24`
//! and block `16=25` states track it). A key's move faces the camera with the strafe camera
//! setting (2515 bit `0x100`, retail `97c9`); without it the body faces the move (ledger
//! 1524410496550436874: 180 degrees off the camera). A still body in an attack's slayer state
//! (`13=08`) follows the camera. The inventory turns the body round to face the camera. The
//! server snaps; the client turns at its `TurnRate`.

use std::f32::consts::{PI, TAU};

/// Degrees past which a still body locked on a target turns to the camera (`Turn_InPlace`; no
/// recording has a lock).
pub(super) const LOCK_TURN_DEG: f32 = 89.0;
/// The 2515 settings bit of the strafe camera: a key's move faces the camera.
pub(crate) const STRAFE_CAMERA_BIT: u32 = 0x100;

/// What one input record says for the facing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct FacingRecord {
    /// The camera yaw of the record.
    pub(super) camera_yaw: f32,
    /// A game pad's run yaw: its stick is tilted with no block.
    pub(super) stick_yaw: Option<f32>,
    /// The held keys: forward (1) or back (-1), right (1) or left (-1).
    pub(super) keys: (i8, i8),
    /// A direction key is held or the stick is tilted.
    pub(super) moves: bool,
    /// The block bit (right-click) is held.
    pub(super) block: bool,
    /// The camera is on an aim's boom ([`super::camera_aims`]).
    pub(super) aims: bool,
    /// The client is locked on a target (row 3 id).
    pub(super) locked: bool,
    /// The record presses or holds the attack key or starts a client action.
    pub(super) acts: bool,
    /// The client's strafe camera setting is on ([`STRAFE_CAMERA_BIT`]).
    pub(super) strafe: bool,
    /// Its slayer state is an attack's (`13=08` or `0a`).
    pub(super) attack_state: bool,
}

/// The new facing and whether it is a pad run's, after `record`, from `facing` (a pad run's when
/// `from_stick`); `None` keeps it.
pub(super) fn next_facing(
    facing: Option<f32>,
    from_stick: bool,
    record: FacingRecord,
) -> Option<(f32, bool)> {
    let camera = record.camera_yaw;
    if let Some(yaw) = record.stick_yaw {
        return Some((yaw, true));
    }
    let Some(now) = facing else {
        return Some((camera, false));
    };
    if record.block || record.aims {
        return Some((camera, false));
    }
    if record.moves {
        return Some((move_yaw(camera, record.keys, record.strafe), false));
    }
    if !from_stick && (record.acts || record.attack_state) {
        return Some((camera, false));
    }
    if record.locked && turned_past(now, camera, LOCK_TURN_DEG) {
        return Some((camera, false));
    }
    None
}

/// The yaw a key's move faces: the camera with the strafe camera, else the move's direction.
fn move_yaw(camera: f32, (forward, right): (i8, i8), strafe: bool) -> f32 {
    if strafe || (forward == 0 && right == 0) {
        return camera;
    }
    wrap(camera - f32::from(right).atan2(f32::from(forward)))
}

/// The facing while the inventory is open: round to face the camera of `camera_yaw`.
pub(super) fn loadout_facing(camera_yaw: f32) -> f32 {
    wrap(camera_yaw + PI)
}

/// `yaw` in -pi..pi.
fn wrap(yaw: f32) -> f32 {
    (yaw + PI).rem_euclid(TAU) - PI
}

/// Whether `yaw` is more than `degrees` from `facing`.
fn turned_past(facing: f32, yaw: f32, degrees: f32) -> bool {
    wrap(yaw - facing).abs() > degrees.to_radians()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACING: f32 = 1.0;

    fn still(camera_deg_off: f32) -> FacingRecord {
        FacingRecord {
            camera_yaw: FACING + camera_deg_off.to_radians(),
            strafe: true,
            ..FacingRecord::default()
        }
    }

    fn keys(forward: i8, right: i8, strafe: bool, off: f32) -> FacingRecord {
        FacingRecord {
            keys: (forward, right),
            moves: true,
            strafe,
            ..still(off)
        }
    }

    #[test]
    fn a_still_body_keeps_its_facing_when_only_the_camera_turns() {
        for off in [10.0, 45.0, 120.0, 179.0, -170.0] {
            assert_eq!(next_facing(Some(FACING), false, still(off)), None, "{off}");
        }
    }

    #[test]
    fn an_aim_or_a_block_faces_the_camera_at_once() {
        for (block, aims) in [(true, true), (true, false), (false, true)] {
            let record = FacingRecord {
                block,
                aims,
                ..still(15.0)
            };
            assert_eq!(
                next_facing(Some(FACING), false, record),
                Some((record.camera_yaw, false))
            );
        }
    }

    #[test]
    fn a_locked_still_body_turns_only_past_89_degrees() {
        let lock = |off| FacingRecord {
            locked: true,
            ..still(off)
        };
        assert_eq!(next_facing(Some(FACING), false, lock(60.0)), None);
        assert!(next_facing(Some(FACING), false, lock(100.0)).is_some());
    }

    #[test]
    fn a_strafe_move_an_attack_and_the_first_record_face_the_camera() {
        let moving = keys(-1, 1, true, 5.0);
        assert_eq!(
            next_facing(Some(FACING), false, moving),
            Some((moving.camera_yaw, false))
        );
        let attack = FacingRecord {
            acts: true,
            ..still(5.0)
        };
        assert!(next_facing(Some(FACING), false, attack).is_some());
        assert_eq!(
            next_facing(None, false, still(90.0)).map(|f| f.1),
            Some(false)
        );
        // A pad run's facing stays through an attack (as before).
        assert_eq!(next_facing(Some(FACING), true, attack), None);
    }

    #[test]
    fn a_free_move_faces_its_keys() {
        for ((forward, right), deg) in [
            ((1, 0), 0.0),
            ((-1, 0), 180.0),
            ((0, -1), 90.0),
            ((0, 1), -90.0),
            ((1, -1), 45.0),
            ((1, 1), -45.0),
            ((-1, -1), 135.0),
            ((-1, 1), -135.0),
        ] {
            let record = keys(forward, right, false, 0.0);
            let (yaw, _) = next_facing(Some(FACING), false, record).expect("turns");
            let off = wrap(yaw - record.camera_yaw).to_degrees();
            assert!(
                (wrap((off - deg).to_radians())).abs() < 1e-4,
                "{forward} {right}: {off}"
            );
        }
    }

    #[test]
    fn a_pad_run_faces_its_stick() {
        let run = FacingRecord {
            stick_yaw: Some(2.0),
            moves: true,
            ..still(0.0)
        };
        assert_eq!(next_facing(Some(FACING), false, run), Some((2.0, true)));
    }

    #[test]
    fn the_angle_wraps_round() {
        assert!(!turned_past(3.1, -3.1, LOCK_TURN_DEG));
        assert!(turned_past(0.0, PI, LOCK_TURN_DEG));
        assert!((loadout_facing(3.0) - (3.0 - PI)).abs() < 1e-6);
    }
}

#[cfg(test)]
mod recorded {
    //! Replays retail input records (camera yaw, keys, block) through [`next_facing`] and checks
    //! the recorded own child 11. Retail turns over up to ~0.5 s; ours snaps, so a recorded
    //! rotation is checked once our facing held for [`SETTLED_MS`]. Files: `S <strafe>`,
    //! `C <ms> <camera deg> <keys FBLR> <block> <acts>`, `A <ms> <child 13>`,
    //! `R <ms> <child 11 deg>`.
    use super::*;

    /// How long our facing must hold before a recorded rotation is compared.
    const SETTLED_MS: u64 = 600;
    /// Degrees a recorded rotation may be from ours.
    const TOLERANCE_DEG: f32 = 15.0;
    /// Degrees of a change of our facing that starts the wait again.
    const MOVED_DEG: f32 = 2.0;

    /// The compared rotations and how many were within [`TOLERANCE_DEG`]; the largest miss.
    fn replay(text: &str) -> (usize, usize, f32) {
        let mut strafe = true;
        let mut attack_state = false;
        let mut facing: Option<f32> = None;
        let mut changed_ms = 0_u64;
        let (mut checked, mut within, mut worst) = (0, 0, 0.0_f32);
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts.as_slice() {
                ["S", bit] => strafe = *bit == "1",
                ["A", _, state] => attack_state = matches!(*state, "08" | "0a"),
                ["C", ms, camera, keys, block, acts] => {
                    let ms: u64 = ms.parse().expect("ms");
                    let camera: f32 = camera.parse().expect("camera");
                    let key = |at: usize| keys.as_bytes()[at] != b'.';
                    let forward = i8::from(key(0)) - i8::from(key(1));
                    let right = i8::from(key(3)) - i8::from(key(2));
                    let record = FacingRecord {
                        camera_yaw: camera.to_radians(),
                        keys: (forward, right),
                        moves: forward != 0 || right != 0,
                        block: *block == "1",
                        acts: *acts == "1",
                        strafe,
                        attack_state,
                        ..FacingRecord::default()
                    };
                    if let Some((yaw, _)) = next_facing(facing, false, record) {
                        if facing.is_none_or(|now| turned_past(now, yaw, MOVED_DEG)) {
                            changed_ms = ms;
                        }
                        facing = Some(yaw);
                    }
                }
                ["R", ms, rotation] => {
                    let ms: u64 = ms.parse().expect("ms");
                    let rotation = rotation.parse::<f32>().expect("rotation").to_radians();
                    let Some(now) = facing else {
                        facing = Some(rotation);
                        continue;
                    };
                    if ms.saturating_sub(changed_ms) < SETTLED_MS {
                        continue;
                    }
                    let off = wrap(rotation - now).to_degrees().abs();
                    checked += 1;
                    within += usize::from(off < TOLERANCE_DEG);
                    worst = worst.max(off);
                }
                _ => panic!("bad line {line}"),
            }
        }
        (checked, within, worst)
    }

    fn assert_share(name: &str, text: &str, least: usize, share: f32) {
        let (checked, within, worst) = replay(text);
        assert!(checked >= least, "{name}: {checked} compared");
        let got = within as f32 / checked as f32;
        assert!(
            got >= share,
            "{name}: {within} of {checked} within, worst {worst}"
        );
    }

    #[test]
    fn a_camera_spin_leaves_a_still_body() {
        // Ledger 1516426369221791866 (spin), 0.2 to 13 s: 360 degrees of camera at 8.5 s.
        let (checked, within, worst) = replay(include_str!("facing_recorded/spin.txt"));
        assert!(checked >= 2 && within == checked && worst < 1.0, "{worst}");
    }

    #[test]
    fn a_strafe_back_run_faces_the_camera() {
        // Ledger 1524410496550436874, back run, settings 97c9, 8.5 to 29 s.
        assert_share(
            "strafe",
            include_str!("facing_recorded/strafe_back.txt"),
            30,
            0.95,
        );
    }

    #[test]
    fn a_free_back_run_faces_away_from_the_camera() {
        // Ledger 1524410496550436874, back run, settings 96c9, 15.5 to 33 s.
        assert_share(
            "free back",
            include_str!("facing_recorded/free_back.txt"),
            30,
            0.95,
        );
    }

    #[test]
    fn a_free_move_faces_its_keys_and_a_still_body_keeps_it() {
        // Ledger 1538647511831547904, settings 96c9, 45 to 125 s: combat, R, B+R, B+L, F.
        assert_share(
            "free keys",
            include_str!("facing_recorded/free_keys.txt"),
            100,
            0.8,
        );
    }

    #[test]
    fn a_strafe_walk_and_an_aim_face_the_camera() {
        // Ledger 1521956741233774744 (raid), settings 97c9, 157 to 181 s: blocks, aims, moves.
        assert_share("aim", include_str!("facing_recorded/aim.txt"), 100, 0.95);
    }
}
