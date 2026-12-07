// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (world list layers): one world list row per layer of a world.
//!
//! The client keeps its characters by world id: a row shows the characters whose `WorldId` is the
//! row's (`lyshineui/_common/worldlistcommon.luac`), and `QueueLogin` names only the row's id. So
//! each layer row has its own id ([`layer_row_id`]: layer 1 is the world's own id, the others a
//! fixed v5 id from it), and the server maps every row id back to the one world. Characters stay
//! stored under the world id only; the replies list each character once per row.
//!
//! `world-director` writes each layer's players every second (`nw:lc:<world>`, JSON, expiring
//! after the heartbeat silence); `edge-http` reads them for the Population column. The same
//! count feeds the sim's `!layer` list. A queue join through a layer row leaves its layer as a
//! pick (`nw:lp:<world>:<character>`), which the director takes at the join.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use nw_protocol::game_api::{POPULATION_HIGH, POPULATION_LOW, POPULATION_MEDIUM};

/// Key prefix of the layer counts of a world (`<prefix><world>`).
pub const LAYER_COUNTS_PREFIX: &str = "nw:lc:";
/// Key prefix of a picked layer (`<prefix><world>:<character>`, [`crate::layer_memory::layer_key`]).
pub const LAYER_PICK_PREFIX: &str = "nw:lp:";
/// The first layer; its row keeps the world's own id.
pub const FIRST_ROW_LAYER: u16 = 1;
/// Placeholder of the layer number in a row name.
pub const LAYER_PLACEHOLDER: &str = "{layer}";
/// Placeholder of the layer's players in a row name.
pub const PLAYERS_PLACEHOLDER: &str = "{players}";
const PERCENT: u64 = 100;

/// One layer as `world-director` last counted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerCount {
    /// The layer.
    pub layer: u16,
    /// Players and admits in flight on its open-map sims.
    pub players: u32,
    /// Sum of the soft caps of those sims (their `max_players` where lower or unset).
    pub soft: u32,
    /// Sum of their `max_players`.
    pub hard: u32,
    /// The layer drains.
    pub draining: bool,
}

/// The key of the layer counts of `world_id`.
pub fn layer_counts_key(world_id: Uuid) -> String {
    format!("{LAYER_COUNTS_PREFIX}{world_id}")
}

/// The world list id of `layer` of `world_id`: the world's own id for [`FIRST_ROW_LAYER`],
/// else a v5 id named after the layer, the same on every server start.
pub fn layer_row_id(world_id: Uuid, layer: u16) -> Uuid {
    if layer == FIRST_ROW_LAYER {
        world_id
    } else {
        Uuid::new_v5(&world_id, format!("undying-layer-{layer}").as_bytes())
    }
}

/// The row name: `pattern` with [`LAYER_PLACEHOLDER`] and [`PLAYERS_PLACEHOLDER`] filled.
pub fn row_name(pattern: &str, layer: u16, players: u32) -> String {
    pattern
        .replace(LAYER_PLACEHOLDER, &layer.to_string())
        .replace(PLAYERS_PLACEHOLDER, &players.to_string())
}

/// The population word of `players` against `capacity`: HIGH from `high_percent`, MED from
/// `medium_percent`, else LOW. A capacity of 0 (no live sim) is LOW.
pub fn population_word(
    players: u32,
    capacity: u32,
    medium_percent: u32,
    high_percent: u32,
) -> &'static str {
    let share = u64::from(players) * PERCENT;
    let at = |percent: u32| u64::from(capacity) * u64::from(percent);
    if capacity == 0 {
        POPULATION_LOW
    } else if share >= at(high_percent) {
        POPULATION_HIGH
    } else if share >= at(medium_percent) {
        POPULATION_MEDIUM
    } else {
        POPULATION_LOW
    }
}

/// The players and soft capacity of `layer` in `counts`; `None` for no layer (all layers summed).
pub fn players_and_capacity(counts: &[LayerCount], layer: Option<u16>) -> (u32, u32) {
    counts
        .iter()
        .filter(|count| layer.is_none_or(|layer| count.layer == layer))
        .fold((0, 0), |(players, soft), count| {
            (
                players.saturating_add(count.players),
                soft.saturating_add(count.soft),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_layer_keeps_the_world_id_and_the_others_get_fixed_ids() {
        let world = Uuid::from_u128(7);
        assert_eq!(layer_row_id(world, 1), world);
        let second = layer_row_id(world, 2);
        assert_ne!(second, world);
        assert_eq!(second, layer_row_id(world, 2), "the same on every start");
        assert_ne!(second, layer_row_id(world, 3));
        assert_ne!(second, layer_row_id(Uuid::from_u128(8), 2));
    }

    #[test]
    fn a_row_name_fills_the_layer_and_the_players() {
        assert_eq!(
            row_name("Undying Layer {layer}", 2, 40),
            "Undying Layer 2"
        );
        assert_eq!(row_name("L{layer} ({players})", 3, 17), "L3 (17)");
    }

    #[test]
    fn the_population_word_follows_the_soft_capacity() {
        // Layer 1: 6 sims at a soft cap of 50.
        let capacity = 300;
        assert_eq!(population_word(0, capacity, 40, 80), POPULATION_LOW);
        assert_eq!(population_word(119, capacity, 40, 80), POPULATION_LOW);
        assert_eq!(population_word(120, capacity, 40, 80), POPULATION_MEDIUM);
        assert_eq!(population_word(239, capacity, 40, 80), POPULATION_MEDIUM);
        assert_eq!(population_word(240, capacity, 40, 80), POPULATION_HIGH);
        assert_eq!(population_word(900, capacity, 40, 80), POPULATION_HIGH);
        assert_eq!(population_word(5, 0, 40, 80), POPULATION_LOW, "no live sim");
    }

    #[test]
    fn players_and_capacity_of_one_layer_or_all() {
        let count = |layer, players, soft| LayerCount {
            layer,
            players,
            soft,
            hard: soft * 2,
            draining: false,
        };
        let counts = [count(1, 10, 300), count(2, 20, 450), count(3, 5, 150)];
        assert_eq!(players_and_capacity(&counts, Some(2)), (20, 450));
        assert_eq!(players_and_capacity(&counts, None), (35, 900));
        assert_eq!(players_and_capacity(&counts, Some(4)), (0, 0));
        let text = serde_json::to_string(&counts).expect("encode");
        assert_eq!(
            serde_json::from_str::<Vec<LayerCount>>(&text).expect("decode"),
            counts
        );
    }
}
