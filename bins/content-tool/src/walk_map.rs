// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (walk map file): `content-tool walk-map` judges the mob walk map of a level ahead of
//! time ([`nw_sim_core::walk_map_file`]) around its mob spawns and patrol paths, on the ground the
//! sim's mobs walk ([`nw_sim_core::mob_level_ground`]), and writes `levels/<level>/walk-map.bin`
//! beside the level's collision file. The sim reads it at its start; a cell outside it is judged
//! live as before.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use nw_content::layout::{COLLISION, ContentLayout, WORLD};
use nw_sim_core::walk_map::{CELL_M, MOB_BODY};
use nw_sim_core::walk_map_file::{FILE_NAME, WalkMapFile, WalkMapSize, WalkMapSource, build};

use crate::error::ToolError;

/// The side of a tile column of the map, m (16 cells).
const TILE_M: f32 = CELL_M * 16.0;
/// Half the diagonal of a tile column, m: a tile is built when any of it is within the reach.
const TILE_HALF_DIAGONAL_M: f32 = TILE_M * std::f32::consts::FRAC_1_SQRT_2;

/// What to build.
#[derive(Debug, Clone)]
pub struct WalkMapPlan {
    /// The level.
    pub level: String,
    /// How far around each mob spawn and patrol point the map is built, m.
    pub reach_m: f32,
    /// The body radii, m.
    pub radii_m: Vec<f32>,
    /// Threads.
    pub threads: usize,
    /// Only the first this many tile columns (a timing sample), written nowhere.
    pub sample: Option<usize>,
    /// Only the tile columns whose middle is inside this box: west, south, east, north, m.
    pub area_m: Option<[f32; 4]>,
    /// Count the tile columns only.
    pub count_only: bool,
    /// Where to write the file instead of the level folder.
    pub out: Option<PathBuf>,
}

/// What a build did.
#[derive(Debug, Clone)]
pub struct WalkMapReport {
    /// Spawn and patrol points.
    pub points: usize,
    /// Tile columns built for each radius.
    pub columns: usize,
    /// Seconds to read the ground.
    pub load_s: f64,
    /// Seconds to judge the cells.
    pub build_s: f64,
    /// The file's size, when built.
    pub size: Option<WalkMapSize>,
    /// Its bytes on disk.
    pub file_bytes: usize,
    /// Where it was written.
    pub path: Option<PathBuf>,
}

/// The tile columns (east, north, in 4 m tiles) within `reach_m` of any of `points`, sorted.
pub fn columns_near(points: &[[f32; 3]], reach_m: f32) -> Vec<(i32, i32)> {
    let mut columns = BTreeSet::new();
    let reach = reach_m + TILE_HALF_DIAGONAL_M;
    // Tiles of a level of some kilometres.
    #[allow(clippy::cast_possible_truncation, reason = "tiles of a level")]
    let tile = |metres: f32| (metres / TILE_M).floor() as i32;
    for &[x, y, _] in points {
        for tile_x in tile(x - reach)..=tile(x + reach) {
            for tile_y in tile(y - reach)..=tile(y + reach) {
                // Tiles of a level of some kilometres.
                #[allow(clippy::cast_precision_loss, reason = "tiles of a level")]
                let (centre_x, centre_y) = (
                    (tile_x as f32 + 0.5) * TILE_M,
                    (tile_y as f32 + 0.5) * TILE_M,
                );
                if (centre_x - x).hypot(centre_y - y) <= reach {
                    columns.insert((tile_x, tile_y));
                }
            }
        }
    }
    columns.into_iter().collect()
}

/// The byte size of the level file at `path` (0 when it cannot be read).
fn file_bytes(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

/// The walk map file's place for `level` of `layout`: beside the level's collision file.
pub fn walk_map_path(layout: &ContentLayout, level: &str) -> PathBuf {
    layout
        .level_file(COLLISION, level)
        .with_file_name(FILE_NAME)
}

/// Builds the walk map of `plan` over the content of `layout`, printing its progress.
///
/// # Errors
///
/// Returns [`ToolError`] when the level's world or collision file cannot be read or the file
/// cannot be written.
#[allow(clippy::print_stderr, reason = "the progress of a long build")]
pub fn run_walk_map(
    layout: &ContentLayout,
    plan: &WalkMapPlan,
) -> Result<WalkMapReport, ToolError> {
    let started = Instant::now();
    let ground = nw_sim_core::mob_level_ground(layout, &plan.level)?;
    let world = ground.terrain();
    let mut points: Vec<[f32; 3]> = world.vitals.iter().map(|spawn| spawn.position).collect();
    points.extend(
        world
            .paths
            .values()
            .flat_map(|path| path.points.iter().copied()),
    );
    let mut columns = columns_near(&points, plan.reach_m);
    if let Some([west, south, east, north]) = plan.area_m {
        // Tiles of a level of some kilometres.
        #[allow(clippy::cast_precision_loss, reason = "tiles of a level")]
        columns.retain(|&(tile_x, tile_y)| {
            let (x, y) = (
                (tile_x as f32 + 0.5) * TILE_M,
                (tile_y as f32 + 0.5) * TILE_M,
            );
            (west..=east).contains(&x) && (south..=north).contains(&y)
        });
    }
    if let Some(sample) = plan.sample {
        // A spread sample: every n-th column.
        let step = (columns.len() / sample.max(1)).max(1);
        columns = columns.into_iter().step_by(step).take(sample).collect();
    }
    let load_s = started.elapsed().as_secs_f64();
    let mut report = WalkMapReport {
        points: points.len(),
        columns: columns.len(),
        load_s,
        build_s: 0.0,
        size: None,
        file_bytes: 0,
        path: None,
    };
    if plan.count_only {
        return Ok(report);
    }
    let source = WalkMapSource {
        level: plan.level.clone(),
        world_bytes: file_bytes(&layout.level_file(WORLD, &plan.level)),
        collision_bytes: file_bytes(&layout.level_file(COLLISION, &plan.level)),
        body: MOB_BODY,
    };
    let building = Instant::now();
    let progress = |done: usize, total: usize| {
        /// Columns between two printed lines.
        const PRINT_EVERY: usize = 20_000;
        if done.is_multiple_of(PRINT_EVERY) || done == total {
            let seconds = building.elapsed().as_secs_f64();
            // A count of columns.
            #[allow(clippy::cast_precision_loss, reason = "a count of columns")]
            let rate = done as f64 / seconds.max(1e-3);
            eprintln!("walk-map: {done}/{total} tile columns, {seconds:.0} s, {rate:.0}/s");
        }
    };
    let file = build(
        &ground,
        source,
        &plan.radii_m,
        &columns,
        plan.threads,
        &progress,
    );
    report.build_s = building.elapsed().as_secs_f64();
    report.size = Some(file.size());
    let bytes = file.to_bytes();
    report.file_bytes = bytes.len();
    // Read back as the sim reads it.
    let read =
        WalkMapFile::from_bytes(&bytes).map_err(|error| ToolError::WalkMap(error.to_string()))?;
    if read != file {
        return Err(ToolError::WalkMap("the file does not read back".to_owned()));
    }
    if plan.sample.is_none() || plan.out.is_some() {
        let path = plan
            .out
            .clone()
            .unwrap_or_else(|| walk_map_path(layout, &plan.level));
        let temporary = path.with_extension("bin.part");
        std::fs::write(&temporary, &bytes)
            .map_err(|error| ToolError::WalkMap(error.to_string()))?;
        std::fs::rename(&temporary, &path)
            .map_err(|error| ToolError::WalkMap(error.to_string()))?;
        report.path = Some(path);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_columns_near_a_point_are_the_tiles_within_the_reach() {
        let columns = columns_near(&[[100.0, 100.0, 5.0]], 10.0);
        assert!(columns.contains(&(25, 25)), "the point's own tile");
        assert!(columns.contains(&(22, 25)) && columns.contains(&(27, 25)));
        assert!(!columns.contains(&(20, 25)), "too far");
        let twice = columns_near(&[[100.0, 100.0, 5.0], [101.0, 100.0, 5.0]], 10.0);
        assert!(twice.len() >= columns.len());
        assert!(
            twice.windows(2).all(|pair| pair[0] < pair[1]),
            "sorted, once each"
        );
    }
}
