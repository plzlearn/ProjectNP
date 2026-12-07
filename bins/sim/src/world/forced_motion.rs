//! Undying (skillc): the push or pull a hit gives its target, from its damage row's
//! `ImpactDistance*` columns ([`nw_content::combat::Impact`]).
//!
//! - Observed (movement study traces, own full-body reactions 13=04: `Gorgon` 322761, 347429,
//!   393922 and 384125 ms): the own place moved along one heading by `D x (1 - r) x r^k` in the
//!   k-th state of 33 ms (D = `ImpactDistanceY`, r = `ImpactDecayRate`), and the same reaction
//!   sequence moved by different totals for rows of different D, so no root motion showed.
//! - Read (`playeractions_reaction.actionlist`): `Reaction` and `Reaction_Knockdown` apply
//!   `ReactionMotion`; `Pushable` (a `NoReaction` hit on a player who is not uninterruptible and
//!   whose grit is off) applies it for 0.4 s with `UsePushNoDecay`. The mob list
//!   (`baseai_reaction.actionlist`) applies it in `Reaction` and `Reaction_Additive`, with a
//!   `PushBackScale` of 0 for `PromotedElite` and no full reaction for the boss types.
//! - Observed (`mobai/traces` Playthrough_Part_07/08): mobs moved in their `r_R*` reactions by
//!   decaying steps (median 0.4 to 0.5 m), about 5 m in `r_R4_*` knockdowns.
//! - Inferred: X is to the right of the line from the source to the target, Y away from it
//!   (below 0 a pull, stopped [`PULL_STOP_M`] short of the source); a decay of 1 or more moves
//!   evenly over [`EVEN_MS`]; a decay of 0 moves all at once.
//!
//! A player's push is a server move ([`super::Push`]): its end is where the walked floor and
//! the walls let it go ([`SimWorld::push_reach`]), the client's moves wait until it is over, and
//! no speed budget counts it. A mob's push goes in steps over its ground
//! ([`crate::mobs::Mobs::knock_back`]), stopped by a wall or a step too high.
//! `UNDYING_KNOCKBACK=0` turns both off.

use std::sync::OnceLock;

use bevy_ecs::entity::Entity;
use nw_content::combat::Impact;

use super::attack::INPUT_RECORD_MS;
use super::{Body, Player, Position, Push, SimWorld, TrackedBody};

/// How long an even push lasts: `Pushable`'s 0.4 s (Read).
pub(super) const EVEN_MS: u64 = 400;
/// The share of a decaying push left when it ends.
const DECAY_LEFT: f32 = 0.02;
/// How far short of its source a pull stops.
pub(super) const PULL_STOP_M: f32 = 0.75;
/// A step of a mob's push shorter than this waits for the next tick.
const MOB_STEP_M: f32 = 0.01;
/// The creature types that no hit moves (Read: no full `Reaction` for the boss types,
/// `PushBackScale` 0 for `PromotedElite`).
const IMMOVABLE_TYPES: [&str; 7] = [
    "Boss",
    "Boss+",
    "Boss-",
    "EliteBoss",
    "Raid10+",
    "Raid20+",
    "PromotedElite",
];

/// Whether hits push at all (`UNDYING_KNOCKBACK=0` turns them off).
fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("UNDYING_KNOCKBACK").map_or(true, |value| value != "0"))
}

/// Whether a creature of `creature_type` is moved by hits.
pub(super) fn movable(creature_type: Option<&str>) -> bool {
    !creature_type.is_some_and(|kind| IMMOVABLE_TYPES.contains(&kind))
}

/// How a push spreads over time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Curve {
    /// Evenly over its length.
    Even,
    /// Keeps this share of the rest each 33 ms.
    Decay(f32),
}

impl Curve {
    /// The curve of `impact`'s decay.
    pub(super) fn of(impact: Impact) -> Self {
        if impact.decay >= 1.0 {
            Self::Even
        } else {
            Self::Decay(impact.decay.max(0.0))
        }
    }

    /// How long it lasts.
    pub(super) fn length_ms(self) -> u64 {
        let step = u64::from(INPUT_RECORD_MS);
        match self {
            Self::Even => EVEN_MS,
            Self::Decay(rate) if rate <= f32::EPSILON => step,
            Self::Decay(rate) => {
                // A few dozen steps.
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "a few dozen steps"
                )]
                let steps = (DECAY_LEFT.ln() / rate.ln()).ceil().max(1.0) as u64;
                steps.saturating_mul(step)
            }
        }
    }

    /// The share of the push done `elapsed_ms` into its `length_ms`.
    pub(super) fn share_at(self, elapsed_ms: u64, length_ms: u64) -> f32 {
        if elapsed_ms >= length_ms {
            return 1.0;
        }
        // Under a second.
        #[allow(clippy::cast_precision_loss, reason = "under a second")]
        match self {
            Self::Even => elapsed_ms as f32 / length_ms.max(1) as f32,
            Self::Decay(rate) => {
                1.0 - rate.powf(elapsed_ms as f32 / f32::from(INPUT_RECORD_MS))
            }
        }
    }
}

/// Where `impact` from `source` sends a target at `at` (before walls and floors); `at` when it
/// has no heading (on its source).
pub(super) fn pushed_to(at: Position, source: Position, impact: Impact) -> Position {
    let length = at.horizontal_distance(source);
    if length <= f32::EPSILON {
        return at;
    }
    let (east, north) = ((at.x - source.x) / length, (at.y - source.y) / length);
    let away = if impact.away_m < 0.0 {
        impact.away_m.max(-(length - PULL_STOP_M).max(0.0))
    } else {
        impact.away_m
    };
    Position {
        x: at.x + east * away + north * impact.side_m,
        y: at.y + north * away - east * impact.side_m,
        z: at.z,
    }
}

/// Holds the keys of `tracked` again for the `left_ms` of its reaction (a server move put the
/// body in place and dropped its hold).
pub(super) fn hold_again(tracked: &mut TrackedBody, left_ms: u64) {
    // Under a few seconds.
    #[allow(clippy::cast_precision_loss, reason = "under a few seconds")]
    tracked.start_reaction(super::hit_reaction::still_motion(left_ms), left_ms as f32);
}

/// A mob's push under way.
#[derive(Debug, Clone, Copy, PartialEq)]
struct MobPush {
    mob: u64,
    /// The unit heading.
    heading: [f32; 2],
    metres: f32,
    curve: Curve,
    start_ms: u64,
    length_ms: u64,
    /// The share gone so far.
    done: f32,
}

/// The pushes of a sim.
#[derive(Debug, Default)]
pub(super) struct Forced {
    /// The source of the hits being given now when it is no attacker (an area's centre, a
    /// splash's); `None`: the attacker.
    pub(super) origin: Option<Position>,
    mobs: Vec<MobPush>,
}

impl SimWorld {
    /// The time player `entity`'s hit reaction still holds its keys at `now_ms`.
    pub(super) fn reaction_left_ms(&self, entity: Entity, now_ms: u64) -> Option<u64> {
        let free_ms = self
            .world
            .get::<super::attack::Vitals>(entity)?
            .reaction
            .as_ref()?
            .free_ms;
        (free_ms > now_ms).then(|| free_ms - now_ms)
    }

    /// Where the push of a hit of `attacker` (at `attacker_at`) comes from: the attacker when
    /// its row says so or no area gives the hit, else the area's centre.
    pub(super) fn impact_source(&self, attacker_at: Position, from_attacker: bool) -> Position {
        match self.forced.origin {
            Some(origin) if !from_attacker => origin,
            _ => attacker_at,
        }
    }

    /// Pushes player `entity` by `impact` from `source` over `curve` from `now_ms`; false when
    /// it does not move (no push, a wall at once, a server move under way).
    pub(super) fn push_player(
        &mut self,
        entity: Entity,
        source: Position,
        (impact, curve): (Impact, Curve),
        now_ms: u64,
    ) -> bool {
        if !enabled() || !impact.moves() {
            return false;
        }
        let Some(at) = self.world.get::<Body>(entity).map(|body| body.motion.position()) else {
            return false;
        };
        let to = pushed_to(at, source, impact);
        let to = self.push_reach(entity, at, to);
        if to.horizontal_distance(at) <= MOB_STEP_M {
            return false;
        }
        let Some(mut player) = self.world.get_mut::<Player>(entity) else {
            return false;
        };
        if player.push.is_some() {
            return false;
        }
        player.push = Some(Push {
            from: at,
            to,
            start_ms: now_ms,
            end_ms: now_ms.saturating_add(curve.length_ms()),
            arrived: false,
            curve,
        });
        true
    }

    /// Starts the push of mob `mob` by `impact` from `source` at `now_ms` (it replaces one
    /// under way).
    pub(super) fn push_mob(&mut self, mob: u64, source: Position, impact: Impact, now_ms: u64) {
        if !enabled() || !impact.moves() {
            return;
        }
        let Some(at) = self.mobs.get(mob).map(|mob| mob.position) else {
            return;
        };
        let to = pushed_to(at, source, impact);
        let metres = to.horizontal_distance(at);
        if metres <= MOB_STEP_M {
            return;
        }
        let curve = Curve::of(impact);
        self.forced.mobs.retain(|push| push.mob != mob);
        self.forced.mobs.push(MobPush {
            mob,
            heading: [(to.x - at.x) / metres, (to.y - at.y) / metres],
            metres,
            curve,
            start_ms: now_ms,
            length_ms: curve.length_ms(),
            done: 0.0,
        });
    }

    /// Moves the mobs being pushed to their place at `now_ms`; a wall or a step too high ends a
    /// push.
    pub(super) fn tick_mob_pushes(&mut self, now_ms: u64) {
        if self.forced.mobs.is_empty() {
            return;
        }
        let ground = std::sync::Arc::clone(&self.mob_ground);
        let mut kept = Vec::new();
        for mut push in std::mem::take(&mut self.forced.mobs) {
            let share = push
                .curve
                .share_at(now_ms.saturating_sub(push.start_ms), push.length_ms);
            let step = push.metres * (share - push.done);
            if step < MOB_STEP_M && share < 1.0 {
                kept.push(push);
                continue;
            }
            let Some(at) = self.mobs.get(push.mob).map(|mob| mob.position) else {
                continue;
            };
            let behind = Position {
                x: at.x - push.heading[0],
                y: at.y - push.heading[1],
                z: at.z,
            };
            let landed = self.mobs.knock_back(push.mob, behind, step, &*ground);
            let blocked = landed.is_none_or(|landed| landed.horizontal_distance(at) < step * 0.5);
            push.done = share;
            if share < 1.0 && !blocked {
                kept.push(push);
            }
        }
        self.forced.mobs = kept;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn at(x: f32, y: f32) -> Position {
        Position { x, y, z: 0.0 }
    }

    const fn impact(side_m: f32, away_m: f32, decay: f32) -> Impact {
        Impact {
            side_m,
            away_m,
            decay,
        }
    }

    #[test]
    fn decay_steps_match_the_gorgon_trace() {
        // 10 m at 0.8: steps of 2.00, 1.60, 1.28, 1.02, 0.82 m (Gorgon 322761 ms).
        let curve = Curve::of(impact(0.0, 10.0, 0.8));
        let length = curve.length_ms();
        let mut done = 0.0;
        for (k, want) in [2.0, 1.6, 1.28, 1.024, 0.8192].into_iter().enumerate() {
            let share = curve.share_at((k as u64 + 1) * 33, length);
            assert!((10.0 * (share - done) - want).abs() < 0.01, "step {k}");
            done = share;
        }
        assert_eq!(curve.share_at(length, length), 1.0);
        // 18 steps leave 1.8 % of 10 m.
        assert_eq!(length, 18 * 33);
    }

    #[test]
    fn decay_zero_is_one_step_and_one_is_even() {
        let at_once = Curve::of(impact(0.0, -7.0, 0.0));
        assert_eq!(at_once.length_ms(), 33);
        assert_eq!(at_once.share_at(0, 33), 0.0);
        assert_eq!(at_once.share_at(33, 33), 1.0);
        let even = Curve::of(impact(0.0, 15.0, 1.0));
        assert_eq!(even, Curve::Even);
        assert_eq!(even.length_ms(), EVEN_MS);
        assert!((even.share_at(200, EVEN_MS) - 0.5).abs() < 1e-6);
    }

    #[test]
    fn pushes_away_to_the_right_and_pulls_short_of_the_source() {
        // Source south of the target: away is north, right is east.
        let source = at(0.0, 0.0);
        let to = pushed_to(at(0.0, 5.0), source, impact(0.0, 3.0, 0.85));
        assert!((to.y - 8.0).abs() < 1e-5 && to.x.abs() < 1e-5);
        let to = pushed_to(at(0.0, 5.0), source, impact(2.0, 0.0, 0.85));
        assert!((to.x - 2.0).abs() < 1e-5 && (to.y - 5.0).abs() < 1e-5);
        // Gravity Well's -7 m from 5 m stops 0.75 m short of the centre.
        let to = pushed_to(at(0.0, 5.0), source, impact(0.0, -7.0, 0.0));
        assert!((to.y - PULL_STOP_M).abs() < 1e-5);
        // On the source: no heading, no move.
        assert_eq!(pushed_to(source, source, impact(0.0, 3.0, 0.0)), source);
    }

    #[test]
    fn bosses_stay_put() {
        assert!(movable(None));
        assert!(movable(Some("Solo+")));
        assert!(!movable(Some("Boss")));
        assert!(!movable(Some("PromotedElite")));
    }
}
