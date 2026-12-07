// SPDX-License-Identifier: AGPL-3.0-or-later
//! The corrupted breaches on the players' world map: the global map data (class 3780) of the
//! slot-2 world entity ([`super::land_claims`]) lists one point per breach that stands.
//!
//! Observed (our retail Windsward capture: 123 breach points; client slices): a point stands at
//! its breach encounter's place, with the type its slice's root names ([`MAP_TYPES`]), the
//! breach's difficulty as its number and flag 0.
//!
//! Inferred: a breach stands from its group's choice until its success, with or without a player
//! near (retail showed 123 at once); the keys are ours (retail's rule is Unknown).

use nw_messages::global_map_data::MapPoint;

use super::dungeon_script::{DungeonRun, mixed};

/// The map point type of each breach slice (Observed: the text field of the root's component
/// `{DEE3F31F-BD45-481B-B8E4-F18F57465DA8}`). The Myrkgard slices (8008, 8009) belong to no
/// spawn group and are left out.
const MAP_TYPES: [(&str, u16); 6] = [
    ("/enc_darkness_minor_monolith_00.dynamicslice", 8001),
    ("/enc_darkness_minor_grove_00.dynamicslice", 8002),
    ("/enc_darkness_minor_portal_00.dynamicslice", 8004),
    ("/enc_darkness_major_monolith_00.dynamicslice", 8005),
    ("/enc_darkness_major_portal_00.dynamicslice", 8006),
    ("/enc_darkness_minor_hive_00.dynamicslice", 8007),
];
/// The flag of every retail breach point.
const BREACH_FLAG: u8 = 0;
/// Mixed into a point's key (ours).
const KEY_SALT: u64 = 3780 << 32;

/// The map point type of the breach slice `slice`.
fn map_type(slice: &str) -> Option<u16> {
    MAP_TYPES
        .iter()
        .find(|(end, _)| slice.ends_with(end))
        .map(|(_, kind)| *kind)
}

/// The points of the breaches of `run` that stand: of a spawn group, its choice, run by this sim
/// (`owned`, by encounter; none means all) and not won.
pub(super) fn breach_points(run: &DungeonRun, owned: &[bool]) -> Vec<MapPoint> {
    (0_u64..)
        .zip(run.script().encounters.iter().enumerate())
        .filter_map(|(key, (index, encounter))| {
            let kind = map_type(&encounter.slice)?;
            let stands = encounter.spawn_group.is_some()
                && owned.get(index).copied().unwrap_or(true)
                && run.chosen(index)
                && !run.held(index)
                && !run.encounter_done(index);
            stands.then(|| MapPoint {
                key: mixed(KEY_SALT | key),
                x: encounter.position[0],
                y: encounter.position[1],
                kind,
                number: encounter.difficulty.unwrap_or_default(),
                flag: BREACH_FLAG,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_breach_slice_has_its_retail_type_and_others_none() {
        let path = |kind: &str| format!("slices/darkness/events/minor/minor_{kind}/enc_darkness_minor_{kind}_00.dynamicslice");
        assert_eq!(map_type(&path("monolith")), Some(8001));
        assert_eq!(map_type(&path("grove")), Some(8002));
        assert_eq!(map_type(&path("hive")), Some(8007));
        assert_eq!(
            map_type("slices/darkness/events/pois/enc_darkness_major_portal_sm_01.dynamicslice"),
            None
        );
    }
}
