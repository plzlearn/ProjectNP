// SPDX-License-Identifier: AGPL-3.0-or-later
//! A level's ground with its structures (level-collision note 2026-09-20): the terrain of the
//! world file and the solid shapes of the collision file ([`nw_world::collision`]). The floor
//! under a body is the higher of the two: a deck, a roof, stairs or a bridge over the terrain, as
//! the client's character stands on them; a wall is a solid on a line at a body's height. A
//! level ground can stand on another (the solids the server shows for one player over the
//! level's own). The level's roads ([`nw_world::roads`]) and water ([`nw_world::water`]) go with
//! it: the road share and the water surface of a place are the maps' where the level ground holds
//! them, else its terrain's.
//!
//! A mob's level ground ([`LevelGround::with_marks`]) stands on the solids of the mobs' `AI`
//! filter and knows the level designers' navigation marks: a mob does not stand inside a solid,
//! on a floor a mark takes away, or in water deeper than a swimming body's feet (Inferred: no
//! mob of the AI data swims, and a body this deep swims, [`SWIM_DEPTH_M`]).

use std::sync::Arc;

use nw_content::container::ContainerError;
use nw_content::layout::ContentLayout;
use nw_world::WorldFile;
use nw_world::collision::LevelCollision;
use nw_world::collision_index::{
    CollisionIndex, FLOOR_SEARCH_ABOVE_M, MAX_WALKABLE_SLOPE_DEG, NavMarkIndex,
};
use nw_world::roads::RoadMap;
use nw_world::water::WaterMap;

use crate::character::{STEP_UP_M, SWIM_DEPTH_M};
use crate::movement::{Ground, Position};

/// The ground a player walks on in `level` of the content of `layout`
/// ([`LevelGround::of_player`]): its terrain, its level collision without the solids that only
/// a shown level asset brings, its water and its roads when it has them; and its sea height, m.
/// The replay tools and a bot that walks with key records stand on it as the sim's players do.
///
/// # Errors
///
/// Returns [`ContainerError`] when the world file or the collision file is missing or not valid.
pub fn player_level_ground(
    layout: &ContentLayout,
    level: &str,
) -> Result<(LevelGround<Arc<WorldFile>>, f32), ContainerError> {
    let world = Arc::new(WorldFile::load(layout, level)?);
    let collision = LevelCollision::load(layout, level)?;
    let collision = Arc::new(CollisionIndex::new(LevelCollision {
        deferred: Vec::new(),
        ..collision
    }));
    let sea_level_m = world.level.ocean_level;
    let water = WaterMap::load(layout, level).ok().map(Arc::new);
    let roads = RoadMap::load(layout, level).ok().map(Arc::new);
    Ok((
        LevelGround::of_player(world, collision, water, roads),
        sea_level_m,
    ))
}

/// Undying (walk map file): the ground the mobs of `level` of `layout` walk on, built as the sim
/// builds it (`sim::run::load_level`): its terrain, the level collision's bodies of the mobs'
/// `AI` filter (the level's own when it has no body of one filter only), the navigation marks
/// over the whole level collision, its water and its roads when it has them. The walk map file
/// is judged on it (`content-tool walk-map`).
///
/// # Errors
///
/// Returns [`ContainerError`] when the world file or the collision file is missing or not valid.
pub fn mob_level_ground(
    layout: &ContentLayout,
    level: &str,
) -> Result<LevelGround<Arc<WorldFile>>, ContainerError> {
    use nw_world::collision::QueryFilter;
    let world = Arc::new(WorldFile::load(layout, level)?);
    let level_collision = LevelCollision::load(layout, level)?;
    let mob_bodies = (level_collision.ai_bodies.len() + level_collision.player_only.len() > 0)
        .then(|| level_collision.bodies_for(QueryFilter::Ai));
    let nav_marks = level_collision.nav_marks.clone();
    let collision = Arc::new(CollisionIndex::new(LevelCollision {
        deferred: Vec::new(),
        ..level_collision
    }));
    let mob_collision = match mob_bodies {
        Some(bodies) => Arc::new(collision.with_bodies(bodies)),
        None => Arc::clone(&collision),
    };
    let marks = Arc::new(NavMarkIndex::of(&collision, &nav_marks));
    let water = WaterMap::load(layout, level).ok().map(Arc::new);
    let roads = RoadMap::load(layout, level).ok().map(Arc::new);
    Ok(LevelGround::of_player(world, mob_collision, water, roads).with_marks(marks))
}

/// The terrain of `terrain` and the structures of `collision`.
#[derive(Debug, Clone)]
pub struct LevelGround<T> {
    terrain: T,
    collision: Arc<CollisionIndex>,
    roads: Option<Arc<RoadMap>>,
    water: Option<Arc<WaterMap>>,
    marks: Option<Arc<NavMarkIndex>>,
}

impl<T: Ground> LevelGround<T> {
    /// The ground of `terrain` with the structures of `collision`.
    pub const fn new(terrain: T, collision: Arc<CollisionIndex>) -> Self {
        Self {
            terrain,
            collision,
            roads: None,
            water: None,
            marks: None,
        }
    }

    /// The ground a player walks on: `terrain` with the structures of `collision`, and the
    /// level's water `water` and roads `roads` when it has them. The sim moves its players on it,
    /// and a bot that walks with key records moves its own body on the same.
    pub fn of_player(
        terrain: T,
        collision: Arc<CollisionIndex>,
        water: Option<Arc<WaterMap>>,
        roads: Option<Arc<RoadMap>>,
    ) -> Self {
        Self {
            water,
            roads,
            ..Self::new(terrain, collision)
        }
    }

    /// The same ground as a mob's: with the navigation marks of `marks`, and its solids and
    /// water closed to a standing mob ([`Ground::no_stand`]).
    #[must_use]
    pub fn with_marks(self, marks: Arc<NavMarkIndex>) -> Self {
        Self {
            marks: Some(marks),
            ..self
        }
    }

    /// The same ground with the water of `water`.
    #[must_use]
    pub fn with_water(self, water: Arc<WaterMap>) -> Self {
        Self {
            water: Some(water),
            ..self
        }
    }

    /// The same ground with the roads of `roads`.
    #[must_use]
    pub fn with_roads(self, roads: Arc<RoadMap>) -> Self {
        Self {
            roads: Some(roads),
            ..self
        }
    }

    /// The terrain.
    pub const fn terrain(&self) -> &T {
        &self.terrain
    }

    /// The structures.
    pub fn collision(&self) -> &CollisionIndex {
        &self.collision
    }
}

impl<T: Ground> Ground for LevelGround<T> {
    fn height_at(&self, x: f32, y: f32) -> Option<f32> {
        self.terrain.height_at(x, y)
    }

    /// The structure's floor under the feet ([`CollisionIndex::floor_at`]) when it is above the
    /// terrain, else the terrain; the terrain too far over the feet to be stepped onto is no
    /// floor where a structure is under them (a body under an overhang of the terrain).
    fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
        let terrain = self.terrain.floor_at(x, y, z);
        match (self.collision.floor_at(x, y, z), terrain) {
            (Some(structure), Some(terrain)) if terrain <= z + FLOOR_SEARCH_ABOVE_M => {
                Some(structure.max(terrain))
            }
            (Some(structure), _) => Some(structure),
            (None, terrain) => terrain,
        }
    }

    /// A wall: a wall of the terrain's ground, or the first solid surface of the structures on
    /// the line when it is too steep to stand on (a ramp or a stair's top on the line is floor,
    /// not wall).
    fn blocked(&self, from: Position, to: Position) -> bool {
        let min_up = MAX_WALKABLE_SLOPE_DEG.to_radians().cos();
        self.terrain.blocked(from, to)
            || self
                .collision
                .raycast([from.x, from.y, from.z], [to.x, to.y, to.z])
                .is_some_and(|hit| hit.normal[2] < min_up)
    }

    /// The first face of the structures that the line enters from outside, when it is too
    /// steep to stand on ([`CollisionIndex::entering_hit`]); else the terrain's wall.
    fn wall(&self, from: Position, to: Position) -> Option<[f32; 2]> {
        let min_up = MAX_WALKABLE_SLOPE_DEG.to_radians().cos();
        self.collision
            .entering_hit([from.x, from.y, from.z], [to.x, to.y, to.z])
            .filter(|hit| hit.normal[2] < min_up)
            .and_then(|hit| {
                let across = hit.normal[0].hypot(hit.normal[1]);
                (across > f32::EPSILON).then(|| [hit.normal[0] / across, hit.normal[1] / across])
            })
            .or_else(|| self.terrain.wall(from, to))
    }

    /// The nearer of the first solid surface of the structures on the line
    /// ([`CollisionIndex::raycast`], with its level entity) and the first solid of the ground
    /// it stands on.
    fn first_solid(&self, from: Position, to: Position) -> Option<(Position, Option<u64>)> {
        let own = self
            .collision
            .raycast([from.x, from.y, from.z], [to.x, to.y, to.z])
            .map(|hit| {
                let [x, y, z] = hit.point;
                (Position { x, y, z }, hit.entity)
            });
        let distance = |at: &Position| {
            let (dx, dy, dz) = (at.x - from.x, at.y - from.y, at.z - from.z);
            dx * dx + dy * dy + dz * dz
        };
        match (own, self.terrain.first_solid(from, to)) {
            (Some(own), Some(under)) => Some(if distance(&own.0) <= distance(&under.0) {
                own
            } else {
                under
            }),
            (own, under) => own.or(under),
        }
    }

    fn road_share(&self, x: f32, y: f32) -> f32 {
        self.roads.as_ref().map_or_else(
            || self.terrain.road_share(x, y),
            |roads| roads.road_share(x, y),
        )
    }

    fn water_surface(&self, x: f32, y: f32, sea_level_m: f32) -> Option<f32> {
        self.water.as_ref().map_or_else(
            || self.terrain.water_surface(x, y, sea_level_m),
            |water| water.surface_at(x, y),
        )
    }

    fn water_flags(&self, x: f32, y: f32) -> Option<u32> {
        self.water.as_ref().map_or_else(
            || self.terrain.water_flags(x, y),
            |water| water.flags_at(x, y),
        )
    }

    /// A mob's ground only ([`Self::with_marks`]): the knee (a step above the feet) inside a
    /// solid, a mark under the feet, or the feet deeper under the water map's surface than a
    /// swimming body's.
    fn no_stand(&self, feet: Position) -> bool {
        let Some(marks) = &self.marks else {
            return self.terrain.no_stand(feet);
        };
        let at = [feet.x, feet.y, feet.z];
        self.collision
            .contains([feet.x, feet.y, feet.z + STEP_UP_M])
            || marks.takes_floor(at)
            || self
                .water
                .as_ref()
                .and_then(|water| water.surface_at(feet.x, feet.y))
                .is_some_and(|surface| surface - feet.z > SWIM_DEPTH_M)
            || self.terrain.no_stand(feet)
    }
}

#[cfg(test)]
mod tests {
    use nw_world::collision::{Body, Geometry, IDENTITY_AFFINE, LevelCollision};

    use super::*;
    use crate::test_support::FlatGround;

    const TERRAIN_Z: f32 = 50.0;
    const DECK_Z: f32 = 89.38;
    const TOLERANCE: f32 = 1e-4;

    /// A box deck 10 m square with its top at [`DECK_Z`], over flat terrain.
    fn ship() -> LevelGround<FlatGround> {
        let mut place = IDENTITY_AFFINE;
        place[2][3] = DECK_Z - 0.5;
        let collision = CollisionIndex::new(LevelCollision {
            level: "ftue_v2".to_owned(),
            geometries: vec![Geometry::Box {
                half_extents: [5.0, 5.0, 0.5],
            }],
            bodies: vec![Body { geometry: 0, place }],
            ..LevelCollision::default()
        });
        LevelGround::new(FlatGround(TERRAIN_Z), Arc::new(collision))
    }

    /// A mob may not stand in the deck box, nor on a deck marked as no floor, nor in a gate
    /// volume; a player's ground holds no such rule.
    #[test]
    fn a_mob_does_not_stand_in_a_solid_or_on_a_marked_floor() {
        use nw_world::collision::{NavMark, NavMarkKind};
        let player = ship();
        let feet = |x: f32, z: f32| Position { x, y: 0.0, z };
        let in_deck = feet(0.0, DECK_Z - 0.8);
        assert!(
            !player.no_stand(in_deck),
            "the players' ground has no marks"
        );
        let mark = |kind, geometry, x: f32, z: f32| {
            let mut place = IDENTITY_AFFINE;
            place[0][3] = x;
            place[2][3] = z;
            NavMark {
                kind,
                geometry,
                place,
            }
        };
        let deck_place = {
            let mut place = IDENTITY_AFFINE;
            place[2][3] = DECK_Z - 0.5;
            place
        };
        let marks = NavMarkIndex::of(
            player.collision(),
            &[
                NavMark {
                    place: deck_place,
                    ..mark(NavMarkKind::NoFloorTop, 0, 0.0, 0.0)
                },
                mark(NavMarkKind::NoFloorVolume, 0, 40.0, TERRAIN_Z),
            ],
        );
        let mob = ship().with_marks(Arc::new(marks));
        assert!(mob.no_stand(in_deck), "inside the deck box");
        assert!(mob.no_stand(feet(1.0, DECK_Z)), "on the marked deck's top");
        assert!(mob.no_stand(feet(40.0, TERRAIN_Z)), "in the gate volume");
        assert!(!mob.no_stand(feet(20.0, TERRAIN_Z)), "on the open terrain");
    }

    #[test]
    fn the_deck_is_the_floor_over_the_terrain_and_the_terrain_beside_it() {
        let ground = ship();
        let floor = ground.floor_at(1.0, 1.0, DECK_Z).expect("deck");
        assert!((floor - DECK_Z).abs() < TOLERANCE);
        assert_eq!(ground.floor_at(20.0, 1.0, DECK_Z), Some(TERRAIN_Z));
        assert_eq!(
            ground.floor_at(1.0, 1.0, TERRAIN_Z),
            Some(TERRAIN_Z),
            "under the deck"
        );
        assert_eq!(ground.height_at(1.0, 1.0), Some(TERRAIN_Z));
    }

    #[test]
    fn the_deck_s_side_is_a_wall_at_its_height() {
        let ground = ship();
        let at = |x: f32, z: f32| Position { x, y: 0.0, z };
        assert!(ground.blocked(at(-8.0, DECK_Z - 0.3), at(-2.0, DECK_Z - 0.3)));
        assert!(!ground.blocked(at(-8.0, DECK_Z + 0.3), at(-2.0, DECK_Z + 0.3)));
    }

    #[test]
    fn the_deck_s_side_is_a_wall_entered_from_outside_only() {
        let ground = ship();
        let at = |x: f32, z: f32| Position { x, y: 0.0, z };
        let normal = ground
            .wall(at(-8.0, DECK_Z - 0.3), at(-2.0, DECK_Z - 0.3))
            .expect("the deck's side");
        assert!((normal[0] + 1.0).abs() < TOLERANCE && normal[1].abs() < TOLERANCE);
        assert_eq!(
            ground.wall(at(-2.0, DECK_Z - 0.3), at(8.0, DECK_Z - 0.3)),
            None,
            "a body inside leaves it"
        );
        assert_eq!(
            ground.wall(at(-8.0, DECK_Z + 0.3), at(-2.0, DECK_Z + 0.3)),
            None,
            "the top is floor"
        );
    }

    #[test]
    fn the_road_share_is_the_road_map_s_and_passes_through_a_level_ground_on_top() {
        use nw_world::roads::RoadRegion;
        /// Region (0, 0) of 2 x 2 cells over 4 m, all road.
        const REGION_M: f32 = 4.0;
        const EDGE: u32 = 2;
        const ROAD: u8 = 1;
        let roads = Arc::new(RoadMap {
            level: "ftue_v2".to_owned(),
            region_size_m: REGION_M,
            regions: vec![RoadRegion::from_tracts(0, 0, EDGE, &[ROAD; 4], ROAD).expect("square")],
        });
        assert!(ship().road_share(1.0, 1.0).abs() < TOLERANCE, "no road map");
        let ground = ship().with_roads(roads);
        assert!((ground.road_share(1.0, 1.0) - 1.0).abs() < TOLERANCE);
        assert!(
            ground.road_share(10.0, 1.0).abs() < TOLERANCE,
            "another region"
        );
        let shown = LevelGround::new(&ground, Arc::new(CollisionIndex::default()));
        assert!((shown.road_share(1.0, 1.0) - 1.0).abs() < TOLERANCE);
    }

    #[test]
    fn the_water_surface_is_the_water_map_s_and_the_sea_without_one() {
        use nw_world::water::{WaterNode, WaterRegion};
        /// Region (0, 0) of 4 m, one lake leaf.
        const REGION_M: f32 = 4.0;
        const LAKE_M: f32 = 292.2249;
        const LAKE: u32 = 0x07;
        const SEA_M: f32 = 40.0;
        let lake = WaterNode {
            height: LAKE_M,
            flags: LAKE,
        };
        let water = Arc::new(WaterMap {
            level: "newworld_vitaeeterna".to_owned(),
            region_size_m: REGION_M,
            regions: vec![WaterRegion::from_nodes(0, 0, vec![lake]).expect("one leaf")],
        });
        assert_eq!(ship().water_surface(1.0, 1.0, SEA_M), Some(SEA_M), "no map");
        let ground = ship().with_water(water);
        assert_eq!(ground.water_surface(1.0, 1.0, SEA_M), Some(LAKE_M));
        assert_eq!(ground.water_surface(10.0, 1.0, SEA_M), None, "dry");
        let shown = LevelGround::new(&ground, Arc::new(CollisionIndex::default()));
        assert_eq!(shown.water_surface(1.0, 1.0, SEA_M), Some(LAKE_M));
    }
}
