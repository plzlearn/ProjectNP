// SPDX-License-Identifier: AGPL-3.0-or-later
//! The store check of `nw-testclient systems --check store`: one bot reads what its account
//! holds from its own entitlement state (3133), as a game client does, tries to buy a store
//! mount (898) and reads the answer.
//!
//! The server's store is blank and every retail cosmetic is every account's (owner decision
//! 2026-12-05, T057 and T075: `[shop] enabled = false`, `all_cosmetics_free = true`). The state
//! must hold the bit of the expansion every account has (`Ent_Xpack_RiseOfTheAngryEarth_Owner`),
//! the balance of the store currency and the bit of the store mount before any purchase; the
//! purchase must get the refusal 3113 `OnRequestFail` at once, and the state must still hold the
//! mount.

use nw_content::store::EntitlementIndexes;
use nw_formats::objectstream::lowercase_crc32;
use nw_messages::facet::component;
use nw_messages::store::{REQUEST_FAIL_TYPE_INDEX, StoreCall, StorePurchase};
use nw_messages::wire::RAW_ID_LEN;
use nw_messages::{EntitlementState, FacetHeader};
use nw_protocol::store_api::STORE_CURRENCY;

use crate::activity::{Act, Proof, STEP_WAIT, Step, step};
use crate::systems::SystemsData;

/// The entitlement every account holds.
const EXPANSION: &str = "Ent_Xpack_RiseOfTheAngryEarth_Owner";
/// The store mount the bot tries to buy, and its retail price in Marks of Fortune.
const MOUNT: &str = "Ent_Mount_MTX_1_wolf";
const MOUNT_PRICE: u32 = 20_000;
/// The locale, currency and country of a retail purchase call.
const LANGUAGE: &[u8] = b"en-US";
const CURRENCY: &[u8] = b"USD";
const COUNTRY: &[u8] = b"US";
/// The fixed word and bytes of a retail purchase call (`mount-menu-buying-all-store-horses`).
const PURCHASE_WORD: u32 = 1;
const PURCHASE_BYTE_B: u8 = 0;
const PURCHASE_BYTE_C: u8 = 1;
/// The request id of the bot's one purchase: the server's answers carry it back.
const REQUEST: [u8; RAW_ID_LEN] = [7; RAW_ID_LEN];

/// Whether the account's state `state` holds a balance of the store currency.
fn has_marks(state: &EntitlementState) -> bool {
    state
        .balance_of(lowercase_crc32(STORE_CURRENCY))
        .is_some()
}

/// The steps of the store check (module text), or what the content lacks.
///
/// # Errors
///
/// Names the entitlement the game data does not hold.
pub fn store_steps(data: &SystemsData<'_>) -> Result<Vec<Step>, String> {
    let indexes = EntitlementIndexes::from_tables(data.activity.tables);
    let bit = |entitlement: &str| {
        indexes
            .index_of(entitlement)
            .ok_or_else(|| format!("the game data has no entitlement {entitlement}"))
    };
    let (expansion, mount) = (bit(EXPANSION)?, bit(MOUNT)?);
    let holds = move |state: &EntitlementState| -> Result<(), String> {
        if !state.owns(expansion) {
            return Err(format!("the state lacks the bit of {EXPANSION}"));
        }
        if !has_marks(state) {
            return Err(format!("the state has no {STORE_CURRENCY} balance"));
        }
        if !state.owns(mount) {
            return Err(format!(
                "the state lacks the bit of {MOUNT}: is [shop] all_cosmetics_free on?"
            ));
        }
        Ok(())
    };
    Ok(vec![
        step(
            "the own entitlement state holds the expansion, the Marks of Fortune and the free mount",
            Vec::new(),
            Proof::Check(
                Box::new(move |sight| Some(holds(sight.entitlements?))),
                format!("the bits of {EXPANSION} and {MOUNT} and a {STORE_CURRENCY} balance"),
            ),
            STEP_WAIT,
        ),
        step(
            format!("the blank store refuses a purchase of {MOUNT}"),
            vec![Act::Call(Box::new(|own| {
                let call = StoreCall::Purchase {
                    header: FacetHeader::of(component::ENTITLEMENT, own),
                    purchase: StorePurchase {
                        language: LANGUAGE.to_vec(),
                        currency: CURRENCY.to_vec(),
                        country: COUNTRY.to_vec(),
                        word_a: PURCHASE_WORD,
                        transaction: REQUEST,
                        offer: MOUNT.as_bytes().to_vec(),
                        offer_again: MOUNT.as_bytes().to_vec(),
                        byte_b: PURCHASE_BYTE_B,
                        product: STORE_CURRENCY.as_bytes().to_vec(),
                        price: MOUNT_PRICE,
                        byte_c: PURCHASE_BYTE_C,
                    },
                };
                Ok((call.type_index(), call.encode()?))
            }))],
            Proof::Message(REQUEST_FAIL_TYPE_INDEX),
            STEP_WAIT,
        ),
        step(
            "the own entitlement state still holds the free mount",
            Vec::new(),
            Proof::Check(
                Box::new(move |sight| {
                    let state = sight.entitlements?;
                    Some(if state.owns(mount) {
                        Ok(())
                    } else {
                        Err(format!("the state lost the bit of {MOUNT}"))
                    })
                }),
                format!("the bit of {MOUNT}"),
            ),
            STEP_WAIT,
        ),
    ])
}
