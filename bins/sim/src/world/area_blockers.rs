// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T476): what stops an area hit (a player's spell area, a projectile's splash, a mob's
//! spell or impact area) between the area's centre and a body. Before, an area reached every
//! body within its radius on the ground plane: through the closed fort barriers and gates of an
//! Outpost Rush match, and up onto a wall over it (owner playtest 2026-12-02).
//!
//! **Walls**: the fort barriers of an Outpost Rush match (always closed, [`super::outpost_rush_doors`]),
//! its outpost gates while they stand, and the gates of a war while they are whole. A wall stands
//! upright through its place along its local x (yaw 0 faces +y and grows toward -x, as a door
//! frame: [`super::door_frames`]), from its place's height up by its height. The line from the
//! centre to the body (both [`LINE_UP_M`] up) is stopped when it crosses the wall's plane within
//! its half width and its height. A few multiplications per wall and body, no ray into the level;
//! the walls are gathered once per pass.
//!
//! **Sizes** (Read: the client slices' collider boxes, taken as half extents since each box's
//! centre stands its half height over the slice's foot; Inferred):
//! - fort barrier (`or_fort_barriers_trench.dynamicslice`, `Static_NotTraversable` box
//!   3.5 x 0.3 x 3.0 at 3.0 m up): 7 m wide, 6 m high.
//! - outpost gate (`or_outpost_gate_t1.dynamicslice`, its widest box 4.0 x 0.75 x 3.0): 8 m wide,
//!   6 m high.
//! - war gate: its slice's physical radius on each side ([`super::siege_structures`] `reach_m`),
//!   twice that high (Inferred).
//!
//! **Height** (Inferred: the spell rows' `ShapeTypes` is mostly `Sphere`): a body is in when the
//! gap between the centre's height and its body, feet to [`BODY_HEIGHT_M`] over them, is within
//! the radius.

use bevy_ecs::entity::Entity;
use nw_sim_core::Position;

use super::SimWorld;

/// How tall a body is for an area's height test, m (Inferred: a player's capsule).
pub(super) const BODY_HEIGHT_M: f32 = 1.8;
/// How far above the centre and the feet the blocking line runs, m (Inferred: off the floor,
/// so a wall's foot on uneven ground does not stop a hit beside it).
const LINE_UP_M: f32 = 1.0;
/// A fort barrier's half width and height, m (module doc).
const BARRIER_HALF_WIDTH_M: f32 = 3.5;
const BARRIER_HEIGHT_M: f32 = 6.0;
/// An outpost gate's half width and height, m (module doc).
const GATE_HALF_WIDTH_M: f32 = 4.0;
const GATE_HEIGHT_M: f32 = 6.0;
/// A war gate's height in its physical radii (module doc).
const WAR_GATE_HEIGHT_RADII: f32 = 2.0;

/// One closed wall: an upright rectangle (module doc).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Wall {
    at: Position,
    yaw: f32,
    half_width_m: f32,
    height_m: f32,
}

impl Wall {
    /// A wall at `place` turned `yaw` radians, `half_width_m` to each side and `height_m` high.
    pub(super) const fn new([x, y, z]: [f32; 3], yaw: f32, half_width_m: f32, height_m: f32) -> Self {
        Self {
            at: Position { x, y, z },
            yaw,
            half_width_m,
            height_m,
        }
    }

    /// A fort barrier at `place` turned `yaw`.
    pub(super) const fn barrier(place: [f32; 3], yaw: f32) -> Self {
        Self::new(place, yaw, BARRIER_HALF_WIDTH_M, BARRIER_HEIGHT_M)
    }

    /// An outpost gate at `place` turned `yaw`.
    pub(super) const fn gate(place: [f32; 3], yaw: f32) -> Self {
        Self::new(place, yaw, GATE_HALF_WIDTH_M, GATE_HEIGHT_M)
    }

    /// A war gate at `place` turned `yaw` whose body reaches `reach_m`.
    pub(super) fn war_gate(place: [f32; 3], yaw: f32, reach_m: f32) -> Self {
        Self::new(place, yaw, reach_m, reach_m * WAR_GATE_HEIGHT_RADII)
    }

    /// `point` along the wall and before its plane.
    fn local(&self, point: Position) -> (f32, f32) {
        let (sin, cos) = self.yaw.sin_cos();
        let (dx, dy) = (point.x - self.at.x, point.y - self.at.y);
        (dx.mul_add(cos, dy * sin), dy.mul_add(cos, -dx * sin))
    }

    /// Whether the straight line from `from` to `to` passes through the wall.
    pub(super) fn crosses(&self, from: Position, to: Position) -> bool {
        let (along_from, before_from) = self.local(from);
        let (along_to, before_to) = self.local(to);
        if (before_from < 0.0) == (before_to < 0.0) {
            return false;
        }
        let share = before_from / (before_from - before_to);
        let along = (along_to - along_from).mul_add(share, along_from);
        let up = (to.z - from.z).mul_add(share, from.z) - self.at.z;
        along.abs() <= self.half_width_m && (0.0..=self.height_m).contains(&up)
    }
}

/// Whether an area of `radius_m` around `centre` reaches a body whose feet stand at `feet`:
/// within the radius on the ground plane, its body within the radius in height, and no wall of
/// `walls` between them (module doc).
pub(super) fn area_reaches(walls: &[Wall], centre: Position, radius_m: f32, feet: Position) -> bool {
    if centre.horizontal_distance(feet) > radius_m {
        return false;
    }
    let gap = (feet.z - centre.z)
        .max(centre.z - (feet.z + BODY_HEIGHT_M))
        .max(0.0);
    if gap > radius_m {
        return false;
    }
    let lift = |point: Position| Position {
        z: point.z + LINE_UP_M,
        ..point
    };
    let (from, to) = (lift(centre), lift(feet));
    !walls.iter().any(|wall| wall.crosses(from, to))
}

impl SimWorld {
    /// The closed walls of this sim now (module doc): an Outpost Rush match's barriers and
    /// standing gates, a war's whole gates.
    pub(super) fn closed_walls(&self) -> Vec<Wall> {
        let mut walls = self.outpost_rush_walls();
        if let Some(fight) = self.war_fight() {
            walls.extend(
                fight
                    .structures
                    .iter()
                    .map(|run| &run.body)
                    .filter(|body| body.door_interact.is_some() && !body.broken)
                    .filter_map(|body| {
                        let reach_m = body.reach_m?;
                        Some(Wall::war_gate(
                            body.structure.place,
                            body.structure.yaw,
                            reach_m,
                        ))
                    }),
            );
        }
        walls
    }

    /// The living players a hostile area of `radius_m` around `centre` reaches
    /// ([`area_reaches`] against [`Self::closed_walls`]).
    pub(super) fn players_in_area(&mut self, centre: Position, radius_m: f32) -> Vec<Entity> {
        let walls = self.closed_walls();
        let mut query = self.world.query::<(Entity, &super::Body, &super::Vitals)>();
        query
            .iter(&self.world)
            .filter(|(_, body, vitals)| {
                !vitals.health.is_dead()
                    && area_reaches(&walls, centre, radius_m, body.motion.position())
            })
            .map(|(entity, _, _)| entity)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::Placement;
    use crate::world::outpost_rush::tests::{FIRST, SECOND, outpost_rush, rush_sim_on};
    use crate::world::tests::NOW;

    const fn at(x: f32, y: f32, z: f32) -> Position {
        Position { x, y, z }
    }

    /// A barrier at the origin facing +y: it runs along x, from -3.5 to 3.5, 6 m high.
    const BARRIER: Wall = Wall::barrier([0.0, 0.0, 0.0], 0.0);

    #[test]
    fn a_line_through_the_wall_is_stopped_and_one_around_or_over_it_is_not() {
        assert!(BARRIER.crosses(at(0.0, -3.0, 1.0), at(1.0, 3.0, 1.0)), "through it");
        assert!(!BARRIER.crosses(at(0.0, 1.0, 1.0), at(1.0, 3.0, 1.0)), "one side");
        assert!(!BARRIER.crosses(at(5.0, -3.0, 1.0), at(5.0, 3.0, 1.0)), "beside it");
        assert!(!BARRIER.crosses(at(0.0, -3.0, 7.0), at(0.0, 3.0, 7.0)), "over it");
        // Turned a quarter: it runs along y.
        let turned = Wall::barrier([0.0, 0.0, 0.0], std::f32::consts::FRAC_PI_2);
        assert!(turned.crosses(at(-3.0, 1.0, 1.0), at(3.0, 1.0, 1.0)));
        assert!(!turned.crosses(at(0.5, -3.0, 1.0), at(0.5, 3.0, 1.0)), "along it");
    }

    #[test]
    fn an_area_reaches_within_its_radius_and_height_and_not_through_a_wall() {
        let centre = at(0.0, -2.0, 0.0);
        assert!(area_reaches(&[], centre, 5.0, at(0.0, 2.0, 0.0)));
        assert!(!area_reaches(&[BARRIER], centre, 5.0, at(0.0, 2.0, 0.0)), "the barrier");
        assert!(area_reaches(&[BARRIER], centre, 5.0, at(0.0, -4.0, 0.0)), "the same side");
        assert!(!area_reaches(&[], centre, 3.0, at(0.0, -2.0, 6.0)), "on a wall above");
        assert!(area_reaches(&[], centre, 3.0, at(0.0, -2.0, 2.5)), "a step up");
        assert!(area_reaches(&[], at(0.0, 0.0, 4.0), 3.0, at(0.0, 0.0, 0.0)), "its head");
        assert!(!area_reaches(&[], centre, 3.0, at(4.0, -2.0, 0.0)), "too far");
    }

    #[test]
    fn a_rush_match_s_fort_barriers_stop_an_area_at_their_outer_side() {
        let mut world = rush_sim_on(outpost_rush());
        let walls = world.closed_walls();
        assert_eq!(walls.len(), 6, "six barriers, no gate built");
        // Either side of the first barrier, along its local y.
        let barrier = walls[0];
        let (sin, cos) = barrier.yaw.sin_cos();
        let off = |metres: f32| {
            at(
                barrier.at.x - metres * sin,
                barrier.at.y + metres * cos,
                barrier.at.z,
            )
        };
        let first = world.player_by_number(FIRST).expect("player");
        let second = world.player_by_number(SECOND).expect("player");
        world.place_player(first, off(-3.0), None, Placement::Drop, NOW);
        world.place_player(second, off(6.0), None, Placement::Drop, NOW);
        let centre = off(3.0);
        let reached = world.players_in_area(centre, 7.0);
        assert!(reached.contains(&second), "the foe outside");
        assert!(!reached.contains(&first), "the player behind the barrier");
    }
}
