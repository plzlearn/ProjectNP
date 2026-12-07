// SPDX-License-Identifier: AGPL-3.0-or-later
//! `[expeditions]` of `config/edge.toml`: whether a player may open an expedition alone or with a
//! group under the expedition's `MinGroupSize` (3 for every retail expedition). The server
//! writes the switch into the remote config it gives the client
//! (`javelin.enable-dungeon-group-restriction`, [`crate::remote_config`]); the sims have the
//! same switch (`small_group_entry` of `config/sim.toml`).
//!
//! Read (client `lyshineui/dungeons/dungeonenterscreen.luac`, function at source line 519): the
//! entrance screen checks the group size only while that key is true (and
//! `javelin.enable-easy-dungeon-testing` false); with it false the Enter button is not greyed for
//! a small group. Retail kept the check on (every retail entry had 3 or more players).

use serde::Deserialize;

/// `[expeditions]`. Left out, small groups may enter (the Undying default for a small server).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpeditionConfig {
    /// A player may open an expedition alone or with a group under its minimum size.
    #[serde(default = "default_small_group_entry")]
    pub small_group_entry: bool,
}

const fn default_small_group_entry() -> bool {
    true
}

impl Default for ExpeditionConfig {
    fn default() -> Self {
        Self {
            small_group_entry: default_small_group_entry(),
        }
    }
}
