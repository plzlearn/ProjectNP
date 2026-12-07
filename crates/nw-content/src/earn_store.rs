// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying earn store (2026-12-06): the offers of the store and the cosmetics it locks, from the
//! game data's store products (`javelindata_storeproducts`) and store entitlements
//! (`javelindata_entitlements`, `SourceType` `Store`).
//!
//! A product names no entitlement, so each is matched to the store entitlements it gives:
//! first by the retail catalog (`store_retail_offers.json`: the 368 offers of one retail catalog
//! reply, `unlock_store_content` capture, call 57), then by id (same id, same id without its
//! prefixes, a set product's id inside its pieces' ids, the same words). An entitlement that no
//! product gives is not sold: the client's store leaves out an offer with no product
//! (`entitlementsdatahandler.luac`), so it stays every account's ([`EarnStore::unlisted`]).
//!
//! Not sold: housing items, pets and decor sets (the sim makes no housing item from an
//! entitlement), Marks of Fortune (no real money), services (server transfer), season pass tier
//! skips and old season passes, the season XP booster (the sim applies no season XP boost),
//! titles and promo entitlements without a product.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use nw_protocol::cosmetics::{Cosmetic, CosmeticKind};
use nw_protocol::store_api::{
    GEAR_SET_LOADOUT, MAX_GEAR_SETS, OfferCategory, OfferGrant, StoreEntitlement, StoreOffer,
    TRANSMOG_TOKEN,
};
use serde::Deserialize;

use crate::bundle::english;
use crate::generated::{EntitlementData, StoreProductData};

/// One retail catalog offer (`store_retail_offers.json`).
#[derive(Debug, Deserialize)]
struct RetailOffer {
    product: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    /// (alias, `Durable`/`Consumable`/`Wallet`, amount).
    entitlements: Vec<(String, String, u32)>,
}

/// The retail catalog reply the offers were taken from.
const RETAIL_OFFERS: &str = include_str!("store_retail_offers.json");
/// `SourceType` of a store entitlement.
const STORE_SOURCE: &str = "Store";
/// Retail entitlement kind of a count.
const CONSUMABLE_KIND: &str = "Consumable";
/// Product types never sold here.
const UNSOLD_PRODUCT_TYPES: [&str; 4] = ["MarksOfFortune", "HousingItem", "HousingSet", "HousePet"];
/// Product types that are sets: they give every piece whose id holds theirs.
const SET_PRODUCT_TYPES: [&str; 4] = ["ApparelSkinSet", "ToolSkinSet", "Bundle", "GuildCrestPack"];
/// The shortest id core a containment match uses.
const MIN_CORE: usize = 5;
/// Id prefixes left out of a core, lowercase.
const PREFIXES: [&str; 27] = [
    "armor_",
    "entitlementskin_",
    "entitlement_skin_",
    "entitlementmount_",
    "entitlementcampskin_",
    "entitlement_",
    "entskin_",
    "entmtx_",
    "ent_skin_",
    "entmount_",
    "ent_",
    "storeitem_",
    "store_",
    "skin_",
    "mtx_",
    "weaponskin_",
    "weapon_",
    "apparel_",
    "tool_",
    "mount_",
    "bundle_",
    "emote_",
    "campskin_",
    "camp_",
    "icon_",
    "mountattachment_",
    "instrument_",
];
/// Words left out of a word match.
const NOISE_WORDS: [&str; 13] = [
    "instrument",
    "ent", "entitlement", "skin", "mtx", "storeitem", "store", "weapon", "apparel", "tool",
    "item", "1h", "2h",
];
/// Words that name the same thing.
const SAME_WORDS: [(&str, &str); 6] = [
    ("longsword", "sword"),
    ("shieldt", "shield"),
    ("kiteshield", "shield"),
    ("blunderbass", "blunderbuss"),
    ("lifestaff", "lifestaff"),
    ("warhammer", "warhammer"),
];

/// The boosters the store sells and the sim honours (5818 starts their effect): product, token,
/// tokens per pack (Observed: retail catalog `Token_*_Boost`, 5 of `Ent_StatusEffect_Token_*`).
/// Not the season XP booster: the sim applies no season XP boost.
const BOOSTERS: [(&str, &str, u32); 4] = [
    ("Token_GatheringXP_Boost", "Ent_StatusEffect_Token_Gather_1", 5),
    ("Token_WeaponXP_Boost", "Ent_StatusEffect_Token_Weapon_1", 5),
    ("Token_TerritoryStanding_Boost", "Ent_StatusEffect_Token_Territory_1", 5),
    ("Token_Proficiency_Boost", "Ent_StatusEffect_Token_Proficiency_1", 5),
];
/// The transmog token products and their tokens (Inferred from their ids; no retail offer).
const TRANSMOG_PACKS: [(&str, u32); 4] = [
    ("Token_Transmog_X1", 1),
    ("Token_Transmog_X2", 2),
    ("Token_Transmog_X5", 5),
    ("Token_Transmog_X10", 10),
];
/// The single premium emote products (`EmotePermit`) and their token (Inferred: one each).
const PREMIUM_EMOTES: [(&str, &str); 6] = [
    ("Emote_Premium_Firework1", "PremiumEmote_Firework1"),
    ("Emote_Premium_Firework2", "PremiumEmote_Firework2"),
    ("Emote_Premium_Firework3", "PremiumEmote_Firework3"),
    ("Emote_Premium_Firework4", "PremiumEmote_Firework4"),
    ("Emote_Premium_Firework5", "PremiumEmote_Firework5"),
    ("Emote_Premium_WitchBroom", "Ent_PremiumEmote_WitchBroom"),
];
/// The barbershop token product and entitlement.
const BARBER_PRODUCT: (&str, &str) = ("StoreItem_Token_Barbershop_X1", "Ent_Barbershop_Token");
/// The gear set product (retail `Gear_Set_Loadout`, type `Loadout`).
const GEAR_SET_PRODUCT: &str = "Gear_Set_Loadout";

/// What the earn store sells and locks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EarnStore {
    /// Every offer.
    pub offers: Vec<StoreOffer>,
    /// The cosmetics an offer gives: owned only once bought.
    pub locked: Vec<Cosmetic>,
    /// Store cosmetics no product gives: they stay every account's.
    pub unlisted: Vec<String>,
    /// Enabled products not sold, by product type.
    pub unsold_products: BTreeMap<String, usize>,
}

/// The lowercase id `id` without its prefixes and with letters and digits only.
fn core(id: &str) -> String {
    let mut rest = id.to_ascii_lowercase();
    while let Some(prefix) = PREFIXES.iter().find(|prefix| rest.starts_with(*prefix)) {
        rest = rest[prefix.len()..].to_owned();
    }
    rest.chars().filter(char::is_ascii_alphanumeric).collect()
}

/// The words of `id`: split at `_` and at each capital after a small letter, lowercase, noise
/// left out, synonyms joined.
fn words(id: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for part in id.split('_') {
        let mut word = String::new();
        let mut last_small = false;
        for ch in part.chars() {
            if ch.is_ascii_uppercase() && last_small && !word.is_empty() {
                out.insert(std::mem::take(&mut word));
            }
            last_small = ch.is_ascii_lowercase() || ch.is_ascii_digit();
            word.push(ch.to_ascii_lowercase());
        }
        if !word.is_empty() {
            out.insert(word);
        }
    }
    out.into_iter()
        .filter(|word| !NOISE_WORDS.contains(&word.as_str()))
        .map(|word| {
            SAME_WORDS
                .iter()
                .find(|(from, _)| *from == word)
                .map_or(word, |(_, to)| (*to).to_owned())
        })
        .collect()
}

/// The `Reward(s)` of `row`, split at `+`.
fn rewards(row: &EntitlementData) -> Vec<String> {
    row.reward_s
        .as_deref()
        .unwrap_or_default()
        .split('+')
        .map(str::trim)
        .filter(|reward| !reward.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The cosmetic kind of `row`, when it is one.
fn cosmetic_kind(row: &EntitlementData) -> Option<CosmeticKind> {
    CosmeticKind::of(row.reward_type.as_deref()?, row.is_consumable == Some(true))
}

/// The English name of `row`, or its id.
fn row_name(row: &EntitlementData, text: &BTreeMap<String, String>) -> String {
    row.display_name
        .as_deref()
        .and_then(|key| english(text, key))
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(&row.unique_tag_id)
        .to_owned()
}

/// The price group of an offer that gives `rows`.
fn category_of(rows: &[&EntitlementData]) -> OfferCategory {
    let types: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.reward_type.as_deref())
        .collect();
    if types.contains(&"Mount") {
        OfferCategory::Mount
    } else if types
        .iter()
        .all(|kind| matches!(*kind, "ItemSkin" | "CampSkin" | "MountAttachment" | "Entitlement"))
    {
        OfferCategory::Skin
    } else {
        OfferCategory::Other
    }
}

/// The retail offer type of a product of type `product_type` (Observed: the retail catalog's
/// metadata type of each product type).
fn retail_kind(product_type: &str) -> &'static str {
    match product_type {
        "ApparelSkin" | "ApparelSkinSet" => "Apparel Skin",
        "ToolSkin" | "ToolSkinSet" => "Tool Skin",
        "Campskin" => "Camp Skin",
        "Emote" => "Emote",
        "GuildCrestPack" => "Crest Pack",
        "ItemDyePack" | "MountDye" => "Dye",
        "MountAttachment" => "Mount Attachment",
        "Loadout" => "Loadout",
        "Token" | "TokenSingle" | "TokenPack" | "Service" | "EmotePermit" => "Service",
        "Bundle" => "Bundle",
        kind if kind.starts_with("Mount") => "Mount",
        kind if kind.starts_with("WeaponSkin") => "Weapon Skin",
        kind if kind.starts_with("InstrumentSkin") => "Instrument",
        _ => "Other",
    }
}

/// Builds the earn store from the entitlement rows `rows`, the products `products`, the English
/// names `text` and the newest season's premium pass entitlement `season_pass`.
pub fn earn_store(
    rows: &[&EntitlementData],
    products: &[&StoreProductData],
    text: &BTreeMap<String, String>,
    season_pass: Option<&str>,
    names: &HashMap<String, String>,
) -> EarnStore {
    let retail: Vec<RetailOffer> = serde_json::from_str(RETAIL_OFFERS).unwrap_or_default();
    earn_store_of(rows, products, text, season_pass, &retail, names)
}

/// The keys a product may name an entitlement by: its id, its name key, and the id, name key
/// (`names`: lowercase id to lowercase name key, no `@`) and English name of each reward.
fn entitlement_keys(
    row: &EntitlementData,
    text: &BTreeMap<String, String>,
    names: &HashMap<String, String>,
) -> BTreeSet<String> {
    let mut keys = BTreeSet::from([row.unique_tag_id.to_ascii_lowercase()]);
    if let Some(key) = row.display_name.as_deref() {
        keys.insert(name_key(key));
    }
    for reward in rewards(row) {
        let reward = reward.to_ascii_lowercase();
        if let Some(key) = names.get(&reward) {
            keys.insert(key.clone());
            if let Some(english) = english(text, &format!("@{key}")) {
                keys.insert(english_key(english));
            }
        }
        keys.insert(reward);
    }
    keys.remove("");
    keys
}

/// The keys of a product: its id, its name key (without a pack size) and its English name.
fn product_keys(product: &StoreProductData, text: &BTreeMap<String, String>) -> BTreeSet<String> {
    let key = name_key(&product.display_name);
    let mut keys = BTreeSet::from([product.unique_tag_id.to_ascii_lowercase()]);
    for size in PACK_SIZES {
        if let Some(short) = key.strip_suffix(&format!("{size}_name")) {
            keys.insert(format!("{short}_name"));
        }
    }
    keys.insert(key);
    if let Some(english) = english(text, &product.display_name) {
        keys.insert(english_key(english));
    }
    keys.remove("");
    keys
}

/// A name key: lowercase, without its `@`.
fn name_key(key: &str) -> String {
    key.trim_start_matches('@').to_ascii_lowercase()
}

/// An English name as a key: lowercase letters and digits after `=`.
fn english_key(name: &str) -> String {
    let squashed: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if squashed.len() < MIN_CORE {
        String::new()
    } else {
        format!("={squashed}")
    }
}

/// Pack sizes in dye pack name keys (`@silver_dye_x10_name`).
const PACK_SIZES: [&str; 3] = ["_x10", "_x5", "_x1"];

/// [`earn_store`] with the retail offers `retail`.
fn earn_store_of(
    rows: &[&EntitlementData],
    products: &[&StoreProductData],
    text: &BTreeMap<String, String>,
    season_pass: Option<&str>,
    retail: &[RetailOffer],
    names: &HashMap<String, String>,
) -> EarnStore {
    let by_id: HashMap<String, &EntitlementData> = rows
        .iter()
        .filter(|row| row.is_enabled)
        .map(|row| (row.unique_tag_id.to_ascii_lowercase(), *row))
        .collect();
    let row_of = |id: &str| by_id.get(&id.to_ascii_lowercase()).copied();
    // The store cosmetics a product may give.
    let sellable: Vec<&EntitlementData> = rows
        .iter()
        .copied()
        .filter(|row| {
            row.is_enabled
                && row.source_type.as_deref() == Some(STORE_SOURCE)
                && cosmetic_kind(row).is_some()
        })
        .collect();
    let is_sellable = |id: &str| {
        sellable
            .iter()
            .any(|row| row.unique_tag_id.eq_ignore_ascii_case(id))
    };
    let mut store = EarnStore::default();
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut offer_ids: BTreeSet<String> = BTreeSet::new();
    let retail_of: HashMap<&str, &RetailOffer> = retail
        .iter()
        .map(|offer| (offer.product.as_str(), offer))
        .collect();
    let cores: Vec<(String, &EntitlementData)> = sellable
        .iter()
        .map(|row| (core(&row.unique_tag_id), *row))
        .collect();
    let mut by_key: HashMap<String, Vec<&EntitlementData>> = HashMap::new();
    for row in &sellable {
        for key in entitlement_keys(row, text, names) {
            by_key.entry(key).or_default().push(*row);
        }
    }
    let keyed = |product: &StoreProductData, taken: &BTreeSet<String>| {
        let mut hits: Vec<&EntitlementData> = product_keys(product, text)
            .iter()
            .filter_map(|key| by_key.get(key))
            .flatten()
            .copied()
            .filter(|row| !taken.contains(&row.unique_tag_id.to_ascii_lowercase()))
            .collect();
        hits.sort_by(|a, b| a.unique_tag_id.cmp(&b.unique_tag_id));
        hits.dedup_by(|a, b| a.unique_tag_id == b.unique_tag_id);
        if hits.len() == 1 { hits } else { Vec::new() }
    };
    for product in products.iter().filter(|product| product.is_enabled != 0) {
        let id = product.unique_tag_id.as_str();
        let kind = product.store_product_type.as_str();
        let name = english(text, &product.display_name)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(id)
            .to_owned();
        let special = special_offer(id, &row_of, season_pass);
        let grants: Vec<(&EntitlementData, bool, u32)> = if let Some(special) = special {
            special
        } else if UNSOLD_PRODUCT_TYPES.contains(&kind) {
            Vec::new()
        } else if let Some(offer) = retail_of.get(id) {
            offer
                .entitlements
                .iter()
                .filter(|(alias, _, _)| is_sellable(alias))
                .filter_map(|(alias, held, amount)| {
                    Some((row_of(alias)?, held == CONSUMABLE_KIND, *amount))
                })
                .collect()
        } else {
            let found = keyed(product, &taken);
            if found.is_empty() { matched(id, kind, &cores, &taken) } else { found }
                .into_iter()
                .map(|row| (row, row.is_consumable == Some(true), consumable_amount(row)))
                .collect()
        };
        if grants.is_empty() {
            *store.unsold_products.entry(kind.to_owned()).or_default() += 1;
            continue;
        }
        let mut all: Vec<(&EntitlementData, bool, u32)> = Vec::new();
        for (row, consumable, amount) in grants {
            push_grant(&mut all, row, consumable, amount);
            // A bundle gives its pieces too.
            if row.reward_type.as_deref() == Some("Entitlement") {
                for piece in rewards(row).iter().filter_map(|piece| row_of(piece)) {
                    push_grant(&mut all, piece, piece.is_consumable == Some(true), 1);
                }
            }
        }
        for (row, _, _) in &all {
            taken.insert(row.unique_tag_id.to_ascii_lowercase());
        }
        let rows_given: Vec<&EntitlementData> = all.iter().map(|(row, _, _)| *row).collect();
        let (category, units, max) = shape_of(id, &rows_given, &all);
        let offer = match all.as_slice() {
            [(row, _, _)] if !offer_ids.contains(&row.unique_tag_id) => row.unique_tag_id.clone(),
            _ => id.to_owned(),
        };
        if !offer_ids.insert(offer.clone()) {
            continue;
        }
        store.offers.push(StoreOffer {
            offer,
            product: id.to_owned(),
            name,
            kind: retail_of
                .get(id)
                .and_then(|offer| offer.kind.clone())
                .unwrap_or_else(|| retail_kind(kind).to_owned()),
            category,
            grants: all
                .iter()
                .map(|(row, consumable, amount)| OfferGrant {
                    unlock: StoreEntitlement {
                        entitlement: row.unique_tag_id.clone(),
                        name: row_name(row, text),
                    },
                    consumable: *consumable,
                    amount: *amount,
                })
                .collect(),
            max_acquisitions: max,
            units,
        });
    }
    let mut locked_ids: BTreeSet<String> = BTreeSet::new();
    for offer in &store.offers {
        for grant in &offer.grants {
            let Some(row) = row_of(&grant.unlock.entitlement) else {
                continue;
            };
            if let Some(kind) = cosmetic_kind(row)
                && locked_ids.insert(row.unique_tag_id.to_ascii_lowercase())
            {
                store.locked.push(Cosmetic {
                    entitlement: row.unique_tag_id.clone(),
                    name: grant.unlock.name.clone(),
                    kind,
                    rewards: rewards(row),
                });
            }
        }
    }
    store.unlisted = sellable
        .iter()
        .filter(|row| !locked_ids.contains(&row.unique_tag_id.to_ascii_lowercase()))
        .map(|row| row.unique_tag_id.clone())
        .collect();
    store
}

/// Adds `row` to `all` once.
fn push_grant<'a>(
    all: &mut Vec<(&'a EntitlementData, bool, u32)>,
    row: &'a EntitlementData,
    consumable: bool,
    amount: u32,
) {
    if !all
        .iter()
        .any(|(known, _, _)| known.unique_tag_id == row.unique_tag_id)
    {
        all.push((row, consumable, amount));
    }
}

/// The amount of a consumable cosmetic per purchase: a dye pack holds 5 (Observed: retail
/// `Dye` offers, `amount` 5); a durable one 1.
fn consumable_amount(row: &EntitlementData) -> u32 {
    if row.is_consumable == Some(true) { 5 } else { 1 }
}

/// The offers that are no cosmetic: the boosters, transmog tokens, gear set, premium emotes,
/// the barbershop token and the newest season pass; `None` for another product.
fn special_offer<'a>(
    product: &str,
    row_of: &impl Fn(&str) -> Option<&'a EntitlementData>,
    season_pass: Option<&str>,
) -> Option<Vec<(&'a EntitlementData, bool, u32)>> {
    let one = |id: &str, consumable: bool, amount: u32| {
        Some(row_of(id).map(|row| vec![(row, consumable, amount)]).unwrap_or_default())
    };
    if let Some((_, token, amount)) = BOOSTERS.iter().find(|(id, _, _)| *id == product) {
        return one(token, true, *amount);
    }
    if let Some((_, amount)) = TRANSMOG_PACKS.iter().find(|(id, _)| *id == product) {
        return one(TRANSMOG_TOKEN, true, *amount);
    }
    if let Some((_, token)) = PREMIUM_EMOTES.iter().find(|(id, _)| *id == product) {
        return one(token, true, 1);
    }
    if product == BARBER_PRODUCT.0 {
        return one(BARBER_PRODUCT.1, true, 1);
    }
    if product == GEAR_SET_PRODUCT {
        return one(GEAR_SET_LOADOUT, true, 1);
    }
    if product.starts_with("Token_") || product.starts_with("Emote_Premium_") {
        // The season XP booster and the premium emote packs of ten.
        return Some(Vec::new());
    }
    if product.starts_with("SeasonPass_") {
        // No season pass given: no season pass product is sold.
        let Some(premium) = season_pass.filter(|_| product.starts_with("SeasonPass_Premium_"))
        else {
            return Some(Vec::new());
        };
        let season = premium.rsplit("Season").next().unwrap_or_default();
        return Some(if product.ends_with(&format!("_Season_{season}")) {
            row_of(premium)
                .map(|row| vec![(row, false, 1)])
                .unwrap_or_default()
        } else {
            Vec::new()
        });
    }
    None
}

/// The price group, units paid and purchase limit of product `product` giving `rows`.
fn shape_of(
    product: &str,
    rows: &[&EntitlementData],
    all: &[(&EntitlementData, bool, u32)],
) -> (OfferCategory, u32, u32) {
    if product == GEAR_SET_PRODUCT {
        return (OfferCategory::GearSet, 1, MAX_GEAR_SETS);
    }
    if let Some((_, amount)) = TRANSMOG_PACKS.iter().find(|(id, _)| *id == product) {
        return (OfferCategory::TransmogToken, *amount, 0);
    }
    if BOOSTERS.iter().any(|(id, _, _)| *id == product) {
        return (OfferCategory::Booster, 1, 0);
    }
    let durable = all.iter().all(|(_, consumable, _)| !consumable);
    let category = if durable {
        category_of(rows)
    } else {
        OfferCategory::Other
    };
    (category, 1, u32::from(durable))
}

/// The store cosmetics product `product` of type `kind` gives by its id: the same id or core,
/// every piece of a set whose core holds its core, one row whose core holds it, or one row
/// with the same words. Rows in `taken` are left out of a single match.
fn matched<'a>(
    product: &str,
    kind: &str,
    cores: &[(String, &'a EntitlementData)],
    taken: &BTreeSet<String>,
) -> Vec<&'a EntitlementData> {
    let wanted = core(product);
    let free = |row: &&EntitlementData| !taken.contains(&row.unique_tag_id.to_ascii_lowercase());
    let same: Vec<&EntitlementData> = cores
        .iter()
        .filter(|(core, row)| {
            (*core == wanted || row.unique_tag_id.eq_ignore_ascii_case(product)) && free(row)
        })
        .map(|(_, row)| *row)
        .collect();
    if same.len() == 1 {
        return same;
    }
    if wanted.len() < MIN_CORE {
        return Vec::new();
    }
    let holding: Vec<&EntitlementData> = cores
        .iter()
        .filter(|(core, _)| core.contains(&wanted))
        .map(|(_, row)| *row)
        .collect();
    if SET_PRODUCT_TYPES.contains(&kind) && !holding.is_empty() {
        return holding;
    }
    let holding: Vec<&EntitlementData> = holding.into_iter().filter(|row| free(row)).collect();
    if holding.len() == 1 {
        return holding;
    }
    let product_words = words(product);
    let same_words: Vec<&EntitlementData> = cores
        .iter()
        .map(|(_, row)| *row)
        .filter(|row| free(row) && words(&row.unique_tag_id) == product_words)
        .collect();
    if same_words.len() == 1 {
        return same_words;
    }
    Vec::new()
}

/// The free cosmetics: `cosmetics` without the locked ones and without a bundle that gives a
/// locked one.
pub fn free_cosmetics(cosmetics: Vec<Cosmetic>, locked: &[Cosmetic]) -> Vec<Cosmetic> {
    let locked: BTreeSet<String> = locked
        .iter()
        .map(|cosmetic| cosmetic.entitlement.to_ascii_lowercase())
        .collect();
    cosmetics
        .into_iter()
        .filter(|cosmetic| {
            !locked.contains(&cosmetic.entitlement.to_ascii_lowercase())
                && !(cosmetic.kind == CosmeticKind::Bundle
                    && cosmetic
                        .rewards
                        .iter()
                        .any(|reward| locked.contains(&reward.to_ascii_lowercase())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, reward_type: &str, source: &str, reward: &str, consumable: bool) -> EntitlementData {
        EntitlementData {
            achievement_id: None,
            description: None,
            display_name: Some(format!("@{id}_name")),
            entitlement_index: 1,
            entitlement_info: None,
            icon: None,
            is_consumable: consumable.then_some(true),
            is_enabled: true,
            notes: None,
            objective_id: None,
            required_entitlements: None,
            reward_s: Some(reward.to_owned()),
            reward_type: Some(reward_type.to_owned()),
            source_type: Some(source.to_owned()),
            unique_tag_id: id.to_owned(),
        }
    }

    fn product(id: &str, kind: &str) -> StoreProductData {
        StoreProductData {
            description: None,
            display_name: format!("@{id}_name"),
            is_enabled: 1,
            landscape_image: String::new(),
            portrait_image: String::new(),
            square_image: String::new(),
            store_product_type: kind.to_owned(),
            thumbnail_image: String::new(),
            type_description: String::new(),
            unique_tag_id: id.to_owned(),
        }
    }

    #[test]
    fn ids_lose_their_prefixes_and_words_their_noise() {
        assert_eq!(core("EntitlementSkin_Monster_GreatAxe"), "monstergreataxe");
        assert_eq!(core("Monster_GreatAxe"), "monstergreataxe");
        assert_eq!(core("Weapon_Balance_Longsword"), "balancelongsword");
        assert_eq!(
            words("Weapon_Balance_Longsword"),
            words("EntitlementSkin_Longsword_Balance")
        );
    }

    /// Season screen (owner, 2026-12-06): without a season pass to sell, no season pass
    /// product is an offer.
    #[test]
    fn no_season_pass_is_sold_without_one() {
        let rows = [row(
            "Entitlement_SeasonPassPurchase_Season10",
            "SeasonsRewards",
            "Store",
            "SeasonPass",
            false,
        )];
        let rows: Vec<&EntitlementData> = rows.iter().collect();
        let products = [
            product("SeasonPass_Premium_Season_10", "Service"),
            product("SeasonPass_Levels_Season_10", "Service"),
        ];
        let products: Vec<&StoreProductData> = products.iter().collect();
        let store = earn_store_of(
            &rows,
            &products,
            &BTreeMap::new(),
            None,
            &[],
            &HashMap::new(),
        );
        assert!(store.offers.is_empty(), "{:?}", store.offers);
        assert_eq!(store.unsold_products.get("Service"), Some(&2));
    }

    #[test]
    fn products_give_their_store_entitlements_and_lock_them() {
        let rows = [
            row("EntitlementSkin_Monster_GreatAxe", "ItemSkin", "Store", "Skin_Monster_GreatAxe", false),
            row("Entitlement_Skin_Head_Cottage", "ItemSkin", "Store", "Skin_Head_Cottage", false),
            row("Entitlement_Skin_Feet_Cottage", "ItemSkin", "Store", "Skin_Feet_Cottage", false),
            row("Ent_Mount_MTX_1_wolf", "Mount", "Store", "Mount_MTX_1_wolf", false),
            row("EntitlementSkin_Twitch", "ItemSkin", "Twitch", "Skin_Twitch", false),
            row("EntitlementSkin_NoProduct", "ItemSkin", "Store", "Skin_NoProduct", false),
            row("gold_dye", "ItemDye", "Store", "DyeA006", true),
            row(GEAR_SET_LOADOUT, "Loadout", "Store", GEAR_SET_LOADOUT, false),
            row(TRANSMOG_TOKEN, "TransmogToken", "Store", "TransmogToken", true),
            row("Ent_StatusEffect_Token_Gather_1", "StatusEffect", "SeasonRewardTrack", "Token_Gather_1", true),
            row("Entitlement_SeasonPassPurchase_Season10", "SeasonsRewards", "Store", "SeasonPass", false),
            row("galaxy_rabbit", "HousingItem", "Store", "House_Rabbit", false),
        ];
        let rows: Vec<&EntitlementData> = rows.iter().collect();
        let products = [
            product("Monster_GreatAxe", "WeaponSkinGreatAxe"),
            product("Apparel_Cottage", "ApparelSkinSet"),
            product("Mount_Wolf_1", "MountWolf"),
            product("Golden_Dye", "ItemDyePack"),
            product(GEAR_SET_PRODUCT, "Loadout"),
            product("Token_Transmog_X5", "TokenPack"),
            product("Token_GatheringXP_Boost", "Token"),
            product("Token_SeasonXP_Boost", "Token"),
            product("SeasonPass_Premium_Season_10", "Service"),
            product("SeasonPass_Premium_Season_9", "Service"),
            product("galaxy_rabbit", "HousePet"),
            product("marks_of_fortune_5000", "MarksOfFortune"),
        ];
        let products: Vec<&StoreProductData> = products.iter().collect();
        let retail = vec![
            RetailOffer {
                product: "Mount_Wolf_1".to_owned(),
                kind: Some("Mount".to_owned()),
                entitlements: vec![("Ent_Mount_MTX_1_wolf".to_owned(), "Durable".to_owned(), 1)],
            },
            RetailOffer {
                product: "Golden_Dye".to_owned(),
                kind: Some("Dye".to_owned()),
                entitlements: vec![("gold_dye".to_owned(), "Consumable".to_owned(), 5)],
            },
        ];
        let store = earn_store_of(
            &rows,
            &products,
            &BTreeMap::new(),
            Some("Entitlement_SeasonPassPurchase_Season10"),
            &retail,
            &HashMap::new(),
        );
        let offers: Vec<(&str, &str, OfferCategory, usize, u32, u32)> = store
            .offers
            .iter()
            .map(|offer| {
                (
                    offer.offer.as_str(),
                    offer.kind.as_str(),
                    offer.category,
                    offer.grants.len(),
                    offer.units,
                    offer.max_acquisitions,
                )
            })
            .collect();
        assert_eq!(
            offers,
            [
                ("EntitlementSkin_Monster_GreatAxe", "Weapon Skin", OfferCategory::Skin, 1, 1, 1),
                ("Apparel_Cottage", "Apparel Skin", OfferCategory::Skin, 2, 1, 1),
                ("Ent_Mount_MTX_1_wolf", "Mount", OfferCategory::Mount, 1, 1, 1),
                ("gold_dye", "Dye", OfferCategory::Other, 1, 1, 0),
                (GEAR_SET_LOADOUT, "Loadout", OfferCategory::GearSet, 1, 1, MAX_GEAR_SETS),
                (TRANSMOG_TOKEN, "Service", OfferCategory::TransmogToken, 1, 5, 0),
                ("Ent_StatusEffect_Token_Gather_1", "Service", OfferCategory::Booster, 1, 1, 0),
                ("Entitlement_SeasonPassPurchase_Season10", "Service", OfferCategory::Other, 1, 1, 1),
            ]
        );
        let locked: Vec<&str> = store
            .locked
            .iter()
            .map(|cosmetic| cosmetic.entitlement.as_str())
            .collect();
        assert_eq!(
            locked,
            [
                "EntitlementSkin_Monster_GreatAxe",
                "Entitlement_Skin_Head_Cottage",
                "Entitlement_Skin_Feet_Cottage",
                "Ent_Mount_MTX_1_wolf",
                "gold_dye"
            ]
        );
        assert_eq!(store.unlisted, ["EntitlementSkin_NoProduct"]);
        assert_eq!(store.unsold_products.get("MarksOfFortune"), Some(&1));
        assert_eq!(store.unsold_products.get("HousePet"), Some(&1));
        assert_eq!(store.unsold_products.get("Token"), Some(&1), "the season XP booster");
        assert_eq!(store.unsold_products.get("Service"), Some(&1), "an old season pass");
        let free = free_cosmetics(
            crate::cosmetics::cosmetics_of(&rows, &BTreeMap::new()),
            &store.locked,
        );
        let free: Vec<&str> = free.iter().map(|c| c.entitlement.as_str()).collect();
        assert_eq!(free, ["EntitlementSkin_Twitch", "EntitlementSkin_NoProduct"]);
    }

    /// The real build: the level cap, and how many sold skins and dye colors the sims can lock.
    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_real_store_locks_skins_and_colors_the_sims_know() {
        use crate::skins::{DyeCatalog, SkinCatalog};

        let bundle = crate::ContentBundle::load(&crate::layout::repo_layout()).expect("bundle");
        let table = crate::store::store_table(&bundle.tables, &bundle.text);
        let cap = crate::progression::Progression::of_tables(&bundle.tables)
            .max_level()
            .saturating_add(1);
        let rewards = |kind: CosmeticKind| -> Vec<(String, String)> {
            table
                .locked
                .iter()
                .filter(|cosmetic| cosmetic.kind == kind)
                .flat_map(|cosmetic| {
                    cosmetic
                        .rewards
                        .iter()
                        .map(|reward| (cosmetic.entitlement.clone(), reward.clone()))
                })
                .collect()
        };
        let mut skins = SkinCatalog::from_tables(&bundle.tables);
        let skin_rewards = rewards(CosmeticKind::ItemSkin);
        let locked_skins = skins.lock(
            skin_rewards.iter().map(|(e, r)| (e.as_str(), r.as_str())),
            [],
        );
        let mut dyes = DyeCatalog::from_tables(&bundle.tables);
        let dye_rewards = rewards(CosmeticKind::ItemDye);
        let locked_colors = dyes.lock(
            dye_rewards.iter().map(|(e, r)| (e.as_str(), r.as_str())),
            [],
        );
        println!(
            "cap {cap}; skins {locked_skins} of {} rewards; colors {locked_colors} of {} rewards",
            skin_rewards.len(),
            dye_rewards.len()
        );
        assert!(locked_skins > 300, "{locked_skins}");
        assert!(locked_colors > 10, "{locked_colors}");
    }

}
