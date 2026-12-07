// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (walk map file): the walk map of a level built ahead of time.
//!
//! The live map ([`crate::walk_map::WalkMapGround`]) judges a cell the first time a mob asks for
//! it, about 65 us a cell on the open world (sim2 lab 2026-12-05), thousands of cells a second
//! in spread play. `content-tool walk-map` judges the cells around the level's spawns ahead of
//! time with the same rule ([`judge_cell`]) and writes their answers to the level's
//! `walk-map.bin`; the sim reads the file at its start and asks it before it judges a cell
//! itself. A cell the file does not hold is judged live as before, so the file changes no
//! answer, only when it is made.
//!
//! The file holds, for each body radius, the map's 4 m tiles of 16 by 16 cells, two bits a cell
//! (the live map's own tiles), for each height layer of a tile column from its lowest to its
//! highest layer with a floor; a tile of one answer is kept as that answer alone, and equal tiles
//! once. A dense index of 64 m blocks finds a tile column in three reads.
//!
//! Layout (little-endian): [`MAGIC`], format version, [`RULE_VERSION`], the cell side, the layer
//! height, the body's height, step and slope (`f32`), the byte sizes of the level's world and
//! collision files it was built from (`u64`), the level name (`u32` length and bytes), the tile
//! count and the tiles (64 bytes each), the part count, and each part: its radius in mm, its
//! first block (`i32` east, north), its blocks wide and high (`u32`), the first column of each
//! block (`u32`, [`NO_BLOCK`] for none), the column count and the columns (`u32` first layer
//! entry, `i16` lowest layer, `u16` layer count), the layer entry count and the entries (`u32`:
//! a tile index, or [`UNIFORM`] and the answer's two bits).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use thiserror::Error;

use crate::movement::Ground;
use crate::walk_map::{
    Body, CELL_M, CellAnswer, CellKey, LAYER_M, ON_FLOOR_M, TILE_BYTES, TILE_CELLS, cell_floor,
    cell_middle, judge_on_floor_radii, radius_mm,
};

/// The first bytes of a walk map file.
pub const MAGIC: [u8; 8] = *b"NWWALK01";
/// The version of the layout.
const FORMAT_VERSION: u32 = 1;
/// The version of the rule the answers were judged by ([`crate::walk_map::stands`],
/// [`crate::walk_map::judge_cell`]): a file of another rule is not read. Raise it with every
/// change to the rule.
pub const RULE_VERSION: u32 = 1;
/// The name of a level's walk map file in its content folder.
pub const FILE_NAME: &str = "walk-map.bin";
/// The side of a block of the index, in tiles (64 m).
const BLOCK_TILES: i32 = 16;
/// The tile columns of a block.
const BLOCK_COLUMNS: usize = (BLOCK_TILES * BLOCK_TILES) as usize;
/// A block of the index with no tile column.
pub const NO_BLOCK: u32 = u32::MAX;
/// A layer entry of one answer for the whole tile: this bit and the answer's two bits.
pub const UNIFORM: u32 = 1 << 31;
/// The two bits of an answer.
const ANSWER_MASK: u32 = 0b11;
/// The most height layers of one tile column (our engineering limit: 48 m of floors over each
/// other in 4 m; a taller column keeps its lowest layers and the rest are judged live).
const MAX_COLUMN_LAYERS: i32 = 48;
/// The most floors of one cell the builder looks through for a column's layers (our
/// engineering limit).
const MAX_CELL_FLOORS: usize = 16;
/// How far under a floor the builder's next look starts, m.
const FLOOR_GAP_M: f32 = 0.05;
/// The height from which the builder looks for a cell's floors, m (over every level).
const TOP_PROBE_M: f32 = 10_000.0;
/// How high over the feet [`Ground::floor_at`] finds a floor, m.
const FLOOR_SEARCH_ABOVE_M: f32 = nw_world::collision_index::FLOOR_SEARCH_ABOVE_M;
/// Cells per byte of a tile.
const CELLS_PER_BYTE: usize = 4;
/// Bits per cell.
const CELL_BITS: usize = 2;

/// A walk map file could not be read.
#[derive(Debug, Error)]
pub enum WalkMapFileError {
    /// The file could not be read or written.
    #[error("walk map file: {0}")]
    Io(#[from] std::io::Error),
    /// The file is not a walk map file of this layout.
    #[error("walk map file: {0}")]
    Format(&'static str),
}

/// The tile column of a part: its layer entries from `start`, the lowest layer and how many.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Column {
    start: u32,
    first_layer: i16,
    count: u16,
}

/// The answers of one body radius.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RadiusPart {
    radius_mm: u32,
    /// The block (east, north) of the first entry of `blocks`.
    origin: [i32; 2],
    /// Blocks wide and high.
    size: [u32; 2],
    /// The first column of each block in `columns`, or [`NO_BLOCK`].
    blocks: Vec<u32>,
    columns: Vec<Column>,
    /// A tile index into the file's tiles, or [`UNIFORM`] and an answer.
    layers: Vec<u32>,
}

/// What a walk map file was built from and for.
#[derive(Debug, Clone, PartialEq)]
pub struct WalkMapSource {
    /// The level.
    pub level: String,
    /// The byte size of the level's world file.
    pub world_bytes: u64,
    /// The byte size of the level's collision file.
    pub collision_bytes: u64,
    /// The body of the map (its radius is each part's own).
    pub body: Body,
}

/// A level's walk map built ahead of time.
#[derive(Debug, Clone, PartialEq)]
pub struct WalkMapFile {
    source: WalkMapSource,
    tiles: Vec<[u8; TILE_BYTES]>,
    parts: Vec<RadiusPart>,
}

/// The size of a walk map file's parts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalkMapSize {
    /// Tile columns held.
    pub columns: usize,
    /// Layer entries (tiles of one column and layer).
    pub layer_tiles: usize,
    /// Of them, of one answer.
    pub uniform: usize,
    /// Distinct tiles of more than one answer.
    pub tiles: usize,
    /// The bytes it holds in memory.
    pub bytes: usize,
}

impl WalkMapFile {
    /// What it was built from.
    pub const fn source(&self) -> &WalkMapSource {
        &self.source
    }

    /// The body radii it holds, mm.
    pub fn radii_mm(&self) -> Vec<u32> {
        self.parts.iter().map(|part| part.radius_mm).collect()
    }

    /// Its size.
    pub fn size(&self) -> WalkMapSize {
        let columns = self
            .parts
            .iter()
            .flat_map(|part| &part.columns)
            .filter(|column| column.count > 0)
            .count();
        let entries = self.parts.iter().flat_map(|part| &part.layers);
        let uniform = entries
            .clone()
            .filter(|entry| *entry & UNIFORM != 0)
            .count();
        let bytes = size_of_val(self.tiles.as_slice())
            + self
                .parts
                .iter()
                .map(|part| {
                    size_of_val(part.blocks.as_slice())
                        + size_of_val(part.columns.as_slice())
                        + size_of_val(part.layers.as_slice())
                })
                .sum::<usize>();
        WalkMapSize {
            columns,
            layer_tiles: entries.count(),
            uniform,
            tiles: self.tiles.len(),
            bytes,
        }
    }

    /// The built answer of cell `cell` ([`crate::walk_map::cell_key`]); `None` where the file
    /// holds no answer for it (a cell outside its tiles, a layer outside its column, a radius it
    /// was not built for).
    pub fn get(&self, cell: CellKey) -> Option<CellAnswer> {
        let (column, row, layer, radius_mm) = cell;
        let part = self.parts.iter().find(|part| part.radius_mm == radius_mm)?;
        let (tile_x, tile_y) = (column.div_euclid(TILE_CELLS), row.div_euclid(TILE_CELLS));
        let block_x = tile_x.div_euclid(BLOCK_TILES) - part.origin[0];
        let block_y = tile_y.div_euclid(BLOCK_TILES) - part.origin[1];
        let (block_x, block_y) = (u32::try_from(block_x).ok()?, u32::try_from(block_y).ok()?);
        if block_x >= part.size[0] || block_y >= part.size[1] {
            return None;
        }
        let first = *part
            .blocks
            .get((block_y * part.size[0] + block_x) as usize)?;
        if first == NO_BLOCK {
            return None;
        }
        let inner = tile_y.rem_euclid(BLOCK_TILES) * BLOCK_TILES + tile_x.rem_euclid(BLOCK_TILES);
        let at = part
            .columns
            .get(first as usize + usize::try_from(inner).ok()?)?;
        let offset = u32::try_from(layer - i32::from(at.first_layer)).ok()?;
        if offset >= u32::from(at.count) {
            return None;
        }
        let entry = *part.layers.get((at.start + offset) as usize)?;
        let bits = if entry & UNIFORM != 0 {
            entry & ANSWER_MASK
        } else {
            let index = usize::try_from(
                row.rem_euclid(TILE_CELLS) * TILE_CELLS + column.rem_euclid(TILE_CELLS),
            )
            .ok()?;
            let tile = self.tiles.get(entry as usize)?;
            u32::from(tile[index / CELLS_PER_BYTE] >> ((index % CELLS_PER_BYTE) * CELL_BITS))
                & ANSWER_MASK
        };
        // Two bits.
        #[allow(clippy::cast_possible_truncation, reason = "two bits")]
        CellAnswer::from_bits(bits as u8)
    }

    /// The file's bytes.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        put_u32(&mut out, FORMAT_VERSION);
        put_u32(&mut out, RULE_VERSION);
        for value in [
            CELL_M,
            LAYER_M,
            self.source.body.height_m,
            self.source.body.step_m,
            self.source.body.max_slope_deg,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&self.source.world_bytes.to_le_bytes());
        out.extend_from_slice(&self.source.collision_bytes.to_le_bytes());
        put_len(&mut out, self.source.level.len());
        out.extend_from_slice(self.source.level.as_bytes());
        put_len(&mut out, self.tiles.len());
        for tile in &self.tiles {
            out.extend_from_slice(tile);
        }
        put_len(&mut out, self.parts.len());
        for part in &self.parts {
            put_u32(&mut out, part.radius_mm);
            for value in part.origin {
                out.extend_from_slice(&value.to_le_bytes());
            }
            for value in part.size {
                put_u32(&mut out, value);
            }
            for block in &part.blocks {
                put_u32(&mut out, *block);
            }
            put_len(&mut out, part.columns.len());
            for column in &part.columns {
                put_u32(&mut out, column.start);
                out.extend_from_slice(&column.first_layer.to_le_bytes());
                out.extend_from_slice(&column.count.to_le_bytes());
            }
            put_len(&mut out, part.layers.len());
            for entry in &part.layers {
                put_u32(&mut out, *entry);
            }
        }
        out
    }

    /// The file of `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`WalkMapFileError::Format`] when the bytes are not a walk map file of this
    /// layout and rule, or its index points outside its own entries.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WalkMapFileError> {
        let mut read = Reader { bytes, at: 0 };
        if read.take(MAGIC.len())? != MAGIC {
            return Err(WalkMapFileError::Format("not a walk map file"));
        }
        if read.u32()? != FORMAT_VERSION {
            return Err(WalkMapFileError::Format("another layout version"));
        }
        if read.u32()? != RULE_VERSION {
            return Err(WalkMapFileError::Format("built by another rule version"));
        }
        let cell_m = read.f32()?;
        let layer_m = read.f32()?;
        if cell_m.to_bits() != CELL_M.to_bits() || layer_m.to_bits() != LAYER_M.to_bits() {
            return Err(WalkMapFileError::Format("another cell or layer size"));
        }
        let body = Body {
            radius_m: 0.0,
            height_m: read.f32()?,
            step_m: read.f32()?,
            max_slope_deg: read.f32()?,
        };
        let world_bytes = read.u64()?;
        let collision_bytes = read.u64()?;
        let level_len = read.len()?;
        let level = String::from_utf8(read.take(level_len)?.to_vec())
            .map_err(|_| WalkMapFileError::Format("a level name that is not UTF-8"))?;
        let tile_count = read.len()?;
        let mut tiles = Vec::with_capacity(tile_count.min(bytes.len() / TILE_BYTES));
        for _ in 0..tile_count {
            let mut tile = [0; TILE_BYTES];
            tile.copy_from_slice(read.take(TILE_BYTES)?);
            tiles.push(tile);
        }
        let part_count = read.len()?;
        let mut parts = Vec::new();
        for _ in 0..part_count {
            let radius_mm = read.u32()?;
            let origin = [read.i32()?, read.i32()?];
            let size = [read.u32()?, read.u32()?];
            let block_count = usize::try_from(u64::from(size[0]) * u64::from(size[1]))
                .map_err(|_| WalkMapFileError::Format("too many blocks"))?;
            let blocks = (0..block_count)
                .map(|_| read.u32())
                .collect::<Result<Vec<u32>, _>>()?;
            let column_count = read.len()?;
            let columns = (0..column_count)
                .map(|_| {
                    Ok(Column {
                        start: read.u32()?,
                        first_layer: read.i16()?,
                        count: read.u16()?,
                    })
                })
                .collect::<Result<Vec<Column>, WalkMapFileError>>()?;
            let layer_count = read.len()?;
            let layers = (0..layer_count)
                .map(|_| read.u32())
                .collect::<Result<Vec<u32>, _>>()?;
            let blocks_fit = blocks
                .iter()
                .all(|&first| first == NO_BLOCK || first as usize + BLOCK_COLUMNS <= columns.len());
            let columns_fit = columns
                .iter()
                .all(|column| column.start as usize + usize::from(column.count) <= layers.len());
            let layers_fit = layers
                .iter()
                .all(|&entry| entry & UNIFORM != 0 || (entry as usize) < tiles.len());
            if !(blocks_fit && columns_fit && layers_fit) {
                return Err(WalkMapFileError::Format("an index outside the file"));
            }
            parts.push(RadiusPart {
                radius_mm,
                origin,
                size,
                blocks,
                columns,
                layers,
            });
        }
        if read.at != bytes.len() {
            return Err(WalkMapFileError::Format("bytes after the last part"));
        }
        Ok(Self {
            source: WalkMapSource {
                level,
                world_bytes,
                collision_bytes,
                body,
            },
            tiles,
            parts,
        })
    }
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// A count of a file part as its `u32`.
fn put_len(out: &mut Vec<u8>, len: usize) {
    put_u32(out, u32::try_from(len).unwrap_or(u32::MAX));
}

/// Reads a walk map file's values in order.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, len: usize) -> Result<&[u8], WalkMapFileError> {
        let end = self
            .at
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(WalkMapFileError::Format("the file ends early"))?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], WalkMapFileError> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, WalkMapFileError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn i16(&mut self) -> Result<i16, WalkMapFileError> {
        Ok(i16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, WalkMapFileError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, WalkMapFileError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, WalkMapFileError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn f32(&mut self) -> Result<f32, WalkMapFileError> {
        Ok(f32::from_le_bytes(self.array()?))
    }

    fn len(&mut self) -> Result<usize, WalkMapFileError> {
        usize::try_from(self.u32()?).map_err(|_| WalkMapFileError::Format("a count too large"))
    }
}

/// The layers of one tile column: its lowest layer and each layer's 64-byte tile.
type ColumnLayers = (i32, Vec<[u8; TILE_BYTES]>);

/// The floors of the middle of the cell of `column` and `row`, top down, at most
/// [`MAX_CELL_FLOORS`]: the layers the builder judges for its tile column.
fn cell_floors(ground: &dyn Ground, column: i32, row: i32) -> Vec<f32> {
    let (x, y) = cell_middle(column, row);
    let mut floors = Vec::new();
    let mut probe = TOP_PROBE_M;
    while floors.len() < MAX_CELL_FLOORS {
        let Some(floor) = ground.floor_at(x, y, probe) else {
            break;
        };
        if floors.last().is_some_and(|last: &f32| floor >= *last) {
            break;
        }
        floors.push(floor);
        probe = floor - FLOOR_GAP_M - FLOOR_SEARCH_ABOVE_M;
    }
    floors
}

/// The layer of height `z`, rounded as the map's cells are.
#[allow(clippy::cast_possible_truncation, reason = "a layer of a level")]
fn layer_at(z: f32) -> i32 {
    (z / LAYER_M).round() as i32
}

/// Judges the tile column (`tile_x`, `tile_y`) for a body of `body`: every cell at every layer
/// from the lowest to the highest that a floor of one of its cells can be the floor of
/// ([`cell_floor`]: within half a layer and `ON_FLOOR_M`), by [`cell_floor`] and
/// [`crate::walk_map::judge_on_floor`] as the live map judges it, for each radius of `radii_m`
/// (`body` has the widest; one walk of its ring answers them all, [`judge_on_floor_radii`]).
/// `None` for a column with no floor.
fn judge_column(
    ground: &dyn Ground,
    tile_x: i32,
    tile_y: i32,
    body: &Body,
    radii_m: &[f32],
) -> Option<Vec<ColumnLayers>> {
    let cells: Vec<(i32, i32)> = (0..TILE_CELLS)
        .flat_map(|row| (0..TILE_CELLS).map(move |column| (column, row)))
        .map(|(column, row)| (tile_x * TILE_CELLS + column, tile_y * TILE_CELLS + row))
        .collect();
    let reach = LAYER_M * 0.5 + ON_FLOOR_M;
    let (mut low, mut high) = (i32::MAX, i32::MIN);
    for &(column, row) in &cells {
        for floor in cell_floors(ground, column, row) {
            low = low.min(layer_at(floor - reach));
            high = high.max(layer_at(floor + reach));
        }
    }
    if low > high {
        return None;
    }
    let high = high.min(low + MAX_COLUMN_LAYERS - 1);
    // The rule's answer on one floor of one cell, kept for the column: the layers next to each
    // other share their floors.
    let mut judged: HashMap<(usize, u32), Vec<CellAnswer>> = HashMap::new();
    let mut parts: Vec<ColumnLayers> = radii_m.iter().map(|_| (low, Vec::new())).collect();
    for layer in low..=high {
        let mut tiles = vec![[0_u8; TILE_BYTES]; radii_m.len()];
        for (index, &(column, row)) in cells.iter().enumerate() {
            let (x, y) = cell_middle(column, row);
            let floor = cell_floor(ground, x, y, layer);
            let answers = floor.map(|floor| {
                judged
                    .entry((index, floor.to_bits()))
                    .or_insert_with(|| judge_on_floor_radii(ground, x, y, floor, body, radii_m))
            });
            for (part, tile) in tiles.iter_mut().enumerate() {
                let answer = answers
                    .as_ref()
                    .map_or(CellAnswer::AtFeet, |answers| answers[part]);
                tile[index / CELLS_PER_BYTE] |=
                    answer.bits() << ((index % CELLS_PER_BYTE) * CELL_BITS);
            }
        }
        for (part, tile) in parts.iter_mut().zip(tiles) {
            part.1.push(tile);
        }
    }
    Some(parts)
}

/// The progress of a build: tile columns done and of how many.
pub type BuildProgress<'a> = &'a (dyn Fn(usize, usize) + Sync);

/// Builds the walk map of `ground` for `source`'s body at each radius of `radii_m`, over the tile
/// columns of `columns` (east, north, in 4 m tiles), on `threads` threads; `progress` hears of
/// each hundred columns done.
pub fn build(
    ground: &(dyn Ground + Sync),
    source: WalkMapSource,
    radii_m: &[f32],
    columns: &[(i32, i32)],
    threads: usize,
    progress: BuildProgress<'_>,
) -> WalkMapFile {
    /// Columns between two progress calls.
    const PROGRESS_EVERY: usize = 100;
    let mut tiles: Vec<[u8; TILE_BYTES]> = Vec::new();
    let mut tile_index: HashMap<[u8; TILE_BYTES], u32> = HashMap::new();
    let mut parts = Vec::new();
    let total = columns.len();
    let done = AtomicUsize::new(0);
    // The widest body: one walk of its ring answers every radius.
    let body = Body {
        radius_m: radii_m.iter().copied().fold(0.0, f32::max),
        ..source.body
    };
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Vec<ColumnLayers>)>> = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads.max(1) {
            scope.spawn(|| {
                let mut own = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(tile_x, tile_y)) = columns.get(index) else {
                        break;
                    };
                    if let Some(layers) = judge_column(ground, tile_x, tile_y, &body, radii_m) {
                        own.push((index, layers));
                    }
                    let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if finished.is_multiple_of(PROGRESS_EVERY) {
                        progress(finished, total);
                    }
                }
                if let Ok(mut all) = results.lock() {
                    all.extend(own);
                }
            });
        }
    });
    let mut judged = results.into_inner().unwrap_or_default();
    for (part, &radius_m) in radii_m.iter().enumerate() {
        let of_radius = judged
            .iter_mut()
            .map(|(index, layers)| (*index, std::mem::take(&mut layers[part])))
            .collect();
        parts.push(index_part(
            radius_mm(radius_m),
            columns,
            of_radius,
            &mut tiles,
            &mut tile_index,
        ));
    }
    progress(total, total);
    // The file holds no radius of its own: each part has one.
    let mut source = source;
    source.body.radius_m = 0.0;
    WalkMapFile {
        source,
        tiles,
        parts,
    }
}

/// The part of radius `radius_mm` over the judged tile columns `judged` (by their index in
/// `columns`), its tiles added to `tiles` once each.
fn index_part(
    radius_mm: u32,
    columns: &[(i32, i32)],
    mut judged: Vec<(usize, ColumnLayers)>,
    tiles: &mut Vec<[u8; TILE_BYTES]>,
    tile_index: &mut HashMap<[u8; TILE_BYTES], u32>,
) -> RadiusPart {
    judged.sort_unstable_by_key(|(index, _)| *index);
    let block_of = |(tile_x, tile_y): (i32, i32)| {
        (
            tile_x.div_euclid(BLOCK_TILES),
            tile_y.div_euclid(BLOCK_TILES),
        )
    };
    let blocks_used: Vec<(i32, i32)> = judged
        .iter()
        .map(|(index, _)| block_of(columns[*index]))
        .collect();
    let Some(origin) = blocks_used
        .iter()
        .copied()
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1)))
    else {
        return RadiusPart {
            radius_mm,
            ..RadiusPart::default()
        };
    };
    let far = blocks_used
        .iter()
        .copied()
        .reduce(|a, b| (a.0.max(b.0), a.1.max(b.1)))
        .unwrap_or(origin);
    let size = [
        u32::try_from(far.0 - origin.0 + 1).unwrap_or(0),
        u32::try_from(far.1 - origin.1 + 1).unwrap_or(0),
    ];
    let mut blocks = vec![NO_BLOCK; size[0] as usize * size[1] as usize];
    let mut part_columns: Vec<Column> = Vec::new();
    let mut layers: Vec<u32> = Vec::new();
    for (index, (first_layer, column_tiles)) in judged {
        let (tile_x, tile_y) = columns[index];
        let (block_x, block_y) = block_of((tile_x, tile_y));
        // Within the part's own blocks.
        #[allow(clippy::cast_sign_loss, reason = "within the part's own blocks")]
        let block =
            (block_y - origin.1) as usize * size[0] as usize + (block_x - origin.0) as usize;
        if blocks[block] == NO_BLOCK {
            blocks[block] = u32::try_from(part_columns.len()).unwrap_or(NO_BLOCK);
            part_columns.extend(std::iter::repeat_n(Column::default(), BLOCK_COLUMNS));
        }
        // Within a block.
        #[allow(clippy::cast_sign_loss, reason = "within a block")]
        let inner = (tile_y.rem_euclid(BLOCK_TILES) * BLOCK_TILES + tile_x.rem_euclid(BLOCK_TILES))
            as usize;
        let start = u32::try_from(layers.len()).unwrap_or(u32::MAX);
        for tile in &column_tiles {
            layers.push(tile_entry(tile, tiles, tile_index));
        }
        part_columns[blocks[block] as usize + inner] = Column {
            start,
            first_layer: i16::try_from(first_layer).unwrap_or(i16::MIN),
            count: u16::try_from(column_tiles.len()).unwrap_or(0),
        };
    }
    RadiusPart {
        radius_mm,
        origin: [origin.0, origin.1],
        size,
        blocks,
        columns: part_columns,
        layers,
    }
}

/// The layer entry of `tile`: its one answer, or its index in `tiles` (added once).
fn tile_entry(
    tile: &[u8; TILE_BYTES],
    tiles: &mut Vec<[u8; TILE_BYTES]>,
    tile_index: &mut HashMap<[u8; TILE_BYTES], u32>,
) -> u32 {
    let first = tile[0] & 0b11;
    let one = first * 0b0101_0101;
    if first != 0 && tile.iter().all(|byte| *byte == one) {
        return UNIFORM | u32::from(first);
    }
    *tile_index.entry(*tile).or_insert_with(|| {
        tiles.push(*tile);
        u32::try_from(tiles.len() - 1).unwrap_or(u32::MAX)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::movement::Position;
    use crate::walk_map::{MOB_BODY, WalkMapGround, judge_cell};

    const GROUND_Z: f32 = 10.0;

    /// A level with each kind of place the map judges: open ground, a slope, a block a body must
    /// keep from, a deck 2.5 m over the ground (two floors), a low deck 1 m over it (the pig
    /// pen's fence: a floor too near over the feet), a closed volume (a town gate's mark) and
    /// deep water (closed below a surface).
    struct Mixed;

    impl Mixed {
        const SLOPE_FROM_X: f32 = 120.0;
        const SLOPE_RISE: f32 = 0.6;
        const BLOCK: ([f32; 2], [f32; 2], f32) = ([104.0, 106.0], [100.0, 103.0], 0.9);
        const DECK: ([f32; 2], [f32; 2], f32) = ([108.0, 114.0], [104.0, 112.0], 2.5);
        const LOW_DECK: ([f32; 2], [f32; 2], f32) = ([100.0, 103.0], [108.0, 111.0], 1.07);
        const GATE: ([f32; 2], [f32; 2]) = ([115.0, 117.0], [100.0, 106.0]);
        const WATER_X: f32 = 126.0;
        /// How far over the feet a floor is found (as the level ground).
        const ABOVE_M: f32 = 1.3;

        fn inside(x: f32, y: f32, (xs, ys): ([f32; 2], [f32; 2])) -> bool {
            (xs[0]..=xs[1]).contains(&x) && (ys[0]..=ys[1]).contains(&y)
        }
    }

    impl Ground for Mixed {
        fn height_at(&self, x: f32, y: f32) -> Option<f32> {
            let slope = (x - Self::SLOPE_FROM_X).max(0.0) * Self::SLOPE_RISE;
            let block = Self::BLOCK;
            let bump = if Self::inside(x, y, (block.0, block.1)) {
                block.2
            } else {
                0.0
            };
            Some(GROUND_Z + slope + bump)
        }

        fn floor_at(&self, x: f32, y: f32, z: f32) -> Option<f32> {
            let ground = self.height_at(x, y)?;
            [Self::DECK, Self::LOW_DECK]
                .iter()
                .filter(|deck| Self::inside(x, y, (deck.0, deck.1)))
                .map(|deck| GROUND_Z + deck.2)
                .filter(|top| *top <= z + Self::ABOVE_M)
                .fold(ground, f32::max)
                .into()
        }

        fn no_stand(&self, feet: Position) -> bool {
            Self::inside(feet.x, feet.y, Self::GATE)
                || (feet.x >= Self::WATER_X && feet.z < GROUND_Z + 3.0 + 2.0)
        }
    }

    /// The tile columns over the mixed level.
    fn mixed_columns() -> Vec<(i32, i32)> {
        let tiles = |from: f32, to: f32| {
            // A few tiles of a test level.
            #[allow(clippy::cast_possible_truncation, reason = "a few tiles")]
            let tile = |metres: f32| (metres / (CELL_M * TILE_CELLS as f32)).floor() as i32;
            tile(from)..=tile(to)
        };
        tiles(96.0, 132.0)
            .flat_map(|x| tiles(96.0, 116.0).map(move |y| (x, y)))
            .collect()
    }

    fn mixed_source() -> WalkMapSource {
        WalkMapSource {
            level: "mixed".to_owned(),
            world_bytes: 1,
            collision_bytes: 2,
            body: MOB_BODY,
        }
    }

    const RADII: [f32; 2] = [0.25, 0.5];

    #[test]
    fn every_built_answer_is_the_live_rule_s_and_the_bytes_read_back() {
        let columns = mixed_columns();
        let file = build(&Mixed, mixed_source(), &RADII, &columns, 3, &|_, _| {});
        let read = WalkMapFile::from_bytes(&file.to_bytes()).expect("a file");
        assert_eq!(read, file, "the bytes read back");
        let mut checked = 0;
        let mut answers = HashMap::new();
        for &radius_m in &RADII {
            let body = Body {
                radius_m,
                ..MOB_BODY
            };
            for &(tile_x, tile_y) in &columns {
                for row in tile_y * TILE_CELLS..(tile_y + 1) * TILE_CELLS {
                    for column in tile_x * TILE_CELLS..(tile_x + 1) * TILE_CELLS {
                        for layer in 8..=16 {
                            let cell = (column, row, layer, radius_mm(radius_m));
                            let live = judge_cell(&Mixed, column, row, layer, &body);
                            if let Some(built) = read.get(cell) {
                                assert_eq!(built, live, "{cell:?}");
                                checked += 1;
                                *answers.entry(built).or_insert(0) += 1;
                            } else {
                                assert_eq!(live, CellAnswer::AtFeet, "{cell:?} left out");
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 20_000, "{checked}");
        for answer in [CellAnswer::Open, CellAnswer::Closed, CellAnswer::AtFeet] {
            assert!(
                answers.get(&answer).is_some_and(|count| *count > 0),
                "{answers:?}"
            );
        }
    }

    #[test]
    fn a_map_with_the_file_answers_every_ask_as_a_map_without_it() {
        let file = std::sync::Arc::new(build(
            &Mixed,
            mixed_source(),
            &RADII,
            &mixed_columns(),
            2,
            &|_, _| {},
        ));
        let with = WalkMapGround::new(Mixed, MOB_BODY, true).with_file(file);
        // A fresh map per ask: nothing kept from another ask.
        let mut asks = 0;
        for step_x in 0..140 {
            for step_y in 0..80 {
                #[allow(clippy::cast_precision_loss, reason = "a test grid")]
                let (x, y) = (97.0 + step_x as f32 * 0.23, 97.0 + step_y as f32 * 0.23);
                for over in [0.0, 0.2, 0.45, 1.07, 2.5, 2.7] {
                    let feet = Position {
                        x,
                        y,
                        z: Mixed.height_at(x, y).unwrap_or(GROUND_Z) + over,
                    };
                    for radius_m in RADII {
                        let fresh = WalkMapGround::new(Mixed, MOB_BODY, true);
                        let sized = crate::walk_map::SizedGround::new(&with, radius_m);
                        let alone = crate::walk_map::SizedGround::new(&fresh, radius_m);
                        assert_eq!(
                            sized.closed_by_walk_map(feet),
                            alone.closed_by_walk_map(feet),
                            "{feet:?} {radius_m}"
                        );
                        assert_eq!(sized.no_stand(feet), alone.no_stand(feet), "{feet:?}");
                        asks += 1;
                    }
                }
            }
        }
        assert!(asks > 100_000);
    }

    /// The open world level.
    const OPEN_WORLD: &str = "newworld_vitaeeterna";

    /// Places of the open world by kind, for the proof on the real level: named places of live
    /// reports, and places found among the spawns (two floors over each other, deep water) and
    /// among the navigation marks (town gates).
    fn proof_places(
        ground: &crate::LevelGround<std::sync::Arc<nw_world::WorldFile>>,
        layout: &nw_content::layout::ContentLayout,
    ) -> Vec<(String, f32, f32)> {
        /// How many places of each kind found.
        const EACH: usize = 4;
        /// How far from a spawn water is looked for, m.
        const WATER_LOOK_M: f32 = 12.0;
        /// Water this deep over the floor is deep water, m.
        const DEEP_M: f32 = 1.0;
        let mut places = vec![
            (
                "slope over the beach (Janszoon)".to_owned(),
                7056.03,
                3137.94,
            ),
            (
                "gallery over a lower floor (Windsward)".to_owned(),
                7340.0,
                5413.5,
            ),
            ("pen fence (Preiddeu Farms)".to_owned(), 7612.58, 2959.02),
            ("deck of a wreck (beach)".to_owned(), 7058.77, 3134.56),
        ];
        let world = ground.terrain();
        let sea = world.level.ocean_level;
        let (mut floors2, mut water) = (0, 0);
        for spawn in world.vitals.iter().step_by(37) {
            let [x, y, _] = spawn.position;
            let (column, row) = (
                crate::walk_map::cell_key(Position { x, y, z: 0.0 }, 0.25).0,
                crate::walk_map::cell_key(Position { x, y, z: 0.0 }, 0.25).1,
            );
            let floors = cell_floors(ground, column, row);
            if floors2 < EACH && floors.len() >= 2 && floors[0] - floors[1] < 12.0 {
                places.push((
                    format!("two floors {:.1} over {:.1}", floors[0], floors[1]),
                    x,
                    y,
                ));
                floors2 += 1;
            }
            if water < EACH {
                for (dx, dy) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                    let (wx, wy) = (x + dx * WATER_LOOK_M, y + dy * WATER_LOOK_M);
                    let deep = ground
                        .water_surface(wx, wy, sea)
                        .zip(ground.height_at(wx, wy));
                    if deep.is_some_and(|(surface, floor)| surface - floor > DEEP_M) {
                        places.push(("deep water by a spawn".to_owned(), wx, wy));
                        water += 1;
                        break;
                    }
                }
            }
            if floors2 >= EACH && water >= EACH {
                break;
            }
        }
        let collision =
            nw_world::collision::LevelCollision::load(layout, OPEN_WORLD).expect("collision file");
        for mark in collision.nav_marks.iter().step_by(97).take(EACH) {
            places.push((
                format!("navigation mark {:?}", mark.kind),
                mark.place[0][3],
                mark.place[1][3],
            ));
        }
        places
    }

    #[test]
    #[ignore = "minutes: the open world's ground; the proof that the built file answers as the live map"]
    #[allow(clippy::print_stdout, reason = "the proof's counts")]
    fn on_the_open_world_the_built_file_answers_as_the_live_map() {
        /// The tile columns around each place, each way.
        const AROUND_TILES: i32 = 1;
        const ALL_RADII: [f32; 4] = [0.25, 0.5, 0.75, 1.0];
        let layout = nw_content::layout::repo_layout();
        let ground = crate::mob_level_ground(&layout, OPEN_WORLD).expect("the open world");
        let places = proof_places(&ground, &layout);
        let mut columns = Vec::new();
        for (_, x, y) in &places {
            // Tiles of a level.
            #[allow(clippy::cast_possible_truncation, reason = "tiles of a level")]
            let (tile_x, tile_y) = (
                (x / (CELL_M * TILE_CELLS as f32)).floor() as i32,
                (y / (CELL_M * TILE_CELLS as f32)).floor() as i32,
            );
            for dx in -AROUND_TILES..=AROUND_TILES {
                for dy in -AROUND_TILES..=AROUND_TILES {
                    columns.push((tile_x + dx, tile_y + dy));
                }
            }
        }
        columns.sort_unstable();
        columns.dedup();
        let source = WalkMapSource {
            level: OPEN_WORLD.to_owned(),
            world_bytes: 0,
            collision_bytes: 0,
            body: MOB_BODY,
        };
        let file = build(&ground, source, &ALL_RADII, &columns, 8, &|_, _| {});
        let file = WalkMapFile::from_bytes(&file.to_bytes()).expect("reads back");
        // 1. Every cell and layer of the file is the live rule's answer, bit for bit.
        let mut cells = 0_u64;
        let mut by_answer: HashMap<CellAnswer, u64> = HashMap::new();
        let mut outside = 0_u64;
        for &radius_m in &ALL_RADII {
            let body = Body {
                radius_m,
                ..MOB_BODY
            };
            for &(tile_x, tile_y) in &columns {
                let floors: Vec<f32> = (0..TILE_CELLS)
                    .flat_map(|i| {
                        cell_floors(&ground, tile_x * TILE_CELLS + i, tile_y * TILE_CELLS + i)
                    })
                    .collect();
                let (low, high) = floors
                    .iter()
                    .fold((i32::MAX, i32::MIN), |(low, high), floor| {
                        (
                            low.min(layer_at(*floor) - 3),
                            high.max(layer_at(*floor) + 3),
                        )
                    });
                for row in tile_y * TILE_CELLS..(tile_y + 1) * TILE_CELLS {
                    for column in tile_x * TILE_CELLS..(tile_x + 1) * TILE_CELLS {
                        for layer in low..=high {
                            let live = judge_cell(&ground, column, row, layer, &body);
                            match file.get((column, row, layer, radius_mm(radius_m))) {
                                Some(built) => {
                                    assert_eq!(
                                        built, live,
                                        "cell {column} {row} {layer} r {radius_m}"
                                    );
                                    cells += 1;
                                    *by_answer.entry(built).or_insert(0) += 1;
                                }
                                None => outside += 1,
                            }
                        }
                    }
                }
            }
        }
        // 2. A map with the file answers each ask as a fresh map without it (nothing kept), at
        // feet on each floor of each cell and 0.2 m and 0.45 m over it.
        let mut asks = 0_u64;
        let mut old_differs = 0_u64;
        // The old answer against the new where they differ, by the feet's height over the floor.
        let mut old_new: std::collections::BTreeMap<(String, String, String), u64> =
            std::collections::BTreeMap::new();
        let with =
            WalkMapGround::new(ground.clone(), MOB_BODY, true).with_file(std::sync::Arc::new(file));
        for &(tile_x, tile_y) in &columns {
            for step in 0..TILE_CELLS * TILE_CELLS / 4 {
                let column = tile_x * TILE_CELLS + (step * 7) % TILE_CELLS;
                let row = tile_y * TILE_CELLS + (step * 3) % TILE_CELLS;
                let (mx, my) = cell_middle(column, row);
                let (x, y) = (mx + 0.07, my - 0.05);
                for floor in cell_floors(&ground, column, row) {
                    for over in [0.0, 0.2, 0.45] {
                        let feet = Position {
                            x,
                            y,
                            z: floor + over,
                        };
                        for radius_m in ALL_RADII {
                            let fresh = WalkMapGround::new(ground.clone(), MOB_BODY, true);
                            assert_eq!(
                                crate::walk_map::SizedGround::new(&with, radius_m).no_stand(feet),
                                crate::walk_map::SizedGround::new(&fresh, radius_m).no_stand(feet),
                                "{feet:?} r {radius_m}"
                            );
                            asks += 1;
                            // 3. How often the old map, which judged a cell at the feet of its
                            // first ask, would have kept another answer for this cell had this
                            // ask been its first (a measure, not a test).
                            let body = Body {
                                radius_m,
                                ..MOB_BODY
                            };
                            let old = match crate::walk_map::stands(
                                &ground,
                                Position {
                                    x: mx,
                                    y: my,
                                    z: feet.z,
                                },
                                &body,
                            ) {
                                Ok(_) => CellAnswer::Open,
                                Err(crate::walk_map::Refusal::NoFloor) => CellAnswer::AtFeet,
                                Err(_) => CellAnswer::Closed,
                            };
                            let layer = crate::walk_map::cell_key(feet, radius_m).2;
                            let new = judge_cell(&ground, column, row, layer, &body);
                            if old != new {
                                old_differs += 1;
                                *old_new
                                    .entry((
                                        format!("{over:.2}"),
                                        format!("{old:?}"),
                                        format!("{new:?}"),
                                    ))
                                    .or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
        }
        println!(
            "walk map proof: {} places, {} tile columns, {} cells x layers x radii equal ({:?}), {} outside the file, {} asks equal; the old first-ask map would have kept another answer at {} of those asks",
            places.len(),
            columns.len(),
            cells,
            by_answer,
            outside,
            asks,
            old_differs
        );
        for ((over, old, new), count) in &old_new {
            println!("  feet {over} m over the floor: old {old}, now {new}: {count}");
        }
        for (name, x, y) in &places {
            println!("  {name}: {x:.1} {y:.1}");
        }
        assert!(cells > 300_000 && asks > 10_000);
    }

    #[test]
    fn a_damaged_file_is_not_read() {
        let file = build(
            &Mixed,
            mixed_source(),
            &[0.25],
            &mixed_columns()[..2],
            1,
            &|_, _| {},
        );
        let bytes = file.to_bytes();
        assert!(WalkMapFile::from_bytes(&bytes[..bytes.len() - 1]).is_err());
        let mut other_rule = bytes.clone();
        other_rule[MAGIC.len() + 4] ^= 1;
        assert!(WalkMapFile::from_bytes(&other_rule).is_err());
        let mut longer = bytes;
        longer.push(0);
        assert!(WalkMapFile::from_bytes(&longer).is_err());
    }
}
