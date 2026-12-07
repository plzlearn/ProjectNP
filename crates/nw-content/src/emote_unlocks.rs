// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T203): every emote is free for every account (owner decision 2026-12-05). The client
//! shows and plays an emote with `IsEntitlement` 1 only when its account holds an entitlement
//! that names it: a row of `javelindata_entitlements` with `RewardType` `Emote` whose
//! `Reward(s)` lists the emote (`thumbs` = `Emote_ThumbsSide+Emote_ThumbsUp+Emote_ThumbsDown`).
//! The account's entitlements reach the client as the bits of `EntitlementComponentReplicatedState`
//! (3133, child 0, bit `EntitlementIndex`; `nw_messages::entitlement_state`). These are the
//! entitlements every account holds for that: each emote row, enabled or not (build 25810808:
//! 162 rows; `Ent_Emote_Viking_Walk` is the one disabled row and the only grant of
//! `Emote_Walk_Viking`). The premium emotes (fireworks, witch broom) are consumable tokens
//! (`RewardType` `StatusEffect`), not these.

use nw_protocol::store_api::StoreEntitlement;

use crate::generated::{EntitlementData, Tables};

/// `RewardType` of an emote entitlement.
pub const EMOTE_REWARD: &str = "Emote";

/// The emote entitlements of `tables`, as entitlements every account holds.
pub fn emote_entitlements(tables: &Tables) -> Vec<StoreEntitlement> {
    emote_entitlements_of(
        tables
            .entitlement_data
            .iter()
            .flat_map(|table| &table.rows),
    )
}

/// The emote entitlements of the entitlement rows `rows`, each once.
pub fn emote_entitlements_of<'a>(
    rows: impl IntoIterator<Item = &'a EntitlementData>,
) -> Vec<StoreEntitlement> {
    let mut held: Vec<StoreEntitlement> = Vec::new();
    for row in rows {
        let names_emote = row
            .reward_s
            .as_deref()
            .is_some_and(|rewards| rewards.split('+').any(|emote| !emote.trim().is_empty()));
        if row.reward_type.as_deref() != Some(EMOTE_REWARD) || !names_emote {
            continue;
        }
        if held
            .iter()
            .any(|known| known.entitlement.eq_ignore_ascii_case(&row.unique_tag_id))
        {
            continue;
        }
        held.push(StoreEntitlement {
            entitlement: row.unique_tag_id.clone(),
            name: row.unique_tag_id.clone(),
        });
    }
    held
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, reward_type: &str, reward: &str, enabled: bool) -> EntitlementData {
        EntitlementData {
            achievement_id: None,
            description: None,
            display_name: None,
            entitlement_index: 1,
            entitlement_info: None,
            icon: None,
            is_consumable: None,
            is_enabled: enabled,
            notes: None,
            objective_id: None,
            required_entitlements: None,
            reward_s: Some(reward.to_owned()),
            reward_type: Some(reward_type.to_owned()),
            source_type: Some("Store".to_owned()),
            unique_tag_id: id.to_owned(),
        }
    }

    /// Build 25810808 rows: a bundle of three emotes, a disabled row that is an emote's only
    /// grant, a skin and a premium emote token (not emote entitlements), a repeat.
    #[test]
    fn every_emote_row_is_held_and_nothing_else() {
        let rows = [
            row(
                "thumbs",
                "Emote",
                "Emote_ThumbsSide+Emote_ThumbsUp+Emote_ThumbsDown",
                true,
            ),
            row("Ent_Emote_Viking_Walk", "Emote", "Emote_Walk_Viking", false),
            row("DLC_Item_WoodsmanArmor", "ItemSkin", "WoodsmanHead", true),
            row(
                "PremiumEmote_Firework1",
                "StatusEffect",
                "PremiumEmote_Firework1",
                true,
            ),
            row("Ent_Empty", "Emote", "", true),
            row("THUMBS", "Emote", "Emote_ThumbsUp", true),
        ];
        let held: Vec<String> = emote_entitlements_of(&rows)
            .into_iter()
            .map(|held| held.entitlement)
            .collect();
        assert_eq!(held, ["thumbs", "Ent_Emote_Viking_Walk"]);
    }
}
