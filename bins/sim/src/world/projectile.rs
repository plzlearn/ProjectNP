// SPDX-License-Identifier: AGPL-3.0-or-later
//! The attacks of ranged and magic weapons (staffs, gauntlets, bows, muskets): the server casts
//! their projectile. A retail client sends no hit request for them, only its inputs (Observed:
//! the fire staff and bow capture holds 293 hits and no client message but inputs around them),
//! and the projectiles are server data: the attack's `CAGE-RangedAttack` clip or its spell
//! (`SpellData`), the ranged attack database's range and radius, the projectile slice's flight
//! ([`nw_content::player_attacks`]). So an attack flies along the player's aim: the first mob on
//! its line, where the client shows it ([`super::mob_trail`]), is hit once the projectile got
//! there.
//!
//! **Level stops.** A solid of the level on the way stops the shot there ([`LevelStop`]): it
//! meets no body behind it, and its projectile entity names the level entity of the solid as its
//! `collidedWithGDEId`, with no hit volume. Observed (`opr_que_and_lost`, projectile states of
//! class 16): 940 states of shots on the OPR Vertical outer perimeter wall `d2667a566f022663` (a
//! capital, [`nw_world::collision::BodyEntity`]) send children 0, 7 and 9 and no child 8; a hit of
//! the world (a solid of no entity) sends 0 and 9 only (projectile study 2026-11-11). A turret's
//! shot names the same id as its 2720 target with result `ff` (helpers B15 and B19). Inferred: the
//! shot's way to the solid is the straight line from its muzzle to where it ends (the body it
//! meets, else the end of its reach with its fall), and a splash meets the bodies around the
//! solid's point.
//!
//! **Crosshair.** A shot flies from the shooter toward the point under the crosshair: the first
//! body or solid of the level that the camera's look meets, else the end of the shot's range on
//! that look ([`SimWorld::crosshair_point`]). Observed (`bowaim`, 1,195 retail ledgers, own
//! arrows of `Bow/Basic` to `Bow/Basic_Plus_Heavy`): of 2,673 arrows that hit a mob 3 m or more
//! away, the spawn velocity was 0.42 degrees (median) off the line to the point of the camera's
//! look nearest the mob, and 1.80 degrees off the camera's own angles; the arrow flew straight
//! at that point (0.06 to 0.29 degrees, median per 10 m of distance, with no climb to make up
//! for its fall). An example: `20261004-175416-488` 601,916 ms, the camera looked down 0.125 rad
//! and the arrow flew down 0.091 rad to the mob it hit 5.5 m away. No retail input carried an
//! aim point (row 3) with an own arrow (0 of 9,770). Before, a shot without an aim point flew
//! along the camera's angles from the middle of the body, 1.6 to 1.8 m under the camera: aimed
//! at a boar 30 m away, it passed 1.2 to 1.4 m under its feet (live 2026-11-19, two shots at
//! 17:35:43 and 17:35:46 with the camera's look 0.03 to 0.14 m beside the boar), and the old
//! rule met 2,245 of 2,876 of those retail hits, the new one 2,568.

use bevy_ecs::entity::Entity;
use nw_bus::ConnectionRef;
use nw_content::player_attacks::Flight;
use nw_sim_core::{CameraView, Position};
use nw_sim_core::camera_check::MAX_BOOM_M;

use super::area_blockers::area_reaches;
use super::attack::{Aim, Pace};
use super::hit_shape::PLAYER_CAPSULE;
use super::mob_timeline::yaw_toward;
use super::turrets::{GROUND_STEP_M, body_on_line, point_on};
use super::{Player, SimWorld};
use crate::combat::{AttackOutcome, AttackRefusal};
use crate::mobs::{Capsule, spawn_index};

/// Milliseconds per second.
const MS_PER_SECOND: f32 = 1_000.0;
/// The radius of the crosshair's look: a line (Inferred: the client's camera ray; no retail
/// value).
const CROSSHAIR_RAY_RADIUS_M: f32 = 0.0;
/// The top share of a body's height that is its head (Inferred: a 1.8 m body's head is about
/// 0.27 m; the retail head volumes hang on the skeleton's head joint, which the server does not
/// animate).
const HEAD_SHARE: f32 = 0.15;

/// How a projectile or hit scan of one attack meets bodies.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Shot {
    /// `m_maxRange`.
    range_m: f32,
    /// `m_projectileRadius`; 0 for a hit scan.
    radius_m: f32,
    /// How it flies; `None` for a hit scan, which is there at once.
    flight: Option<Flight>,
    /// The radius around the body it meets in which every mob is hit; 0: that body only.
    splash_m: f32,
}

impl Shot {
    /// A projectile of `range_m` and `radius_m` that flies as `flight`
    /// ([`AttackHit::Projectile`]).
    pub(super) const fn projectile(range_m: f32, radius_m: f32, flight: Flight) -> Self {
        Self {
            range_m,
            radius_m,
            flight: Some(flight),
            splash_m: 0.0,
        }
    }

    /// A hit scan of `range_m` ([`AttackHit::HitScan`]).
    pub(super) const fn hit_scan(range_m: f32) -> Self {
        Self {
            range_m,
            radius_m: 0.0,
            flight: None,
            splash_m: 0.0,
        }
    }

    /// How far it goes when it meets nothing, and when it ends there (seconds): its range, or
    /// where its flight's lifetime ends before it.
    pub(super) fn end(&self) -> (f32, f32) {
        match &self.flight {
            None => (self.range_m, 0.0),
            Some(flight) => {
                let distance_m = self.range_m.min(flight.distance_at(flight.lifetime_s));
                let time_s = flight.time_to(distance_m).unwrap_or(flight.lifetime_s);
                (distance_m, time_s)
            }
        }
    }

    /// The shot, hitting every mob within `splash_m` of the body it meets.
    pub(super) const fn with_splash(self, splash_m: f32) -> Self {
        Self { splash_m, ..self }
    }
}

/// What a shot does to the mobs it hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ShotHit<'a> {
    /// The `DamageData` row of the hit; `None` for a spell of status effects alone, which hurts
    /// no one.
    pub(super) damage_id: Option<&'a str>,
    /// The status effects it puts on a mob it hurts, with the number of the player they come
    /// from (an ability spell's `StatusEffects`).
    pub(super) effects: Option<(&'a [String], u64)>,
    /// It meets the head of the mob it flies to ([`meets_head`]).
    pub(super) headshot: bool,
}

impl<'a> ShotHit<'a> {
    /// A hit of the row `damage_id` and nothing more.
    pub(super) const fn plain(damage_id: &'a str) -> Self {
        Self {
            damage_id: Some(damage_id),
            effects: None,
            headshot: false,
        }
    }
}

/// Where a shot meets the level's solids first ([`SimWorld::level_stop`], module doc **Level
/// stops**).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LevelStop {
    /// Where it meets the solid.
    pub(super) at: Position,
    /// How far from where it left, in the ground plane (the distance of its flight).
    pub(super) along_m: f32,
    /// The GDE id of the level entity whose solid it is; `None` for a solid of no entity.
    pub(super) entity: Option<u64>,
}

/// Where a shot ends ([`SimWorld::shot_stop`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum ShotEnd {
    /// On the body `target`, after `flight_s` seconds.
    Body { target: u64, flight_s: f32 },
    /// On a solid of the level, after `flight_s` seconds.
    Level { stop: LevelStop, flight_s: f32 },
    /// Nowhere within its reach.
    Free,
}

/// What a projectile flies to.
#[derive(Debug, Clone, Copy, PartialEq)]
enum FlightEnd {
    /// The mob or PvP foe of this number.
    Body(u64),
    /// A solid of the level.
    Level(LevelStop),
}

/// A projectile on its way to what it hits.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ProjectileFlight {
    attacker: ConnectionRef,
    end: FlightEnd,
    /// [`ShotHit::damage_id`].
    damage_id: Option<String>,
    /// When it gets there.
    land_ms: u64,
    /// [`Shot::with_splash`].
    splash_m: f32,
    /// [`ShotHit::effects`].
    effects: Option<(Vec<String>, u64)>,
    /// [`ShotHit::headshot`].
    headshot: bool,
    /// The slot key of its projectile entity ([`super::shot_entity`]), when it has one.
    entity: Option<u64>,
    /// Undying: the shot, the shooter's place and the aim of a flight to a body ([`impact_on`]).
    line: Option<(Shot, Position, AimLine)>,
}

impl ProjectileFlight {
    /// Undying: the player that shot it, for a sim border that waits for its landing.
    pub(super) const fn attacker(&self) -> &ConnectionRef {
        &self.attacker
    }
}

/// A flight of `flight_s` seconds in whole milliseconds.
pub(super) fn flight_ms(flight_s: f32) -> u64 {
    // A flight of at most its lifetime, a few seconds.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a flight of at most a few seconds"
    )]
    let flight_ms = (flight_s.max(0.0) * MS_PER_SECOND) as u64;
    flight_ms
}

/// Where an attack is aimed: the camera's yaw and pitch (the input's view angles; a positive
/// pitch looks down, Observed: the retail `lookDir` z is `-sin(pitch)`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct AimLine {
    pub(super) yaw: f32,
    pub(super) pitch: f32,
}

/// Half of a height.
const HALF: f32 = 0.5;

impl AimLine {
    /// The line of a shot from a shooter standing at `from`: to the point under the crosshair
    /// `point` (the aim point of the client's input) when the input sent one, else along the
    /// camera's `yaw` and `pitch`; `None` without a yaw or a pitch. The camera stands over the
    /// shooter's shoulder, so its angles from the shooter's own place pass beside or under the
    /// body under the crosshair (live 2026-11-10: 13 of 69 life staff casts met no mob, with
    /// the crosshair on it); the line to the point leaves the middle of the shooter's body.
    pub(super) fn of(
        from: Position,
        point: Option<Position>,
        yaw: Option<f32>,
        pitch: Option<f32>,
    ) -> Option<Self> {
        point
            .and_then(|point| {
                let along_m = from.horizontal_distance(point);
                let rise_m = point.z - (from.z + PLAYER_CAPSULE.height_m * HALF);
                (along_m > f32::EPSILON).then(|| Self {
                    yaw: yaw_toward(from, point),
                    pitch: -(rise_m / along_m).atan(),
                })
            })
            .or_else(|| {
                Some(Self {
                    yaw: yaw?,
                    pitch: pitch?,
                })
            })
    }
}

/// Where `shot` from a shooter standing at `from` along `aim` passes a body at `at`: how far
/// along its line (m), how far beside it (m), how long it flies there (s) and how far its line
/// rose from where it left the shooter (m; below 0 it sank); `None` behind the shooter or
/// beyond its flight. It climbs or sinks with the aim's pitch and falls by its gravity.
fn line_at(
    shot: &Shot,
    from: Position,
    aim: AimLine,
    at: Position,
) -> Option<(f32, f32, f32, f32)> {
    let yaw = aim.yaw;
    // Yaw 0 faces +y; yaw grows toward -x (see `yaw_toward`).
    let (east, north) = (-yaw.sin(), yaw.cos());
    let (dx, dy) = (at.x - from.x, at.y - from.y);
    let along = dx * east + dy * north;
    if along < 0.0 {
        return None;
    }
    let aside = (dx * north - dy * east).abs();
    let (time_s, drop_m) = match &shot.flight {
        Some(flight) => {
            let time_s = flight.time_to(along)?;
            (time_s, flight.drop_at(time_s))
        }
        None => (0.0, 0.0),
    };
    Some((along, aside, time_s, along * (-aim.pitch).tan() - drop_m))
}

/// The point `along_m` metres (in the ground plane) along the line of `shot` that leaves
/// `muzzle` along `aim`: it climbs or sinks with the aim's pitch and falls by its gravity until
/// then ([`line_at`]).
fn point_along(shot: &Shot, muzzle: Position, aim: AimLine, along_m: f32) -> Position {
    let (east, north) = (-aim.yaw.sin(), aim.yaw.cos());
    let drop_m = shot.flight.as_ref().map_or(0.0, |flight| {
        flight.drop_at(flight.time_to(along_m).unwrap_or(flight.lifetime_s))
    });
    Position {
        x: muzzle.x + east * along_m,
        y: muzzle.y + north * along_m,
        z: muzzle.z + along_m * (-aim.pitch).tan() - drop_m,
    }
}

/// Undying (T116): how far a chord of a falling path may sag under it, m (our choice: 1 cm).
const PATH_SAG_M: f32 = 0.01;

/// Undying (T116): the longest chord of the path of a shot of `flight` that sags at most
/// [`PATH_SAG_M`] under it (a chord of length `c` of a fall under `g` at speed `v` sags
/// `g c^2 / 8 v^2`; at its base speed, its slowest): 9.0 m for the bow's arrow, 22.6 m for the
/// musket's ball; `None` for a flight of no gravity, whose path is straight.
fn path_chord_m(flight: &Flight) -> Option<f32> {
    const EIGHT: f32 = 8.0;
    (flight.gravity_mps2 > 0.0)
        .then(|| (EIGHT * PATH_SAG_M / flight.gravity_mps2).sqrt() * flight.base_speed_mps.max(1.0))
}

/// How long `shot` flies to `along_m` metres (in the ground plane): 0 for a hit scan; the end of
/// its lifetime when its flight does not get that far.
fn flight_time_to(shot: &Shot, along_m: f32) -> f32 {
    shot.flight.as_ref().map_or(0.0, |flight| {
        flight.time_to(along_m).unwrap_or(flight.lifetime_s)
    })
}

/// Undying (T116): `line` from a shooter standing at `from` to `point`, raised by the fall of
/// `shot` at the point ([`line_at`]: the fall counts by the time to its distance in the ground
/// plane), so its path, its level stops and its impact meet the point under the crosshair.
/// Before, the line led straight at the point and the shot fell under it: the bow's arrow
/// (9.8 m/s^2) 0.19 m at 20 m, 1.13 m at 50 m, and on flat ground at 50 m it met the terrain
/// 10 m short. Unchanged for a hit scan, a shot of no gravity, a point beyond the flight.
fn lifted(shot: &Shot, from: Position, point: Position, line: AimLine) -> AimLine {
    let Some(flight) = shot.flight.as_ref().filter(|flight| flight.gravity_mps2 > 0.0) else {
        return line;
    };
    let muzzle = muzzle_of(from);
    let along_m = muzzle.horizontal_distance(point);
    if along_m <= f32::EPSILON {
        return line;
    }
    let Some(time_s) = flight.time_to(along_m) else {
        return line;
    };
    let rise_m = point.z - muzzle.z + flight.drop_at(time_s);
    AimLine {
        pitch: -(rise_m / along_m).atan(),
        ..line
    }
}

/// Undying (T116): how far along the camera ray a falling shot is raised for when the server
/// knows nothing under the crosshair, m (our choice: 20 m keeps the arrow within 5 cm of the ray
/// from 3 to 10 m, 0.26 degree under it at 30 m and 0.95 degree under at 60 m; 25 m passed 7 cm
/// over it at 10 m). `!aim lift` changes it live.
pub(super) const DEFAULT_LIFT_M: f32 = 20.0;

/// Undying (T116): the live offsets of player shots along the camera ray (`!aim`,
/// [`super::gm_chat`]): the origin moved right, up and ahead of the point of the ray abreast of
/// the muzzle, the direction turned right and up, and the distance a shot is raised for when
/// nothing known is under the crosshair. For the owner to dial in on screen; the values are
/// logged on every change, to be baked into constants.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct AimTuning {
    pub(super) side_m: f32,
    pub(super) up_m: f32,
    pub(super) fwd_m: f32,
    pub(super) lift_m: f32,
    pub(super) yaw_deg: f32,
    pub(super) pitch_deg: f32,
}

impl Default for AimTuning {
    fn default() -> Self {
        Self {
            side_m: 0.0,
            up_m: 0.0,
            fwd_m: 0.0,
            lift_m: DEFAULT_LIFT_M,
            yaw_deg: 0.0,
            pitch_deg: 0.0,
        }
    }
}

/// Undying (T116): a shot of `shot` along the ray of a camera at `camera` looking along `look`,
/// for a shooter whose muzzle is at `muzzle`: it leaves the point of the ray abreast of the
/// muzzle (the foot of the perpendicular from the muzzle; never behind the camera) and flies
/// along the look, raised by its fall at `known` (the point under the crosshair the server knows)
/// or at the tuning's default distance ([`lifted`]); `tuning` moves the origin and turns the
/// direction. Gives the place to hand the shot functions (its [`muzzle_of`] is the origin), the
/// line and the distance raised for. A shot of no gravity flies exactly along the ray. The
/// projectile entity has one start (child 0) and one velocity (child 2): the arrow shows leaving
/// the ray, about 0.5 m right of the bow hand.
pub(super) fn camera_ray_shot(
    shot: &Shot,
    muzzle: Position,
    (camera, look): (Position, AimLine),
    known: Option<Position>,
    tuning: AimTuning,
) -> (Position, AimLine, f32) {
    let ahead = point_on(camera, look, 1.0);
    let depth_m = ((muzzle.x - camera.x) * (ahead.x - camera.x)
        + (muzzle.y - camera.y) * (ahead.y - camera.y)
        + (muzzle.z - camera.z) * (ahead.z - camera.z))
        .max(0.0);
    let abreast = point_on(camera, look, depth_m);
    let (east, north) = (-look.yaw.sin(), look.yaw.cos());
    let origin = Position {
        x: abreast.x + tuning.side_m * north + tuning.fwd_m * east,
        y: abreast.y - tuning.side_m * east + tuning.fwd_m * north,
        z: abreast.z + tuning.up_m,
    };
    let place = Position {
        z: origin.z - PLAYER_CAPSULE.height_m * HALF,
        ..origin
    };
    // Yaw grows to the west (left); a positive pitch looks down.
    let flight = AimLine {
        yaw: look.yaw - tuning.yaw_deg.to_radians(),
        pitch: look.pitch - tuning.pitch_deg.to_radians(),
    };
    let lift_m = known.map_or(tuning.lift_m, |point| {
        let (dx, dy, dz) = (point.x - origin.x, point.y - origin.y, point.z - origin.z);
        (dx * dx + dy * dy + dz * dz).sqrt()
    });
    let line = lifted(shot, place, point_on(origin, flight, lift_m), flight);
    (place, line, lift_m)
}

/// The place a shot leaves from a shooter standing at `from`: the middle of its body.
pub(super) fn muzzle_of(from: Position) -> Position {
    Position {
        z: from.z + PLAYER_CAPSULE.height_m * HALF,
        ..from
    }
}

/// Undying: how high over its feet a player's shot leaves, m: the player skeleton's
/// `aim_direction` joint, the `m_aimJoint` of 295 of the 323 attacks of
/// `rangedattackdatabase.radb`, stands 1.433 m up in the bind pose of `player_male.chr` and
/// `player_female.chr` (build 25810808; `Head` 1.613 m, `Neck` 1.494 m). Before, a shot left
/// the middle of the body, 1.0 m up. Unknown: how far the aim pose moves the joint.
pub(super) const AIM_JOINT_RISE_M: f32 = 1.433;
/// Undying: how far ahead of the body's axis the `aim_direction` joint stands, m (the same bind
/// pose: 0.253 m forward, on the axis).
pub(super) const AIM_JOINT_AHEAD_M: f32 = 0.253;
/// Undying: how far the client's body that the camera shows may stand from the server's and still
/// be where a shot leaves, m (our choice: the keys-only body of a held aim erred 1.4 m at the
/// 90th percentile in the 2026-11-18 replay; a camera farther off is not on the body's boom).
pub(super) const CAMERA_BODY_TRUST_M: f32 = 3.0;
/// Undying: halvings of the step a shot's path enters the terrain in (0.5 m over 2^8 is 2 mm).
const TERRAIN_HALVINGS: u32 = 8;

/// Undying: the place to hand the shot functions for a player whose body stands at `body` and
/// fires along `yaw`: [`muzzle_of`] takes it to the `aim_direction` joint
/// ([`AIM_JOINT_RISE_M`], [`AIM_JOINT_AHEAD_M`]), so the line, its level stops, its head test and
/// its projectile entity all leave from the joint.
pub(super) fn shot_place(body: Position, yaw: Option<f32>) -> Position {
    let (east, north) = yaw.map_or((0.0, 0.0), |yaw| (-yaw.sin(), yaw.cos()));
    Position {
        x: body.x + east * AIM_JOINT_AHEAD_M,
        y: body.y + north * AIM_JOINT_AHEAD_M,
        z: body.z + AIM_JOINT_RISE_M - PLAYER_CAPSULE.height_m * HALF,
    }
}

/// Undying: where the client's body stands under its camera `view`, from the server's body at
/// `server_at` moving at `velocity`: the camera sits on a boom behind the body's shoulder
/// ([`CameraView::body`]), so the body is on the camera's line; the server's body is taken onto
/// that line (its distance along the view gives the boom). The client's own place differs from
/// the server's across the view, where a shot's start shows, and while a bow or a gun aims the
/// server moves the body by its keys alone (`world.rs` `aim_camera_hold`: 1.38 m off at the
/// median in the 2026-11-18 replay of moving aims). The server's body when there is no camera,
/// no line in the ground plane, or the line's body stands more than [`CAMERA_BODY_TRUST_M`] off.
pub(super) fn body_under_camera(
    server_at: Position,
    view: Option<CameraView>,
    velocity: [f32; 2],
) -> Position {
    let Some(view) = view else {
        return server_at;
    };
    let base = view.body(0.0, velocity);
    let step = view.body(1.0, velocity);
    let ray = [step.x - base.x, step.y - base.y];
    let level = ray[0] * ray[0] + ray[1] * ray[1];
    if level <= f32::EPSILON {
        return server_at;
    }
    let boom_m = (((server_at.x - base.x) * ray[0] + (server_at.y - base.y) * ray[1]) / level)
        .clamp(0.0, MAX_BOOM_M);
    let body = view.body(boom_m, velocity);
    let off_m = body.horizontal_distance(server_at).max((body.z - server_at.z).abs());
    if off_m > CAMERA_BODY_TRUST_M {
        return server_at;
    }
    body
}

/// Undying: where a shot from a shooter at `from` along `aim` meets a body standing at `at`: at
/// the height its line passes the body, within the body. Before, every hit showed in the middle
/// of the body, wherever the shot flew.
pub(super) fn impact_on(shot: &Shot, (from, aim): (Position, AimLine), at: Position) -> Position {
    let muzzle = muzzle_of(from);
    let passes = point_along(shot, muzzle, aim, muzzle.horizontal_distance(at));
    Position {
        z: passes.z.clamp(at.z, at.z + PLAYER_CAPSULE.height_m),
        ..at
    }
}

/// The first body of `bodies` (mob, place, capsule) that `shot` from a shooter standing at `from`
/// along `aim` meets, with how long it flies to it (seconds); `None` when it meets none. It meets
/// a body whose edge is within its range and its radius of its line, before its flight ends,
/// while it is level with the body: it leaves within the shooter's body height ([`line_at`]).
pub(super) fn first_on_line(
    shot: &Shot,
    from: Position,
    aim: AimLine,
    bodies: &[(u64, Position, Capsule)],
) -> Option<(u64, f32)> {
    bodies
        .iter()
        .filter_map(|(mob, at, body)| {
            let (along, aside, time_s, rise_m) = line_at(shot, from, aim, *at)?;
            if along > shot.range_m + body.radius_m || aside > shot.radius_m + body.radius_m {
                return None;
            }
            let low = from.z + rise_m - shot.radius_m;
            let high = from.z + PLAYER_CAPSULE.height_m + rise_m + shot.radius_m;
            let level = low < at.z + body.height_m && at.z < high;
            level.then_some((*mob, along, time_s))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(mob, _, time_s)| (mob, time_s))
}

/// Whether `shot` from `from` along `aim` meets mob `target` of `bodies` on its head: its
/// line, which leaves the middle of the shooter's body, passes in the top [`HEAD_SHARE`] of the
/// body.
pub(super) fn meets_head(
    shot: &Shot,
    (from, aim): (Position, AimLine),
    target: u64,
    bodies: &[(u64, Position, Capsule)],
) -> bool {
    bodies
        .iter()
        .find(|(mob, _, _)| *mob == target)
        .is_some_and(|(_, at, body)| {
            line_at(shot, from, aim, *at).is_some_and(|(_, _, _, rise_m)| {
                let height = from.z + PLAYER_CAPSULE.height_m * HALF + rise_m;
                height >= at.z + body.height_m * (1.0 - HEAD_SHARE)
            })
        })
}

impl SimWorld {
    /// The player of `attacker` at `position` fires `shot` of the attack whose hit is `hit` at
    /// `now_ms`, along `aim`. The mob it meets of `places` is hit when the shot gets there
    /// ([`SimWorld::projectile_flights_due`]).
    pub(super) fn cast(
        &mut self,
        attacker: &ConnectionRef,
        (shot, hit): (Shot, ShotHit<'_>),
        (position, aim): (Position, AimLine),
        places: &[(u64, Position, Capsule)],
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let met = first_on_line(&shot, position, aim, places);
        let end = self.shot_stop(&shot, (position, aim), met, places);
        tracing::debug!(attacker = ?attacker, damage_id = ?hit.damage_id, ?aim, end = ?end, "player cast");
        let entity = self.shot_entity_of(attacker, &shot, &hit, (position, aim), now_ms);
        match end {
            ShotEnd::Body { target, flight_s } => {
                let headshot = meets_head(&shot, (position, aim), target, places);
                self.launch(
                    attacker,
                    (shot, ShotHit { headshot, ..hit }),
                    (target, entity),
                    (flight_s, (position, aim)),
                    now_ms,
                );
                Vec::new()
            }
            ShotEnd::Level { stop, flight_s } => {
                self.launch_to_level(attacker, (shot, hit), (stop, entity), flight_s, now_ms);
                vec![Ok(AttackOutcome::Missed)]
            }
            ShotEnd::Free => vec![Ok(AttackOutcome::Missed)],
        }
    }

    /// The first solid of the level on the straight line from `from` to `to` (module doc
    /// **Level stops**); `None` when the line meets none.
    pub(super) fn level_stop(&self, from: Position, to: Position) -> Option<LevelStop> {
        let (at, entity) = self.ground.first_solid(from, to)?;
        Some(LevelStop {
            at,
            along_m: from.horizontal_distance(at),
            entity,
        })
    }

    /// Undying (T116): the first solid of the level on the path of `shot` from `muzzle` along
    /// `aim`, up to `way_m` in the ground plane ([`point_along`]): chord by chord of
    /// [`path_chord_m`] for a falling shot, one straight line for a shot of no gravity. Before,
    /// one chord from the muzzle to the path's end, which sags under the path: an arrow aimed at
    /// a wall 12.8 m out stopped 0.43 m under the crosshair (live 2026-12-03 17:02:58; the
    /// owner's `!aim up 0.5` lifted it back at that distance only).
    fn path_stop(
        &self,
        shot: &Shot,
        (muzzle, aim): (Position, AimLine),
        way_m: f32,
    ) -> Option<LevelStop> {
        let Some(chord_m) = shot.flight.as_ref().and_then(path_chord_m) else {
            return self.level_stop(muzzle, point_along(shot, muzzle, aim, way_m));
        };
        let mut from = muzzle;
        let mut along_m = 0.0;
        while along_m < way_m {
            along_m = (along_m + chord_m).min(way_m);
            let to = point_along(shot, muzzle, aim, along_m);
            if let Some((at, entity)) = self.ground.first_solid(from, to) {
                return Some(LevelStop {
                    at,
                    along_m: muzzle.horizontal_distance(at),
                    entity,
                });
            }
            from = to;
        }
        None
    }

    /// Where `shot` from a shooter standing at `position` along `aim` ends: on the body `met`
    /// ([`first_on_line`] of `places`) unless a solid of the level stands on the way to it,
    /// else on the first solid within its reach (module doc **Level stops**).
    pub(super) fn shot_stop(
        &self,
        shot: &Shot,
        (position, aim): (Position, AimLine),
        met: Option<(u64, f32)>,
        places: &[(u64, Position, Capsule)],
    ) -> ShotEnd {
        let muzzle = muzzle_of(position);
        // The shot flies along its own line ([`point_along`]) up to the body it met, or to the
        // end of its reach: a solid of the level on that way stops it first.
        let body = met.and_then(|(target, flight_s)| {
            places
                .iter()
                .find(|(number, _, _)| *number == target)
                .map(|(_, at, capsule)| {
                    (target, flight_s, muzzle.horizontal_distance(*at), capsule.radius_m)
                })
        });
        let way_m = body.map_or(shot.end().0, |(_, _, along_m, _)| along_m);
        let solid = self.path_stop(shot, (muzzle, aim), way_m);
        // Undying: so does the terrain, up to the edge of the body it met (T123). The terrain
        // has no solid ([`nw_sim_core::Ground::first_solid`] of the height map is none), so a
        // shot into the ground met nothing: no impact showed, and the arrow flew on under it.
        let terrain_way_m = body.map_or(way_m, |(_, _, along_m, radius_m)| {
            (along_m - radius_m).max(0.0)
        });
        let terrain = self
            .terrain_entry(terrain_way_m, |along_m| {
                point_along(shot, muzzle, aim, along_m)
            })
            .map(|along_m| LevelStop {
                at: point_along(shot, muzzle, aim, along_m),
                along_m,
                entity: None,
            });
        let first = match (solid, terrain) {
            (Some(solid), Some(terrain)) => Some(if solid.along_m <= terrain.along_m {
                solid
            } else {
                terrain
            }),
            (one, other) => one.or(other),
        };
        if let Some(stop) = first {
            return ShotEnd::Level {
                stop,
                flight_s: flight_time_to(shot, stop.along_m),
            };
        }
        body.map_or(ShotEnd::Free, |(target, flight_s, _, _)| ShotEnd::Body {
            target,
            flight_s,
        })
    }

    /// Undying: how far along a path from 0 to `way_m` (`at` gives its point at a distance) it
    /// first goes under the terrain, to [`TERRAIN_HALVINGS`] halvings of the step it enters in;
    /// `None` when it stays over the terrain, or starts under it (Inferred: a cave or a floor of a
    /// building under the height map, where the height map is no ground).
    fn terrain_entry(&self, way_m: f32, at: impl Fn(f32) -> Position) -> Option<f32> {
        let under = |along_m: f32| {
            let point = at(along_m);
            self.ground
                .height_at(point.x, point.y)
                .is_some_and(|height| point.z <= height)
        };
        if way_m <= 0.0 || under(0.0) {
            return None;
        }
        // A way of at most a shot's range, a few hundred steps.
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a few hundred steps"
        )]
        let entry = (1..=(way_m / GROUND_STEP_M).ceil() as u32)
            .map(|step| (step as f32 * GROUND_STEP_M).min(way_m))
            .find(|along_m| under(*along_m))?;
        let (mut above_m, mut below_m) = ((entry - GROUND_STEP_M).max(0.0), entry);
        for _ in 0..TERRAIN_HALVINGS {
            let middle_m = (above_m + below_m) * HALF;
            if under(middle_m) {
                below_m = middle_m;
            } else {
                above_m = middle_m;
            }
        }
        Some(below_m)
    }

    /// Undying: where player `entity`, whose server body stands at `body`, fires a shot along
    /// `yaw` from, as the shot functions take it ([`shot_place`]): the `aim_direction` joint of
    /// the body its client's camera shows ([`body_under_camera`]). Before, a shot left the
    /// middle of the server's body (T116: shots started slightly off).
    pub(super) fn shot_from(&self, entity: Entity, body: Position, yaw: Option<f32>) -> Position {
        let client = self.world.get::<Player>(entity).map_or(body, |player| {
            let view = player
                .camera
                .zip(player.view)
                .map(|(camera, look)| CameraView::new(camera, look.yaw, look.pitch));
            body_under_camera(body, view, player.tracked.velocity())
        });
        shot_place(client, yaw)
    }

    /// Spawns the projectile entity of `shot` with the hit `hit`, which the player of
    /// `attacker` fires from `position` along `aim` at `now_ms` ([`super::shot_entity`]); gives
    /// its slot key. A hit scan and a shot of effects alone have none.
    pub(super) fn shot_entity_of(
        &mut self,
        attacker: &ConnectionRef,
        shot: &Shot,
        hit: &ShotHit<'_>,
        origin: (Position, AimLine),
        now_ms: u64,
    ) -> Option<u64> {
        shot.flight?;
        let shooter = self.by_connection.get(attacker).copied()?;
        self.spawn_shot_entity(shooter, hit.damage_id?, origin, now_ms)
    }

    /// Sends `shot` of `attacker` with the hit `hit` to `target`, which it gets to after
    /// `flight_s` from `now_ms` along `line` (the shooter's place and the aim, Undying: its
    /// impact shows where the line passes the target, [`impact_on`]); `entity` is the slot key
    /// of its projectile entity.
    pub(super) fn launch(
        &mut self,
        attacker: &ConnectionRef,
        (shot, hit): (Shot, ShotHit<'_>),
        (target, entity): (u64, Option<u64>),
        (flight_s, line): (f32, (Position, AimLine)),
        now_ms: u64,
    ) {
        self.push_flight(
            attacker,
            (shot, hit),
            (FlightEnd::Body(target), entity),
            flight_s,
            now_ms,
        );
        if let Some(flight) = self.projectile_flights.last_mut() {
            flight.line = Some((shot, line.0, line.1));
        }
    }

    /// Sends `shot` of `attacker` with the hit `hit` to the solid of the level at `stop`, which
    /// it gets to after `flight_s` from `now_ms`; `entity` is the slot key of its projectile
    /// entity. A shot with neither an entity nor a splash leaves nothing to show.
    pub(super) fn launch_to_level(
        &mut self,
        attacker: &ConnectionRef,
        (shot, hit): (Shot, ShotHit<'_>),
        (stop, entity): (LevelStop, Option<u64>),
        flight_s: f32,
        now_ms: u64,
    ) {
        if entity.is_none() && shot.splash_m <= 0.0 {
            return;
        }
        self.push_flight(
            attacker,
            (shot, hit),
            (FlightEnd::Level(stop), entity),
            flight_s,
            now_ms,
        );
    }

    fn push_flight(
        &mut self,
        attacker: &ConnectionRef,
        (shot, hit): (Shot, ShotHit<'_>),
        (end, entity): (FlightEnd, Option<u64>),
        flight_s: f32,
        now_ms: u64,
    ) {
        self.projectile_flights.push(ProjectileFlight {
            attacker: attacker.clone(),
            end,
            entity,
            damage_id: hit.damage_id.map(str::to_owned),
            land_ms: now_ms.saturating_add(flight_ms(flight_s)),
            splash_m: shot.splash_m,
            effects: hit
                .effects
                .map(|(effects, source)| (effects.to_vec(), source)),
            headshot: hit.headshot,
            line: None,
        });
    }

    /// The line of `shot` that a player standing at `from` fires with `aim` (`bodies`: the mobs
    /// and foes it can meet): along the yaw of a lock and the camera's pitch; else to the aim
    /// point of the input; else to the point under the crosshair of the input's camera
    /// ([`SimWorld::crosshair_point`], module doc **Crosshair**); else along the camera's
    /// angles. `None` without a yaw or a pitch.
    ///
    /// Undying (T116): gives the place to hand the shot functions with the line. An unlocked aim
    /// with a camera and no input aim point flies along the camera's ray
    /// ([`camera_ray_shot`]): the client flies the arrow itself from our spawn point and velocity
    /// and meets its own geometry, which the server lacks (live 2026-12-03 13:15:24, build 0019:
    /// led to a body 7.9 m out, the arrow stuck in a crate 4-5 m out 15-20 cm left of and 10 cm
    /// under the crosshair; the old line passed 24 cm left and 12 cm under the ray there).
    pub(super) fn shot_aim(
        &self,
        shot: &Shot,
        (from, aim): (Position, Aim),
        bodies: &[(u64, Position, Capsule)],
    ) -> Option<(Position, AimLine)> {
        let yaw = Self::aim_yaw(aim.lock_target, aim.facing, from, bodies);
        let unlocked = aim.lock_target.is_none();
        // Undying (T116): along the camera ray, raised for what the server knows under the
        // crosshair, else for the tuning's default distance.
        if unlocked
            && aim.point.is_none()
            && let (Some(camera), Some(view_yaw), Some(view_pitch)) =
                (aim.camera, aim.facing, aim.pitch)
        {
            let look = AimLine {
                yaw: view_yaw,
                pitch: view_pitch,
            };
            let (point, known) = self.crosshair_hit(shot, from, (camera, look), bodies);
            let (place, line, lift_m) = camera_ray_shot(
                shot,
                muzzle_of(from),
                (camera, look),
                known.then_some(point),
                self.aim_tuning,
            );
            tracing::debug!(
                muzzle = ?muzzle_of(place),
                body_muzzle = ?muzzle_of(from),
                camera = ?aim.camera,
                view_yaw = ?aim.facing,
                view_pitch = ?aim.pitch,
                lock = ?aim.lock_target,
                input_point = ?aim.point,
                point = ?Some(point),
                known,
                lift_m,
                line = ?Some(line),
                "shot aim"
            );
            return Some((place, line));
        }
        let point = aim.point.filter(|_| unlocked).or_else(|| {
            let camera = aim.camera.filter(|_| unlocked)?;
            let look = AimLine {
                yaw: aim.facing?,
                pitch: aim.pitch?,
            };
            Some(self.crosshair_point(shot, from, (camera, look), bodies))
        });
        // Undying (T116): a falling shot is raised so that its fall brings it onto the point.
        let line = AimLine::of(from, point, yaw, aim.pitch)
            .map(|line| point.map_or(line, |point| lifted(shot, from, point, line)));
        // Undying (T116): one line per shot with what the client sent (camera, view angles, aim
        // point, lock) and what the server made of it (muzzle, crosshair point, line), so a live
        // session's shots replay against the crosshair (`reports/bow/bowshots.py`).
        tracing::debug!(
            muzzle = ?muzzle_of(from),
            camera = ?aim.camera,
            view_yaw = ?aim.facing,
            view_pitch = ?aim.pitch,
            lock = ?aim.lock_target,
            input_point = ?aim.point,
            point = ?point,
            ?line,
            "shot aim"
        );
        line.map(|line| (from, line))
    }

    /// The point under the crosshair of a camera at `camera` that looks along `look`, for `shot`
    /// of a shooter standing at `from`: where the look meets the first body of `bodies` (the
    /// point of the look nearest the body's middle, [`body_on_line`]) or, before it, a solid of
    /// the level; else the end of the shot's range on the look. The look counts from the
    /// shooter's own depth on it (Inferred: a body between the camera and the shooter is not
    /// under the crosshair), and the range counts from there (Inferred: `m_maxRange` is the
    /// shot's reach from its shooter).
    pub(super) fn crosshair_point(
        &self,
        shot: &Shot,
        from: Position,
        (camera, look): (Position, AimLine),
        bodies: &[(u64, Position, Capsule)],
    ) -> Position {
        self.crosshair_hit(shot, from, (camera, look), bodies).0
    }

    /// Undying (T116): [`SimWorld::crosshair_point`], and whether the server knows what is there
    /// (a body, a solid, the terrain; not the end of the range).
    pub(super) fn crosshair_hit(
        &self,
        shot: &Shot,
        from: Position,
        (camera, look): (Position, AimLine),
        bodies: &[(u64, Position, Capsule)],
    ) -> (Position, bool) {
        let ahead = point_on(camera, look, 1.0);
        let muzzle = muzzle_of(from);
        let depth_m = ((muzzle.x - camera.x) * (ahead.x - camera.x)
            + (muzzle.y - camera.y) * (ahead.y - camera.y)
            + (muzzle.z - camera.z) * (ahead.z - camera.z))
            .max(0.0);
        let start = point_on(camera, look, depth_m);
        let body = body_on_line(start, look, (shot.range_m, CROSSHAIR_RAY_RADIUS_M), bodies);
        let reach_m = body.map_or(shot.range_m, |(_, along_m)| along_m);
        let end = point_on(start, look, reach_m);
        let solid = self.ground.first_solid(start, end).map(|(at, _)| at);
        // Undying: the terrain under the crosshair holds it too (a look at the ground met no
        // solid, and the shot flew to the end of its range under the ground).
        let terrain = self
            .terrain_entry(reach_m, |along_m| point_on(start, look, along_m))
            .map(|along_m| point_on(start, look, along_m));
        let from_start = |at: &Position| {
            let (dx, dy, dz) = (at.x - start.x, at.y - start.y, at.z - start.z);
            dx * dx + dy * dy + dz * dz
        };
        match (solid, terrain) {
            (Some(solid), Some(terrain)) => {
                if from_start(&solid) <= from_start(&terrain) {
                    (solid, true)
                } else {
                    (terrain, true)
                }
            }
            (one, other) => one.or(other).map_or((end, body.is_some()), |at| (at, true)),
        }
    }

    /// The yaw of an attack from `from` with the aim of a lock on `lock_target` (toward it when it
    /// is among `places`) or the camera yaw `facing`.
    pub(super) fn aim_yaw(
        lock_target: Option<u64>,
        facing: Option<f32>,
        from: Position,
        places: &[(u64, Position, Capsule)],
    ) -> Option<f32> {
        lock_target
            .and_then(|target| {
                places
                    .iter()
                    .find(|(mob, _, _)| *mob == target)
                    .map(|(_, at, _)| yaw_toward(from, *at))
            })
            .or(facing)
    }

    /// Lands the projectiles that got to their target (a mob, a PvP foe or a solid of the level)
    /// at `now_ms`: a splash also hits the other living mobs and foes within its radius of that
    /// target, and each one it hurts takes its effects; a projectile of effects alone puts them
    /// on each living target it reaches. One on the level hurts only by its splash.
    pub(super) fn projectile_flights_due(
        &mut self,
        now_ms: u64,
    ) -> Vec<Result<AttackOutcome, AttackRefusal>> {
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.projectile_flights)
            .into_iter()
            .partition(|flight| now_ms >= flight.land_ms);
        self.projectile_flights = later;
        let mut results = Vec::new();
        for flight in due {
            let (first, centre) = match flight.end {
                FlightEnd::Body(target) => {
                    let at = self.target_at(target);
                    // The projectile entity shows the hit where its target is now, at the
                    // height its line passes it (Undying).
                    if let Some((entity, at)) = flight.entity.zip(at) {
                        let impact = flight.line.map_or(
                            Position {
                                z: at.z + PLAYER_CAPSULE.height_m * HALF,
                                ..at
                            },
                            |(shot, from, aim)| impact_on(&shot, (from, aim), at),
                        );
                        self.shot_entity_hit(entity, target, impact, now_ms);
                    }
                    (Some(target), at)
                }
                FlightEnd::Level(stop) => {
                    if let Some(entity) = flight.entity {
                        self.shot_entity_on_level(entity, stop.entity, stop.at, now_ms);
                    }
                    (None, Some(stop.at))
                }
            };
            let splashed =
                centre.map_or_else(Vec::new, |centre| self.splashed(&flight, centre, first));
            let first = first.into_iter().map(|target| (target, true));
            for (target, paced) in first.chain(splashed.into_iter().map(|other| (other, false))) {
                let Some(damage_id) = &flight.damage_id else {
                    if let Some((effects, source)) = &flight.effects {
                        self.spell_effects_on_target(&flight.attacker, target, effects, *source);
                    }
                    continue;
                };
                // Only the target it flew to takes it on the head; the splash does not.
                let pace = Pace {
                    paced,
                    headshot: paced && flight.headshot,
                };
                // Undying (skillc): a splash pushes from its centre, the shot from the shooter.
                self.forced.origin = if paced { None } else { centre };
                let result =
                    self.hit_paced(&flight.attacker, target, damage_id, None, pace, now_ms);
                self.forced.origin = None;
                if let (Ok(AttackOutcome::Hit { target, .. }), Some((effects, source))) =
                    (&result, &flight.effects)
                {
                    self.spell_effects_on_target(&flight.attacker, *target, effects, *source);
                }
                results.push(result);
            }
        }
        results
    }

    /// The living targets within the splash of `flight` around `centre`, besides the target it
    /// flew to (`flown_to`): mobs, and the PvP foes of its attacker.
    fn splashed(
        &mut self,
        flight: &ProjectileFlight,
        centre: Position,
        flown_to: Option<u64>,
    ) -> Vec<u64> {
        if flight.splash_m <= 0.0 {
            return Vec::new();
        }
        let foes = self
            .by_connection
            .get(&flight.attacker)
            .copied()
            .map_or_else(Vec::new, |attacker| self.foe_places(attacker));
        // Undying (T476): not through a closed barrier or gate, nor far over or under it.
        let walls = self.closed_walls();
        let mobs = self
            .mob_states()
            .filter(|(_, _, state)| state.health > 0)
            .map(|(mob, at, _)| (mob, at));
        mobs.chain(foes.into_iter().map(|(foe, at, _)| (foe, at)))
            .filter(|(other, at)| {
                Some(*other) != flown_to && area_reaches(&walls, centre, flight.splash_m, *at)
            })
            .map(|(other, _)| other)
            .collect()
    }

    /// Puts the spell `effects` of player `source`, whose connection is `attacker`, on the
    /// living target `target` of its attack: a mob, or a player.
    pub(super) fn spell_effects_on_target(
        &mut self,
        attacker: &ConnectionRef,
        target: u64,
        effects: &[String],
        source: u64,
    ) {
        if spawn_index(target).is_some() {
            let alive = self
                .mob_states()
                .any(|(mob, _, state)| mob == target && state.health > 0);
            if alive {
                self.spell_effects_on_mob(target, effects, source, false);
            }
            return;
        }
        let Some(entity) = self.player_by_number(target) else {
            return;
        };
        let hit_amount = self
            .by_connection
            .get(attacker)
            .copied()
            .map_or(0.0, |caster| self.spell_heal_base(caster));
        self.spell_effects_on_player(entity, effects, (source, hit_amount), false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FROM: Position = Position {
        x: 100.0,
        y: 100.0,
        z: 20.0,
    };
    const BODY: Capsule = Capsule {
        radius_m: 0.5,
        height_m: 1.8,
    };
    const NORTH: AimLine = AimLine {
        yaw: 0.0,
        pitch: 0.0,
    };
    /// The ice gauntlet's light bolt (`IceMagic` / `Primary`: 50 m, radius 0.15;
    /// `icemagic_primary_proj`: 100 m/s, 25 more over 1 s, no gravity, 0.5 s).
    const BOLT: Shot = Shot::projectile(
        50.0,
        0.15,
        Flight {
            base_speed_mps: 100.0,
            extra_speed_mps: 25.0,
            time_for_max_speed_s: 1.0,
            gravity_mps2: 0.0,
            lifetime_s: 0.5,
        },
    );
    /// The bow's hip shot (`Bow` / `Basic`: 100 m, radius 0.15; `basic_arrow`: gravity 9.8, 10 s).
    const ARROW: Shot = Shot::projectile(
        100.0,
        0.15,
        Flight {
            base_speed_mps: 100.0,
            extra_speed_mps: 25.0,
            time_for_max_speed_s: 1.0,
            gravity_mps2: 9.8,
            lifetime_s: 10.0,
        },
    );

    fn at(dx: f32, dy: f32) -> Position {
        Position {
            x: FROM.x + dx,
            y: FROM.y + dy,
            ..FROM
        }
    }

    #[test]
    fn a_projectile_meets_the_first_body_on_its_line() {
        let bodies = [
            (1, at(0.0, 15.0), BODY),
            (2, at(0.3, 8.0), BODY),
            (3, at(3.0, 5.0), BODY),
            (4, at(0.0, -5.0), BODY),
        ];
        assert_eq!(
            first_on_line(&BOLT, FROM, NORTH, &bodies).map(|(mob, _)| mob),
            Some(2),
            "the nearer one on the line; not the one aside nor behind"
        );
        let east = [(7, at(10.0, 0.0), BODY)];
        let yaw_east = AimLine {
            yaw: yaw_toward(FROM, at(10.0, 0.0)),
            pitch: 0.0,
        };
        assert_eq!(
            first_on_line(&BOLT, FROM, yaw_east, &east).map(|(mob, _)| mob),
            Some(7),
            "the yaw convention of yaw_toward"
        );
    }

    #[test]
    fn a_bolt_in_the_top_of_a_body_is_a_head_shot() {
        // The bolt's line leaves 0.9 m over the shooter's feet and stays level: on a body whose
        // feet are 0.72 m lower it passes in the top 0.27 m; on a level body, at its middle.
        let low = Position {
            z: FROM.z - 0.72,
            ..at(0.0, 20.0)
        };
        let head = [(1, low, BODY)];
        assert_eq!(
            first_on_line(&BOLT, FROM, NORTH, &head).map(|(mob, _)| mob),
            Some(1)
        );
        assert!(meets_head(&BOLT, (FROM, NORTH), 1, &head));
        let level = [(1, at(0.0, 20.0), BODY)];
        assert!(!meets_head(&BOLT, (FROM, NORTH), 1, &level));
        assert!(!meets_head(&BOLT, (FROM, NORTH), 2, &head), "no such mob");
    }

    #[test]
    fn a_projectile_flies_until_its_lifetime_ends() {
        // 0.5 s of the bolt: 50 m plus 3.125 m of its gained speed.
        let (_, time_s) =
            first_on_line(&BOLT, FROM, NORTH, &[(1, at(0.0, 40.0), BODY)]).expect("in reach");
        // 100 t + 12.5 t^2 = 40: t = 0.382 s.
        assert!((time_s - 0.382).abs() < 0.002, "{time_s}");
        assert_eq!(
            first_on_line(&BOLT, FROM, NORTH, &[(1, at(0.0, 54.0), BODY)]),
            None,
            "beyond its flight"
        );
    }

    #[test]
    fn a_falling_projectile_passes_under_a_high_body() {
        // An arrow at 80 m flies about 0.73 s and falls about 2.6 m: aimed level it passes under
        // a level body, aimed up by 2.6 m over 80 m it meets it.
        let up = AimLine {
            yaw: 0.0,
            pitch: -(2.6_f32 / 80.0).atan(),
        };
        let level = [(1, at(0.0, 80.0), BODY)];
        assert_eq!(first_on_line(&ARROW, FROM, NORTH, &level), None);
        assert!(first_on_line(&ARROW, FROM, up, &level).is_some());
        let high = [(
            1,
            Position {
                z: FROM.z + PLAYER_CAPSULE.height_m + BODY.radius_m,
                ..at(0.0, 80.0)
            },
            BODY,
        )];
        let below = [(
            1,
            Position {
                z: FROM.z - 3.0,
                ..at(0.0, 80.0)
            },
            BODY,
        )];
        assert_eq!(first_on_line(&ARROW, FROM, up, &high), None);
        assert!(
            first_on_line(&ARROW, FROM, NORTH, &below).is_some(),
            "it fell to the body"
        );
        let bolt_below = [(
            1,
            Position {
                z: FROM.z - 3.0,
                ..at(0.0, 40.0)
            },
            BODY,
        )];
        assert_eq!(
            first_on_line(&BOLT, FROM, NORTH, &bolt_below),
            None,
            "a bolt does not fall"
        );
    }

    #[test]
    fn a_shot_flies_to_the_point_under_the_crosshair() {
        // A mob 8 m ahead whose middle is 0.9 m beside the shooter's own line of the camera's
        // yaw (the camera stands over the shoulder): the camera's angles from the shooter's
        // place pass beside it, the line to the aim point on it meets it.
        const DOWN: f32 = 0.1;
        let mob = at(0.9, 8.0);
        let bodies = [(1, mob, BODY)];
        let point = Position {
            z: mob.z + BODY.height_m * HALF,
            ..mob
        };
        let camera = AimLine::of(FROM, None, Some(0.0), Some(DOWN)).expect("angles");
        assert_eq!(first_on_line(&BOLT, FROM, camera, &bodies), None);
        let aimed = AimLine::of(FROM, Some(point), Some(0.0), Some(DOWN)).expect("point");
        assert!(first_on_line(&BOLT, FROM, aimed, &bodies).is_some());
        assert_eq!(AimLine::of(FROM, None, None, Some(DOWN)), None);
        assert_eq!(
            AimLine::of(FROM, Some(FROM), Some(0.0), Some(DOWN)),
            Some(camera)
        );
    }

    /// How far north of [`FROM`] the test wall stands, m.
    const WALL_M: f32 = 10.0;
    /// The level entity of the test wall: the capital id of the OPR Vertical outer perimeter
    /// (the retail 2720 target).
    const PERIMETER: u64 = 0xd266_7a56_6f02_2663;

    /// A flat level with one wall across the north at [`WALL_M`], a solid of [`PERIMETER`].
    struct WallGround;

    impl nw_sim_core::Ground for WallGround {
        fn height_at(&self, _x: f32, _y: f32) -> Option<f32> {
            Some(0.0)
        }

        fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
            let wall = FROM.y + WALL_M;
            let rise = to.y - from.y;
            if rise.abs() <= f32::EPSILON || (from.y - wall) * (to.y - wall) > 0.0 {
                return None;
            }
            let share = (wall - from.y) / rise;
            let at = Position {
                x: from.x + (to.x - from.x) * share,
                y: wall,
                z: from.z + (to.z - from.z) * share,
            };
            Some((at, Some(PERIMETER)))
        }
    }

    /// A world on the level of [`WallGround`].
    fn wall_world() -> SimWorld {
        use std::sync::Arc;

        use super::super::tests::{MANY, MAX_PLAYERS, settings, slot};
        use crate::combat::tests::test_combat;
        use crate::login::WorldIds;

        SimWorld::new(
            settings(MANY, MAX_PLAYERS),
            WorldIds::random(0).expect("ids"),
            Arc::new(WallGround),
            slot("sim-a"),
            test_combat(),
            Arc::default(),
        )
    }

    #[test]
    fn a_wall_of_the_level_stops_a_shot_before_the_body_behind_it() {
        let world = wall_world();
        let behind = [(1, at(0.0, 15.0), BODY)];
        let met = first_on_line(&BOLT, FROM, NORTH, &behind);
        assert!(met.is_some(), "the body is on the bolt's line");
        let ShotEnd::Level { stop, flight_s } = world.shot_stop(&BOLT, (FROM, NORTH), met, &behind)
        else {
            panic!("the wall stops the bolt");
        };
        assert_eq!(stop.entity, Some(PERIMETER));
        assert!((stop.along_m - WALL_M).abs() < 1e-3, "{stop:?}");
        assert!(
            (stop.at.z - (FROM.z + PLAYER_CAPSULE.height_m * HALF)).abs() < 1e-3,
            "the bolt leaves the middle of the shooter's body and stays level: {stop:?}"
        );
        // 100 t + 12.5 t^2 = 10: t = 0.0990 s.
        assert!((flight_s - 0.099).abs() < 0.001, "{flight_s}");
        let before = [(2, at(0.0, 8.0), BODY)];
        let met = first_on_line(&BOLT, FROM, NORTH, &before);
        assert_eq!(
            world.shot_stop(&BOLT, (FROM, NORTH), met, &before),
            ShotEnd::Body {
                target: 2,
                flight_s: met.expect("met").1
            },
            "a body before the wall takes the bolt"
        );
    }

    #[test]
    fn a_shot_that_meets_no_body_ends_on_the_wall_within_its_reach() {
        let world = wall_world();
        assert!(matches!(
            world.shot_stop(&BOLT, (FROM, NORTH), None, &[]),
            ShotEnd::Level { stop, .. } if stop.entity == Some(PERIMETER)
        ));
        let south = AimLine {
            yaw: std::f32::consts::PI,
            pitch: 0.0,
        };
        assert_eq!(
            world.shot_stop(&BOLT, (FROM, south), None, &[]),
            ShotEnd::Free,
            "away from the wall"
        );
        let short = Shot::hit_scan(WALL_M / 2.0);
        assert_eq!(
            world.shot_stop(&short, (FROM, NORTH), None, &[]),
            ShotEnd::Free,
            "the wall is beyond its reach"
        );
    }

    #[test]
    fn a_falling_shot_reaches_the_place_of_its_flight_and_its_time() {
        // The arrow at 80 m: 0.73 s and a fall of about 2.6 m.
        let muzzle = muzzle_of(FROM);
        let end = point_along(&ARROW, muzzle, NORTH, 80.0);
        assert!((end.y - (FROM.y + 80.0)).abs() < 1e-3, "{end:?}");
        assert!((muzzle.z - end.z - 2.6).abs() < 0.1, "{end:?}");
        assert!((flight_time_to(&ARROW, 80.0) - 0.73).abs() < 0.01);
        assert_eq!(flight_time_to(&Shot::hit_scan(14.0), 10.0), 0.0);
        assert_eq!(
            flight_time_to(&BOLT, 1_000.0),
            0.5,
            "a flight that does not get there ends with its lifetime"
        );
    }

    #[test]
    fn a_shot_on_the_level_with_nothing_to_show_flies_nowhere() {
        let mut world = wall_world();
        let attacker = super::super::tests::connection(1);
        let stop = LevelStop {
            at: at(0.0, WALL_M),
            along_m: WALL_M,
            entity: Some(PERIMETER),
        };
        world.launch_to_level(
            &attacker,
            (BOLT, ShotHit::plain("Test_Row")),
            (stop, None),
            0.1,
            0,
        );
        assert!(world.projectile_flights.is_empty(), "no entity, no splash");
        world.launch_to_level(
            &attacker,
            (BOLT.with_splash(3.0), ShotHit::plain("Test_Row")),
            (stop, None),
            0.1,
            0,
        );
        assert_eq!(world.projectile_flights.len(), 1, "its splash lands");
        assert!(
            world
                .projectile_flights_due(MS_PER_SECOND as u64)
                .is_empty(),
            "no body stands in the splash"
        );
        assert!(world.projectile_flights.is_empty());
    }

    /// The boar of the live 2026-11-19 shots (mob 17179883780 at 17:35:59, the server's default
    /// body).
    const LIVE_BOAR: (u64, Position, Capsule) = (
        17_179_883_780,
        Position {
            x: 7_316.661_6,
            y: 3_117.923_3,
            z: 45.786_087,
        },
        crate::mobs::DEFAULT_MOB_CAPSULE,
    );

    /// The aim of a live input: the camera's look and point, no lock, no aim point.
    fn live_aim(yaw: f32, pitch: f32, camera: Position) -> Aim {
        Aim {
            facing: Some(yaw),
            pitch: Some(pitch),
            lock_target: None,
            point: None,
            camera: Some(camera),
        }
    }

    #[test]
    fn a_shot_at_the_boar_under_the_crosshair_meets_it() {
        // Live 2026-11-19 17:35:43.74 (input 5467 of player 183, `BowAttack1`): the camera
        // 2.6 m over the feet looked 0.057 rad down at the boar 30 m away, 0.14 m beside its
        // middle and 0.05 m over its feet. Along the camera's angles from the middle of the body
        // the arrow passed 1.4 m under its feet and met nothing (`end=Free`).
        let world = wall_world();
        let body = Position {
            x: 7_302.975,
            y: 3_096.334_2,
            z: 44.907_288,
        };
        let camera = Position {
            x: 7_301.08,
            y: 3_092.295,
            z: 47.539_474,
        };
        let (yaw, pitch) = (-0.550_917_3, 0.056_706_02);
        let boar = [LIVE_BOAR];
        assert_eq!(
            first_on_line(&ARROW, body, AimLine { yaw, pitch }, &boar),
            None,
            "the camera's angles from the body pass under the boar"
        );
        let (body, aim) = world
            .shot_aim(&ARROW, (body, live_aim(yaw, pitch, camera)), &boar)
            .expect("aim");
        let met = first_on_line(&ARROW, body, aim, &boar);
        assert_eq!(met.map(|(mob, _)| mob), Some(LIVE_BOAR.0), "{aim:?}");
        assert!(matches!(
            world.shot_stop(&ARROW, (body, aim), met, &boar),
            ShotEnd::Body { target, .. } if target == LIVE_BOAR.0
        ));
        // 17:35:57.17: the look 1 m over the boar's feet; that shot met it before and still does.
        let body = Position {
            x: 7_302.792_5,
            y: 3_096.244_4,
            z: 44.914_318,
        };
        let camera = Position {
            x: 7_302.531,
            y: 3_094.860_8,
            z: 46.599_518,
        };
        let (body, aim) = world
            .shot_aim(
                &ARROW,
                (body, live_aim(-0.549_958_2, -0.006_171_383, camera)),
                &boar,
            )
            .expect("aim");
        assert_eq!(
            first_on_line(&ARROW, body, aim, &boar).map(|(mob, _)| mob),
            Some(LIVE_BOAR.0)
        );
    }

    #[test]
    fn the_crosshair_meets_the_first_body_or_solid_ahead_of_the_shooter() {
        let world = wall_world();
        // The camera 4 m behind and 1.7 m over the shooter's feet, looking level north.
        let camera = Position {
            z: FROM.z + 1.7,
            ..at(0.0, -4.0)
        };
        let look = NORTH;
        let ahead = (1, at(0.0, 6.0), BODY);
        let point = world.crosshair_point(&ARROW, FROM, (camera, look), &[ahead]);
        assert!((point.y - (FROM.y + 6.0)).abs() < 1e-3, "{point:?}");
        assert!((point.z - camera.z).abs() < 1e-3, "on the look: {point:?}");
        let behind = (2, at(0.0, -2.0), BODY);
        let point = world.crosshair_point(&ARROW, FROM, (camera, look), &[behind]);
        assert!(
            (point.y - (FROM.y + WALL_M)).abs() < 1e-3,
            "a body between the camera and the shooter is not under the crosshair; the wall is: \
             {point:?}"
        );
        let beyond = (3, at(0.0, WALL_M + 5.0), BODY);
        let point = world.crosshair_point(&ARROW, FROM, (camera, look), &[beyond]);
        assert!(
            (point.y - (FROM.y + WALL_M)).abs() < 1e-3,
            "the wall first: {point:?}"
        );
        let south = AimLine {
            yaw: std::f32::consts::PI,
            pitch: 0.0,
        };
        let camera = Position {
            z: FROM.z + 1.7,
            ..at(0.0, 4.0)
        };
        let point = world.crosshair_point(&BOLT, FROM, (camera, south), &[]);
        assert!(
            (point.y - (FROM.y - BOLT.range_m)).abs() < 1e-3,
            "nothing under it: the end of the range from the shooter: {point:?}"
        );
    }

    #[test]
    fn an_aim_without_a_camera_or_with_a_lock_keeps_its_line() {
        let world = wall_world();
        let camera = Position {
            z: FROM.z + 1.7,
            ..at(0.0, -4.0)
        };
        let bodies = [(1, at(0.0, 6.0), BODY)];
        let angles = Aim {
            camera: None,
            ..live_aim(0.0, 0.1, camera)
        };
        assert_eq!(
            world
                .shot_aim(&ARROW, (FROM, angles), &bodies)
                .map(|(_, line)| line),
            Some(AimLine {
                yaw: 0.0,
                pitch: 0.1
            })
        );
        let locked = Aim {
            lock_target: Some(1),
            ..live_aim(1.0, 0.1, camera)
        };
        assert_eq!(
            world
                .shot_aim(&ARROW, (FROM, locked), &bodies)
                .map(|(_, line)| line),
            Some(AimLine {
                yaw: 0.0,
                pitch: 0.1
            }),
            "toward the lock with the camera's pitch"
        );
        let pointed = Aim {
            point: Some(at(3.0, 6.0)),
            ..live_aim(0.0, 0.1, camera)
        };
        let (_, line) = world
            .shot_aim(&ARROW, (FROM, pointed), &bodies)
            .expect("aim");
        assert!(
            (line.yaw - yaw_toward(FROM, at(3.0, 6.0))).abs() < 1e-6,
            "the input's aim point first"
        );
        assert_eq!(
            world.shot_aim(&ARROW, (FROM, Aim::default()), &bodies),
            None
        );
    }

    /// Undying (T116): a shot leaves the `aim_direction` joint, 1.433 m up and 0.253 m ahead of
    /// the body along the shot's yaw, not the middle of the body.
    #[test]
    fn a_player_shot_leaves_its_aim_joint() {
        let east = -std::f32::consts::FRAC_PI_2;
        let muzzle = muzzle_of(shot_place(FROM, Some(east)));
        assert!((muzzle.z - (FROM.z + AIM_JOINT_RISE_M)).abs() < 1e-4, "{muzzle:?}");
        assert!((muzzle.x - (FROM.x + AIM_JOINT_AHEAD_M)).abs() < 1e-4, "{muzzle:?}");
        assert!((muzzle.y - FROM.y).abs() < 1e-4, "{muzzle:?}");
        let level = muzzle_of(shot_place(FROM, None));
        assert!((level.x - FROM.x).abs() < 1e-4 && (level.y - FROM.y).abs() < 1e-4);
    }

    /// Undying (T116): the client's body is on its camera's line; the server's body is taken
    /// onto it. A server body 1.2 m beside the client's (a held aim moves it by the keys alone)
    /// gives the client's place across the view, and keeps its own distance along it.
    #[test]
    fn a_shot_leaves_the_body_its_camera_shows() {
        const YAW: f32 = 0.4;
        const PITCH: f32 = 0.1;
        const AIM_BOOM_M: f32 = 1.0;
        let client = at(3.0, 2.0);
        let view = CameraView::of_body(client, YAW, PITCH, AIM_BOOM_M, [0.0, 0.0]);
        let (east, north) = (-YAW.sin(), YAW.cos());
        // 1.2 m to the right of the view and 0.3 m ahead along it, 0.4 m low.
        let server = Position {
            x: client.x + north * 1.2 + east * 0.3,
            y: client.y - east * 1.2 + north * 0.3,
            z: client.z - 0.4,
        };
        let body = body_under_camera(server, Some(view), [0.0, 0.0]);
        let (dx, dy) = (body.x - client.x, body.y - client.y);
        let across = dx * north - dy * east;
        let along = dx * east + dy * north;
        assert!(across.abs() < 1e-3, "across the view: {body:?}");
        assert!((along - 0.3).abs() < 1e-3, "the server's own distance along it: {body:?}");
        assert!(
            (body.z - (client.z - 0.3 * PITCH.tan())).abs() < 0.01,
            "the camera's height: {body:?}"
        );
        assert_eq!(body_under_camera(server, None, [0.0, 0.0]), server, "no camera");
        let far = Position {
            x: client.x + north * 5.0,
            y: client.y - east * 5.0,
            ..client
        };
        assert_eq!(
            body_under_camera(far, Some(view), [0.0, 0.0]),
            far,
            "a camera that is not on the body's boom"
        );
    }

    /// Undying (T123): a shot into the ground ends on the terrain, with no level entity, so its
    /// projectile shows the impact; before, the height map had no solid and the shot met nothing.
    #[test]
    fn a_shot_into_the_ground_ends_on_the_terrain() {
        let world = wall_world();
        let muzzle = muzzle_of(FROM);
        // South, down to the flat ground 15 m away.
        let down = AimLine {
            yaw: std::f32::consts::PI,
            pitch: (muzzle.z / 15.0).atan(),
        };
        let ShotEnd::Level { stop, flight_s } = world.shot_stop(&BOLT, (FROM, down), None, &[])
        else {
            panic!("the ground stops the bolt");
        };
        assert_eq!(stop.entity, None, "a hit of the world");
        assert!((stop.along_m - 15.0).abs() < 0.01, "{stop:?}");
        assert!(stop.at.z.abs() < 0.01, "{stop:?}");
        assert!(flight_s > 0.0);
        let level = AimLine {
            yaw: std::f32::consts::PI,
            pitch: 0.0,
        };
        assert_eq!(
            world.shot_stop(&BOLT, (FROM, level), None, &[]),
            ShotEnd::Free,
            "a level shot stays over the ground"
        );
        let under = Position { z: -5.0, ..FROM };
        assert_eq!(
            world.shot_stop(&BOLT, (under, down), None, &[]),
            ShotEnd::Free,
            "a shooter under the height map is not stopped by it"
        );
        // A body the line meets before the ground still takes it.
        let body = [(1, Position { z: 6.0, ..at(0.0, -10.0) }, BODY)];
        let met = first_on_line(&BOLT, FROM, down, &body);
        assert!(met.is_some());
        assert!(matches!(
            world.shot_stop(&BOLT, (FROM, down), met, &body),
            ShotEnd::Body { target: 1, .. }
        ));
    }

    /// Undying: a look at the ground holds the crosshair on the ground, not at the end of the
    /// shot's range under it.
    #[test]
    fn the_crosshair_on_the_ground_is_where_the_look_meets_it() {
        let world = wall_world();
        let camera = Position {
            z: FROM.z + 1.7,
            ..at(0.0, 4.0)
        };
        let look = AimLine {
            yaw: std::f32::consts::PI,
            pitch: (camera.z / 20.0).atan(),
        };
        let point = world.crosshair_point(&BOLT, FROM, (camera, look), &[]);
        assert!(point.z.abs() < 0.01, "on the ground: {point:?}");
        assert!((point.y - (camera.y - 20.0)).abs() < 0.05, "{point:?}");
    }

    /// Undying: a hit shows where the shot's line passes the body, not in its middle.
    #[test]
    fn a_hit_shows_where_the_line_passes_the_body() {
        let target = at(0.0, 10.0);
        let rise = AimLine {
            yaw: 0.0,
            pitch: -(0.8_f32 / 10.0).atan(),
        };
        let impact = impact_on(&BOLT, (FROM, rise), target);
        let muzzle = muzzle_of(FROM);
        assert!((impact.z - (muzzle.z + 0.8)).abs() < 0.01, "{impact:?}");
        assert_eq!((impact.x, impact.y), (target.x, target.y));
        let over = AimLine {
            yaw: 0.0,
            pitch: -(5.0_f32 / 10.0).atan(),
        };
        let impact = impact_on(&BOLT, (FROM, over), target);
        assert!(
            (impact.z - (target.z + PLAYER_CAPSULE.height_m)).abs() < 1e-3,
            "within the body: {impact:?}"
        );
    }

    #[test]
    fn a_hit_scan_is_there_at_once_within_its_range() {
        // The blunderbuss's spread (`BlunderbussPrimaryFire_Spread`: hit scan, 14 m).
        let spread = Shot::hit_scan(14.0);
        assert_eq!(
            first_on_line(&spread, FROM, NORTH, &[(1, at(0.0, 10.0), BODY)]),
            Some((1, 0.0))
        );
        assert_eq!(
            first_on_line(&spread, FROM, NORTH, &[(1, at(0.0, 15.0), BODY)]),
            None
        );
    }

    /// Undying (T116): the camera of a bow's aim over the shoulder of a body at `body` looking
    /// at `target` (retail aim boom 1.0 m, [`nw_sim_core::camera_check::SHOULDER_RIGHT_M`] to
    /// the right, [`nw_sim_core::camera_check::CAMERA_RISE_M`] over the feet), with its look.
    fn aim_camera(body: Position, target: Position) -> (Position, AimLine) {
        use nw_sim_core::camera_check::{CAMERA_RISE_M, SHOULDER_RIGHT_M};
        const AIM_BOOM_M: f32 = 1.0;
        let yaw = yaw_toward(body, target);
        let (east, north) = (-yaw.sin(), yaw.cos());
        let pivot = Position {
            x: body.x + SHOULDER_RIGHT_M * north,
            y: body.y - SHOULDER_RIGHT_M * east,
            z: body.z + CAMERA_RISE_M,
        };
        let look_at = |from: Position| {
            let along = from.horizontal_distance(target);
            AimLine {
                yaw: yaw_toward(from, target),
                pitch: -((target.z - from.z) / along).atan(),
            }
        };
        let look = look_at(pivot);
        let back = point_on(pivot, look, -AIM_BOOM_M);
        (back, look_at(back))
    }

    /// Undying (T116): the angle at `eye` between the points `a` and `b`, degrees.
    fn angle_deg(eye: Position, a: Position, b: Position) -> f32 {
        let u = [a.x - eye.x, a.y - eye.y, a.z - eye.z];
        let v = [b.x - eye.x, b.y - eye.y, b.z - eye.z];
        let dot: f32 = u.iter().zip(&v).map(|(p, q)| p * q).sum();
        let len = |w: [f32; 3]| w.iter().map(|c| c * c).sum::<f32>().sqrt();
        (dot / (len(u) * len(v))).clamp(-1.0, 1.0).acos().to_degrees()
    }

    /// Undying (T116): the radius of the bow's crosshair circle we hold a shot to, degrees (our
    /// choice, no retail value read: half a degree is 9 px of a 1080 px screen with a 60 degree
    /// view, smaller than the bow reticle's ring; the pass mark is a landing inside it).
    const CROSSHAIR_CIRCLE_DEG: f32 = 0.5;

    /// Undying (T116): a shooter strafing east at 5 m/s fires an aimed arrow (fire 33 ms after
    /// the input; the hip shot's 400 ms too) at a boar 10, 30 and 60 m north: the path the
    /// server flies, with its fall, and the impact it sends pass within the crosshair circle.
    /// Before, the arrow led straight at the point and fell under it: 1.5 degrees at 60 m.
    #[test]
    fn a_strafing_archers_arrow_lands_in_the_crosshair() {
        const STRAFE_MPS: f32 = 5.0;
        let world = wall_world();
        for distance_m in [10.0_f32, 30.0, 60.0] {
            for fire_s in [0.033_f32, 0.4] {
                let body = at(-40.0, -400.0);
                let boar = (1, at(-40.0, -400.0 + distance_m), BODY);
                let middle = Position {
                    z: boar.1.z + BODY.height_m * HALF,
                    ..boar.1
                };
                let (camera, look) = aim_camera(body, middle);
                // The body moved on before the shot left; the look stays the input's.
                let fired_from = Position {
                    x: body.x + STRAFE_MPS * fire_s,
                    ..body
                };
                let from = shot_place(fired_from, Some(look.yaw));
                let (from, aim) = world
                    .shot_aim(&ARROW, (from, live_aim(look.yaw, look.pitch, camera)), &[boar])
                    .expect("aim");
                let muzzle = muzzle_of(from);
                let passes = point_along(&ARROW, muzzle, aim, muzzle.horizontal_distance(middle));
                let off = angle_deg(camera, middle, passes);
                assert!(
                    off <= CROSSHAIR_CIRCLE_DEG,
                    "{distance_m} m, fired {fire_s} s on: {off} degrees off, {passes:?}"
                );
                let impact = impact_on(&ARROW, (from, aim), boar.1);
                let shown = angle_deg(camera, middle, impact);
                assert!(shown <= CROSSHAIR_CIRCLE_DEG, "impact {shown} degrees off");
                assert_eq!(
                    first_on_line(&ARROW, from, aim, &[boar]).map(|(mob, _)| mob),
                    Some(1)
                );
            }
        }
    }

    /// Undying (T116): an arrow at the crosshair on flat ground 30 and 50 m ahead stops on the
    /// ground at the crosshair. Before, it met the ground 3.6 m and 10 m short.
    #[test]
    fn an_arrow_at_the_ground_lands_at_the_crosshair() {
        let world = wall_world();
        for distance_m in [30.0_f32, 50.0] {
            let body = Position { z: 0.0, ..at(0.0, -5.0) };
            let spot = Position { z: 0.0, ..at(0.0, -5.0 - distance_m) };
            let (camera, look) = aim_camera(body, spot);
            let from = shot_place(body, Some(look.yaw));
            let (from, aim) = world
                .shot_aim(&ARROW, (from, live_aim(look.yaw, look.pitch, camera)), &[])
                .expect("aim");
            let ShotEnd::Level { stop, .. } = world.shot_stop(&ARROW, (from, aim), None, &[])
            else {
                panic!("the ground stops the arrow");
            };
            assert!(
                stop.at.horizontal_distance(spot) < 0.5,
                "{distance_m} m: {stop:?} against {spot:?}"
            );
        }
    }

    /// Undying (T116): a shot of no gravity (the fire staff's and the gauntlets' bolts) keeps
    /// the straight line to the point; the musket's ball (12 m/s^2 at 250 m/s) rises a little.
    #[test]
    fn only_a_falling_shot_is_raised() {
        let point = Position { z: FROM.z + 0.9, ..at(0.0, 40.0) };
        let straight = AimLine::of(FROM, Some(point), Some(0.0), Some(0.0)).expect("line");
        assert_eq!(lifted(&BOLT, FROM, point, straight), straight);
        assert_eq!(lifted(&Shot::hit_scan(14.0), FROM, point, straight), straight);
        let ball = Shot::projectile(
            125.0,
            0.1,
            Flight {
                base_speed_mps: 250.0,
                extra_speed_mps: 50.0,
                time_for_max_speed_s: 0.33,
                gravity_mps2: 12.0,
                lifetime_s: 1.0,
            },
        );
        let raised = lifted(&ball, FROM, point, straight);
        let lift_deg = (straight.pitch - raised.pitch).to_degrees();
        assert!(lift_deg > 0.0 && lift_deg < 0.3, "{lift_deg}");
        let arrow = lifted(&ARROW, FROM, point, straight);
        let lift_deg = (straight.pitch - arrow.pitch).to_degrees();
        assert!((lift_deg - 1.0).abs() < 0.2, "{lift_deg}");
    }

    /// Undying (T116): moving the muzzle does not move where the line meets the crosshair
    /// point, since the line is led to the point from wherever the shot leaves (why T116's new
    /// aim joint changed nothing the owner could see at the target).
    #[test]
    fn the_muzzle_does_not_move_the_point_the_line_meets() {
        let world = wall_world();
        let body = at(0.0, -30.0);
        let boar = (1, at(0.0, 0.0), BODY);
        let middle = Position { z: boar.1.z + BODY.height_m * HALF, ..boar.1 };
        let (camera, look) = aim_camera(body, middle);
        for from in [body, shot_place(body, Some(look.yaw))] {
            let (from, aim) = world
                .shot_aim(&BOLT, (from, live_aim(look.yaw, look.pitch, camera)), &[boar])
                .expect("aim");
            let muzzle = muzzle_of(from);
            let passes = point_along(&BOLT, muzzle, aim, muzzle.horizontal_distance(middle));
            assert!(angle_deg(camera, middle, passes) < 0.01, "{passes:?}");
        }
    }

    /// Undying (T116): the shot table of the report: each shot through `shot_aim`, with the
    /// angle between the camera's look and the server's line and the miss at the target seen
    /// from the camera, straight and with the fall. `cargo test shot_table -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "prints the report's table"]
    #[allow(clippy::print_stderr, reason = "the report's table")]
    fn shot_table() {
        let world = wall_world();
        // Live 2026-11-19 17:35:43.74 and 17:35:57.17 (the boar test above), then strafing
        // aims and a look at nothing (the point at the end of the range).
        let live: [(&str, Position, Position, f32, f32); 2] = [
            (
                "live 17:35:43",
                Position { x: 7_302.975, y: 3_096.334_2, z: 44.907_288 },
                Position { x: 7_301.08, y: 3_092.295, z: 47.539_474 },
                -0.550_917_3,
                0.056_706_02,
            ),
            (
                "live 17:35:57",
                Position { x: 7_302.792_5, y: 3_096.244_4, z: 44.914_318 },
                Position { x: 7_302.531, y: 3_094.860_8, z: 46.599_518 },
                -0.549_958_2,
                -0.006_171_383,
            ),
        ];
        // A shot: its name, the body, the camera, its look, the bodies, the target's middle.
        type Row = (String, Position, Position, AimLine, Vec<(u64, Position, Capsule)>, Position);
        let mut rows: Vec<Row> = Vec::new();
        for (name, body, camera, yaw, pitch) in live {
            let target = Position {
                z: LIVE_BOAR.1.z + LIVE_BOAR.2.height_m * HALF,
                ..LIVE_BOAR.1
            };
            rows.push((name.to_owned(), body, camera, AimLine { yaw, pitch }, vec![LIVE_BOAR], target));
        }
        for distance_m in [10.0_f32, 20.0, 30.0, 40.0, 50.0, 60.0, 80.0] {
            let body = at(-40.0, -400.0);
            let boar = (1, at(-40.0, -400.0 + distance_m), BODY);
            let middle = Position { z: boar.1.z + BODY.height_m * HALF, ..boar.1 };
            let (camera, look) = aim_camera(body, middle);
            rows.push((format!("boar {distance_m} m"), body, camera, look, vec![boar], middle));
            // The same look with nothing under the crosshair that the server knows.
            rows.push((format!("prop {distance_m} m"), body, camera, look, Vec::new(), middle));
        }
        eprintln!("shot | view yaw,pitch deg | muzzle | line yaw,pitch deg | look-line deg | miss at target deg (straight / with fall) | miss m with fall where the look is 20 m / 50 m out");
        for (name, body, camera, look, bodies, middle) in rows {
            // The crosshair: the point of the look nearest the target's middle.
            let ahead = point_on(camera, look, 1.0);
            let depth = (middle.x - camera.x) * (ahead.x - camera.x)
                + (middle.y - camera.y) * (ahead.y - camera.y)
                + (middle.z - camera.z) * (ahead.z - camera.z);
            let target = point_on(camera, look, depth);
            let from = shot_place(body, Some(look.yaw));
            let (from, aim) = world
                .shot_aim(&ARROW, (from, live_aim(look.yaw, look.pitch, camera)), &bodies)
                .expect("aim");
            let muzzle = muzzle_of(from);
            let along = muzzle.horizontal_distance(target);
            let straight = point_on(muzzle, aim, along / aim.pitch.cos());
            let falling = point_along(&ARROW, muzzle, aim, along);
            let ray = |d: f32| point_on(camera, look, d);
            let look_line = angle_deg(
                Position { x: 0.0, y: 0.0, z: 0.0 },
                point_on(Position { x: 0.0, y: 0.0, z: 0.0 }, look, 1.0),
                point_on(Position { x: 0.0, y: 0.0, z: 0.0 }, aim, 1.0),
            );
            let miss_at = |d: f32| {
                let on_ray = ray(d);
                let at_m = muzzle.horizontal_distance(on_ray);
                point_along(&ARROW, muzzle, aim, at_m).horizontal_distance(on_ray).hypot(
                    point_along(&ARROW, muzzle, aim, at_m).z - on_ray.z,
                )
            };
            eprintln!(
                "{name} | {:.2},{:.2} | {:.2},{:.2},{:.2} | {:.2},{:.2} | {:.2} | {:.2} / {:.2} | {:.2} / {:.2}",
                look.yaw.to_degrees(),
                look.pitch.to_degrees(),
                muzzle.x,
                muzzle.y,
                muzzle.z,
                aim.yaw.to_degrees(),
                aim.pitch.to_degrees(),
                look_line,
                angle_deg(camera, target, straight),
                angle_deg(camera, target, falling),
                miss_at(20.0),
                miss_at(50.0),
            );
        }
    }

    /// Undying (T116): where the path of `shot` leaving `place` along `line` is when it is
    /// abreast of the point `s_m` out on the camera's ray, and that point.
    fn path_by_ray(
        shot: &Shot,
        (place, line): (Position, AimLine),
        (camera, look): (Position, AimLine),
        s_m: f32,
    ) -> (Position, Position) {
        let on_ray = point_on(camera, look, s_m);
        let muzzle = muzzle_of(place);
        (point_along(shot, muzzle, line, muzzle.horizontal_distance(on_ray)), on_ray)
    }

    /// Undying (T116): how close to the ray a shot along it passes a prop the server does not
    /// know, at 3 to 10 m (the client meets its own geometry there), m.
    const NEAR_RAY_M: f32 = 0.05;
    /// Undying (T116): the circle a shot at a far prop the server does not know is held to,
    /// degrees. Under 9.8 m/s^2 no one raise keeps both 10 m within [`NEAR_RAY_M`] (it needs a
    /// raise for 20 m or less) and 60 m within half a degree (it needs 42 m or more): with the
    /// 20 m default, 60 m passes 0.95 degree under the crosshair. `!aim lift` trades the two.
    const FAR_PROP_CIRCLE_DEG: f32 = 1.0;

    /// Undying (T116): a strafing archer (5 m/s east, aim camera on its 1 m boom over the right
    /// shoulder) shoots at props on the camera's ray that the server does not know, 3 to 60 m
    /// out: the arrow passes within 5 cm of the ray at 3, 5 and 10 m, within half a degree at
    /// 30 m and within [`FAR_PROP_CIRCLE_DEG`] at 60 m. Before, it was led to a point 100 m out
    /// and passed the 5 m prop 45 cm left and under the crosshair (live 2026-12-03: a crate).
    #[test]
    fn an_arrow_at_a_prop_the_server_does_not_know_flies_along_the_crosshair() {
        const STRAFE_MPS: f32 = 5.0;
        let world = wall_world();
        let body = at(-40.0, -400.0);
        let (camera, look) = aim_camera(body, at(-40.0, -300.0));
        for fire_s in [0.033_f32, 0.4] {
            let moved = Position {
                x: body.x + STRAFE_MPS * fire_s,
                ..body
            };
            let from = shot_place(moved, Some(look.yaw));
            let shot = world
                .shot_aim(&ARROW, (from, live_aim(look.yaw, look.pitch, camera)), &[])
                .expect("aim");
            for s_m in [3.0_f32, 5.0, 10.0, 30.0, 60.0] {
                let (passes, on_ray) = path_by_ray(&ARROW, shot, (camera, look), s_m);
                let off_m = passes.horizontal_distance(on_ray).hypot(passes.z - on_ray.z);
                let off_deg = angle_deg(camera, on_ray, passes);
                if s_m <= 10.0 {
                    assert!(off_m <= NEAR_RAY_M, "{s_m} m, {fire_s} s: {off_m} m off");
                } else if s_m <= 30.0 {
                    assert!(off_deg <= CROSSHAIR_CIRCLE_DEG, "{s_m} m: {off_deg} degrees");
                } else {
                    assert!(off_deg <= FAR_PROP_CIRCLE_DEG, "{s_m} m: {off_deg} degrees");
                }
            }
        }
    }

    /// Undying (T116): a level of one wall across the north, its `.0` metres north of [`FROM`], a solid
    /// of [`PERIMETER`].
    struct WallAt(f32);

    impl nw_sim_core::Ground for WallAt {
        fn height_at(&self, _x: f32, _y: f32) -> Option<f32> {
            Some(0.0)
        }

        fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
            let wall = FROM.y + self.0;
            let rise = to.y - from.y;
            if rise.abs() <= f32::EPSILON || (from.y - wall) * (to.y - wall) > 0.0 {
                return None;
            }
            let share = (wall - from.y) / rise;
            let at = Position {
                x: from.x + (to.x - from.x) * share,
                y: wall,
                z: from.z + (to.z - from.z) * share,
            };
            Some((at, Some(PERIMETER)))
        }
    }

    /// Undying (T116): the musket's shot (`Musket` / `Basic`: 125 m; 250 m/s, 50 more over 1 s,
    /// gravity 12).
    const BULLET: Shot = Shot::projectile(
        125.0,
        0.1,
        Flight {
            base_speed_mps: 250.0,
            extra_speed_mps: 50.0,
            time_for_max_speed_s: 1.0,
            gravity_mps2: 12.0,
            lifetime_s: 2.0,
        },
    );

    /// Undying (T116): a shot at a wall the server knows, aimed with the bow's aim camera at a
    /// point of the wall level with the camera or 25 degrees over it (the owner's look of
    /// 2026-12-03 17:03, pitch -24.5 degrees), stops on that point, within 3 cm, at 5, 15, 30
    /// and 60 m: the arrow, the musket's ball and the bolts of no gravity (fire staff, ice
    /// gauntlet). Before, the wall was sought on the straight chord from the muzzle to the end
    /// of the falling path, which sags under the path: the arrow stopped 0.43 m under the
    /// crosshair at 12.8 m (live 17:02:58, `point` z 173.80, the stop's z 173.37), and the owner
    /// dialled `!aim up 0.5` to lift it back.
    #[test]
    fn a_shot_at_a_wall_the_server_knows_stops_on_the_crosshair() {
        use std::sync::Arc;

        use super::super::tests::{MANY, MAX_PLAYERS, settings, slot};
        use crate::combat::tests::test_combat;
        use crate::login::WorldIds;

        for wall_m in [5.0_f32, 15.0, 30.0, 60.0] {
            let world = SimWorld::new(
                settings(MANY, MAX_PLAYERS),
                WorldIds::random(0).expect("ids"),
                Arc::new(WallAt(wall_m)),
                slot("sim-a"),
                test_combat(),
                Arc::default(),
            );
            for up_deg in [0.0_f32, 25.0] {
                let rise_m = 1.685 + (wall_m + 1.0) * up_deg.to_radians().tan();
                let point = Position {
                    z: FROM.z + rise_m,
                    ..at(0.0, wall_m)
                };
                let (camera, look) = aim_camera(FROM, point);
                let from = shot_place(FROM, Some(look.yaw));
                for (name, shot) in [("arrow", ARROW), ("ball", BULLET), ("bolt", BOLT)] {
                    if wall_m > shot.end().0 {
                        continue;
                    }
                    let (place, line) = world
                        .shot_aim(&shot, (from, live_aim(look.yaw, look.pitch, camera)), &[])
                        .expect("aim");
                    let ShotEnd::Level { stop, .. } =
                        world.shot_stop(&shot, (place, line), None, &[])
                    else {
                        panic!("{name} at {wall_m} m, {up_deg} degrees: the wall stops it");
                    };
                    let off_m = stop
                        .at
                        .horizontal_distance(point)
                        .hypot(stop.at.z - point.z);
                    assert!(
                        off_m < 0.03,
                        "{name} at {wall_m} m, {up_deg} degrees: {off_m} m off, {:+.3} m high",
                        stop.at.z - point.z
                    );
                }
            }
        }
    }

    /// Undying (T116): the owner's shot of 2026-12-03 13:15:25.17 (build 0019): the server knew
    /// a body 7.9 m out under the crosshair; the crate he hit stood about 4.5 m out. Along the
    /// camera ray the arrow passes the crate within 2 cm of the crosshair. Before: 24 cm left and
    /// 12 cm under (he saw 15-20 cm left, 10 cm under).
    #[test]
    fn the_owners_crate_shot_lands_on_the_crosshair() {
        let world = wall_world();
        let camera = Position { x: 11_100.606, y: 7_395.314, z: 157.396_82 };
        let look = AimLine { yaw: 1.747_600_6, pitch: 0.002_343_353_1 };
        let muzzle = Position { x: 11_099.867, y: 7_394.674, z: 157.143_45 };
        let from = Position { z: muzzle.z - PLAYER_CAPSULE.height_m * HALF, ..muzzle };
        let beyond = point_on(camera, look, 7.9);
        let mob = (1, Position { z: beyond.z - BODY.height_m * HALF, ..beyond }, BODY);
        let shot = world
            .shot_aim(&ARROW, (from, live_aim(look.yaw, look.pitch, camera)), &[mob])
            .expect("aim");
        let (passes, on_ray) = path_by_ray(&ARROW, shot, (camera, look), 4.5);
        let off_m = passes.horizontal_distance(on_ray).hypot(passes.z - on_ray.z);
        assert!(off_m < 0.02, "{off_m} m off at the crate: {passes:?} {on_ray:?}");
    }

    /// Undying (T116): a bolt of no gravity (the fire staff's) flies exactly along the camera
    /// ray, whatever is under the crosshair.
    #[test]
    fn a_fire_staff_bolt_flies_exactly_along_the_camera_ray() {
        let world = wall_world();
        let body = at(-40.0, -400.0);
        let target = at(-40.0, -380.0);
        let (camera, look) = aim_camera(body, Position { z: target.z + 0.9, ..target });
        let from = shot_place(body, Some(look.yaw));
        for bodies in [vec![], vec![(1, target, BODY)]] {
            let shot = world
                .shot_aim(&BOLT, (from, live_aim(look.yaw, look.pitch, camera)), &bodies)
                .expect("aim");
            assert_eq!(shot.1, look, "the view's own angles");
            for s_m in [2.0_f32, 10.0, 40.0] {
                let (passes, on_ray) = path_by_ray(&BOLT, shot, (camera, look), s_m);
                let off_m = passes.horizontal_distance(on_ray).hypot(passes.z - on_ray.z);
                assert!(off_m < 1e-3, "{s_m} m: {off_m} m off");
            }
        }
    }

    /// Undying (T116): the shot leaves the ray abreast of the muzzle, never behind the camera.
    #[test]
    fn a_camera_ray_shot_leaves_the_ray_abreast_of_the_muzzle() {
        let camera = Position { z: FROM.z + 1.7, ..at(0.5, -1.0) };
        let muzzle = muzzle_of(FROM);
        let tuning = AimTuning::default();
        let (place, line, lift_m) =
            camera_ray_shot(&BOLT, muzzle, (camera, NORTH), None, tuning);
        let origin = muzzle_of(place);
        assert!((origin.y - FROM.y).abs() < 1e-4, "abreast: {origin:?}");
        assert!((origin.x - camera.x).abs() < 1e-4 && (origin.z - camera.z).abs() < 1e-4);
        assert_eq!((line, lift_m), (NORTH, DEFAULT_LIFT_M));
        // A muzzle behind the camera: the shot leaves the camera.
        let behind = Position { y: camera.y - 2.0, ..muzzle };
        let (place, _, _) = camera_ray_shot(&BOLT, behind, (camera, NORTH), None, tuning);
        assert!(muzzle_of(place).horizontal_distance(camera) < 1e-4);
    }

    /// Undying (T116): the world's `!aim` offsets move and turn the next shot: right, up and
    /// ahead of the ray's point abreast of the muzzle, turned right and up, raised for the set
    /// distance when nothing is known under the crosshair.
    #[test]
    fn the_aim_tuning_moves_and_turns_the_next_shot() {
        let mut world = wall_world();
        let body = at(-40.0, -400.0);
        let (camera, look) = aim_camera(body, at(-40.0, -300.0));
        let from = shot_place(body, Some(look.yaw));
        let aim = live_aim(look.yaw, look.pitch, camera);
        let (place, line) = world.shot_aim(&BOLT, (from, aim), &[]).expect("aim");
        world.aim_tuning = AimTuning {
            side_m: 0.3,
            up_m: 0.1,
            fwd_m: 0.2,
            yaw_deg: 1.0,
            pitch_deg: 2.0,
            ..AimTuning::default()
        };
        let (moved, turned) = world.shot_aim(&BOLT, (from, aim), &[]).expect("aim");
        // Ahead along the look's yaw (yaw 0 looks north, +y); right is ahead turned clockwise.
        let (ahead_x, ahead_y) = (-look.yaw.sin(), look.yaw.cos());
        let (dx, dy, dz) = (moved.x - place.x, moved.y - place.y, moved.z - place.z);
        let right_m = dx * ahead_y - dy * ahead_x;
        let ahead_m = dx * ahead_x + dy * ahead_y;
        assert!((right_m - 0.3).abs() < 1e-3, "right {right_m}");
        assert!((ahead_m - 0.2).abs() < 1e-3 && (dz - 0.1).abs() < 1e-3, "{ahead_m} {dz}");
        assert!((line.yaw - turned.yaw - 1_f32.to_radians()).abs() < 1e-5, "turned right");
        assert!((line.pitch - turned.pitch - 2_f32.to_radians()).abs() < 1e-5, "turned up");
        // A falling shot raised for 40 m instead of 20 m leaves higher.
        world.aim_tuning = AimTuning::default();
        let (_, near) = world.shot_aim(&ARROW, (from, aim), &[]).expect("aim");
        world.aim_tuning.lift_m = 40.0;
        let (_, far) = world.shot_aim(&ARROW, (from, aim), &[]).expect("aim");
        assert!(far.pitch < near.pitch, "{far:?} {near:?}");
    }

    /// Undying (T116): the owner's logged shots (`BOW_SHOTS`: the TSV of
    /// `reports/bow/bowshots.py --tsv`) replayed: where the logged line (before) and the line along
    /// the camera ray (after, default tuning) pass a prop the server does not know on the camera
    /// ray 4.5 m from the camera (the crate), or 3.7 m past the muzzle when the camera sits
    /// further back (hip shots on the long boom), right and up of the crosshair in cm, and the
    /// miss in degrees
    /// at the point the server knew. `BOW_SHOTS=... cargo test -p sim --lib replay_owner -- --ignored --nocapture`
    #[test]
    #[ignore = "reads a TSV of a live log"]
    fn replay_owner_shots() {
        const CRATE_M: f32 = 4.5;
        const PAST_MUZZLE_M: f32 = 3.7;
        let path = std::env::var("BOW_SHOTS").expect("BOW_SHOTS");
        let text = std::fs::read_to_string(path).expect("read");
        println!("time\tpoint_m\tknown\tprop_m\tbefore_right_cm\tbefore_up_cm\tafter_right_cm\tafter_up_cm\tbefore_deg_at_point\tafter_deg_at_point");
        for row in text.lines().skip(1) {
            let cols: Vec<&str> = row.split('\t').collect();
            let v: Vec<f32> = cols[1..].iter().map(|c| c.parse().unwrap_or(f32::NAN)).collect();
            let camera = Position { x: v[0], y: v[1], z: v[2] };
            let look = AimLine { yaw: v[3], pitch: v[4] };
            let muzzle = Position { x: v[5], y: v[6], z: v[7] };
            let point = (!v[8].is_nan()).then_some(Position { x: v[8], y: v[9], z: v[10] });
            let logged = AimLine { yaw: v[11], pitch: v[12] };
            let from = Position { z: muzzle.z - PLAYER_CAPSULE.height_m * HALF, ..muzzle };
            let point_m = point.map_or(f32::NAN, |point| {
                let (dx, dy, dz) = (point.x - camera.x, point.y - camera.y, point.z - camera.z);
                (dx * dx + dy * dy + dz * dz).sqrt()
            });
            // The server knew a body, a solid or the terrain short of the range's end.
            let known = point.filter(|_| point_m < ARROW.range_m - 1.0);
            let (place, line, _) =
                camera_ray_shot(&ARROW, muzzle, (camera, look), known, AimTuning::default());
            let (right_x, right_y) = (look.yaw.cos(), look.yaw.sin());
            let ahead = point_on(camera, look, 1.0);
            let depth_m = (muzzle.x - camera.x) * (ahead.x - camera.x)
                + (muzzle.y - camera.y) * (ahead.y - camera.y)
                + (muzzle.z - camera.z) * (ahead.z - camera.z);
            let prop_m = CRATE_M.max(depth_m + PAST_MUZZLE_M);
            let off_cm = |shot: (Position, AimLine)| {
                let (passes, on_ray) = path_by_ray(&ARROW, shot, (camera, look), prop_m);
                let (dx, dy) = (passes.x - on_ray.x, passes.y - on_ray.y);
                ((dx * right_x + dy * right_y) * 100.0, (passes.z - on_ray.z) * 100.0)
            };
            let at_point_deg = |shot: (Position, AimLine)| {
                point.map_or(f32::NAN, |point| {
                    let muzzle = muzzle_of(shot.0);
                    let passes = point_along(&ARROW, muzzle, shot.1, muzzle.horizontal_distance(point));
                    angle_deg(camera, point, passes)
                })
            };
            let (before, after) = ((from, logged), (place, line));
            let (b, a) = (off_cm(before), off_cm(after));
            println!(
                "{}\t{point_m:.1}\t{}\t{prop_m:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.1}\t{:.2}\t{:.2}",
                cols[0],
                known.is_some(),
                b.0,
                b.1,
                a.0,
                a.1,
                at_point_deg(before),
                at_point_deg(after)
            );
        }
    }
}
