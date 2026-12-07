// SPDX-License-Identifier: AGPL-3.0-or-later
//! The retail cosmetics every account owns ([`nw_protocol::cosmetics`], T075) from the rows of
//! `javelindata_entitlements`: every enabled row of a cosmetic `RewardType` in its own form (a
//! durable skin, mount, mount attachment, emote, title, camp skin or crest; a consumable dye
//! pack), and every enabled bundle (`Entitlement`) whose rewards are all such cosmetics.
//!
//! Build 25810808 (the quest1 export of the table, 3,342 rows): 1,911 skins, 160 emotes, 140
//! titles, 69 crests, 56 mounts, 44 camp skins, 41 mount attachments, 81 bundles, 42 armor dye
//! packs and 31 mount dye packs. Observed (`unlock_store_content`, retail entitlement list of
//! one account: 780 entries): skins, emotes, titles, crests, camp skins, mounts, dye packs
//! (`Consumable`, `freeAmount` 5) and bundles were all held as entitlements.

use std::collections::{BTreeMap, BTreeSet};

use nw_protocol::cosmetics::{Cosmetic, CosmeticKind};

use crate::bundle::english;
use crate::generated::EntitlementData;

/// The start of a text key in a `DisplayName` cell.
const TEXT_KEY: &str = "@";
/// Between the rewards of a `Reward(s)` cell.
const REWARD_SEPARATOR: char = '+';

/// The rewards of `row`: its `Reward(s)` split at `+`.
fn rewards(row: &EntitlementData) -> Vec<String> {
    row.reward_s
        .as_deref()
        .unwrap_or_default()
        .split(REWARD_SEPARATOR)
        .map(str::trim)
        .filter(|reward| !reward.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The cosmetics of the entitlement rows `rows`, with the English names of `text`, in row order.
pub fn cosmetics_of(rows: &[&EntitlementData], text: &BTreeMap<String, String>) -> Vec<Cosmetic> {
    let cosmetic = |row: &EntitlementData, kind: CosmeticKind| Cosmetic {
        entitlement: row.unique_tag_id.clone(),
        name: row
            .display_name
            .as_deref()
            .and_then(|key| {
                // A few rows hold the English name itself (`Gold Dye`).
                english(text, key).or_else(|| (!key.starts_with(TEXT_KEY)).then_some(key))
            })
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(&row.unique_tag_id)
            .to_owned(),
        kind,
        rewards: rewards(row),
    };
    let kinds: Vec<Option<CosmeticKind>> = rows
        .iter()
        .map(|row| {
            let reward_type = row.reward_type.as_deref()?;
            let kind = CosmeticKind::of(reward_type, row.is_consumable == Some(true))?;
            row.is_enabled.then_some(kind)
        })
        .collect();
    let granted: BTreeSet<String> = rows
        .iter()
        .zip(&kinds)
        .filter(|(_, kind)| kind.is_some_and(|kind| kind != CosmeticKind::Bundle))
        .map(|(row, _)| row.unique_tag_id.to_lowercase())
        .collect();
    rows.iter()
        .zip(kinds)
        .filter_map(|(row, kind)| {
            let kind = kind?;
            let cosmetic = cosmetic(row, kind);
            let whole = kind != CosmeticKind::Bundle
                || (!cosmetic.rewards.is_empty()
                    && cosmetic
                        .rewards
                        .iter()
                        .all(|reward| granted.contains(&reward.to_lowercase())));
            whole.then_some(cosmetic)
        })
        .collect()
}

/// How many cosmetics of each kind `cosmetics` holds.
pub fn counts(cosmetics: &[Cosmetic]) -> BTreeMap<CosmeticKind, usize> {
    let mut counts = BTreeMap::new();
    for cosmetic in cosmetics {
        *counts.entry(cosmetic.kind).or_default() += 1;
    }
    counts
}

/// How many enabled rows of `rows` are not granted, by `RewardType` (consumable rows marked
/// ` (consumable)`): what `content-tool store` lists as left out.
pub fn left_out(rows: &[&EntitlementData], cosmetics: &[Cosmetic]) -> BTreeMap<String, usize> {
    let granted: BTreeSet<&str> = cosmetics
        .iter()
        .map(|cosmetic| cosmetic.entitlement.as_str())
        .collect();
    let mut left = BTreeMap::new();
    for row in rows {
        if !row.is_enabled || granted.contains(row.unique_tag_id.as_str()) {
            continue;
        }
        let reward_type = row.reward_type.as_deref().unwrap_or_default();
        let name = if row.is_consumable == Some(true) {
            format!("{reward_type} (consumable)")
        } else {
            reward_type.to_owned()
        };
        *left.entry(name).or_default() += 1;
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, reward_type: &str, reward: &str, consumable: bool) -> EntitlementData {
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
            source_type: Some("Store".to_owned()),
            unique_tag_id: id.to_owned(),
        }
    }

    #[test]
    fn every_enabled_cosmetic_and_its_bundles_are_granted_and_nothing_else() {
        let mut off = row("off_skin", "ItemSkin", "Skin_Off", false);
        off.is_enabled = false;
        let rows = [
            row("howl_at_dawn", "ItemSkin", "HowlatDawn", false),
            row(
                "thumbs",
                "Emote",
                "Emote_ThumbsSide+Emote_ThumbsUp+Emote_ThumbsDown",
                false,
            ),
            row("gold_dye", "ItemDye", "DyeA006", true),
            row("galaxy_rabbit", "HousingItem", "House_Rabbit", false),
            row("PenaltyTest", "Misc", "", false),
            row("consumable_skin", "ItemSkin", "Skin_Box", true),
            row("Ent_Bundle", "Entitlement", "howl_at_dawn+thumbs", false),
            row("Ent_HouseBundle", "Entitlement", "galaxy_rabbit", false),
            row("DEBUG_LOTE", "Entitlement", "EveryDangThing", false),
            off,
        ];
        let rows: Vec<&EntitlementData> = rows.iter().collect();
        let text = BTreeMap::from([("thumbs_name".to_owned(), "Thumbs Emotes".to_owned())]);
        let cosmetics = cosmetics_of(&rows, &text);
        let granted: Vec<(&str, CosmeticKind)> = cosmetics
            .iter()
            .map(|cosmetic| (cosmetic.entitlement.as_str(), cosmetic.kind))
            .collect();
        assert_eq!(
            granted,
            [
                ("howl_at_dawn", CosmeticKind::ItemSkin),
                ("thumbs", CosmeticKind::Emote),
                ("gold_dye", CosmeticKind::ItemDye),
                ("Ent_Bundle", CosmeticKind::Bundle),
            ]
        );
        assert_eq!(cosmetics[1].name, "Thumbs Emotes");
        assert_eq!(cosmetics[1].rewards.len(), 3);
        assert_eq!(cosmetics[0].name, "howl_at_dawn", "no English name");
        assert_eq!(counts(&cosmetics).get(&CosmeticKind::Emote), Some(&1));
        let left = left_out(&rows, &cosmetics);
        assert_eq!(left.get("HousingItem"), Some(&1));
        assert_eq!(left.get("Entitlement"), Some(&2), "the housing and debug bundles");
        assert_eq!(left.get("ItemSkin (consumable)"), Some(&1));
        assert_eq!(left.get("Misc"), Some(&1));
        assert_eq!(left.get("ItemSkin"), None, "a disabled row is not listed");
    }

    #[test]
    #[ignore = "needs the build 25810808 content bundle in NW_CONTENT_DIR"]
    fn the_build_grants_its_cosmetics_by_kind() {
        let bundle =
            crate::bundle::ContentBundle::load(&crate::layout::repo_layout()).expect("bundle");
        let rows: Vec<&EntitlementData> = bundle
            .tables
            .entitlement_data
            .iter()
            .flat_map(|table| &table.rows)
            .collect();
        let cosmetics = cosmetics_of(&rows, &bundle.text);
        let counts = counts(&cosmetics);
        println!("granted {counts:?}");
        println!("left out {:?}", left_out(&rows, &cosmetics));
        let skins = crate::skins::SkinCatalog::from_tables(&bundle.tables);
        println!("distinct granted skins {}", skins.granted_count());
        // The quest1 export of the table (module notes).
        assert_eq!(counts.get(&CosmeticKind::ItemSkin), Some(&1_911));
        assert_eq!(counts.get(&CosmeticKind::Mount), Some(&56));
        assert_eq!(counts.get(&CosmeticKind::Emote), Some(&160));
        assert!(
            !cosmetics
                .iter()
                .any(|cosmetic| cosmetic.entitlement == "DEBUG_LOTE"
                    || cosmetic.entitlement.starts_with("PenaltyTest")),
            "no debug or ban entitlement"
        );
    }
}
