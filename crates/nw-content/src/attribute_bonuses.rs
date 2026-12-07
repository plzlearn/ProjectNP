// SPDX-License-Identifier: AGPL-3.0-or-later
//! The abilities an attribute value turns on (abilities design note, 2026-10-31): each
//! `AttributeDefinition` row names, in `EquipAbilities`, the `AttributeThresholdAbilityTable`
//! abilities a value of its `Level` or more holds (Focus 100: `Foc_Bonus_100_1,Foc_Bonus_100_2`).
//! Their `AbilityData` cells change the mana and the cooldowns: `MaxMana` (Focus 100: 0.1),
//! `ManaRate` (Focus 100: 0.2) and `CooldownTimer` (Focus 25: -0.03), each a share added to 1.
//! **Observed** (retail `general-other-01`, Focus 250): a mana max of 110, the 100 of
//! `ManaBaseMax` and the 0.1 of `Foc_Bonus_100_1`.
//!
//! A threshold ability's `OnEquipStatusEffect` is the status effect its holder has while it
//! holds the ability ([`AttributeBonuses::equip_effects`]); Observed (build 25810808): the second
//! ability of each row names one (`Foc_Bonus_50_2`: `ATB_Foc_Bonus_50_2_Effect`), and some first
//! abilities too (`Foc_Bonus_50_1`: `ATB_Foc_Bonus_50_1_Effect`, `HealMod` 0.05). Those of the
//! second abilities hold lasting (`BaseDuration` -1) fishing and gathering stats: gathering efficiency (`EFF_*`, the 25 and 200
//! rows), yield (`MULT_*`, 250), luck (`ROL_*`, Constitution 50 and the 350 rows), the fish size
//! roll (Focus 25, 200, 250) and cast distance (Focus 50, [`crate::fishing`]).

use std::collections::{HashMap, HashSet};

use nw_formats::objectstream::lowercase_crc32;

use crate::Tables;
use crate::character_points::ATTRIBUTE_NAMES;
use crate::generated::AbilityData;
use crate::passive_abilities::has_event;

/// Undying (perks1): the `CDRImmediatelyOptions` of the held weapon's abilities.
const ACTIVE_WEAPON: &str = "ActiveWeapon";
/// Undying (perks1): the `CDRImmediatelyOptions` of the `CooldownId` ability.
const ABILITY_SPECIFIC: &str = "AbilitySpecific";

/// Separates the abilities of an `EquipAbilities` cell.
const ABILITY_SEPARATOR: char = ',';

/// Undying (perks1): how many lasting cuts of one ability's cooldown the stats keep (build
/// 25810808: 5 rows cut one ability lasting, a player holds a few).
pub const ABILITY_CUT_SLOTS: usize = 4;

/// What the held abilities add to the mana and the cooldowns, as shares of the base.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AbilityStats {
    /// `MaxMana`.
    pub max_mana: f64,
    /// `ManaRate`.
    pub mana_rate: f64,
    /// `CooldownTimer` (below 0: shorter cooldowns).
    pub cooldown: f64,
    /// Undying (perks1): the lasting `CooldownTimer` of the rows with `CDRImmediatelyOptions`
    /// `ActiveWeapon` and no event ([`lasting_cuts`]): a share of every cooldown of the held
    /// weapon's abilities.
    pub weapon_cooldown: f64,
    /// Undying (perks1): `MaxHealth`, a share of the max health ([`max_health_share`]).
    pub max_health: f64,
    /// Undying (perks1): the lasting `CooldownTimer` of the rows with `AbilitySpecific` and no
    /// event: (CRC-32 of the lowercase `CooldownId`, share); 0: an empty slot.
    pub ability_cooldowns: [(u32, f64); ABILITY_CUT_SLOTS],
}

impl AbilityStats {
    fn plus(self, other: Self) -> Self {
        let mut ability_cooldowns = self.ability_cooldowns;
        for (crc, share) in other.ability_cooldowns.into_iter().filter(|(crc, _)| *crc != 0) {
            if let Some(slot) = ability_cooldowns
                .iter_mut()
                .find(|(own, _)| *own == crc || *own == 0)
            {
                *slot = (crc, slot.1 + share);
            }
        }
        Self {
            max_mana: self.max_mana + other.max_mana,
            mana_rate: self.mana_rate + other.mana_rate,
            cooldown: self.cooldown + other.cooldown,
            weapon_cooldown: self.weapon_cooldown + other.weapon_cooldown,
            max_health: self.max_health + other.max_health,
            ability_cooldowns,
        }
    }

    /// Undying (perks1): these stats times `scale`.
    fn scaled(self, scale: f64) -> Self {
        Self {
            max_mana: self.max_mana * scale,
            mana_rate: self.mana_rate * scale,
            cooldown: self.cooldown * scale,
            weapon_cooldown: self.weapon_cooldown * scale,
            max_health: self.max_health * scale,
            ability_cooldowns: self
                .ability_cooldowns
                .map(|(crc, share)| (crc, share * scale)),
        }
    }

    /// Undying (perks1): the share these stats add to the cooldown of ability `id` (any case),
    /// one of the held weapon's (`weapon`) or not: every cooldown's, the weapon's and the
    /// ability's own.
    pub fn cooldown_share(&self, id: &str, weapon: bool) -> f64 {
        let crc = lowercase_crc32(id);
        let own: f64 = self
            .ability_cooldowns
            .iter()
            .filter(|(slot, _)| *slot != 0 && *slot == crc)
            .map(|(_, share)| share)
            .sum();
        self.cooldown + if weapon { self.weapon_cooldown } else { 0.0 } + own
    }
}

/// The lasting cooldown shares of a row: its `CooldownTimer` a share of every cooldown it
/// starts when it has no `CDRImmediatelyOptions`; none for a row with the option and an event,
/// whose timer cuts running cooldowns once at its event ([`crate::passive_abilities`]). Build
/// 25810808: 131 rows with a timer have the option (the flail's `Upgrade_Flail_Slam_Upgrade1`,
/// `AbilitySpecific` for its Slam on a hit; `Foc_Bonus_350_1`, `All` when a heart rune is
/// used); `Foc_Bonus_25_1` (-0.03) has none. Ours added the 131 to every cooldown: the server's
/// flail and life staff cooldowns ended before the client's, and the client played no animation
/// for a press the server took (live 2026-11-14).
///
/// Undying (perks1): whether `row` holds all the time it is held: no event, and none of the
/// conditions that gate it to a moment (after a dodge: `CDROnDodgePerk1-3`,
/// `Global_Common_CDRonDodge`; a hit on a debuffed target: `Passive_Bow_Skirmish_DebuffDur`).
fn lasting(row: &AbilityData) -> bool {
    let filled = |cell: &Option<String>| cell.as_deref().is_some_and(|cell| !cell.trim().is_empty());
    !has_event(row)
        && ![
            &row.after_action,
            &row.after_sequence,
            &row.in_action,
            &row.in_sequence,
            &row.target_status_effect,
            &row.target_status_effect_category,
        ]
        .into_iter()
        .any(filled)
        && row.require_reaction != Some(true)
        && row.track_hit_count != Some(true)
}

/// Undying (perks1): 18 rows have the option and no event, so no event cuts with them: the
/// perks Refreshing (`Global_Common_CDR`, `ActiveWeapon` -0.02: "Reduce max cooldowns by 2%"),
/// Refreshment II, Deadly Frost (`AbilitySpecific` `IceMagic_IceShower` -0.03). Read as a lasting
/// share of the held weapon's cooldowns, or of the named one (Inferred from the texts). Before,
/// they did nothing.
fn lasting_cuts(row: &AbilityData) -> (f64, f64, [(u32, f64); ABILITY_CUT_SLOTS]) {
    let mut cuts = [(0, 0.0); ABILITY_CUT_SLOTS];
    let Some(timer) = row.cooldown_timer.filter(|timer| *timer != 0.0) else {
        return (0.0, 0.0, cuts);
    };
    let options = row
        .cdr_immediately_options
        .as_deref()
        .map(str::trim)
        .filter(|options| !options.is_empty());
    match options {
        None => (timer, 0.0, cuts),
        Some(_) if !lasting(row) => (0.0, 0.0, cuts),
        Some(ACTIVE_WEAPON) => (0.0, timer, cuts),
        Some(ABILITY_SPECIFIC) => {
            if let Some(id) = row
                .cooldown_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
            {
                cuts[0] = (lowercase_crc32(id), timer);
            }
            (0.0, 0.0, cuts)
        }
        Some(_) => (0.0, 0.0, cuts),
    }
}

/// Undying (perks1): the share of the max health `row`'s `MaxHealth` adds while it is held: the
/// perks (Health, `Global_Amulet_HP` 0.03: "Increase max health by 3% of the base value"; the
/// stat swap, the artifacts). None for an attribute threshold ability (`threshold_ids`,
/// lowercase): Observed (`general-other-01`, level 64, Constitution 200, which holds
/// `Con_Bonus_100_1`'s 0.03) a max of exactly 856 + 7168 + 6419 = 14443, so the Constitution
/// table holds it. Inferred: the share is of the whole max; the artifact's `EquipLoadCategory`
/// is not checked.
fn max_health_share(row: &AbilityData, threshold_ids: &HashSet<String>) -> f64 {
    if !lasting(row) || threshold_ids.contains(&row.ability_id.to_lowercase()) {
        return 0.0;
    }
    row.max_health.unwrap_or_default()
}

/// Undying (perks1): the lasting shares held abilities add to status effect durations: the rows
/// without an event that fill `StatusEffectDurationReduction` with `StatusEffectDurationCats`
/// (the effects put on the holder: Freedom, "Reduce the base duration of Slow, Stun, and Root
/// by 3%", `CC` -0.03; Prolonged Favor, `Buff` 0.0786) or `TargetStatusEffectDurationMult`
/// with `TargetStatusEffectDurationCats` / `TargetStatusEffectDurationList` (the effects it puts
/// on others). Read from the rows and texts; before, they did nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DurationMods {
    /// (lowercase category, share) of the effects put on the holder.
    pub incoming: Vec<(String, f64)>,
    /// (lowercase category or `StatusID`, share) of the effects the holder puts on others.
    pub outgoing: Vec<(String, f64)>,
}

impl DurationMods {
    /// The lasting duration shares of `row`; `None` for a row with an event or without them.
    fn of_row(row: &AbilityData) -> Option<Self> {
        if !lasting(row) {
            return None;
        }
        let names = |cells: &[&Option<String>]| -> Vec<String> {
            cells
                .iter()
                .filter_map(|cell| cell.as_deref())
                .flat_map(|cell| cell.split(ABILITY_SEPARATOR))
                .map(|name| name.trim().to_lowercase())
                .filter(|name| !name.is_empty())
                .collect()
        };
        let share_of = |share: Option<f64>, names: Vec<String>| -> Vec<(String, f64)> {
            share
                .filter(|share| *share != 0.0)
                .map_or_else(Vec::new, |share| {
                    names.into_iter().map(|name| (name, share)).collect()
                })
        };
        let mods = Self {
            incoming: share_of(
                row.status_effect_duration_reduction
                    .or(row.status_effect_duration_mult),
                names(&[&row.status_effect_duration_cats]),
            ),
            outgoing: share_of(
                row.target_status_effect_duration_mult,
                names(&[
                    &row.target_status_effect_duration_cats,
                    &row.target_status_effect_duration_list,
                ]),
            ),
        };
        (mods != Self::default()).then_some(mods)
    }
}

/// The threshold abilities of every attribute and their stats.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttributeBonuses {
    /// Attribute id, the `Level` from which they hold, and the abilities.
    thresholds: Vec<(u32, u32, Vec<String>)>,
    /// The stats of the abilities, by lowercase `AbilityID`.
    stats: HashMap<String, AbilityStats>,
    /// The `OnEquipStatusEffect` of the threshold abilities that have one, by lowercase
    /// `AbilityID`.
    equip_effects: HashMap<String, String>,
    /// Undying (perks1): the copies of each ability with stats that count, by lowercase
    /// `AbilityID` (`IsStackableMax` of a stackable row, else 1); an ability not here counts
    /// every copy.
    stack_max: HashMap<String, u32>,
    /// Undying (perks1): the lasting duration shares of the abilities that have them, by
    /// lowercase `AbilityID`.
    durations: HashMap<String, DurationMods>,
}

impl AttributeBonuses {
    /// The bonuses of `tables`: the `EquipAbilities` of each attribute table's rows, and the
    /// `MaxMana`, `ManaRate` and lasting `CooldownTimer` ([`lasting_cuts`]) of every
    /// `AbilityData` row.
    pub fn from_tables(tables: &Tables) -> Self {
        let thresholds = tables.attribute_definition.iter().flat_map(|table| {
            let attribute = ATTRIBUTE_NAMES
                .iter()
                .position(|name| name.eq_ignore_ascii_case(&table.unique_id));
            table.rows.iter().filter_map(move |row| {
                let attribute = u32::try_from(attribute?).ok()?;
                Some((
                    attribute,
                    u32::try_from(row.level).ok()?,
                    row.equip_abilities.as_deref()?.to_owned(),
                ))
            })
        });
        let threshold_ids: HashSet<String> = tables
            .attribute_definition
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| row.equip_abilities.as_deref())
            .flat_map(|cell| cell.split(ABILITY_SEPARATOR))
            .map(|id| id.trim().to_lowercase())
            .collect();
        let stats = tables
            .ability_data
            .iter()
            .flat_map(|table| &table.rows)
            .map(|row| {
                let (cooldown, weapon_cooldown, ability_cooldowns) = lasting_cuts(row);
                (
                    row.ability_id.clone(),
                    AbilityStats {
                        max_mana: row.max_mana.unwrap_or_default(),
                        mana_rate: row.mana_rate.unwrap_or_default(),
                        cooldown,
                        weapon_cooldown,
                        ability_cooldowns,
                        max_health: max_health_share(row, &threshold_ids),
                    },
                )
            })
            .filter(|(_, stats)| *stats != AbilityStats::default());
        let equip_effects = tables
            .ability_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| {
                let effect = row.on_equip_status_effect.as_deref()?.trim();
                (!effect.is_empty()).then(|| (row.ability_id.clone(), effect.to_owned()))
            });
        let stack_max = tables
            .ability_data
            .iter()
            .flat_map(|table| &table.rows)
            .map(|row| {
                let max = if row.is_stackable_ability == Some(true) {
                    row.is_stackable_max
                        .and_then(|max| u32::try_from(max).ok())
                        .unwrap_or(1)
                        .max(1)
                } else {
                    1
                };
                (row.ability_id.to_lowercase(), max)
            })
            .collect();
        let mut bonuses = Self::build(thresholds, stats).with_equip_effects(equip_effects);
        bonuses.stack_max = stack_max;
        bonuses.durations = tables
            .ability_data
            .iter()
            .flat_map(|table| &table.rows)
            .filter_map(|row| Some((row.ability_id.to_lowercase(), DurationMods::of_row(row)?)))
            .collect();
        bonuses
    }

    /// These bonuses with the `OnEquipStatusEffect` of their threshold abilities among
    /// `effects` (ability id, status id); an ability of no threshold is left out.
    #[must_use]
    pub fn with_equip_effects(
        mut self,
        effects: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let threshold: std::collections::HashSet<String> = self
            .thresholds
            .iter()
            .flat_map(|(_, _, abilities)| abilities.iter().map(|ability| ability.to_lowercase()))
            .collect();
        self.equip_effects = effects
            .into_iter()
            .map(|(ability, effect)| (ability.to_lowercase(), effect))
            .filter(|(ability, _)| threshold.contains(ability))
            .collect();
        self
    }

    /// The bonuses of the `thresholds` (attribute id, level, `EquipAbilities` cell) and the
    /// ability `stats` (id, stats).
    pub fn build(
        thresholds: impl IntoIterator<Item = (u32, u32, String)>,
        stats: impl IntoIterator<Item = (String, AbilityStats)>,
    ) -> Self {
        Self {
            thresholds: thresholds
                .into_iter()
                .map(|(attribute, level, cell)| {
                    let abilities = cell
                        .split(ABILITY_SEPARATOR)
                        .map(str::trim)
                        .filter(|ability| !ability.is_empty())
                        .map(str::to_owned)
                        .collect();
                    (attribute, level, abilities)
                })
                .collect(),
            stats: stats
                .into_iter()
                .map(|(id, stats)| (id.to_lowercase(), stats))
                .collect(),
            equip_effects: HashMap::new(),
            stack_max: HashMap::new(),
            durations: HashMap::new(),
        }
    }

    /// The abilities that the attribute values `value_of` (attribute id to its value) hold.
    pub fn abilities(&self, value_of: impl Fn(u32) -> u32) -> Vec<&str> {
        self.thresholds
            .iter()
            .filter(|(attribute, level, _)| value_of(*attribute) >= *level)
            .flat_map(|(_, _, abilities)| abilities.iter().map(String::as_str))
            .collect()
    }

    /// The status effects that the threshold abilities among `abilities` (any case) hold.
    pub fn equip_effects<'a>(
        &'a self,
        abilities: impl IntoIterator<Item = &'a str>,
    ) -> impl Iterator<Item = &'a str> {
        abilities
            .into_iter()
            .filter_map(|ability| self.equip_effects.get(&ability.to_lowercase()))
            .map(String::as_str)
    }

    /// The summed stats of `abilities` (any case; one without stats adds nothing).
    pub fn stats_of<'a>(&self, abilities: impl IntoIterator<Item = &'a str>) -> AbilityStats {
        self.stats_of_scaled(abilities.into_iter().map(|ability| (ability, 1.0)))
    }

    /// Undying (perks1): the summed stats of `abilities` (id in any case, the multiple of its
    /// numbers: a perk's gear score potency), each ability counting at most its stack max of
    /// copies (the strongest first). Before, every copy counted unscaled.
    pub fn stats_of_scaled<'a>(
        &self,
        abilities: impl IntoIterator<Item = (&'a str, f64)>,
    ) -> AbilityStats {
        self.counted(abilities, |id| self.stats.contains_key(id))
            .into_iter()
            .fold(AbilityStats::default(), |sum, (id, scale)| {
                sum.plus(self.stats[&id].scaled(scale))
            })
    }

    /// Undying (perks1): the lasting duration shares of `abilities` (id in any case, the
    /// multiple of its numbers), each counting at most its stack max of copies.
    pub fn durations_of_scaled<'a>(
        &self,
        abilities: impl IntoIterator<Item = (&'a str, f64)>,
    ) -> DurationMods {
        let mut mods = DurationMods::default();
        for (id, scale) in self.counted(abilities, |id| self.durations.contains_key(id)) {
            let own = &self.durations[&id];
            let scaled = |entries: &[(String, f64)]| {
                entries
                    .iter()
                    .map(|(name, share)| (name.clone(), share * scale))
                    .collect::<Vec<_>>()
            };
            mods.incoming.extend(scaled(&own.incoming));
            mods.outgoing.extend(scaled(&own.outgoing));
        }
        mods
    }

    /// Undying (perks1): the copies of `abilities` (id, scale) that `kept` keeps (lowercase id),
    /// at most each one's stack max of them, the strongest first.
    fn counted<'a>(
        &self,
        abilities: impl IntoIterator<Item = (&'a str, f64)>,
        kept: impl Fn(&str) -> bool,
    ) -> Vec<(String, f64)> {
        let mut copies: HashMap<String, Vec<f64>> = HashMap::new();
        for (ability, scale) in abilities {
            let id = ability.to_lowercase();
            if kept(&id) {
                copies.entry(id).or_default().push(scale);
            }
        }
        let mut counted = Vec::new();
        for (id, mut scales) in copies {
            let max = self.stack_max.get(&id).map_or(scales.len(), |max| {
                usize::try_from(*max).unwrap_or(usize::MAX)
            });
            scales.sort_by(|a, b| b.total_cmp(a));
            counted.extend(scales.into_iter().take(max).map(|scale| (id.clone(), scale)));
        }
        counted
    }

    /// Undying (perks1), tests: these bonuses with the lasting duration shares of `rows`.
    #[must_use]
    pub fn with_duration_rows<'a>(
        mut self,
        rows: impl IntoIterator<Item = &'a AbilityData>,
    ) -> Self {
        self.durations = rows
            .into_iter()
            .filter_map(|row| Some((row.ability_id.to_lowercase(), DurationMods::of_row(row)?)))
            .collect();
        self
    }

    /// Undying (perks1), tests: these bonuses with the stack max `stack_max` (id, copies).
    #[must_use]
    pub fn with_stack_max(mut self, stack_max: impl IntoIterator<Item = (String, u32)>) -> Self {
        self.stack_max = stack_max
            .into_iter()
            .map(|(id, max)| (id.to_lowercase(), max))
            .collect();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FOCUS: u32 = 1;
    const STRENGTH: u32 = 2;

    /// The Focus rows 25 and 100 and their abilities (build 25810808).
    fn bonuses() -> AttributeBonuses {
        AttributeBonuses::build(
            [
                (FOCUS, 25, "Foc_Bonus_25_1,Foc_Bonus_25_2".to_owned()),
                (FOCUS, 100, "Foc_Bonus_100_1, Foc_Bonus_100_2".to_owned()),
                (STRENGTH, 25, "Str_Bonus_25_1".to_owned()),
            ],
            [
                (
                    "Foc_Bonus_25_1".to_owned(),
                    AbilityStats {
                        cooldown: -0.03,
                        ..AbilityStats::default()
                    },
                ),
                (
                    "Foc_Bonus_100_1".to_owned(),
                    AbilityStats {
                        max_mana: 0.1,
                        mana_rate: 0.2,
                        ..AbilityStats::default()
                    },
                ),
            ],
        )
    }

    #[test]
    fn an_attribute_value_holds_the_abilities_of_its_rows_and_their_stats_add_up() {
        let bonuses = bonuses();
        let focus = |value: u32| move |attribute: u32| if attribute == FOCUS { value } else { 5 };
        assert!(bonuses.abilities(focus(24)).is_empty());
        assert_eq!(
            bonuses.abilities(focus(250)),
            [
                "Foc_Bonus_25_1",
                "Foc_Bonus_25_2",
                "Foc_Bonus_100_1",
                "Foc_Bonus_100_2"
            ]
        );
        let stats = bonuses.stats_of(bonuses.abilities(focus(250)));
        assert!((stats.max_mana - 0.1).abs() < 1e-9);
        assert!((stats.mana_rate - 0.2).abs() < 1e-9);
        assert!((stats.cooldown + 0.03).abs() < 1e-9);
        assert_eq!(
            bonuses.stats_of(["foc_bonus_25_2"]),
            AbilityStats::default()
        );
    }

    /// Undying (perks1): copies past the stack max add nothing, the strongest count, and each
    /// counts times its scale.
    #[test]
    fn copies_count_to_their_stack_max_each_by_its_scale() {
        let bonuses = bonuses().with_stack_max([("Foc_Bonus_25_1".to_owned(), 2)]);
        let stats = bonuses.stats_of_scaled([
            ("Foc_Bonus_25_1", 1.0),
            ("foc_bonus_25_1", 1.5),
            ("Foc_Bonus_25_1", 1.2),
        ]);
        assert!((stats.cooldown + 0.03 * 2.7).abs() < 1e-9);
    }

    fn row(fields: serde_json::Value) -> AbilityData {
        serde_json::from_value(fields).expect("row")
    }

    #[test]
    fn a_cooldown_cut_at_an_event_is_no_lasting_share() {
        let cuts = |fields: serde_json::Value| lasting_cuts(&row(fields));
        let (all, weapon, _) =
            cuts(serde_json::json!({"ability_id": "A", "cooldown_timer": -0.03}));
        assert!((all + 0.03).abs() < 1e-9 && weapon == 0.0);
        let (all, _, _) = cuts(serde_json::json!({
            "ability_id": "A", "cooldown_timer": -0.03, "cdr_immediately_options": " "
        }));
        assert!((all + 0.03).abs() < 1e-9);
        for options in ["AbilitySpecific", "All", "ActiveWeapon"] {
            let (all, weapon, specific) = cuts(serde_json::json!({
                "ability_id": "A", "on_hit": true, "cooldown_timer": -0.05,
                "cdr_immediately_options": options, "cooldown_id": "Ability_X"
            }));
            assert_eq!((all, weapon), (0.0, 0.0), "{options}");
            assert_eq!(specific[0].0, 0, "{options}");
        }
        assert_eq!(cuts(serde_json::json!({"ability_id": "A"})).0, 0.0);
    }

    /// Undying (perks1): Freedom (`Global_Armor_DurCC`, 4 copies stack) shortens the CC put on
    /// the holder; a row with a target list lengthens what the holder puts on others; a row with
    /// an event (Shield Bash's perk) holds nothing lasting.
    #[test]
    fn lasting_duration_shares_come_from_rows_without_an_event() {
        let rows = [
            row(serde_json::json!({
                "ability_id": "Global_Armor_DurCC",
                "status_effect_categories": "CC",
                "status_effect_duration_reduction": -0.03,
                "status_effect_duration_cats": "CC"
            })),
            row(serde_json::json!({
                "ability_id": "Test_Outgoing",
                "target_status_effect_duration_mult": 0.1,
                "target_status_effect_duration_cats": "Burn",
                "target_status_effect_duration_list": "Rapier_Bleed_DOT"
            })),
            row(serde_json::json!({
                "ability_id": "GlobalPerk_Ability_Shield_ShieldBash",
                "on_hit": true,
                "target_status_effect_duration_cats": "Buff",
                "target_status_effect_duration_mult": -0.15
            })),
            row(serde_json::json!({
                "ability_id": "Passive_Bow_Skirmish_DebuffDur",
                "require_reaction": true,
                "target_status_effect_category": "Debuff",
                "target_status_effect_duration_cats": "Debilitate,DoT",
                "target_status_effect_duration_mult": 0.2
            })),
        ];
        let bonuses = AttributeBonuses::default()
            .with_duration_rows(&rows)
            .with_stack_max([("Global_Armor_DurCC".to_owned(), 4)]);
        let mods = bonuses.durations_of_scaled([
            ("Global_Armor_DurCC", 1.5),
            ("Global_Armor_DurCC", 1.0),
            ("Test_Outgoing", 1.0),
            ("GlobalPerk_Ability_Shield_ShieldBash", 1.0),
            ("Passive_Bow_Skirmish_DebuffDur", 1.0),
        ]);
        let incoming: f64 = mods.incoming.iter().map(|(_, share)| share).sum();
        assert!((incoming + 0.075).abs() < 1e-9);
        assert!(mods.incoming.iter().all(|(name, _)| name == "cc"));
        assert_eq!(
            mods.outgoing,
            [("burn".to_owned(), 0.1), ("rapier_bleed_dot".to_owned(), 0.1)]
        );
    }

    /// Undying (perks1): the Health perk adds its `MaxHealth`; Constitution 100's does not (the
    /// Constitution table holds it).
    #[test]
    fn a_perks_max_health_counts_and_a_thresholds_does_not() {
        let thresholds: HashSet<String> = ["con_bonus_100_1".to_owned()].into_iter().collect();
        let amulet = row(serde_json::json!({"ability_id": "Global_Amulet_HP", "max_health": 0.03}));
        let con = row(serde_json::json!({"ability_id": "Con_Bonus_100_1", "max_health": 0.03}));
        assert!((max_health_share(&amulet, &thresholds) - 0.03).abs() < 1e-12);
        assert_eq!(max_health_share(&con, &thresholds), 0.0);
    }

    /// Undying (perks1): Refreshing (`Global_Common_CDR`) and Deadly Frost
    /// (`GlobalPerk_Ability_IceGauntlet_DeadlyFrost`) name no event: lasting cuts of the held
    /// weapon's cooldowns and of the Ice Shower's.
    #[test]
    fn a_cut_without_an_event_lasts_for_its_scope() {
        let refreshing = lasting_cuts(&row(serde_json::json!({
            "ability_id": "Global_Common_CDR",
            "is_stackable_ability": true,
            "is_stackable_max": 3,
            "cdr_immediately_options": "ActiveWeapon",
            "cooldown_timer": -0.02
        })));
        assert!(refreshing.0 == 0.0 && (refreshing.1 + 0.02).abs() < 1e-9);
        let frost = lasting_cuts(&row(serde_json::json!({
            "ability_id": "GlobalPerk_Ability_IceGauntlet_DeadlyFrost",
            "cooldown_id": "IceMagic_IceShower",
            "cdr_immediately_options": "AbilitySpecific",
            "cooldown_timer": -0.03
        })));
        assert_eq!(frost.2[0], (lowercase_crc32("icemagic_iceshower"), -0.03));
        let dodge = lasting_cuts(&row(serde_json::json!({
            "ability_id": "Global_Common_CDRonDodge",
            "after_action": "Dodge",
            "duration": 2.0,
            "cdr_immediately_options": "ActiveWeapon",
            "cooldown_timer": -0.005
        })));
        assert!(dodge.0 == 0.0 && dodge.1 == 0.0, "only after a dodge");
        let stats = AbilityStats {
            cooldown: -0.01,
            weapon_cooldown: refreshing.1,
            ability_cooldowns: frost.2,
            ..AbilityStats::default()
        };
        let stats = stats.plus(stats.scaled(0.5));
        let frost_share = stats.cooldown_share("IceMagic_IceShower", true);
        assert!((frost_share + 0.015 + 0.03 + 0.045).abs() < 1e-9);
        assert!((stats.cooldown_share("Ability_Rune", false) + 0.015).abs() < 1e-9);
    }

    /// The real rows: Focus 25 cuts every cooldown by 3 %; Focus 350 and the Slam's first
    /// upgrade cut only at their events (build 25810808).
    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_event_cuts_are_no_lasting_share() {
        let bundle = crate::ContentBundle::load(&crate::layout::repo_layout()).expect("bundle");
        let bonuses = AttributeBonuses::from_tables(&bundle.tables);
        assert!((bonuses.stats_of(["Foc_Bonus_25_1"]).cooldown + 0.03).abs() < 1e-9);
        for event_cut in [
            "Foc_Bonus_350_1",
            "Upgrade_Flail_Slam_Upgrade1",
            "Passive_Flail_Eldritch_Passive2",
            "GlobalPerk_Ability_Flail_DefensiveStrike",
        ] {
            assert_eq!(bonuses.stats_of([event_cut]).cooldown, 0.0, "{event_cut}");
        }
    }

    #[test]
    fn a_held_threshold_ability_holds_its_equip_effect() {
        let bonuses = bonuses().with_equip_effects([
            (
                "Foc_Bonus_25_2".to_owned(),
                "ATB_Foc_Bonus_25_2_Effect".to_owned(),
            ),
            ("Not_A_Threshold".to_owned(), "Some_Effect".to_owned()),
        ]);
        let effects: Vec<&str> = bonuses
            .equip_effects(["foc_bonus_25_2", "Foc_Bonus_100_1", "Not_A_Threshold"])
            .collect();
        assert_eq!(effects, ["ATB_Foc_Bonus_25_2_Effect"]);
    }

    /// Focus 50 holds `Foc_Bonus_50_2`, whose effect makes the cast 3 % farther (build 25810808).
    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_focus_50_bonus_holds_the_cast_distance_effect() {
        const FOCUS_50: u32 = 50;
        let bundle = crate::ContentBundle::load(&crate::layout::repo_layout()).expect("bundle");
        let bonuses = AttributeBonuses::from_tables(&bundle.tables);
        let abilities =
            bonuses.abilities(|attribute| if attribute == FOCUS { FOCUS_50 } else { 0 });
        let effects: Vec<&str> = bonuses.equip_effects(abilities).collect();
        assert_eq!(
            effects,
            [
                "ATB_Foc_Bonus_25_2_Effect",
                "ATB_Foc_Bonus_50_1_Effect",
                "ATB_Foc_Bonus_50_2_Effect"
            ]
        );
        let fishing = crate::fishing::FishingRules::from_tables(&bundle.tables);
        let stats = fishing.effect_stats(effects);
        assert!((stats.cast_distance - 0.03).abs() < 1e-9);
        assert!((stats.modifiers.size - 0.5).abs() < 1e-9);
    }
}
