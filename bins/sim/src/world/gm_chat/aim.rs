// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T116): the GM command `!aim`: live offsets of player shots along the camera ray
//! ([`super::super::projectile::AimTuning`]), for this world, from the next shot on. For the
//! owner to dial the arrow onto the crosshair on screen; every change is logged (`aim tuning`)
//! to be baked into constants.
//!
//! - `!aim`: the values;
//! - `!aim side <m>` / `up <m>` / `fwd <m>`: the origin moved right / up / ahead of the point of
//!   the camera ray abreast of the muzzle;
//! - `!aim yaw <deg>` / `pitch <deg>`: the direction turned right / up;
//! - `!aim lift <m>`: the distance a falling shot is raised for when the server knows nothing
//!   under the crosshair;
//! - `!aim reset`: the defaults.

use super::super::SimWorld;
use super::super::projectile::AimTuning;
use super::{Command, number};

/// Undying (T116): the furthest the origin may move, m.
const MOVE_MAX_M: f32 = 3.0;
/// Undying (T116): the furthest the direction may turn, degrees.
const TURN_MAX_DEG: f32 = 10.0;
/// Undying (T116): the range of the default raise distance, m.
const LIFT_RANGE_M: (f32, f32) = (1.0, 200.0);

/// Undying (T116): one value of [`AimTuning`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AimKnob {
    Side,
    Up,
    Fwd,
    Lift,
    Yaw,
    Pitch,
}

/// Undying (T116): what `!aim` does.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum AimCommand {
    Show,
    Set(AimKnob, f32),
    Reset,
}

/// Undying (T116): the `!aim` command of the words after `!aim`; `None` for a value out of its
/// range.
pub(super) fn read(words: &[&str]) -> Option<Command> {
    let command = match words {
        [] => AimCommand::Show,
        [word] if word.eq_ignore_ascii_case("reset") => AimCommand::Reset,
        [knob, value] => {
            let knob = match knob.to_ascii_lowercase().as_str() {
                "side" => AimKnob::Side,
                "up" => AimKnob::Up,
                "fwd" => AimKnob::Fwd,
                "lift" => AimKnob::Lift,
                "yaw" => AimKnob::Yaw,
                "pitch" => AimKnob::Pitch,
                _ => return None,
            };
            let value: f32 = number(value)?;
            let fits = match knob {
                AimKnob::Side | AimKnob::Up | AimKnob::Fwd => value.abs() <= MOVE_MAX_M,
                AimKnob::Yaw | AimKnob::Pitch => value.abs() <= TURN_MAX_DEG,
                AimKnob::Lift => (LIFT_RANGE_M.0..=LIFT_RANGE_M.1).contains(&value),
            };
            if !fits {
                return None;
            }
            AimCommand::Set(knob, value)
        }
        _ => return None,
    };
    Some(Command::Aim(command))
}

/// Undying (T116): `tuning` with `command` applied.
pub(super) fn tuned(tuning: AimTuning, command: AimCommand) -> AimTuning {
    match command {
        AimCommand::Show => tuning,
        AimCommand::Reset => AimTuning::default(),
        AimCommand::Set(knob, value) => {
            let mut tuning = tuning;
            *match knob {
                AimKnob::Side => &mut tuning.side_m,
                AimKnob::Up => &mut tuning.up_m,
                AimKnob::Fwd => &mut tuning.fwd_m,
                AimKnob::Lift => &mut tuning.lift_m,
                AimKnob::Yaw => &mut tuning.yaw_deg,
                AimKnob::Pitch => &mut tuning.pitch_deg,
            } = value;
            tuning
        }
    }
}

/// Undying (T116): the answer line of `tuning`.
pub(super) fn line(tuning: AimTuning) -> String {
    format!(
        "aim: side {:.2} m, up {:.2} m, fwd {:.2} m, lift {:.1} m, yaw {:.2} deg, pitch {:.2} deg",
        tuning.side_m, tuning.up_m, tuning.fwd_m, tuning.lift_m, tuning.yaw_deg, tuning.pitch_deg
    )
}

impl SimWorld {
    /// Undying (T116): `!aim` of game master `number`: the tuning changed (logged) and shown.
    pub(super) fn gm_aim(&mut self, number: u64, command: AimCommand) -> Vec<String> {
        let tuning = tuned(self.aim_tuning, command);
        if command != AimCommand::Show {
            self.aim_tuning = tuning;
            tracing::info!(
                gm = number,
                side_m = tuning.side_m,
                up_m = tuning.up_m,
                fwd_m = tuning.fwd_m,
                lift_m = tuning.lift_m,
                yaw_deg = tuning.yaw_deg,
                pitch_deg = tuning.pitch_deg,
                "aim tuning"
            );
        }
        vec![line(tuning)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aim(words: &[&str]) -> Option<AimCommand> {
        match read(words)? {
            Command::Aim(command) => Some(command),
            _ => None,
        }
    }

    /// Undying (T116): every `!aim` form reads; a wrong knob, a wrong number or a value out of
    /// its range does not.
    #[test]
    fn aim_reads_its_forms_and_refuses_the_rest() {
        assert_eq!(aim(&[]), Some(AimCommand::Show));
        assert_eq!(aim(&["RESET"]), Some(AimCommand::Reset));
        for (word, knob) in [
            ("side", AimKnob::Side),
            ("up", AimKnob::Up),
            ("Fwd", AimKnob::Fwd),
            ("yaw", AimKnob::Yaw),
            ("pitch", AimKnob::Pitch),
        ] {
            assert_eq!(aim(&[word, "-0.25"]), Some(AimCommand::Set(knob, -0.25)), "{word}");
        }
        assert_eq!(aim(&["lift", "35"]), Some(AimCommand::Set(AimKnob::Lift, 35.0)));
        for bad in [
            &["side"][..],
            &["roll", "1"],
            &["up", "high"],
            &["side", "3.5"],
            &["yaw", "-11"],
            &["lift", "0.5"],
            &["lift", "NaN"],
            &["side", "1", "2"],
            &["reset", "now"],
        ] {
            assert_eq!(aim(bad), None, "{bad:?}");
        }
    }

    /// Undying (T116): the `!aim` usage line names the ranges [`read`] holds the values to.
    #[test]
    fn the_aim_usage_names_the_ranges() {
        let usage = super::super::VERBS
            .iter()
            .find(|verb| verb.name == "aim")
            .expect("aim")
            .usage;
        for range in [
            format!("<-{MOVE_MAX_M}..{MOVE_MAX_M} m>"),
            format!("<{}..{} m>", LIFT_RANGE_M.0, LIFT_RANGE_M.1),
            format!("<-{TURN_MAX_DEG}..{TURN_MAX_DEG} deg>"),
        ] {
            assert!(usage.contains(&range), "{range} in {usage}");
        }
    }

    /// Undying (T116): a set changes its own value only; reset gives the defaults.
    #[test]
    fn aim_sets_one_value_and_resets_all() {
        let side = tuned(AimTuning::default(), AimCommand::Set(AimKnob::Side, 0.3));
        let both = tuned(side, AimCommand::Set(AimKnob::Pitch, 1.5));
        assert_eq!(
            both,
            AimTuning {
                side_m: 0.3,
                pitch_deg: 1.5,
                ..AimTuning::default()
            }
        );
        assert_eq!(tuned(both, AimCommand::Show), both);
        assert_eq!(tuned(both, AimCommand::Reset), AimTuning::default());
        assert_eq!(
            line(both),
            "aim: side 0.30 m, up 0.00 m, fwd 0.00 m, lift 20.0 m, yaw 0.00 deg, pitch 1.50 deg"
        );
    }
}
