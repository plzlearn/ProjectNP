// SPDX-License-Identifier: AGPL-3.0-or-later
//! `content-tool store`: the store table ([`nw_protocol::store_api`]) from the content bundle,
//! for `edge-http`'s store catalog. It needs no game install.

use std::collections::BTreeMap;
use std::path::PathBuf;

use nw_content::ContentBundle;
use nw_content::cosmetics;
use nw_content::generated::EntitlementData;
use nw_protocol::cosmetics::CosmeticKind;
use nw_content::layout::{ContentLayout, STORE, write_atomic};
use nw_content::store::store_table;
use nw_protocol::store_api::{OfferCategory, StoreTableError};

use crate::error::ToolError;

/// What `store` wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreReport {
    /// The file.
    pub path: PathBuf,
    /// The mounts the store sells.
    pub mounts: usize,
    /// The token packs the store sells.
    pub tokens: usize,
    /// The entitlements every account holds.
    pub held_by_all: usize,
    /// The cosmetics every account owns while `[shop] all_cosmetics_free` is on, by kind.
    pub cosmetics: BTreeMap<CosmeticKind, usize>,
    /// The enabled entitlements no rule grants, by `RewardType`.
    pub left_out: BTreeMap<String, usize>,
    /// Undying earn store: its offers.
    pub offers: usize,
    /// Its offers by retail offer type.
    pub offers_by_kind: BTreeMap<String, usize>,
    /// Its offers by price group.
    pub offers_by_category: BTreeMap<OfferCategory, usize>,
    /// The cosmetics it locks until bought, by kind.
    pub locked: BTreeMap<CosmeticKind, usize>,
    /// Store cosmetics with no product (they stay every account's).
    pub unlisted: usize,
    /// Products it does not sell, by product type.
    pub unsold_products: BTreeMap<String, usize>,
}

/// Writes the store table of `layout`, from its merged bundle.
///
/// # Errors
///
/// Returns [`ToolError`] when the bundle cannot be read or the table cannot be written.
pub fn write_store_table(layout: &ContentLayout) -> Result<StoreReport, ToolError> {
    let bundle = ContentBundle::load(layout)?;
    let table = store_table(&bundle.tables, &bundle.text);
    let path = layout.file(STORE);
    let bytes = table.to_json().map_err(|source| StoreTableError::Json {
        path: path.clone(),
        source,
    })?;
    write_atomic(&path, &bytes).map_err(|source| StoreTableError::Io {
        path: path.clone(),
        source,
    })?;
    let rows: Vec<&EntitlementData> = bundle
        .tables
        .entitlement_data
        .iter()
        .flat_map(|table| &table.rows)
        .collect();
    Ok(StoreReport {
        path,
        mounts: table.mounts.len(),
        tokens: table.tokens.len(),
        held_by_all: table.held_by_all.len(),
        cosmetics: cosmetics::counts(&table.cosmetics),
        left_out: cosmetics::left_out(&rows, &[table.cosmetics.clone(), table.locked.clone()].concat()),
        offers: table.offers.len(),
        offers_by_kind: count(table.offers.iter().map(|offer| offer.kind.clone())),
        offers_by_category: count(table.offers.iter().map(|offer| offer.category)),
        locked: cosmetics::counts(&table.locked),
        unlisted: table.unlisted.len(),
        unsold_products: nw_content::store::unsold_products(&bundle.tables, &bundle.text),
    })
}

/// How many of each value `values` holds.
fn count<K: Ord>(values: impl Iterator<Item = K>) -> BTreeMap<K, usize> {
    let mut counts = BTreeMap::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    counts
}
