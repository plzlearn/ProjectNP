# The store's "Transaction Status" box

Date: 2026-12-06. Client data: `client-1.460.6033.6024067` (`DataStrm-part3.pak`). Labels:
**Observed**, **Inferred**, **Unknown**.

## Summary for a non-programmer

- After a Marks of Fortune purchase the store shows "Transaction in progress..." until the
  client sees the bought item in what the account holds. The box has no timer for these
  purchases, so if that never happens it stays until the player leaves the store.
- Retail's server sends three things after a purchase; this server sends the same three, in the
  same order and shape. What the client reads to see "the account holds it now" is in the game
  executable, which could not be opened in this run.

## 1. The client's store scripts

Lua 5.1 bytecode, read with a small lister (no decompiler).

- **Observed** (`lyshineui/store/transactionstatuspopup.luac`): texts `@ui_transaction_status`
  and `@ui_transaction_in_progress`; functions `SetTransactionInProgress`,
  `SetTransactionSuccess` (hides the box), `SetTransactionFailed`, `SetTransactionTimedOut`.
- **Observed** (`lyshineui/store/storescreenv2.luac`):
  - A Marks purchase (`OnPurchaseProduct`, its confirm closure) sends the transaction
    (`EntitlementRequestBus.RequestTransaction`, type `ExchangeEntitlementsPurchase`: our 898),
    then `AddExpectedPurchase`, then `EntitlementRequestBus.SyncEntitlements` (the HTTP
    `POST .../entitlements/sync`).
  - `AddExpectedPurchase` opens the box and stores, per offer, `countBefore` (the offer's
    entitlement balance, `EntitlementRequestBus.GetEntitlementBalance` of the CRC-32 of the
    lowercase alias) and `wasUnlocked`. It starts no timer; only the Steam path
    (`BuySteamProduct`) and a retry start the 15 s `OMNI_TIMEOUT_SECONDS`.
  - The box closes in `CheckCelebrations`, called only from `OnEntitlementsChange`
    (`EntitlementNotificationBus`). It calls `SetTransactionSuccess` when the offer is unlocked
    now and was not before, or a consumable's count went up, or a durable's balance changed.
    For an offer with `maxAcquisitionCount` 1 (our mounts), "unlocked" means a balance of 1.
  - `OnEntitlementError` (our 3113) closes it as failed when its `clientTransactionId` is the
    purchase's request id.
  - Leaving the store clears the list and hides the box (the owner's workaround).

## 2. Retail's answers

**Observed** (Open World recording `1516995059915030670` "Buying from ingame store",
`ledgers/1516995059915030670_unlock_store_content/dtls/ledger.bin`, three 898 purchases):

| | gear set | pet `Ent_Pet_BlackTiger` | headband `entMTX_CatEar_FunnyHat` |
|---|---|---|---|
| 898 | 23.700 s | 40.598 s | 81.996 s |
| 5936 | +0.51 s | +0.26 s | +0.25 s |
| 1285 | +0.81 s | +0.45 s | +0.71 s |
| 3133 (in a type 8 bundle) | 1285 +36 ms: gear set count 3 to 4 | 1285 +47 ms: bit 389 set | 1285 +40 ms: bit 2659 set, Marks 28000 to 23000 |

A durable sets a new bit; no balance list entry changes for it. Apart from pings (349), 335,
the anti-cheat message 6484 and state bundles, no other server message comes in the 4 s after
a purchase. The client sends 2709 0.4 to 1 s after each 1285 (meaning here Unknown).

## 3. This server

`bins/sim/src/world/store_purchase.rs` sends 5936 at once, 1285 after the global database saved
the purchase, and the whole 3133 on the next tick (the mount's bit and the wallet). Layouts:
`crates/nw-messages/src/store.rs` (tested on retail bytes) and `entitlement_state.rs`.

## 4. Unknown

- Which client event raises `OnEntitlementsChange`: the 1285 handler (`FUN_143010c40`'s
  caller), the 3133 change, or the HTTP entitlement list after `SyncEntitlements`.
- What `GetEntitlementBalance` reads for a durable: the 3133 bit, the 1285 record, or the HTTP
  list.
- Both decide why the box stays here. Next step: in Ghidra (run by the owner), find the event
  list `FUN_1450b84f0` and the callers that raise `OnEntitlementsChange`.

## 5. Live run 2026-12-07 (login service log)

- **Observed.** After the purchase the client sent `POST entitlements/sync` (answered 202, as
  retail) and 0.84 s later fetched the four stores and the catalog again. It never fetched the
  entitlement list, neither then nor on store open.
- **Observed** (store table, code): a mount offer's catalog alias, its 3133 bit and its 1285
  record all use the same `UniqueTagID`, so the script's CRC-32 of the lowercase alias names
  the entitlement whose bit is set. After a purchase the catalog gives the offer
  `acquisitionCount` 1 (shop tests).
- The sim now logs one info line per started request (5936) and one per answered purchase:
  offer, entitlement, its CRC-32, its bit, balance before and after, Marks, request id.
