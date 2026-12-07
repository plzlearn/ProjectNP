// SPDX-License-Identifier: AGPL-3.0-or-later
//! The world entity's global map data (`Javelin::GlobalMapDataManagerComponentReplicatedState`,
//! class 3780): the live world map points (corrupted breaches, world events).
//!
//! Observed (member layout table, client reader classing; retail Windsward capture
//! `replay-1400`, 125 points): slot 0, child 0 `globalMapData`, a keyed list. Its full form is the
//! header 0, the version flag 1, a wide version, the count and one entry per point: key `u64`,
//! x `f32`, y `f32`, type `u16`, number `u32`, flag `u8` (big-endian, 23 bytes). Breach points
//! have types 8001 to 8009, their difficulty as the number and flag 0. Only the full form is
//! written here; the delta form (with removals) is in no capture we hold.

use crate::slots::SLOT_0;
use crate::wire::{MessageError, Reader, Writer};

/// The class type index.
pub const GLOBAL_MAP_DATA_CLASS: u64 = 3780;
/// Child byte: child 0 (`globalMapData`) only.
const CHILD_0: u8 = 0x01;
/// List header of the full form.
const FULL_FORM: u64 = 0;
/// Version flag: a version follows.
const VERSION_PRESENT: u8 = 1;
/// The field of this class's errors.
const FIELD: &str = "global map data";
/// The most points a body may hold (a larger count is a misread body).
const MAX_POINTS: u64 = 100_000;

/// One world map point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MapPoint {
    /// Its key in the list.
    pub key: u64,
    /// Its place on the map, world metres: x.
    pub x: f32,
    /// And y.
    pub y: f32,
    /// Its type (8001 to 8009: a breach).
    pub kind: u16,
    /// A breach's difficulty.
    pub number: u32,
    /// Its flag (0 for every retail breach point).
    pub flag: u8,
}

/// The whole list of map points at one version.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GlobalMapData {
    /// The list version; a client keeps a list of the version it has (Inferred, as the
    /// sign-up lists).
    pub version: u64,
    /// The points.
    pub points: Vec<MapPoint>,
}

impl GlobalMapData {
    /// The body: slot 0, child 0, the full form of the list.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError`] when the count does not fit its prefix.
    pub fn encode(&self) -> Result<Vec<u8>, MessageError> {
        let mut writer = Writer::new();
        writer.u8(SLOT_0).u8(CHILD_0);
        // The header and count are prefix-coded (member layout); a wide prefix reads the same
        // below 128.
        writer
            .prefixed(FULL_FORM)?
            .u8(VERSION_PRESENT)
            .wide_prefixed(self.version);
        writer.prefixed(self.points.len() as u64)?;
        for point in &self.points {
            writer
                .u64(point.key)
                .f32(point.x)
                .f32(point.y)
                .u16(point.kind)
                .u32(point.number)
                .u8(point.flag);
        }
        Ok(writer.finish())
    }

    /// Reads a body in the full form.
    ///
    /// # Errors
    ///
    /// Returns [`MessageError::Unsized`] for another slot, child or a delta form, and another
    /// [`MessageError`] when the bytes do not fit.
    pub fn decode(body: &[u8]) -> Result<Self, MessageError> {
        let mut reader = Reader::new(body);
        for expected in [SLOT_0, CHILD_0] {
            let byte = reader.u8()?;
            if byte != expected {
                return Err(MessageError::Unsized { field: FIELD, byte });
            }
        }
        let header = reader.prefixed()?;
        if header != FULL_FORM {
            return Err(MessageError::Unsized {
                field: FIELD,
                byte: u8::try_from(header).unwrap_or(u8::MAX),
            });
        }
        let version = match reader.u8()? {
            VERSION_PRESENT => reader.wide_prefixed()?,
            value => return Err(MessageError::NotBoolean { value }),
        };
        let count = reader.prefixed()?;
        if count > MAX_POINTS {
            return Err(MessageError::CountTooLarge {
                count,
                limit: MAX_POINTS,
            });
        }
        let points = (0..count)
            .map(|_| {
                Ok(MapPoint {
                    key: reader.u64()?,
                    x: reader.f32()?,
                    y: reader.f32()?,
                    kind: reader.u16()?,
                    number: reader.u32()?,
                    flag: reader.u8()?,
                })
            })
            .collect::<Result<_, MessageError>>()?;
        reader.finish()?;
        Ok(Self { version, points })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A retail body: our Windsward capture (`world/replay-1400.json`, the world entity's
    /// component 1), 2,883 bytes.
    const RETAIL_HEX: &str = include_str!("global_map_data_retail.hex");

    fn retail() -> Vec<u8> {
        let hex: String = RETAIL_HEX.split_whitespace().collect();
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn a_retail_body_decodes_and_encodes_to_the_same_bytes() {
        let body = retail();
        assert_eq!(body.len(), 2_883);
        let data = GlobalMapData::decode(&body).expect("decode");
        assert_eq!(data.points.len(), 125);
        assert_eq!(data.version, 18_405, "wide c5 3f 02");
        let breaches = data
            .points
            .iter()
            .filter(|point| (8001..=8009).contains(&point.kind))
            .count();
        assert_eq!(breaches, 123);
        let first = data.points[0];
        assert_eq!(first.key, 0x4fb7_35f8_6021_105a);
        assert_eq!((first.kind, first.number, first.flag), (8006, 3, 0));
        assert!((first.x - 13_530.8).abs() < 0.1 && (first.y - 7_839.5).abs() < 0.1);
        assert_eq!(data.encode().expect("encode"), body, "byte for byte");
    }

    #[test]
    fn the_empty_first_list_is_the_old_constant() {
        let empty = GlobalMapData {
            version: crate::items::FIRST_VERSION,
            points: Vec::new(),
        };
        let body = empty.encode().expect("encode");
        assert_eq!(body, [0x01, 0x01, 0x00, 0x01, 0x03, 0x00]);
        assert_eq!(GlobalMapData::decode(&body), Ok(empty));
    }

    #[test]
    fn a_delta_form_is_refused() {
        assert!(matches!(
            GlobalMapData::decode(&[0x01, 0x01, 0x01, 0x01]),
            Err(MessageError::Unsized { .. })
        ));
    }
}
