// SPDX-License-Identifier: AGPL-3.0-or-later
//! The status effects that worn perks hold (`PerkData.Affix` -> `AffixStatData.StatusEffect`):
//! 138 perks of build 25810808, the tool, armour, amulet and bag tradeskill perks among them
//! (`PerkID_Tools_Efficiency_Mining` -> `Status_Perk_Tools_Efficiency_Mining`).
//!
//! **Observed** (client `FUN_143675f70` reads `ScalingPerGearScore` with `FUN_14367c270`): the
//! cell is a comma list of steps, each `<gearScore>:<scale>`, the first without a gear score
//! (`0.00457,625:0.008`). **Observed** (retail `general-other-01`, the own local effects map at
//! 1792964570474): `Status_Perk_Bags_HarestingWeight` held with potency 2.5078 (a half float)
//! while the player wore a `BagAT4` of gear score 430 (scale `0.00457,625:0.008`):
//! 1 + 0.00457 x (430 - 100) = 2.508. So the potency is 1 plus, from gear score 100 up to the
//! item's, each step's scale per gear score point (Inferred from that one entry: the other two
//! bags, 525 and 580, give 2.94 and 3.19). A perk without the cell has potency 1
//! (`Status_Perk_Weapon_OnCritEmpower`, potency 1 in the same map).
//!
//! A perk with an `EquipAbility` turns those abilities on while it is worn
//! ([`PerkEffects::abilities_on`]: the ability lists test them with `IfAbilityActive`).
//! **Unknown**: `ScalingPerGearScoreAttributes`.
//!
//! Undying (perks1): the cell is a comma list (246 perks of build 25810808 list several, the
//! gems among them). An entry `<ItemClass>:<AbilityID>` holds only while the perk is on an item
//! of that class (Read: `PerkID_Ability_Rapier_Tondo` lists
//! `GlobalPerk_Ability_Rapier_Tondo,Rapier:GlobalPerk_Ability_Rapier_Tondo2`, its item classes
//! are `Rapier+Armor`, and its English text says "If this perk is on a weapon, Tondo also
//! inflicts weaken": the second ability's effect; `ItemClassGSBonus` uses the same
//! `Rapier:700` form). Ids not in the ability tables are left out ([`PerkEffects::unknown`]).
//!
//! Undying (perks1): an equipment set (`EquipmentSetData`, 8 sets) holds each of its perks
//! while the worn items whose `EquipmentSetId` is the set number at least that perk's
//! `PerkNThreshold` ([`PerkEffects::set_perks`]; Read: the set table names placeholder
//! `ItemIds`, the 243 set items name their set in `EquipmentSetId`).

use std::collections::{HashMap, HashSet};

use crate::Tables;

/// Separates the entries of an `EquipAbility` cell.
const ABILITY_SEPARATOR: char = ',';
/// Separates an `EquipAbility` entry's item class and ability.
const ITEM_CLASS_SEPARATOR: char = ':';
/// Separates the classes of an `ItemClass` cell.
const CLASS_SEPARATOR: char = '+';

/// The gear score from which the scale counts (module notes).
const SCALE_FROM_GEAR_SCORE: u32 = 100;
/// The potency of a perk at the scale's start.
const BASE_POTENCY: f64 = 1.0;
/// Separates the steps of a `ScalingPerGearScore` cell.
const STEP_SEPARATOR: char = ',';
/// Separates a step's gear score and scale.
const GEAR_SCORE_SEPARATOR: char = ':';

/// A perk's `ScalingPerGearScore`: how its strength grows with its item's gear score (module
/// notes). The affliction shares of a worn perk's affix grow with it too
/// ([`crate::afflictions::PerkShares`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GearScoreScale {
    /// (gear score from which it applies, scale per point), ascending.
    steps: Vec<(u32, f64)>,
}

impl GearScoreScale {
    /// The scale of `ScalingPerGearScore` cell `scaling`; a missing cell, or one that does not
    /// read, gives none (potency 1 at every gear score).
    pub fn of_cell(scaling: Option<&str>) -> Self {
        Self {
            steps: scaling.map(steps_of).unwrap_or_default(),
        }
    }

    /// The potency on an item of gear score `gear_score` (module notes).
    pub fn potency(&self, gear_score: u32) -> f64 {
        let mut potency = BASE_POTENCY;
        for (index, (from, scale)) in self.steps.iter().enumerate() {
            let start = (*from).max(SCALE_FROM_GEAR_SCORE);
            let end = self
                .steps
                .get(index + 1)
                .map_or(gear_score, |(next, _)| (*next).min(gear_score));
            if end > start {
                potency += scale * f64::from(end - start);
            }
        }
        potency
    }
}

/// The effect one perk holds while its item is worn.
#[derive(Debug, Clone, PartialEq)]
pub struct PerkEffect {
    /// `AffixStatData.StatusEffect`: the effect's `StatusID`.
    pub status_effect: String,
    /// `ScalingPerGearScore`.
    scale: GearScoreScale,
}

impl PerkEffect {
    /// The effect `status_effect` with the scale of `ScalingPerGearScore` cell `scaling`.
    pub fn new(status_effect: &str, scaling: Option<&str>) -> Self {
        Self {
            status_effect: status_effect.to_owned(),
            scale: GearScoreScale::of_cell(scaling),
        }
    }

    /// The potency on an item of gear score `gear_score` (module notes).
    pub fn potency(&self, gear_score: u32) -> f64 {
        self.scale.potency(gear_score)
    }
}

/// The steps of a `ScalingPerGearScore` cell, ascending; none when a step does not read.
fn steps_of(cell: &str) -> Vec<(u32, f64)> {
    let steps: Option<Vec<(u32, f64)>> = cell
        .split(STEP_SEPARATOR)
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .map(|step| match step.split_once(GEAR_SCORE_SEPARATOR) {
            Some((from, scale)) => Some((from.trim().parse().ok()?, scale.trim().parse().ok()?)),
            None => Some((0, step.parse().ok()?)),
        })
        .collect();
    let mut steps = steps.unwrap_or_default();
    steps.sort_by_key(|(from, _)| *from);
    steps
}

/// One ability of a perk's `EquipAbility` cell (module notes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerkAbility {
    /// `AbilityID`.
    pub id: String,
    /// The item class the perk's item must have (`Rapier:`), lowercase; `None`: any item.
    pub item_class: Option<String>,
}

impl PerkAbility {
    /// The entries of `EquipAbility` cell `cell`, in order; empty entries left out.
    pub fn list_of(cell: &str) -> Vec<Self> {
        cell.split(ABILITY_SEPARATOR)
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| match entry.split_once(ITEM_CLASS_SEPARATOR) {
                Some((class, id)) => Self {
                    id: id.trim().to_owned(),
                    item_class: Some(class.trim().to_lowercase()),
                },
                None => Self {
                    id: entry.to_owned(),
                    item_class: None,
                },
            })
            .collect()
    }
}

/// One equipment set: its perks and the worn pieces each needs.
#[derive(Debug, Clone, Default, PartialEq)]
struct EquipmentSet {
    /// (`PerkNThreshold`, `PerkN`).
    perks: Vec<(u32, String)>,
}

/// The effect of every perk that holds one, and the abilities of every perk that turns some on,
/// by lowercase `PerkID`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PerkEffects {
    by_perk: HashMap<String, PerkEffect>,
    abilities: HashMap<String, Vec<PerkAbility>>,
    /// The classes named by an ability's item class (`Rapier:`) of each item that has one, by
    /// lowercase `ItemID`, lowercase.
    gated_classes: HashMap<String, Vec<String>>,
    /// The (perk, ability) entries whose ability no ability table has.
    unknown: Vec<(String, String)>,
    /// The equipment sets, by lowercase `EquipmentSetId`.
    sets: HashMap<String, EquipmentSet>,
    /// The set of each set item, by lowercase `ItemID`: its lowercase `EquipmentSetId`.
    set_of_item: HashMap<String, String>,
    /// Undying (perks1): the `ScalingPerGearScore` of each perk that has one, by lowercase
    /// `PerkID` ([`Self::ability_potency`]).
    scales: HashMap<String, GearScoreScale>,
}

impl PerkEffects {
    /// The effects of `tables`: each perk with an `Affix` whose `AffixStatData` row names a
    /// `StatusEffect`; and each perk's `EquipAbility`.
    pub fn from_tables(tables: &Tables) -> Self {
        let known: HashSet<String> = tables
            .ability_data
            .iter()
            .flat_map(|table| &table.rows)
            .map(|row| row.ability_id.to_lowercase())
            .collect();
        let cells = tables
            .perk_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| Some((row.perk_id.as_str(), row.equip_ability.as_deref()?)));
        let items = tables
            .master_item_definitions
            .iter()
            .flat_map(|table| &table.rows)
            .map(|row| {
                (
                    row.item_id.as_str(),
                    row.item_class.as_deref().unwrap_or_default(),
                )
            });
        let set_items = tables
            .master_item_definitions
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| Some((row.item_id.as_str(), row.equipment_set_id.as_deref()?)));
        let sets = tables
            .equipment_set_data
            .iter()
            .flat_map(|table| &table.rows)
            .map(|row| {
                let mut perks = vec![
                    (row.perk1_threshold, row.perk1.as_str()),
                    (row.perk2_threshold, row.perk2.as_str()),
                ];
                if let (Some(perk), Some(threshold)) = (&row.perk3, row.perk3_threshold) {
                    perks.push((threshold, perk.as_str()));
                }
                (row.equipment_set_id.as_str(), perks)
            });
        let effects: HashMap<String, &str> = tables
            .affix_stat_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| {
                let effect = row
                    .status_effect
                    .as_deref()
                    .filter(|cell| !cell.is_empty())?;
                Some((row.status_id.to_lowercase(), effect))
            })
            .collect();
        Self::build(
            tables
                .perk_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| {
                    let affix = row.affix.as_deref()?.to_lowercase();
                    let effect = effects.get(&affix)?;
                    Some((
                        row.perk_id.clone(),
                        PerkEffect::new(effect, row.scaling_per_gear_score.as_deref()),
                    ))
                }),
        )
        .with_abilities(cells, Some(&known))
        .with_items(items)
        .with_sets(sets, set_items)
        .with_scales(
            tables
                .perk_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| {
                    Some((row.perk_id.as_str(), row.scaling_per_gear_score.as_deref()?))
                }),
        )
    }

    /// Undying (perks1): these effects, with the `ScalingPerGearScore` cells `cells` (perk id,
    /// cell) of the perks' abilities.
    #[must_use]
    pub fn with_scales<'a>(mut self, cells: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        for (perk, cell) in cells {
            self.scales
                .entry(perk.to_lowercase())
                .or_insert_with(|| GearScoreScale::of_cell(Some(cell)));
        }
        self
    }

    /// Undying (perks1): the multiple of the numbers of perk `perk`'s abilities on an item of
    /// gear score `gear_score`: the `{perkMultiplier}` of the perk texts ("Reduce max cooldowns
    /// by {[-0.02 * -100 * {perkMultiplier}]}%"), read as the potency of its
    /// `ScalingPerGearScore` (module notes; Inferred: the same cell, the same multiplier). 1 for
    /// a perk without the cell.
    pub fn ability_potency(&self, perk: &str, gear_score: u32) -> f64 {
        self.scales
            .get(&perk.to_lowercase())
            .map_or(BASE_POTENCY, |scale| scale.potency(gear_score))
    }

    /// These effects, with the equipment sets `sets` (`EquipmentSetId`, (threshold, perk)s)
    /// and the set of each item of `items` (`ItemID`, `EquipmentSetId`).
    pub fn with_sets<'a>(
        mut self,
        sets: impl IntoIterator<Item = (&'a str, Vec<(i64, &'a str)>)>,
        items: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        for (id, perks) in sets {
            let perks = perks
                .into_iter()
                .filter(|(_, perk)| !perk.trim().is_empty())
                .filter_map(|(threshold, perk)| {
                    Some((u32::try_from(threshold).ok()?, perk.trim().to_owned()))
                })
                .collect();
            self.sets.insert(id.to_lowercase(), EquipmentSet { perks });
        }
        self.set_of_item = items
            .into_iter()
            .map(|(item, set)| (item.to_lowercase(), set.trim().to_lowercase()))
            .filter(|(_, set)| !set.is_empty())
            .collect();
        self
    }

    /// The perks the sets of the worn items `worn` (item ids, one per worn piece) hold: each
    /// set perk whose threshold the worn pieces of its set reach.
    pub fn set_perks<'a, 'b>(&'a self, worn: impl IntoIterator<Item = &'b str>) -> Vec<&'a str> {
        let mut pieces: HashMap<&str, u32> = HashMap::new();
        for item in worn {
            if let Some(set) = self.set_of_item.get(&item.to_lowercase()) {
                *pieces.entry(set.as_str()).or_default() += 1;
            }
        }
        let mut held: Vec<&str> = pieces
            .into_iter()
            .filter_map(|(set, count)| Some((self.sets.get(set)?, count)))
            .flat_map(|(set, count)| {
                set.perks
                    .iter()
                    .filter(move |(threshold, _)| count >= *threshold)
                    .map(|(_, perk)| perk.as_str())
            })
            .collect();
        held.sort_unstable();
        held
    }

    /// These effects, with the abilities of the `EquipAbility` cells `cells` (perk id, cell).
    /// With `known` (lowercase ability ids), an entry whose ability it lacks is left out and
    /// listed in [`Self::unknown`].
    pub fn with_abilities<'a>(
        mut self,
        cells: impl IntoIterator<Item = (&'a str, &'a str)>,
        known: Option<&HashSet<String>>,
    ) -> Self {
        for (perk, cell) in cells {
            let mut list = PerkAbility::list_of(cell);
            list.retain(|ability| {
                let found = known.is_none_or(|known| known.contains(&ability.id.to_lowercase()));
                if !found {
                    self.unknown.push((perk.to_owned(), ability.id.clone()));
                }
                found
            });
            if !list.is_empty() {
                self.abilities
                    .entry(perk.to_lowercase())
                    .or_insert(list);
            }
        }
        self
    }

    /// These effects, with the item classes of `items` (`ItemID`, `ItemClass`): only the
    /// classes an ability entry names are kept.
    pub fn with_items<'a>(mut self, items: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let gating: HashSet<&str> = self
            .abilities
            .values()
            .flatten()
            .filter_map(|ability| ability.item_class.as_deref())
            .collect();
        let mut gated_classes = HashMap::new();
        for (item, classes) in items {
            let named: Vec<String> = classes
                .split(CLASS_SEPARATOR)
                .map(|class| class.trim().to_lowercase())
                .filter(|class| gating.contains(class.as_str()))
                .collect();
            if !named.is_empty() {
                gated_classes.insert(item.to_lowercase(), named);
            }
        }
        self.gated_classes = gated_classes;
        self
    }

    /// The abilities perk `perk` (any case) turns on while it is worn on item `item` (an entry
    /// with an item class holds only on an item of that class).
    pub fn abilities_on<'a>(
        &'a self,
        perk: &str,
        item: &str,
    ) -> impl Iterator<Item = &'a str> + use<'a> {
        let classes = self.gated_classes.get(&item.to_lowercase());
        self.abilities
            .get(&perk.to_lowercase())
            .into_iter()
            .flatten()
            .filter(move |ability| {
                ability.item_class.as_ref().is_none_or(|class| {
                    classes.is_some_and(|classes| classes.contains(class))
                })
            })
            .map(|ability| ability.id.as_str())
    }

    /// The (perk, ability) entries of the `EquipAbility` cells whose ability no table has.
    pub fn unknown(&self) -> &[(String, String)] {
        &self.unknown
    }

    /// The effects of `perks` (perk id, effect); the first of an id wins.
    pub fn build(perks: impl IntoIterator<Item = (String, PerkEffect)>) -> Self {
        let mut by_perk = HashMap::new();
        for (perk, effect) in perks {
            by_perk.entry(perk.to_lowercase()).or_insert(effect);
        }
        Self {
            by_perk,
            ..Self::default()
        }
    }

    /// The effect of perk `perk` (any case).
    pub fn of(&self, perk: &str) -> Option<&PerkEffect> {
        self.by_perk.get(&perk.to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `PerkID_Bags_HarestingWeight`'s cell (build 25810808; the data spells it so).
    const BAG_SCALING: &str = "0.00457,625:0.008";
    /// The retail potency, as the half float read it.
    const RETAIL_POTENCY: f64 = 2.507_812_5;
    /// The half float's step near 2.5.
    const HALF_STEP: f64 = 0.001_953_125;

    #[test]
    fn the_potency_of_the_retail_bag_fits_its_gear_score() {
        let bag = PerkEffect::new("Status_Perk_Bags_HarestingWeight", Some(BAG_SCALING));
        assert!((bag.potency(430) - RETAIL_POTENCY).abs() < HALF_STEP);
        assert!((bag.potency(625) - (1.0 + 0.004_57 * 525.0)).abs() < 1e-9);
        assert!(
            (bag.potency(700) - (1.0 + 0.004_57 * 525.0 + 0.008 * 75.0)).abs() < 1e-9,
            "the second step from 625"
        );
        assert!((bag.potency(50) - 1.0).abs() < 1e-12, "below 100: none");
    }

    /// Undying (perks1): `PerkID_Common_CDR` (Refreshing) scales `0.0008,550:0.00`: from gear
    /// score 100 to 550, then flat.
    #[test]
    fn a_perks_abilities_scale_with_its_items_gear_score() {
        let perks = PerkEffects::default().with_scales([("PerkID_Common_CDR", "0.0008,550:0.00")]);
        assert!((perks.ability_potency("perkid_common_cdr", 500) - 1.32).abs() < 1e-9);
        assert!((perks.ability_potency("PerkID_Common_CDR", 700) - 1.36).abs() < 1e-9);
        assert!((perks.ability_potency("PerkID_Other", 700) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn a_perk_without_scaling_or_with_a_bad_cell_has_potency_one() {
        let plain = PerkEffect::new("Status_Perk_Weapon_OnCritEmpower", None);
        assert!((plain.potency(600) - 1.0).abs() < 1e-12);
        let bad = PerkEffect::new("Status_Perk_Lucky", Some("x,625:0"));
        assert!((bad.potency(600) - 1.0).abs() < 1e-12);
        let stops = PerkEffect::new("Status_Perk_Lucky", Some("0.00909090909090909,625:0"));
        assert!(
            (stops.potency(700) - stops.potency(625)).abs() < 1e-12,
            "a scale of 0 from 625"
        );
    }

    #[test]
    fn perks_are_found_by_their_id_in_any_case() {
        let effects = PerkEffects::build([(
            "PerkID_Tools_Efficiency_Mining".to_owned(),
            PerkEffect::new("Status_Perk_Tools_Efficiency_Mining", Some("7.27E-3")),
        )]);
        let effect = effects.of("perkid_tools_efficiency_mining").expect("perk");
        assert_eq!(effect.status_effect, "Status_Perk_Tools_Efficiency_Mining");
        assert!(effects.of("PerkID_Common_Luck").is_none());
    }

    #[test]
    fn a_perk_names_the_ability_it_turns_on_in_any_case() {
        const ABILITY: &str = "GlobalPerk_Ability_Sword_WhirlingBlade";
        let effects = PerkEffects::build([])
            .with_abilities([("PerkID_Ability_Sword_WhirlingBlade", ABILITY)], None);
        assert_eq!(
            effects
                .abilities_on("perkid_ability_sword_whirlingblade", "1hSwordT5")
                .collect::<Vec<_>>(),
            [ABILITY]
        );
        assert_eq!(effects.abilities_on("PerkID_Common_Luck", "").count(), 0);
    }

    /// `PerkID_Ability_Rapier_Tondo`'s cell (build 25810808).
    const TONDO: &str = "GlobalPerk_Ability_Rapier_Tondo,Rapier:GlobalPerk_Ability_Rapier_Tondo2";

    #[test]
    fn a_comma_list_turns_on_each_ability_and_a_class_entry_only_on_its_class() {
        let effects = PerkEffects::build([])
            .with_abilities([("PerkID_Ability_Rapier_Tondo", TONDO)], None)
            .with_items([
                ("1hRapierT5", "Weapon+EquippableMainHand+Rapier+Melee"),
                ("MediumChestT5", "Armor+EquippableChest+Medium"),
            ]);
        let on = |item: &str| {
            effects
                .abilities_on("PerkID_Ability_Rapier_Tondo", item)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            on("1HRAPIERT5"),
            [
                "GlobalPerk_Ability_Rapier_Tondo",
                "GlobalPerk_Ability_Rapier_Tondo2"
            ],
            "on the rapier: both"
        );
        assert_eq!(
            on("MediumChestT5"),
            ["GlobalPerk_Ability_Rapier_Tondo"],
            "on armour: the first only"
        );
        assert_eq!(on("Unknown_Item"), ["GlobalPerk_Ability_Rapier_Tondo"]);
    }

    #[test]
    fn an_unknown_or_empty_entry_is_left_out_and_listed() {
        let known: HashSet<String> = ["a_known".to_owned()].into();
        let effects = PerkEffects::build([]).with_abilities(
            [
                ("PerkID_Gem", " A_Known , ,Not_Here,."),
                ("PerkID_None", "Missing"),
            ],
            Some(&known),
        );
        assert_eq!(
            effects.abilities_on("PerkID_Gem", "").collect::<Vec<_>>(),
            ["A_Known"]
        );
        assert_eq!(effects.abilities_on("PerkID_None", "").count(), 0);
        assert_eq!(
            effects.unknown(),
            [
                ("PerkID_Gem".to_owned(), "Not_Here".to_owned()),
                ("PerkID_Gem".to_owned(), ".".to_owned()),
                ("PerkID_None".to_owned(), "Missing".to_owned()),
            ]
        );
    }

    #[test]
    fn a_list_entry_reads_its_class() {
        assert_eq!(
            PerkAbility::list_of(TONDO),
            [
                PerkAbility {
                    id: "GlobalPerk_Ability_Rapier_Tondo".to_owned(),
                    item_class: None,
                },
                PerkAbility {
                    id: "GlobalPerk_Ability_Rapier_Tondo2".to_owned(),
                    item_class: Some("rapier".to_owned()),
                },
            ]
        );
    }

    /// The real tables: 246 perks list several abilities; Tondo's second only on a rapier.
    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_comma_lists_split() {
        let bundle = crate::ContentBundle::load(&crate::layout::repo_layout()).expect("bundle");
        let effects = PerkEffects::from_tables(&bundle.tables);
        let listed = effects.abilities.values().filter(|list| list.len() > 1).count();
        assert!(listed >= 240, "{listed}");
        assert_eq!(
            effects
                .abilities_on("PerkID_Gem_OpportunistGem1", "")
                .count(),
            effects.abilities["perkid_gem_opportunistgem1"].len()
        );
        assert!(effects.abilities_on("PerkID_Gem_OpportunistGem1", "").count() > 1);
        assert!(!effects.unknown().is_empty());
    }

    /// Tenacity (build 25810808): Perk1 from 2 pieces, Perk2 from 4.
    #[test]
    fn a_set_holds_each_perk_from_its_piece_count() {
        let effects = PerkEffects::build([]).with_sets(
            [(
                "SetBonus_Tenacity",
                vec![
                    (2, "PerkID_SetBonus_Tenacity_Perk1"),
                    (4, "PerkID_SetBonus_Tenacity_Perk2"),
                ],
            )],
            [
                ("Set_Tenacity_Ring", "SetBonus_Tenacity"),
                ("Set_Tenacity_Head", "SetBonus_Tenacity"),
                ("Set_Tenacity_Chest", "SetBonus_Tenacity"),
                ("Set_Tenacity_Feet", "SetBonus_Tenacity"),
                ("Other_Head", ""),
            ],
        );
        assert!(effects.set_perks(["Set_Tenacity_Ring", "Other_Head"]).is_empty());
        assert_eq!(
            effects.set_perks(["set_tenacity_ring", "Set_Tenacity_Head", "Other_Head"]),
            ["PerkID_SetBonus_Tenacity_Perk1"]
        );
        assert_eq!(
            effects.set_perks([
                "Set_Tenacity_Ring",
                "Set_Tenacity_Head",
                "Set_Tenacity_Chest",
                "Set_Tenacity_Feet"
            ]),
            [
                "PerkID_SetBonus_Tenacity_Perk1",
                "PerkID_SetBonus_Tenacity_Perk2"
            ]
        );
    }

    /// The real sets: 4 Tenacity pieces hold both perks, whose abilities include the grit life
    /// steal.
    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_tenacity_set_holds_its_perks() {
        let bundle = crate::ContentBundle::load(&crate::layout::repo_layout()).expect("bundle");
        let effects = PerkEffects::from_tables(&bundle.tables);
        let worn: Vec<&str> = effects
            .set_of_item
            .iter()
            .filter(|(_, set)| set.as_str() == "setbonus_tenacity")
            .map(|(item, _)| item.as_str())
            .take(4)
            .collect();
        let perks = effects.set_perks(worn);
        assert_eq!(perks.len(), 2, "{perks:?}");
        assert!(
            perks
                .iter()
                .flat_map(|perk| effects.abilities_on(perk, ""))
                .any(|ability| ability == "AbilityTable_SetBonus_Tenacity_Perk2_GritLifeSteal")
        );
    }
}
