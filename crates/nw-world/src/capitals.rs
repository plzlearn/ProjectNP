// SPDX-License-Identifier: AGPL-3.0-or-later
//! Reader for `*.capitals.json` placement files (M1b spec section 3.3). Unknown JSON keys are
//! ignored; a missing required key is an error.

use serde::Deserialize;

use crate::height::TerrainCookie;
use crate::records::Capital;

/// The tag of a capital's entity id: its low 3 bits (GDE id note, section 3).
const CAPITAL_TAG: u64 = 3;
/// The bit a capital's id clears before its tag.
const CAPITAL_CLEARED_BIT: u64 = 4;
/// Hex digits of one half of a capital's GUID.
const GUID_HALF_DIGITS: usize = 16;
/// Radix of a GUID's digits.
const HEX_RADIX: u32 = 16;
/// The GUID separator.
const GUID_SEPARATOR: char = '-';

/// The capitals of one file and the terrain cookies among them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CapitalsRead {
    /// Every capital of the file.
    pub capitals: Vec<Capital>,
    /// The `cookie` of each capital that has one, at the capital's position.
    pub cookies: Vec<TerrainCookie>,
}

#[derive(Deserialize)]
struct CapitalsFile {
    #[serde(rename = "Capitals")]
    capitals: Vec<CapitalJson>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapitalJson {
    id: String,
    world_position: Vector3Json,
    rotation: QuaternionJson,
    scale: Option<f32>,
    slice_name: String,
    variant_name: Option<String>,
    slice_asset_id: String,
    cookie: Option<CookieJson>,
}

/// A capital's `cookie`. A missing key reads as the client's default (`FUN_1469b55c0`): 0.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CookieJson {
    #[serde(default)]
    inner_radius: f32,
    #[serde(default)]
    outer_radius: f32,
    #[serde(default)]
    max_height_blend: f32,
}

#[derive(Deserialize)]
struct Vector3Json {
    x: f32,
    y: f32,
    z: f32,
}

#[derive(Deserialize)]
struct QuaternionJson {
    x: f32,
    y: f32,
    z: f32,
    w: f32,
}

/// Reads the capitals of one `*.capitals.json` file.
pub fn parse_capitals(bytes: &[u8]) -> Result<Vec<Capital>, serde_json::Error> {
    parse_capitals_and_cookies(bytes).map(|read| read.capitals)
}

/// Reads the capitals of one `*.capitals.json` file and their terrain cookies.
pub fn parse_capitals_and_cookies(bytes: &[u8]) -> Result<CapitalsRead, serde_json::Error> {
    let file: CapitalsFile = serde_json::from_slice(bytes)?;
    let mut read = CapitalsRead::default();
    for capital in file.capitals {
        let position = [
            capital.world_position.x,
            capital.world_position.y,
            capital.world_position.z,
        ];
        if let Some(cookie) = capital.cookie {
            read.cookies.push(TerrainCookie {
                center: position,
                inner_radius: cookie.inner_radius,
                outer_radius: cookie.outer_radius,
                max_height_blend: cookie.max_height_blend,
            });
        }
        read.capitals.push(Capital {
            id: capital.id,
            position,
            rotation: [
                capital.rotation.x,
                capital.rotation.y,
                capital.rotation.z,
                capital.rotation.w,
            ],
            scale: capital.scale,
            slice_name: capital.slice_name,
            variant_name: capital.variant_name,
            slice_asset_id: capital.slice_asset_id,
        });
    }
    Ok(read)
}

/// The entity id of the capital of GUID text `guid`: `(hi ^ lo) & !4 | 3`, the halves read
/// big-endian (GDE id note, section 3; all 7,584 tag-3 ids of the captures).
pub fn capital_id(guid: &str) -> Option<u64> {
    let digits: String = guid.chars().filter(|c| *c != GUID_SEPARATOR).collect();
    if digits.len() != 2 * GUID_HALF_DIGITS {
        return None;
    }
    let (high, low) = digits.split_at(GUID_HALF_DIGITS);
    let high = u64::from_str_radix(high, HEX_RADIX).ok()?;
    let low = u64::from_str_radix(low, HEX_RADIX).ok()?;
    Some((high ^ low) & !CAPITAL_CLEARED_BIT | CAPITAL_TAG)
}

/// The entity id of the capital that a facet entity `facet` of it names: a facet entity and its
/// capital's id ([`capital_id`]) differ in the low bits only, which the capital's id sets to its
/// tag. Retail: the vault storage request of 2026-09-27 named `e0f260617543bb93`, the capital id
/// of GUID `f7763200-249e-87c4-1784-526151dd3c56`; a quest plan names that object with its low
/// bits clear (`e0f260617543bb90`, the GUID key of `nw_content::gathering::capital_key`).
pub const fn capital_of_facet(facet: u64) -> u64 {
    facet & !(CAPITAL_CLEARED_BIT | CAPITAL_TAG) | CAPITAL_TAG
}

/// The slice folder of the settlements' capitals.
const SETTLEMENT_FOLDER: &str = "structures/settlements/v2_settlements/";
/// The slice name end of a settlement's capital.
const SETTLEMENT_SUFFIX: &str = "_complete";
/// The slice file name start of an outpost's capital.
const OUTPOST_PREFIX: &str = "outpost_";
/// Outpost slices that hold no trading post or storage: watchtower camps and the Outpost Rush
/// layouts.
const NOT_SETTLEMENT_PREFIXES: [&str; 2] = ["outpost_watchtower", "outpostrush"];
/// The separators of a slice path.
const SLICE_PATH_SEPARATORS: [char; 2] = ['/', '\\'];

/// Whether `slice` (a capital's slice path) is a settlement's or an outpost's: the capitals whose
/// entity ids the trading post and the storage name as their settlement (retail, 22 of 22 ids of
/// the 5 trading post and storage captures: 13 `Structures/Settlements/V2_Settlements/*_Complete`,
/// 7 `POI/Outpost/Outpost_*`, 2 generated `Outpost_FirstLight_*`).
pub fn is_settlement_slice(slice: &str) -> bool {
    let path = slice.to_ascii_lowercase();
    let file = path
        .rsplit(SLICE_PATH_SEPARATORS)
        .next()
        .unwrap_or_default();
    let settlement = path.contains(SETTLEMENT_FOLDER) && path.ends_with(SETTLEMENT_SUFFIX);
    let outpost = file.starts_with(OUTPOST_PREFIX)
        && !NOT_SETTLEMENT_PREFIXES
            .iter()
            .any(|prefix| file.starts_with(prefix));
    settlement || outpost
}

/// The wire form of a settlement id: the capital's entity id ([`capital_id`]) as the `u64` of
/// its little-endian bytes read big-endian. Retail: contract `outpost` `b325909b3cc6434f` is the
/// Ebonscale Reach capital `0x4f43c63c9b9025b3`, whose bytes the client also sends in its storage
/// calls (387) and in a search's settlement filter (`B325909B3CC6434F0000000000000000`).
pub const fn settlement_wire_id(capital: u64) -> u64 {
    u64::from_be_bytes(capital.to_le_bytes())
}

/// Undying: the wire ids ([`settlement_wire_id`]) of the settlements and outposts among
/// `capitals` ([`is_settlement_slice`]), each once, in capital order.
pub fn settlement_ids(capitals: &[Capital]) -> Vec<u64> {
    let mut ids = Vec::new();
    for capital in capitals {
        if !is_settlement_slice(&capital.slice_name) {
            continue;
        }
        if let Some(id) = capital_id(&capital.id).map(settlement_wire_id)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settlement_ids_are_the_wire_ids_of_settlement_capitals_once() {
        let capital = |id: &str, slice: &str| Capital {
            id: id.to_owned(),
            slice_name: slice.to_owned(),
            ..Capital::default()
        };
        let town = "f6593b66-abc3-7460-7a4d-5afaeb8b2620";
        let capitals = [
            capital(town, "Structures/Settlements/V2_Settlements/Windsward_Complete"),
            capital(town, "Structures/Settlements/V2_Settlements/Windsward_Complete"),
            capital("f7763200-249e-87c4-1784-526151dd3c56", "POI/Outpost/Outpost_Watchtower_A"),
            capital("not a guid", "POI/Outpost/Outpost_Brimstone"),
        ];
        let id = settlement_wire_id(capital_id(town).expect("id"));
        assert_eq!(settlement_ids(&capitals), vec![id]);
        assert_eq!(id, u64::from_be_bytes(0x8c14_619c_4048_5243_u64.to_le_bytes()));
    }

    #[test]
    fn a_capital_id_is_the_xor_of_its_guid_halves_tagged_3() {
        // The start beach watchtower (newchar 2026-09-18).
        assert_eq!(
            capital_id("f6593b66-abc3-7460-7a4d-5afaeb8b2620"),
            Some(0x8c14_619c_4048_5243)
        );
        assert_eq!(capital_id("not-a-guid"), None);
    }

    #[test]
    fn each_facet_of_a_capital_names_its_capital_id() {
        /// Retail vault capture 2026-09-27: the storage's capital and the facet it sent.
        const GUID: &str = "f7763200-249e-87c4-1784-526151dd3c56";
        const SENT_FACET: u64 = 0xe0f2_6061_7543_bb93;
        /// The low bits in which a facet entity may differ from its capital's id.
        const LOW_BITS: u64 = 0b111;
        let capital = capital_id(GUID).expect("capital");
        assert_eq!(capital, SENT_FACET, "retail sent the capital id itself");
        for low in 0..=LOW_BITS {
            assert_eq!(capital_of_facet(capital & !LOW_BITS | low), capital);
        }
    }

    const FULL: &str = r#"{"Capitals": [{
        "id": "79091f06-f24f-466f-2641-f8743605f9b7",
        "worldPosition": {"x": 14174.326171875, "y": 8069.5, "z": 56.98},
        "rotation": {"x": 0.0, "y": 0.0, "z": -0.25, "w": 0.75},
        "scale": 0.5,
        "footprint": {"type": "Circle", "id": "3d7f29bc", "radius": 1.0},
        "sliceName": "Master_LootContainer",
        "variantName": "Ancient_T3_M",
        "sliceAssetId": "{B00A72FE-BA8F-5CD6-A5FC-014F7E771769}:2"
    }]}"#;
    const PLOT: &str = r#"{"Capitals": [{
        "id": "a", "worldPosition": {"x": 1, "y": 2, "z": 3},
        "rotation": {"x": 0, "y": 0, "z": 0, "w": 1},
        "footprint": {"type": "Rectangle", "id": "b", "width": 4, "height": 5},
        "sliceName": "<PLOT>", "sliceAssetId": "{00000000-0000-0000-0000-000000000000}:0"
    }]}"#;
    const COOKIE: &str = r#"{"Capitals": [{
        "id": "c", "worldPosition": {"x": 7049.9, "y": 3094.4, "z": 45.0},
        "rotation": {"x": 0, "y": 0, "z": 0, "w": 1},
        "cookie": {"outerRadius": 27.0, "maxHeightBlend": 1.0, "edgeNoise": 0.1},
        "sliceName": "<PLOT>", "sliceAssetId": "{00000000-0000-0000-0000-000000000000}:0"
    }]}"#;
    const MISSING_ID: &str = r#"{"Capitals": [{
        "worldPosition": {"x": 1, "y": 2, "z": 3}, "rotation": {"x": 0, "y": 0, "z": 0, "w": 1},
        "sliceName": "<PLOT>", "sliceAssetId": "x"
    }]}"#;

    #[test]
    fn reads_every_field_and_ignores_unknown_keys() {
        let capitals = parse_capitals(FULL.as_bytes()).unwrap();
        assert_eq!(
            capitals,
            [Capital {
                id: "79091f06-f24f-466f-2641-f8743605f9b7".to_owned(),
                position: [14174.326, 8069.5, 56.98],
                rotation: [0.0, 0.0, -0.25, 0.75],
                scale: Some(0.5),
                slice_name: "Master_LootContainer".to_owned(),
                variant_name: Some("Ancient_T3_M".to_owned()),
                slice_asset_id: "{B00A72FE-BA8F-5CD6-A5FC-014F7E771769}:2".to_owned(),
            }]
        );
    }

    #[test]
    fn plot_entry_has_no_scale_or_variant() {
        let capital = &parse_capitals(PLOT.as_bytes()).unwrap()[0];
        assert_eq!(capital.slice_name, "<PLOT>");
        assert_eq!(capital.position, [1.0, 2.0, 3.0]);
        assert_eq!(capital.scale, None);
        assert_eq!(capital.variant_name, None);
    }

    #[test]
    fn a_cookie_is_read_at_its_capitals_place_with_the_clients_defaults() {
        let read = parse_capitals_and_cookies(COOKIE.as_bytes()).unwrap();
        assert_eq!(read.capitals.len(), 1);
        assert_eq!(
            read.cookies,
            [TerrainCookie {
                center: [7049.9, 3094.4, 45.0],
                inner_radius: 0.0,
                outer_radius: 27.0,
                max_height_blend: 1.0,
            }]
        );
        assert!(
            parse_capitals_and_cookies(FULL.as_bytes())
                .unwrap()
                .cookies
                .is_empty()
        );
    }

    #[test]
    fn missing_required_key_is_an_error() {
        assert!(parse_capitals(MISSING_ID.as_bytes()).is_err());
    }
}
