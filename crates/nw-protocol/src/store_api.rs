// SPDX-License-Identifier: AGPL-3.0-or-later
//! The store table: what this server's store sells and the entitlements every account holds. `content-tool store` writes it from the game data (`nw_content::store`) into the content
//! folder (`services/store.json` of the build folder) for `edge-http`, which serves the catalog
//! and the entitlement list from it; the sims build the same table from the content bundle and
//! grant the purchases.
//!
//! Retail sold its store mounts for 0 in its last weeks (`mount-menu-buying-all-store-horses`,
//! 2026-11-04: 35 mounts unlocked for 0 Marks of Fortune), and its barbershop tokens too
//! (`buy_barbertoken_and_change_style`: one token for 0, listed at 10000). This server sells at
//! the listed prices unless `[shop] free` is on.
//!
//! Undying earn store (2026-12-06): the store sells every product of the game data's store that
//! maps to a store entitlement ([`StoreOffer`]), for Marks of Fortune that players earn by
//! playing (flat prices per [`OfferCategory`], `[shop.prices]`). What it sells is locked
//! ([`StoreTable::locked`]) until an account buys it; every other cosmetic stays every
//! account's ([`StoreTable::cosmetics`]). Marks are never sold.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cosmetics::{Cosmetic, CosmeticKind};

/// The store currency: its alias and id (retail `currencyAlias`, `currencyId`).
pub const STORE_CURRENCY: &str = "Marks of Fortune";
/// The store currency's name (retail `currencyName`).
pub const STORE_CURRENCY_NAME: &str = "New World - Marks of Fortune";
/// The transmog token entitlement (retail `unlock_store_content`: alias `Transmog_Token`, name
/// `Transmog Token`). The inventory's token counter (`transmogtokenscontainer.luac`) shows a
/// spinner until the client holds its balance (`GetEntitlementBalance` of the CRC of
/// `transmog_token`); retail's entitlement list and its entitlement state both held it.
pub const TRANSMOG_TOKEN: &str = "Transmog_Token";
/// The transmog tokens of every account. Inferred: this server grants none and charges none (a
/// skin of the collection is applied for free, `bins/sim/src/world/transmog.rs`).
pub const TRANSMOG_TOKENS_HELD: i64 = 0;
/// The additional gear set entitlement (retail `Gear_Set_Loadout`, `Durable` with one instance
/// per purchase, `unlock_store_content` list: 3 instances, `totalAmount` 3; Observed,
/// `Hive_Transmog` 3133 balances: CRC `4e613e6b` with 5). Stored as a count per account.
pub const GEAR_SET_LOADOUT: &str = "Gear_Set_Loadout";
/// The most gear sets one account may buy (remote config
/// `javelin.gear-set-storage-max-num-paid-loadouts`, retail catalog `maxAcquisitionCount` 27).
pub const MAX_GEAR_SETS: u32 = 27;

/// What an offer is, for its flat price (`[shop.prices]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum OfferCategory {
    /// Armor, weapon, tool, instrument and camp skins, mount attachments, and bundles of them.
    Skin,
    /// A mount.
    Mount,
    /// Transmog tokens (price per token).
    TransmogToken,
    /// One additional gear set slot.
    GearSet,
    /// A booster token pack (gathering, weapon, territory standing, proficiency).
    Booster,
    /// Everything else (emotes, crests, dye packs, the barbershop token, the season pass).
    Other,
}

/// One entitlement an offer gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferGrant {
    /// The entitlement and its name.
    #[serde(flatten)]
    pub unlock: StoreEntitlement,
    /// Held as a count rather than one bit.
    pub consumable: bool,
    /// How many one purchase gives.
    pub amount: u32,
}

/// One offer of the store: a store product and the entitlements it gives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreOffer {
    /// The offer id the client sends back in its purchase (898): the single entitlement's id, or
    /// the product for an offer of several.
    pub offer: String,
    /// The store product (`javelindata_storeproducts` `UniqueTagID`), the offer's alias.
    pub product: String,
    /// Its English name.
    pub name: String,
    /// The retail offer `type` (`Weapon Skin`, `Mount`, ...).
    pub kind: String,
    /// Its price group.
    pub category: OfferCategory,
    /// What one purchase gives.
    pub grants: Vec<OfferGrant>,
    /// How many times an account may buy it; 0: no limit.
    pub max_acquisitions: u32,
    /// Units the category price is paid for (tokens of a transmog token pack), at least 1.
    #[serde(default = "one_unit")]
    pub units: u32,
}

const fn one_unit() -> u32 {
    1
}

impl StoreOffer {
    /// Whether every grant is held once (a durable offer).
    pub fn is_durable(&self) -> bool {
        self.grants.iter().all(|grant| !grant.consumable)
    }
}

/// An entitlement and its English name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreEntitlement {
    /// The entitlement: the game data's `UniqueTagID` (`Ent_Mount_MTX_7_bear_Ronin`). The store's
    /// offer and entitlement ids are this text too.
    pub entitlement: String,
    /// Its English name (`Ronin Bear Mount`), or the entitlement when the game data has none.
    pub name: String,
}

/// One mount the store sells.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreMount {
    /// The entitlement that unlocks the mount.
    #[serde(flatten)]
    pub unlock: StoreEntitlement,
    /// The mount it unlocks: its `MountId` (`Mount_MTX_7_bear_Ronin`).
    pub mount: String,
    /// Its store product: the `UniqueTagID` of `javelindata_storeproducts`
    /// (`Mount_Bear_MTX7_Ronin`), the offer's `alias` (retail: the client finds an offer's product
    /// by its alias, and leaves out an offer without one).
    pub product: String,
}

/// One consumable the store sells: a pack of tokens that the server spends on a use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreToken {
    /// The consumable entitlement (`Ent_Barbershop_Token`, `Barbershop Token`).
    #[serde(flatten)]
    pub token: StoreEntitlement,
    /// Its store product, the offer's `alias` (`StoreItem_Token_Barbershop_X1`).
    pub product: String,
    /// The product's English name, the offer's `name` (`Barbershop Token X1`).
    pub product_name: String,
    /// How many tokens one purchase gives.
    pub amount: u32,
    /// Its listed price in Marks of Fortune.
    pub list_price: u32,
}

/// The store table.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreTable {
    /// Every mount the store sells.
    pub mounts: Vec<StoreMount>,
    /// Every consumable the store sells (a table written before tokens were sold has none).
    #[serde(default)]
    pub tokens: Vec<StoreToken>,
    /// The entitlements every account holds: those the store mounts require (the expansion,
    /// `Ent_Xpack_RiseOfTheAngryEarth_Owner`).
    pub held_by_all: Vec<StoreEntitlement>,
    /// The retail cosmetics every account owns while `[shop] all_cosmetics_free` is on
    /// ([`crate::cosmetics`]); a table written before them has none.
    #[serde(default)]
    pub cosmetics: Vec<Cosmetic>,
    /// Undying: the cosmetics the store sells, owned only once bought (every account's while
    /// `[shop] all_cosmetics_free` is on: [`StoreTable::free_all`]).
    #[serde(default)]
    pub locked: Vec<Cosmetic>,
    /// Undying: every offer of the earn store.
    #[serde(default)]
    pub offers: Vec<StoreOffer>,
    /// Undying: store entitlements with no store product: never shown by the client's store, so
    /// they stay every account's (in [`StoreTable::cosmetics`] when cosmetic).
    #[serde(default)]
    pub unlisted: Vec<String>,
}

/// The store table cannot be read.
#[derive(Debug, thiserror::Error)]
pub enum StoreTableError {
    /// The file cannot be read.
    #[error("cannot read the store table {}: {source}", .path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// The I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The file is no store table.
    #[error("the store table {} is not valid: {source}", .path.display())]
    Json {
        /// The file.
        path: PathBuf,
        /// The JSON error.
        #[source]
        source: serde_json::Error,
    },
}

impl StoreTable {
    /// Reads the table at `path`; an empty table when the file does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreTableError`] when the file cannot be read or is no store table.
    pub fn load(path: &Path) -> Result<Self, StoreTableError> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let mut table: Self =
                    serde_json::from_slice(&bytes).map_err(|source| StoreTableError::Json {
                        path: path.to_path_buf(),
                        source,
                    })?;
                table.drop_season_pass();
                Ok(table)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(StoreTableError::Io {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Season screen (owner, 2026-12-06): the season pass is not for sale, so every offer that
    /// gives a season pass entitlement goes, also from a table written before.
    pub fn drop_season_pass(&mut self) {
        self.offers.retain(|offer| {
            !offer
                .grants
                .iter()
                .any(|grant| is_season_pass(&grant.unlock.entitlement))
        });
    }

    /// The table as the text of its file (pretty JSON); the content writer writes it.
    ///
    /// # Errors
    ///
    /// Returns the JSON error when the table cannot be encoded.
    pub fn to_json(&self) -> Result<Vec<u8>, serde_json::Error> {
        serde_json::to_vec_pretty(self)
    }

    /// The mount that `entitlement` unlocks.
    pub fn mount_of(&self, entitlement: &str) -> Option<&StoreMount> {
        self.mounts
            .iter()
            .find(|mount| mount.unlock.entitlement == entitlement)
    }

    /// The token pack whose consumable entitlement is `entitlement`.
    pub fn token_of(&self, entitlement: &str) -> Option<&StoreToken> {
        self.tokens
            .iter()
            .find(|token| token.token.entitlement == entitlement)
    }

    /// The store mount whose `MountId` is `mount` (any case).
    pub fn unlock_of(&self, mount: &str) -> Option<&StoreMount> {
        self.mounts
            .iter()
            .find(|store| store.mount.eq_ignore_ascii_case(mount))
    }

    /// Whether every account owns a cosmetic of kind `kind` with the reward `reward` (any case).
    pub fn grants_reward(&self, kind: CosmeticKind, reward: &str) -> bool {
        crate::cosmetics::grants_reward(&self.cosmetics, kind, reward)
    }

    /// Every sold cosmetic becomes every account's (`[shop] all_cosmetics_free`).
    pub fn free_all(&mut self) {
        let locked = std::mem::take(&mut self.locked);
        self.cosmetics.extend(locked);
    }

    /// The offer `offer` (its id).
    pub fn offer(&self, offer: &str) -> Option<&StoreOffer> {
        self.offers.iter().find(|known| known.offer == offer)
    }

    /// Whether `entitlement` (any case) is sold and so owned only once bought.
    pub fn is_locked(&self, entitlement: &str) -> bool {
        self.locked
            .iter()
            .any(|cosmetic| cosmetic.entitlement.eq_ignore_ascii_case(entitlement))
    }

    /// Whether an account that holds what `holds` says owns a cosmetic of kind `kind` with
    /// reward `reward`: every account's, or a locked one it bought.
    pub fn owns_reward(
        &self,
        kind: CosmeticKind,
        reward: &str,
        holds: impl Fn(&str) -> bool,
    ) -> bool {
        self.grants_reward(kind, reward)
            || self.locked.iter().any(|cosmetic| {
                cosmetic.kind == kind
                    && cosmetic
                        .rewards
                        .iter()
                        .any(|granted| granted.eq_ignore_ascii_case(reward))
                    && holds(&cosmetic.entitlement)
            })
    }

    /// The name of entitlement `entitlement`: an offer's grant, a mount, a token, or itself.
    pub fn name_of<'a>(&'a self, entitlement: &'a str) -> &'a str {
        self.offers
            .iter()
            .flat_map(|offer| &offer.grants)
            .find(|grant| grant.unlock.entitlement == entitlement)
            .map(|grant| grant.unlock.name.as_str())
            .or_else(|| {
                self.mount_of(entitlement)
                    .map(|mount| mount.unlock.name.as_str())
            })
            .or_else(|| {
                self.token_of(entitlement)
                    .map(|token| token.token.name.as_str())
            })
            .unwrap_or(entitlement)
    }
}

/// The entitlement prefix of the season passes and their level packs
/// (`Entitlement_SeasonPassPurchase_Season10`, `Entitlement_SeasonPassLevels_Season10`).
const SEASON_PASS_PREFIX: &str = "entitlement_seasonpass";

/// Whether `entitlement` (any case) is a season pass or a pack of its levels.
pub fn is_season_pass(entitlement: &str) -> bool {
    entitlement
        .to_ascii_lowercase()
        .starts_with(SEASON_PASS_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loaded_table_sells_no_season_pass() {
        let offer = |entitlement: &str| StoreOffer {
            offer: entitlement.to_owned(),
            product: entitlement.to_owned(),
            name: entitlement.to_owned(),
            kind: "Service".to_owned(),
            category: OfferCategory::Other,
            grants: vec![OfferGrant {
                unlock: StoreEntitlement {
                    entitlement: entitlement.to_owned(),
                    name: entitlement.to_owned(),
                },
                consumable: false,
                amount: 1,
            }],
            max_acquisitions: 1,
            units: 1,
        };
        let mut written = table();
        written.offers = vec![
            offer("Entitlement_SeasonPassPurchase_Season10"),
            offer("Entitlement_SeasonPassLevels_Season10"),
            offer("barber_token"),
        ];
        let dir = std::env::temp_dir().join(format!("store-pass-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("store.json");
        std::fs::write(&path, written.to_json().expect("json")).expect("write");
        let read = StoreTable::load(&path).expect("read");
        let offers: Vec<&str> = read.offers.iter().map(|o| o.offer.as_str()).collect();
        assert_eq!(offers, ["barber_token"]);
        assert!(is_season_pass("ENTITLEMENT_SEASONPASSPURCHASE_SEASON9"));
        assert!(!is_season_pass("Ent_Mount_Bear"));
        std::fs::remove_dir_all(&dir).expect("removed");
    }

    fn table() -> StoreTable {
        StoreTable {
            mounts: vec![StoreMount {
                unlock: StoreEntitlement {
                    entitlement: "Ent_Mount_MTX_7_bear_Ronin".to_owned(),
                    name: "Ronin Bear Mount".to_owned(),
                },
                mount: "Mount_MTX_7_bear_Ronin".to_owned(),
                product: "Mount_Bear_MTX7_Ronin".to_owned(),
            }],
            tokens: vec![StoreToken {
                token: StoreEntitlement {
                    entitlement: "Ent_Barbershop_Token".to_owned(),
                    name: "Barbershop Token".to_owned(),
                },
                product: "StoreItem_Token_Barbershop_X1".to_owned(),
                product_name: "Barbershop Token X1".to_owned(),
                amount: 1,
                list_price: 10_000,
            }],
            held_by_all: vec![StoreEntitlement {
                entitlement: "Ent_Xpack_RiseOfTheAngryEarth_Owner".to_owned(),
                name: "Rise of the Angry Earth".to_owned(),
            }],
            cosmetics: vec![Cosmetic {
                entitlement: "coin_toss".to_owned(),
                name: "Coin Toss".to_owned(),
                kind: CosmeticKind::Emote,
                rewards: vec!["Emote_CoinToss".to_owned()],
            }],
            locked: Vec::new(),
            offers: Vec::new(),
            unlisted: Vec::new(),
        }
    }

    fn cosmetic(entitlement: &str, kind: CosmeticKind, reward: &str) -> Cosmetic {
        Cosmetic {
            entitlement: entitlement.to_owned(),
            name: entitlement.to_owned(),
            kind,
            rewards: vec![reward.to_owned()],
        }
    }

    #[test]
    fn a_locked_cosmetic_is_owned_once_bought_and_free_all_frees_it() {
        let mut table = table();
        table.locked = vec![cosmetic("Ent_Mount_Bear", CosmeticKind::Mount, "Mount_Bear")];
        table.offers = vec![StoreOffer {
            offer: "Ent_Mount_Bear".to_owned(),
            product: "Mount_Bear_1".to_owned(),
            name: "Bear".to_owned(),
            kind: "Mount".to_owned(),
            category: OfferCategory::Mount,
            grants: vec![OfferGrant {
                unlock: StoreEntitlement {
                    entitlement: "Ent_Mount_Bear".to_owned(),
                    name: "Bear Mount".to_owned(),
                },
                consumable: false,
                amount: 1,
            }],
            max_acquisitions: 1,
            units: 1,
        }];
        assert!(table.is_locked("ent_mount_bear"));
        assert!(!table.owns_reward(CosmeticKind::Mount, "mount_bear", |_| false));
        assert!(table.owns_reward(CosmeticKind::Mount, "mount_bear", |e| e == "Ent_Mount_Bear"));
        assert!(
            table.owns_reward(CosmeticKind::Emote, "Emote_CoinToss", |_| false),
            "a free cosmetic"
        );
        assert_eq!(table.name_of("Ent_Mount_Bear"), "Bear Mount");
        assert_eq!(table.name_of("Ent_Nothing"), "Ent_Nothing");
        assert!(table.offer("Ent_Mount_Bear").is_some_and(StoreOffer::is_durable));
        table.free_all();
        assert!(table.locked.is_empty());
        assert!(table.owns_reward(CosmeticKind::Mount, "Mount_Bear", |_| false));
    }

    #[test]
    fn a_table_is_written_and_read_back_and_finds_its_mounts() {
        let dir = std::env::temp_dir().join(format!("store-table-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("folder");
        let path = dir.join("store.json");
        assert_eq!(
            StoreTable::load(&path).expect("absent"),
            StoreTable::default()
        );
        std::fs::write(&path, table().to_json().expect("json")).expect("write");

        let read = StoreTable::load(&path).expect("read");
        assert_eq!(read, table());
        assert_eq!(
            read.mount_of("Ent_Mount_MTX_7_bear_Ronin")
                .map(|m| m.mount.as_str()),
            Some("Mount_MTX_7_bear_Ronin")
        );
        assert!(read.unlock_of("mount_mtx_7_bear_ronin").is_some());
        assert_eq!(
            read.token_of("Ent_Barbershop_Token")
                .map(|token| token.product.as_str()),
            Some("StoreItem_Token_Barbershop_X1")
        );
        assert!(read.token_of("Ent_Mount_MTX_7_bear_Ronin").is_none());
        std::fs::write(&path, br#"{"mounts":[],"held_by_all":[]}"#).expect("write");
        assert!(
            StoreTable::load(&path)
                .expect("an older table")
                .tokens
                .is_empty(),
            "a table from before the tokens sells none"
        );
        assert!(read.mount_of("Ent_Nothing").is_none());
        assert!(read.grants_reward(CosmeticKind::Emote, "emote_cointoss"));
        assert!(!read.grants_reward(CosmeticKind::Mount, "Emote_CoinToss"));
        std::fs::write(&path, br#"{"mounts":[],"held_by_all":[]}"#).expect("write");
        assert!(
            StoreTable::load(&path)
                .expect("an older table")
                .cosmetics
                .is_empty(),
            "a table from before the cosmetics grants none"
        );
        std::fs::write(&path, b"[]").expect("write");
        assert!(matches!(
            StoreTable::load(&path),
            Err(StoreTableError::Json { .. })
        ));
        std::fs::remove_dir_all(&dir).expect("removed");
    }
}
