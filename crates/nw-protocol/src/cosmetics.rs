// SPDX-License-Identifier: AGPL-3.0-or-later
//! The retail cosmetics every account owns on this server (T075, owner decision 2026-12-05):
//! weapon, armor and tool skins, mounts and their attachments, emotes, titles, camp skins,
//! guild crests, the bundles made only of those, and the dye packs. One rule grants them all
//! (`[shop] all_cosmetics_free`): no database row per item. The store table carries the list
//! (`nw_content::cosmetics` builds it from `javelindata_entitlements`); the sims set each one's
//! bit in the entitlement state and the edge lists each one in the entitlement list.
//!
//! Not granted (listed by `content-tool store`): housing items (placing one needs a house item,
//! not only an unlock), inventory items and caches, season reward track and pass entitlements,
//! status effect tokens (boosts, premium emote fireworks), the barbershop and transmog tokens,
//! the store currency, services, loadouts, world ids, misc flags (one is a ban) and every
//! disabled row.

use serde::{Deserialize, Serialize};

/// What a cosmetic is: the `RewardType` of its `javelindata_entitlements` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CosmeticKind {
    /// A weapon, armor or tool skin (`ItemSkin`): its rewards are skin items.
    ItemSkin,
    /// A mount (`Mount`): its reward is a `MountId`.
    Mount,
    /// A mount attachment (`MountAttachment`).
    MountAttachment,
    /// An emote (`Emote`): its rewards are emote ids.
    Emote,
    /// A title (`PlayerTitle`): its reward is a `TitleID`.
    PlayerTitle,
    /// A camp skin (`CampSkin`).
    CampSkin,
    /// A guild crest part (`GuildCrest`).
    GuildCrest,
    /// A bundle (`Entitlement`) whose rewards are all granted cosmetics.
    Bundle,
    /// An armor dye pack (`ItemDye`): a consumable, held as a balance.
    ItemDye,
    /// A mount dye pack (`ItemMountDye`): a consumable, held as a balance.
    ItemMountDye,
}

impl CosmeticKind {
    /// The kind of `RewardType` `reward_type` when it is consumable or not, among the durable
    /// kinds that are owned with one bit and the dye packs that are held as a balance; `None`
    /// for a kind that is not granted.
    pub fn of(reward_type: &str, consumable: bool) -> Option<Self> {
        let kind = match reward_type {
            "ItemSkin" => Self::ItemSkin,
            "Mount" => Self::Mount,
            "MountAttachment" => Self::MountAttachment,
            "Emote" => Self::Emote,
            "PlayerTitle" => Self::PlayerTitle,
            "CampSkin" => Self::CampSkin,
            "GuildCrest" => Self::GuildCrest,
            "Entitlement" => Self::Bundle,
            "ItemDye" => Self::ItemDye,
            "ItemMountDye" => Self::ItemMountDye,
            _ => return None,
        };
        (consumable == kind.is_balance()).then_some(kind)
    }

    /// Whether the account holds it as a balance (a dye pack) rather than as one bit.
    pub const fn is_balance(self) -> bool {
        matches!(self, Self::ItemDye | Self::ItemMountDye)
    }
}

/// One granted cosmetic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cosmetic {
    /// The entitlement: its `UniqueTagID`.
    pub entitlement: String,
    /// Its English name, or the entitlement when the game data has none.
    pub name: String,
    /// What it is.
    pub kind: CosmeticKind,
    /// Its `Reward(s)`, split at `+` (a skin item, a `MountId`, an emote, a title...).
    pub rewards: Vec<String>,
}

/// The dye pack balance every account holds of each granted dye pack. Inferred: retail held 5 of
/// a Prime dye pack (`unlock_store_content` entitlement list, `amazonorange_dye`); this server
/// never spends one, so the count only has to stay above 0.
pub const DYE_PACK_BALANCE: i64 = 999;

/// The barber's token (Observed: the debit of every retail barber call).
pub const BARBERSHOP_TOKEN: &str = "Ent_Barbershop_Token";
/// The barbershop tokens every account holds while cosmetics are free: the barber then spends
/// none (the store no longer sells them).
pub const BARBERSHOP_TOKENS_HELD: i64 = 999;

/// Whether `cosmetics` holds one of kind `kind` with the reward `reward` (any case).
pub fn grants_reward(cosmetics: &[Cosmetic], kind: CosmeticKind, reward: &str) -> bool {
    cosmetics.iter().any(|cosmetic| {
        cosmetic.kind == kind
            && cosmetic
                .rewards
                .iter()
                .any(|granted| granted.eq_ignore_ascii_case(reward))
    })
}

/// The rewards of every granted cosmetic of kind `kind`.
pub fn rewards_of(cosmetics: &[Cosmetic], kind: CosmeticKind) -> impl Iterator<Item = &str> {
    cosmetics
        .iter()
        .filter(move |cosmetic| cosmetic.kind == kind)
        .flat_map(|cosmetic| cosmetic.rewards.iter().map(String::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cosmetic(entitlement: &str, kind: CosmeticKind, rewards: &[&str]) -> Cosmetic {
        Cosmetic {
            entitlement: entitlement.to_owned(),
            name: entitlement.to_owned(),
            kind,
            rewards: rewards.iter().map(|reward| (*reward).to_owned()).collect(),
        }
    }

    #[test]
    fn a_kind_is_granted_only_in_its_own_form() {
        assert_eq!(
            CosmeticKind::of("ItemSkin", false),
            Some(CosmeticKind::ItemSkin)
        );
        assert_eq!(
            CosmeticKind::of("ItemDye", true),
            Some(CosmeticKind::ItemDye)
        );
        assert_eq!(
            CosmeticKind::of("ItemSkin", true),
            None,
            "a consumable skin"
        );
        assert_eq!(CosmeticKind::of("ItemDye", false), None);
        assert_eq!(CosmeticKind::of("HousingItem", false), None);
        assert_eq!(CosmeticKind::of("Misc", false), None, "a ban flag is Misc");
        assert_eq!(CosmeticKind::of("StatusEffect", true), None);
    }

    #[test]
    fn a_reward_is_found_by_kind_in_any_case() {
        let cosmetics = [
            cosmetic("coin_toss", CosmeticKind::Emote, &["Emote_CoinToss"]),
            cosmetic(
                "thumbs",
                CosmeticKind::Emote,
                &["Emote_ThumbsSide", "Emote_ThumbsUp"],
            ),
            cosmetic(
                "Ent_Mount_MTX_1_wolf",
                CosmeticKind::Mount,
                &["Mount_MTX_1_wolf"],
            ),
        ];
        assert!(grants_reward(
            &cosmetics,
            CosmeticKind::Emote,
            "emote_thumbsup"
        ));
        assert!(grants_reward(
            &cosmetics,
            CosmeticKind::Mount,
            "Mount_MTX_1_wolf"
        ));
        assert!(!grants_reward(
            &cosmetics,
            CosmeticKind::Emote,
            "Mount_MTX_1_wolf"
        ));
        assert_eq!(
            rewards_of(&cosmetics, CosmeticKind::Emote).count(),
            3,
            "every emote of every emote entitlement"
        );
    }
}
