// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T060): the layer memory of `world-director` (layers build plan, slice 6): each
//! character's last layer and the time of its last layer switch, kept with their time to live so
//! a director restart keeps them. A key per character (`nw:ll:<world>:<character>` = the layer,
//! `nw:ls:<world>:<character>` = a switch), each with its own expiry; a new director reads them
//! all once at its start.

use std::future::Future;

use uuid::Uuid;

use crate::store::StoreError;

/// Key prefix of the last layers (`<prefix><world>:<character>`).
pub const LAST_LAYER_PREFIX: &str = "nw:ll:";
/// Key prefix of the layer switches (`<prefix><world>:<character>`).
pub const LAYER_SWITCH_PREFIX: &str = "nw:ls:";

/// The kept layer memory of a world, with the time each entry has left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayerMemory {
    /// Each character's last layer and its milliseconds left.
    pub last: Vec<(Uuid, u16, u64)>,
    /// Each character whose switch cooldown runs, with its milliseconds left.
    pub switched: Vec<(Uuid, u64)>,
}

/// Where `world-director` keeps the layer memory.
pub trait LayerMemoryStore: Clone + Send + Sync + 'static {
    /// `character` of `world_id` went to `layer`; kept for `ttl_ms`.
    fn note_last_layer(
        &self,
        world_id: Uuid,
        character: Uuid,
        layer: u16,
        ttl_ms: u64,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// `character` of `world_id` switched layers; its cooldown runs `ttl_ms`.
    fn note_layer_switch(
        &self,
        world_id: Uuid,
        character: Uuid,
        ttl_ms: u64,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;

    /// Everything kept for `world_id`.
    fn layer_memory(
        &self,
        world_id: Uuid,
    ) -> impl Future<Output = Result<LayerMemory, StoreError>> + Send;
}

/// The key of `character` of `world_id` under `prefix`.
pub fn layer_key(prefix: &str, world_id: Uuid, character: Uuid) -> String {
    format!("{prefix}{world_id}:{character}")
}

/// The character of `key` under `prefix` and `world_id`; `None` for another key.
pub fn character_of_key(prefix: &str, world_id: Uuid, key: &str) -> Option<Uuid> {
    let rest = key.strip_prefix(prefix)?;
    let rest = rest.strip_prefix(&world_id.to_string())?;
    Uuid::parse_str(rest.strip_prefix(':')?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_names_its_world_and_character() {
        let world = Uuid::from_u128(1);
        let character = Uuid::from_u128(2);
        let key = layer_key(LAST_LAYER_PREFIX, world, character);
        assert_eq!(
            key,
            "nw:ll:00000000-0000-0000-0000-000000000001:00000000-0000-0000-0000-000000000002"
        );
        assert_eq!(
            character_of_key(LAST_LAYER_PREFIX, world, &key),
            Some(character)
        );
        assert_eq!(character_of_key(LAYER_SWITCH_PREFIX, world, &key), None);
        assert_eq!(
            character_of_key(LAST_LAYER_PREFIX, Uuid::from_u128(3), &key),
            None
        );
        assert_eq!(character_of_key(LAST_LAYER_PREFIX, world, "nw:ll:x"), None);
    }
}
