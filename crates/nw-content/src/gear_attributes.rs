// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T190): the attribute points worn perks add (`PerkData.Affix` ->
//! `AffixStatData.MODConstitution`, `MODFocus`, `MODStrength`, `MODDexterity`,
//! `MODIntelligence`), grown with the item's gear score. They add to the same attribute values
//! as the character's own points: max health (Constitution), the weapon damage scaling and the
//! threshold abilities.
//!
//! **Observed** (build 25810808): only the 33 `PerkID_Stat_BattleRoyale_*` perks have `MOD*`
//! values (30 of one attribute on armour, 15 and 15 of two, 20 on a trinket). The 82 attribute
//! perks of normal gear (`PerkID_Stat_ArmorSentry`, `ExclusiveLabels` `Attribute+Constitution`,
//! `ScalingPerGearScore` `0.018,550:0.00`) name affixes whose `MOD*` cells are all 0: the points
//! they give are not in the datasheets (Unknown: the client's rule, likely in
//! `playerbaseattributes.pbadb` or code). No perk fills `ScalingPerGearScoreAttributes`.
//! An operator may give such a perk its points ([`GearAttributes::with_configured`]); off by
//! default.
//!
//! Inferred: a perk's points are its `MOD*` value (or configured points) times the potency of
//! its item's gear score ([`GearScoreScale`], the scale of the perks' status effects), from the
//! perk's `ScalingPerGearScoreAttributes` cell, else its `ScalingPerGearScore`, rounded down. No
//! retail capture of a geared character's attribute values was compared.

use std::collections::HashMap;

use crate::Tables;
use crate::character_points::ATTRIBUTE_COUNT;
use crate::perk_effects::GearScoreScale;

/// The attribute points of one perk.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PerkAttributes {
    /// The affix's `MOD*` values, by attribute id.
    points: [i64; ATTRIBUTE_COUNT],
    /// How they grow with the item's gear score.
    scale: GearScoreScale,
}

impl PerkAttributes {
    /// The perk of affix values `points` (by attribute id) and the scale of cell `scaling`.
    pub fn new(points: [i64; ATTRIBUTE_COUNT], scaling: Option<&str>) -> Self {
        Self {
            points,
            scale: GearScoreScale::of_cell(scaling),
        }
    }

    /// The points it adds to each attribute on an item of gear score `gear_score` (module
    /// notes); a negative value takes points away.
    pub fn at(&self, gear_score: u32) -> [i64; ATTRIBUTE_COUNT] {
        let potency = self.scale.potency(gear_score);
        // Attribute points: a few dozen.
        #[allow(clippy::cast_possible_truncation, reason = "a few dozen points")]
        self.points
            .map(|points| (points as f64 * potency).floor() as i64)
    }
}

/// The attribute points of every perk whose affix has `MOD*` values, by lowercase `PerkID`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GearAttributes {
    by_perk: HashMap<String, PerkAttributes>,
    /// The scaling cell of every perk with one, by lowercase `PerkID`, for configured points.
    scalings: HashMap<String, String>,
}

impl GearAttributes {
    /// The perks of `tables`.
    pub fn from_tables(tables: &Tables) -> Self {
        let affixes: HashMap<String, [i64; ATTRIBUTE_COUNT]> = tables
            .affix_stat_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| {
                let points = [
                    row.mod_constitution,
                    row.mod_focus,
                    row.mod_strength,
                    row.mod_dexterity,
                    row.mod_intelligence,
                ]
                .map(Option::unwrap_or_default);
                (points != [0; ATTRIBUTE_COUNT]).then(|| (row.status_id.to_lowercase(), points))
            })
            .collect();
        let scaling_of = |row: &crate::generated::PerkData| {
            row.scaling_per_gear_score_attributes
                .as_deref()
                .filter(|cell| !cell.trim().is_empty())
                .or(row.scaling_per_gear_score.as_deref())
                .map(str::to_owned)
        };
        let rows = || tables.perk_data.iter().flat_map(|table| &table.rows);
        let mut attributes = Self::build(rows().filter_map(|row| {
            let points = affixes.get(&row.affix.as_deref()?.trim().to_lowercase())?;
            Some((
                row.perk_id.clone(),
                PerkAttributes::new(*points, scaling_of(row).as_deref()),
            ))
        }));
        for row in rows() {
            if let Some(scaling) = scaling_of(row) {
                attributes
                    .scalings
                    .entry(row.perk_id.to_lowercase())
                    .or_insert(scaling);
            }
        }
        attributes
    }

    /// These perks with the points an operator gives `configured` perks (perk id, points by
    /// attribute id at gear score 100): each grows with its perk's scaling cell and takes the
    /// place of the datasheet's points.
    #[must_use]
    pub fn with_configured(
        mut self,
        configured: impl IntoIterator<Item = (String, [i64; ATTRIBUTE_COUNT])>,
    ) -> Self {
        for (perk, points) in configured {
            let key = perk.to_lowercase();
            let scaling = self.scalings.get(&key).map(String::as_str);
            let attributes = PerkAttributes::new(points, scaling);
            self.by_perk.insert(key, attributes);
        }
        self
    }

    /// The perks `perks` (perk id, points); the first of an id wins.
    pub fn build(perks: impl IntoIterator<Item = (String, PerkAttributes)>) -> Self {
        let mut by_perk = HashMap::new();
        for (perk, attributes) in perks {
            by_perk.entry(perk.to_lowercase()).or_insert(attributes);
        }
        Self {
            by_perk,
            scalings: HashMap::new(),
        }
    }

    /// The points worn perks `perks` (perk id, its item's gear score) add to each attribute, by
    /// attribute id; each sum at least 0.
    pub fn points(&self, perks: &[(&str, u32)]) -> [u32; ATTRIBUTE_COUNT] {
        let mut sums = [0_i64; ATTRIBUTE_COUNT];
        for (perk, gear_score) in perks {
            if let Some(attributes) = self.by_perk.get(&perk.to_lowercase()) {
                for (sum, points) in sums.iter_mut().zip(attributes.at(*gear_score)) {
                    *sum += points;
                }
            }
        }
        sums.map(|sum| u32::try_from(sum.max(0)).unwrap_or(u32::MAX))
    }

    /// How many perks add attribute points.
    pub fn len(&self) -> usize {
        self.by_perk.len()
    }

    /// Whether no perk adds attribute points.
    pub fn is_empty(&self) -> bool {
        self.by_perk.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::character_points::{CONSTITUTION, STRENGTH};

    const CON: usize = CONSTITUTION as usize;
    const STR: usize = STRENGTH as usize;

    #[test]
    fn worn_perks_add_their_points_grown_with_gear_score() {
        let mut both = [0; ATTRIBUTE_COUNT];
        both[CON] = 4;
        both[STR] = 6;
        let mut con = [0; ATTRIBUTE_COUNT];
        con[CON] = 10;
        let attributes = GearAttributes::build([
            ("PerkID_Stat_Both".to_owned(), PerkAttributes::new(both, Some("0.01"))),
            ("PerkID_Stat_Con".to_owned(), PerkAttributes::new(con, None)),
        ]);
        // 1 + 0.01 x (300 - 100) = 3.
        let points = attributes.points(&[("perkid_stat_both", 300), ("PerkID_Stat_Con", 600)]);
        assert_eq!(points[CON], 4 * 3 + 10);
        assert_eq!(points[STR], 18);
        assert_eq!(attributes.points(&[("PerkID_Other", 600)]), [0; ATTRIBUTE_COUNT]);
    }

    #[test]
    fn a_configured_perk_grows_with_its_scaling_cell() {
        let mut attributes = GearAttributes::default();
        attributes
            .scalings
            .insert("perkid_stat_armorsentry".to_owned(), "0.018,550:0.00".to_owned());
        let mut con = [0; ATTRIBUTE_COUNT];
        con[CON] = 2;
        let attributes = attributes.with_configured([("PerkID_Stat_ArmorSentry".to_owned(), con)]);
        // 2 x (1 + 0.018 x 450) = 18.2 at 550 and above.
        assert_eq!(attributes.points(&[("PerkID_Stat_ArmorSentry", 600)])[CON], 18);
        // 2 x (1 + 0.018 x 200) = 9.2.
        assert_eq!(attributes.points(&[("PerkID_Stat_ArmorSentry", 300)])[CON], 9);
    }

    /// The datasheets give the battle royale perks their points and the normal attribute perks
    /// none (module notes).
    #[test]
    #[ignore = "needs the content bundle (NW_CONTENT_DIR)"]
    fn the_content_perks_give_their_points() {
        let layout = crate::layout::ContentLayout::new(
            std::env::var("NW_CONTENT_DIR").expect("NW_CONTENT_DIR"),
            "25810808",
        );
        let bundle = crate::bundle::ContentBundle::load(&layout).expect("bundle");
        let attributes = GearAttributes::from_tables(&bundle.tables);
        assert_eq!(attributes.len(), 33);
        assert_eq!(
            attributes.points(&[("PerkID_Stat_BattleRoyale_ArmorCON", 100)])[CON],
            30
        );
        assert_eq!(
            attributes.points(&[("PerkID_Stat_ArmorSentry", 600)]),
            [0; ATTRIBUTE_COUNT]
        );
    }

    #[test]
    fn a_fraction_of_a_point_is_cut_and_a_sum_stays_at_least_zero() {
        let mut minus = [0; ATTRIBUTE_COUNT];
        minus[CON] = -5;
        let mut con = [0; ATTRIBUTE_COUNT];
        con[CON] = 3;
        let attributes = GearAttributes::build([
            ("Minus".to_owned(), PerkAttributes::new(minus, None)),
            ("Con".to_owned(), PerkAttributes::new(con, Some("0.0025"))),
        ]);
        // 3 x (1 + 0.0025 x 100) = 3.75: 3.
        assert_eq!(attributes.points(&[("Con", 200)])[CON], 3);
        assert_eq!(attributes.points(&[("Minus", 600), ("Con", 200)])[CON], 0);
    }
}
