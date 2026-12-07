// SPDX-License-Identifier: AGPL-3.0-or-later
//! Item skins and dyes (run-15 items2 study): the skin each item gives to the transmog
//! collection, which items a skin fits, the skins every character has for free, and the dye
//! colors and dye items.
//!
//! **Skin ids (Observed).** A skin is the CRC-32 of a lowercase appearance id: all 423 skins of
//! a retail `SkinCollection` match. An armor item gives the `AppearanceName` of the
//! `ArmorAppearanceDefinitions` row its `ArmorAppearanceM` names (2676 of 2677 rows whose
//! appearance is collected; the name is shared by both genders); a weapon or tool gives its
//! `WeaponAppearanceOverride`, else its own `ItemID` (1448 of 1450).
//!
//! **What a skin fits (best guess).** A skin goes on an item of the same kind: armor of the same
//! paperdoll slot (`EquippableHead`, ...), a weapon or tool of the same type (the class part
//! after its `Equippable` part, as in `Weapon+EquippableTwoHand+GreatSword+Melee`).
//!
//! **Free skins (Observed: `ItemSkinData`).** 2612 of 2621 rows are entitlements (store,
//! Twitch, season and leaderboard rewards) and are never granted here. Of the 9 others, the 5
//! without an `Outfit` (the hide-armor skins) are every character's; the 4 of the
//! `RabbitsRevenge2024` outfit come from that event (best guess: an outfit is an event reward).
//!
//! **Published look (Observed: 427 armor slots of retail `PublishedData`, the character select
//! look).** Each armor slot holds the CRC-32 of the lowercase `ArmorAppearanceDefinitions`
//! `ItemID` the character shows there, of its gender (`m_DynastyWarriorHeavy_Chest`): store
//! skins appear in them, so a worn skin counts over its item ([`SkinCatalog::published_look`]).

use std::collections::{HashMap, HashSet};

use nw_formats::objectstream::lowercase_crc32;

use crate::Tables;
use crate::perks::parts;
use crate::starter::EquipSlot;

/// The armor slots of a published look, in [`PublishedLook`] order.
pub const PUBLISHED_SLOTS: [EquipSlot; 5] = [
    EquipSlot::Head,
    EquipSlot::Chest,
    EquipSlot::Hands,
    EquipSlot::Legs,
    EquipSlot::Feet,
];
/// The appearance a character shows in each slot of [`PUBLISHED_SLOTS`]: the CRC-32 of the
/// lowercase gendered appearance id, 0 for a slot it wears nothing in.
pub type PublishedLook = [u32; PUBLISHED_SLOTS.len()];
/// A published look slot that shows nothing.
pub const NO_APPEARANCE: u32 = 0;

/// The start of the class part that names where an item is worn.
const EQUIPPABLE_PREFIX: &str = "Equippable";
/// The class parts of the armor slots: a skin of one of these goes on armor of the same slot.
const ARMOR_SLOTS: [&str; 5] = [
    "EquippableHead",
    "EquippableChest",
    "EquippableHands",
    "EquippableLegs",
    "EquippableFeet",
];
/// The class parts of items whose appearance is a weapon appearance.
const WEAPON_SLOTS: [&str; 4] = [
    "EquippableMainHand",
    "EquippableTwoHand",
    "EquippableOffHand",
    "EquippableTool",
];

/// The kind of item a skin goes on, from an item's class parts: the armor slot part, else the
/// part after the `Equippable` part (the weapon or tool type), else that part.
pub fn skin_kind(classes: &[String]) -> Option<String> {
    let at = classes
        .iter()
        .position(|part| part.starts_with(EQUIPPABLE_PREFIX))?;
    let slot = &classes[at];
    if ARMOR_SLOTS
        .iter()
        .any(|armor| armor.eq_ignore_ascii_case(slot))
    {
        return Some(slot.to_lowercase());
    }
    Some(classes.get(at + 1).unwrap_or(slot).to_lowercase())
}

/// One `MasterItemDefinitions` row as the skins need it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkinItemRow {
    /// `ItemID`.
    pub item_id: String,
    /// The parts of `ItemClass`.
    pub classes: Vec<String>,
    /// `ArmorAppearanceM`.
    pub armor_appearance: Option<String>,
    /// `ArmorAppearanceF`.
    pub armor_appearance_female: Option<String>,
    /// `WeaponAppearanceOverride`.
    pub weapon_appearance: Option<String>,
}

/// What a [`SkinCatalog`] is built from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkinSource {
    /// The item rows.
    pub items: Vec<SkinItemRow>,
    /// `ArmorAppearanceDefinitions`: (`ItemID`, `AppearanceName`).
    pub armor_appearances: Vec<(String, Option<String>)>,
    /// The `ToItemID` of the `ItemSkinData` rows every character has.
    pub free_items: Vec<String>,
    /// The `ToItemID` of the other `ItemSkinData` rows: the store, Twitch, season and event
    /// skins, granted to all while `[shop] all_cosmetics_free` is on.
    pub granted_items: Vec<String>,
}

impl SkinSource {
    /// The skin rows of `tables`.
    pub fn from_tables(tables: &Tables) -> Self {
        let filled = |cell: &Option<String>| cell.clone().filter(|text| !text.trim().is_empty());
        Self {
            items: tables
                .master_item_definitions
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| SkinItemRow {
                    item_id: row.item_id.clone(),
                    classes: parts(row.item_class.as_deref()),
                    armor_appearance: filled(&row.armor_appearance_m),
                    armor_appearance_female: filled(&row.armor_appearance_f),
                    weapon_appearance: filled(&row.weapon_appearance_override),
                })
                .collect(),
            armor_appearances: tables
                .armor_appearance_definitions
                .iter()
                .flat_map(|table| &table.rows)
                .map(|row| (row.item_id.clone(), filled(&row.appearance_name)))
                .collect(),
            free_items: tables
                .item_skin_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter(|row| row.is_entitlement == 0 && filled(&row.outfit).is_none())
                .map(|row| row.to_item_id.clone())
                .collect(),
            granted_items: tables
                .item_skin_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter(|row| row.is_entitlement != 0 || filled(&row.outfit).is_some())
                .map(|row| row.to_item_id.clone())
                .collect(),
        }
    }
}

/// The skins of the items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkinCatalog {
    /// The skin of each lowercase item id.
    by_item: HashMap<String, u32>,
    /// The kind each skin goes on ([`skin_kind`]).
    kinds: HashMap<u32, String>,
    /// The skins every character has.
    free: Vec<u32>,
    /// The entitlement and event skins ([`SkinSource::granted_items`]).
    granted: HashSet<u32>,
    /// Whether every character has the granted skins too ([`SkinCatalog::grant_all`]).
    all_granted: bool,
    /// Undying earn store: each sold skin and the entitlements that sell it
    /// ([`SkinCatalog::lock`]).
    locked: HashMap<u32, Vec<String>>,
    /// The published slot and look of each lowercase armor item id.
    armor_looks: HashMap<String, (usize, GenderedLook)>,
    /// The look of each armor skin: that of the first item that gives it.
    skin_looks: HashMap<u32, GenderedLook>,
}

/// The appearance CRCs of one armor look, male and female.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GenderedLook {
    male: u32,
    female: u32,
}

impl GenderedLook {
    const fn of(&self, female: bool) -> u32 {
        if female { self.female } else { self.male }
    }
}

impl SkinCatalog {
    /// The skins of `tables`.
    pub fn from_tables(tables: &Tables) -> Self {
        Self::build(SkinSource::from_tables(tables))
    }

    /// The skins of `source` (module notes).
    pub fn build(source: SkinSource) -> Self {
        let names: HashMap<String, Option<String>> = source
            .armor_appearances
            .into_iter()
            .map(|(item_id, name)| (item_id.to_lowercase(), name))
            .collect();
        let mut catalog = Self::default();
        for row in &source.items {
            let weapon = row.classes.iter().any(|part| {
                WEAPON_SLOTS
                    .iter()
                    .any(|slot| slot.eq_ignore_ascii_case(part))
            });
            let appearance = if weapon {
                Some(
                    row.weapon_appearance
                        .clone()
                        .unwrap_or_else(|| row.item_id.clone()),
                )
            } else {
                row.armor_appearance.as_ref().map(|appearance| {
                    names
                        .get(&appearance.to_lowercase())
                        .cloned()
                        .flatten()
                        .unwrap_or_else(|| appearance.clone())
                })
            };
            let (Some(appearance), Some(kind)) = (appearance, skin_kind(&row.classes)) else {
                continue;
            };
            let skin = lowercase_crc32(&appearance);
            catalog.by_item.insert(row.item_id.to_lowercase(), skin);
            catalog.kinds.entry(skin).or_insert(kind);
            let slot = row.classes.iter().find_map(|part| {
                PUBLISHED_SLOTS
                    .iter()
                    .position(|slot| EquipSlot::of_item_class(part) == Some(*slot))
            });
            if let (Some(slot), Some(male)) = (slot, &row.armor_appearance) {
                let female = row.armor_appearance_female.as_ref().unwrap_or(male);
                let look = GenderedLook {
                    male: lowercase_crc32(male),
                    female: lowercase_crc32(female),
                };
                catalog
                    .armor_looks
                    .insert(row.item_id.to_lowercase(), (slot, look));
                catalog.skin_looks.entry(skin).or_insert(look);
            }
        }
        catalog.free = source
            .free_items
            .iter()
            .filter_map(|item_id| catalog.skin_of(item_id))
            .collect();
        catalog.granted = source
            .granted_items
            .iter()
            .filter_map(|item_id| catalog.skin_of(item_id))
            .collect();
        catalog
    }

    /// Every character has the entitlement and event skins too (`[shop] all_cosmetics_free`,
    /// T075). They are not added to an account's collection: a skin call for one is accepted.
    pub fn grant_all(&mut self) {
        self.all_granted = true;
    }

    /// Whether every character has `skin` without collecting it: one of the granted skins while
    /// they are granted, unless the store sells it.
    pub fn is_granted(&self, skin: u32) -> bool {
        self.all_granted && self.granted.contains(&skin) && !self.locked.contains_key(&skin)
    }

    /// Undying earn store: the skins of `sold` (entitlement, skin item id) are owned only by an
    /// account that holds one of their entitlements; a skin of `free` (skin item ids every
    /// account owns) stays everyone's. Returns how many skins are locked.
    pub fn lock<'a>(
        &mut self,
        sold: impl IntoIterator<Item = (&'a str, &'a str)>,
        free: impl IntoIterator<Item = &'a str>,
    ) -> usize {
        let free: HashSet<u32> = free.into_iter().filter_map(|item| self.skin_of(item)).collect();
        for (entitlement, item) in sold {
            if let Some(skin) = self.skin_of(item).filter(|skin| !free.contains(skin)) {
                self.locked
                    .entry(skin)
                    .or_default()
                    .push(entitlement.to_owned());
            }
        }
        self.locked.len()
    }

    /// Whether an account that holds what `holds` says has `skin` without collecting it.
    pub fn is_owned(&self, skin: u32, holds: impl Fn(&str) -> bool) -> bool {
        self.is_granted(skin)
            || self
                .locked
                .get(&skin)
                .is_some_and(|sellers| sellers.iter().any(|entitlement| holds(entitlement)))
    }

    /// How many distinct skins [`SkinCatalog::grant_all`] grants.
    pub fn granted_count(&self) -> usize {
        self.granted.len()
    }

    /// The skin item `item_id` (any case) gives; `None` for an item without an appearance.
    pub fn skin_of(&self, item_id: &str) -> Option<u32> {
        self.by_item.get(&item_id.to_lowercase()).copied()
    }

    /// The skins every character has.
    pub fn free(&self) -> &[u32] {
        &self.free
    }

    /// The published look of a character of gender `female` who wears `worn` (item id, applied
    /// skin or 0): each armor item's appearance, or its skin's when one is applied ([module
    /// notes](self)). Items that are not armor are left out.
    pub fn published_look<'a>(
        &self,
        worn: impl IntoIterator<Item = (&'a str, u32)>,
        female: bool,
    ) -> PublishedLook {
        let mut look = [NO_APPEARANCE; PUBLISHED_SLOTS.len()];
        for (item_id, skin) in worn {
            let Some((slot, item_look)) = self.armor_looks.get(&item_id.to_lowercase()) else {
                continue;
            };
            let shown = self.skin_looks.get(&skin).unwrap_or(item_look);
            look[*slot] = shown.of(female);
        }
        look
    }

    /// Whether `skin` goes on an item of `classes`.
    pub fn fits(&self, skin: u32, classes: &[String]) -> bool {
        self.kinds
            .get(&skin)
            .is_some_and(|kind| skin_kind(classes).as_deref() == Some(kind.as_str()))
    }
}

/// The dye colors and the dye items.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DyeCatalog {
    /// Whether each `DyeColorData` index is an entitlement (a store color).
    colors: HashMap<u8, bool>,
    /// The color of each lowercase dye item id (`DyeItemDefinitions`).
    items: HashMap<String, u8>,
    /// Whether the store colors are free ([`DyeCatalog::free_store_colors`]).
    store_colors_free: bool,
    /// Undying earn store: store colors of dye packs every account owns.
    free_store: HashSet<u8>,
    /// Undying earn store: each sold store color and the dye packs that sell it.
    sold: HashMap<u8, Vec<String>>,
}

impl DyeCatalog {
    /// The dyes of `tables`; a color index past one byte is left out.
    pub fn from_tables(tables: &Tables) -> Self {
        Self::build(
            tables
                .dye_color_data
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| Some((u8::try_from(row.index).ok()?, row.is_entitlement != 0))),
            tables
                .dye_item_definitions
                .iter()
                .flat_map(|table| &table.rows)
                .filter_map(|row| {
                    Some((row.dye_item_id.clone(), u8::try_from(row.color_index).ok()?))
                }),
        )
    }

    /// The dyes of `colors` (index, is entitlement) and `items` (dye item id, color index).
    pub fn build(
        colors: impl IntoIterator<Item = (u8, bool)>,
        items: impl IntoIterator<Item = (String, u8)>,
    ) -> Self {
        Self {
            colors: colors.into_iter().collect(),
            items: items
                .into_iter()
                .map(|(item_id, color)| (item_id.to_lowercase(), color))
                .collect(),
            store_colors_free: false,
            free_store: HashSet::new(),
            sold: HashMap::new(),
        }
    }

    /// Undying earn store: the colors of the dye packs `free` (dye item ids) may be used by all,
    /// those of `sold` (pack entitlement, dye item id) by an account that holds the pack.
    /// Returns how many colors are sold.
    pub fn lock<'a>(
        &mut self,
        sold: impl IntoIterator<Item = (&'a str, &'a str)>,
        free: impl IntoIterator<Item = &'a str>,
    ) -> usize {
        for item in free {
            if let Some(color) = self.color_of(item) {
                self.free_store.insert(color);
            }
        }
        for (pack, item) in sold {
            if let Some(color) = self.color_of(item).filter(|color| !self.free_store.contains(color)) {
                self.sold.entry(color).or_default().push(pack.to_owned());
            }
        }
        self.sold.len()
    }

    /// Whether an account that holds what `holds` says may use color `index`. A held pack's
    /// color takes no dye item (packs are not counted down on this server).
    pub fn may_use(&self, index: u8, holds: impl Fn(&str) -> bool) -> bool {
        self.is_free_color(index)
            || self
                .sold
                .get(&index)
                .is_some_and(|packs| packs.iter().any(|pack| holds(pack)))
    }

    /// Whether color `index` may be used: a known color that is no entitlement, or any known
    /// color once the store colors are free.
    pub fn is_free_color(&self, index: u8) -> bool {
        self.colors.get(&index).is_some_and(|store| {
            !store || self.store_colors_free || self.free_store.contains(&index)
        })
    }

    /// Every store color may be used, and needs no dye item (`[shop] all_cosmetics_free`, T075:
    /// every account holds every dye pack).
    pub fn free_store_colors(&mut self) {
        self.store_colors_free = true;
    }

    /// Whether a channel set to color `index` takes a dye item: every color but a free store
    /// color.
    pub fn takes_dye_item(&self, index: u8) -> bool {
        let usable = self.store_colors_free
            || self.free_store.contains(&index)
            || self.sold.contains_key(&index);
        !(usable && self.colors.get(&index) == Some(&true))
    }

    /// The color of dye item `item_id` (any case); `None` for an item that is no dye.
    pub fn color_of(&self, item_id: &str) -> Option<u8> {
        self.items.get(&item_id.to_lowercase()).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(item_id: &str, classes: &str, armor: Option<&str>, weapon: Option<&str>) -> SkinItemRow {
        SkinItemRow {
            item_id: item_id.to_owned(),
            classes: parts(Some(classes)),
            armor_appearance: armor.map(str::to_owned),
            armor_appearance_female: armor.map(|male| format!("f_{male}")),
            weapon_appearance: weapon.map(str::to_owned),
        }
    }

    fn catalog() -> SkinCatalog {
        SkinCatalog::build(SkinSource {
            items: vec![
                row(
                    "HeavyChest_MonarchsBluffT3",
                    "EquippableChest+Armor+Heavy",
                    Some("Conquistador_Chest_T2"),
                    None,
                ),
                row(
                    "LightChestT1",
                    "EquippableChest+Armor+Light",
                    Some("Cloth_Shirt_T1"),
                    None,
                ),
                row(
                    "2hBowMonarchsBluffT3",
                    "Weapon+EquippableTwoHand+Bow+Ranged",
                    None,
                    Some("2hBowT3"),
                ),
                row("2hBowT4", "Weapon+EquippableTwoHand+Bow+Ranged", None, None),
                row(
                    "2hGreatSwordT2",
                    "Weapon+EquippableTwoHand+GreatSword+Melee",
                    None,
                    None,
                ),
                row(
                    "Skin_Head_HideHelmet",
                    "EquippableHead+Skin",
                    Some("HideHelmet"),
                    None,
                ),
                row("PotionHealthT1", "Consumable+Potion", None, None),
            ],
            armor_appearances: vec![(
                "Conquistador_Chest_T2".to_owned(),
                Some("Conquistador_Chest".to_owned()),
            )],
            free_items: vec!["Skin_Head_HideHelmet".to_owned(), "NoSuchItem".to_owned()],
            granted_items: vec!["2hBowT4".to_owned()],
        })
    }

    #[test]
    fn the_entitlement_skins_are_everyone_s_only_while_granted() {
        let mut catalog = catalog();
        let store_bow = lowercase_crc32("2hBowT4");
        assert_eq!(catalog.granted_count(), 1);
        assert!(!catalog.is_granted(store_bow), "not granted by default");
        catalog.grant_all();
        assert!(catalog.is_granted(store_bow));
        assert!(
            !catalog.is_granted(lowercase_crc32("Cloth_Shirt_T1")),
            "an item's own look still needs collecting"
        );
    }

    #[test]
    fn a_sold_skin_or_color_is_owned_once_its_entitlement_is_held() {
        let mut catalog = catalog();
        catalog.grant_all();
        let store_bow = lowercase_crc32("2hBowT4");
        assert_eq!(catalog.lock([("Ent_Bow", "2hBowT4")], []), 1);
        assert!(!catalog.is_granted(store_bow));
        assert!(!catalog.is_owned(store_bow, |_| false));
        assert!(catalog.is_owned(store_bow, |held| held == "Ent_Bow"));
        let mut free = self::tests::catalog();
        free.grant_all();
        assert_eq!(free.lock([("Ent_Bow", "2hBowT4")], ["2hBowT4"]), 0, "also free");
        assert!(free.is_owned(store_bow, |_| false));

        const PLAIN: u8 = 4;
        const STORE: u8 = 148;
        const GIFT: u8 = 149;
        let mut dyes = DyeCatalog::build(
            [(PLAIN, false), (STORE, true), (GIFT, true)],
            [("DyeA148".to_owned(), STORE), ("DyeA149".to_owned(), GIFT)],
        );
        assert_eq!(dyes.lock([("gold_dye", "DyeA148")], ["DyeA149"]), 1);
        assert!(dyes.may_use(GIFT, |_| false) && !dyes.takes_dye_item(GIFT));
        assert!(!dyes.may_use(STORE, |_| false));
        assert!(dyes.may_use(STORE, |held| held == "gold_dye") && !dyes.takes_dye_item(STORE));
        assert!(dyes.may_use(PLAIN, |_| false) && dyes.takes_dye_item(PLAIN));
    }

    #[test]
    fn free_store_colors_need_no_dye_item() {
        const PLAIN: u8 = 4;
        const STORE: u8 = 148;
        let mut dyes = DyeCatalog::build([(PLAIN, false), (STORE, true)], Vec::new());
        assert!(!dyes.is_free_color(STORE) && dyes.takes_dye_item(STORE));
        dyes.free_store_colors();
        assert!(dyes.is_free_color(STORE) && !dyes.takes_dye_item(STORE));
        assert!(dyes.is_free_color(PLAIN) && dyes.takes_dye_item(PLAIN));
        assert!(!dyes.is_free_color(5), "an unknown color stays refused");
    }

    #[test]
    fn the_published_look_shows_each_slots_item_or_its_skin_by_gender() {
        let catalog = catalog();
        let worn = [
            ("HeavyChest_MonarchsBluffT3", NO_APPEARANCE),
            ("2hBowT4", NO_APPEARANCE),
        ];
        let chest = PUBLISHED_SLOTS
            .iter()
            .position(|slot| *slot == EquipSlot::Chest)
            .expect("chest");
        let male = catalog.published_look(worn, false);
        assert_eq!(male[chest], lowercase_crc32("Conquistador_Chest_T2"));
        assert_eq!(
            male.iter().filter(|crc| **crc != NO_APPEARANCE).count(),
            1,
            "a weapon has no armor slot"
        );
        assert_eq!(
            catalog.published_look(worn, true)[chest],
            lowercase_crc32("f_Conquistador_Chest_T2")
        );
        let cloth = catalog.skin_of("LightChestT1").expect("skin");
        assert_eq!(
            catalog.published_look([("HeavyChest_MonarchsBluffT3", cloth)], false)[chest],
            lowercase_crc32("Cloth_Shirt_T1"),
            "the skin shows over the item"
        );
        assert_eq!(
            catalog.published_look([], false),
            [NO_APPEARANCE; PUBLISHED_SLOTS.len()]
        );
    }

    #[test]
    fn items_give_their_appearance_as_a_skin() {
        let catalog = catalog();
        assert_eq!(
            catalog.skin_of("heavychest_monarchsbluffT3"),
            Some(lowercase_crc32("Conquistador_Chest"))
        );
        assert_eq!(
            catalog.skin_of("LightChestT1"),
            Some(lowercase_crc32("Cloth_Shirt_T1"))
        );
        assert_eq!(
            catalog.skin_of("2hBowMonarchsBluffT3"),
            Some(lowercase_crc32("2hBowT3"))
        );
        assert_eq!(catalog.skin_of("2hBowT4"), Some(lowercase_crc32("2hBowT4")));
        assert_eq!(catalog.skin_of("PotionHealthT1"), None);
        assert_eq!(catalog.free(), [lowercase_crc32("HideHelmet")]);
    }

    #[test]
    fn a_skin_fits_the_same_slot_or_weapon_type() {
        let catalog = catalog();
        let chest = lowercase_crc32("Conquistador_Chest");
        let bow = lowercase_crc32("2hBowT3");
        assert!(catalog.fits(chest, &parts(Some("EquippableChest+Armor+Light"))));
        assert!(!catalog.fits(chest, &parts(Some("EquippableLegs+Armor+Heavy"))));
        assert!(catalog.fits(bow, &parts(Some("Weapon+EquippableTwoHand+Bow+Ranged"))));
        assert!(!catalog.fits(
            bow,
            &parts(Some("Weapon+EquippableTwoHand+GreatSword+Melee"))
        ));
        assert!(!catalog.fits(0, &parts(Some("EquippableChest"))));
    }

    #[test]
    fn dyes_know_their_colors_and_store_colors() {
        let dyes = DyeCatalog::build(
            [(4, false), (148, true)],
            [("DyeB4".to_owned(), 4), ("DyeA148".to_owned(), 148)],
        );
        assert!(dyes.is_free_color(4));
        assert!(!dyes.is_free_color(148));
        assert!(!dyes.is_free_color(5));
        assert_eq!(dyes.color_of("dyeb4"), Some(4));
        assert_eq!(dyes.color_of("PotionHealthT1"), None);
    }
}
