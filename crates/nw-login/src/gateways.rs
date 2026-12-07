// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (gateway per box): the live gateways that `edge-http` may hand to a login, and the
//! choice of one. `world-director` writes the list every second from the gateways' status
//! messages (`nw:gw:<world>`, JSON, expiring after the heartbeat silence), so a gateway that went
//! silent, or a silent director, drops out by itself. Only gateways with a public address are
//! listed; with none, `edge-http` hands out `rep_address` of the world as before.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Key prefix of the gateway list of a world (`<prefix><world>`).
pub const GATEWAYS_PREFIX: &str = "nw:gw:";

/// One live gateway, as `world-director` last heard it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayEntry {
    /// The gateway's bus id.
    pub id: String,
    /// Its public `IP:port`.
    pub address: String,
    /// Players routed through it.
    pub players: u32,
    /// Its connection limit.
    pub max_players: u32,
    /// The layers whose area sims run on its machine; empty: none in particular.
    pub layers: Vec<u16>,
    /// Free places under the soft cap on the area sims of those layers (of every layer when it
    /// names none).
    pub room: u32,
}

impl GatewayEntry {
    /// Whether it serves `layer` on its own machine.
    pub fn serves(&self, layer: u16) -> bool {
        self.layers.contains(&layer)
    }
}

/// The key of the gateway list of `world_id`.
pub fn gateways_key(world_id: Uuid) -> String {
    format!("{GATEWAYS_PREFIX}{world_id}")
}

/// The gateway for a login whose character was last on `last` (`None`: no kept layer): the
/// least loaded of those that serve that layer and have room there, else the least loaded with
/// room, else the least loaded that is not full. `None` when no gateway is listed or every one
/// is full: then the world's `rep_address`.
pub fn choose_gateway(gateways: &[GatewayEntry], last: Option<u16>) -> Option<&GatewayEntry> {
    let open: Vec<&GatewayEntry> = gateways
        .iter()
        .filter(|gateway| !gateway.address.is_empty() && gateway.players < gateway.max_players)
        .collect();
    let with_room = |keep: &dyn Fn(&GatewayEntry) -> bool| {
        least_loaded(
            open.iter()
                .copied()
                .filter(|gateway| gateway.room > 0 && keep(gateway)),
        )
    };
    last.and_then(|layer| with_room(&|gateway| gateway.serves(layer)))
        .or_else(|| with_room(&|_| true))
        .or_else(|| least_loaded(open.iter().copied()))
}

/// The gateway with the smallest share of its limit taken; the lower id on a tie.
fn least_loaded<'a>(gateways: impl Iterator<Item = &'a GatewayEntry>) -> Option<&'a GatewayEntry> {
    gateways.min_by(|first, second| {
        // players / max compared without division: a * d against c * b.
        let load = |gateway: &GatewayEntry, other: &GatewayEntry| {
            u64::from(gateway.players) * u64::from(other.max_players.max(1))
        };
        load(first, second)
            .cmp(&load(second, first))
            .then_with(|| first.id.cmp(&second.id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gateway(id: &str, players: u32, layers: &[u16], room: u32) -> GatewayEntry {
        GatewayEntry {
            id: id.to_owned(),
            address: format!("203.0.113.{}:33435", id.len()),
            players,
            max_players: 2000,
            layers: layers.to_vec(),
            room,
        }
    }

    #[test]
    fn the_key_names_the_world() {
        assert_eq!(
            gateways_key(Uuid::from_u128(1)),
            "nw:gw:00000000-0000-0000-0000-000000000001"
        );
    }

    #[test]
    fn the_last_layer_picks_its_machine_while_that_layer_has_room() {
        let list = [
            gateway("gw-a", 100, &[1], 50),
            gateway("gw-b", 900, &[2], 10),
        ];
        assert_eq!(
            choose_gateway(&list, Some(2)).map(|g| g.id.as_str()),
            Some("gw-b")
        );
        assert_eq!(
            choose_gateway(&list, Some(1)).map(|g| g.id.as_str()),
            Some("gw-a")
        );
        let full = [
            gateway("gw-a", 100, &[1], 50),
            gateway("gw-b", 900, &[2], 0),
        ];
        assert_eq!(
            choose_gateway(&full, Some(2)).map(|g| g.id.as_str()),
            Some("gw-a"),
            "layer 2 has no room: the least loaded with room"
        );
        assert_eq!(
            choose_gateway(&list, Some(3)).map(|g| g.id.as_str()),
            Some("gw-a"),
            "no machine runs layer 3"
        );
    }

    #[test]
    fn a_new_login_goes_to_the_least_loaded_gateway_with_room() {
        let list = [
            gateway("gw-a", 300, &[1], 40),
            gateway("gw-b", 200, &[2], 0),
            gateway("gw-c", 250, &[3], 40),
        ];
        assert_eq!(
            choose_gateway(&list, None).map(|g| g.id.as_str()),
            Some("gw-c")
        );
        let mut other_limit = list.clone();
        other_limit[0].max_players = 4000;
        assert_eq!(
            choose_gateway(&other_limit, None).map(|g| g.id.as_str()),
            Some("gw-a"),
            "300 of 4000 is less than 250 of 2000"
        );
        let tie = [gateway("gw-b", 10, &[2], 5), gateway("gw-a", 10, &[1], 5)];
        assert_eq!(
            choose_gateway(&tie, None).map(|g| g.id.as_str()),
            Some("gw-a")
        );
    }

    #[test]
    fn with_no_room_anywhere_the_least_loaded_open_gateway_and_never_a_full_one() {
        let list = [gateway("gw-a", 300, &[1], 0), gateway("gw-b", 200, &[2], 0)];
        assert_eq!(
            choose_gateway(&list, Some(1)).map(|g| g.id.as_str()),
            Some("gw-b")
        );
        let mut full = list.clone();
        full[1].players = 2000;
        assert_eq!(
            choose_gateway(&full, None).map(|g| g.id.as_str()),
            Some("gw-a")
        );
        full[0].players = 2000;
        assert_eq!(choose_gateway(&full, None), None);
        let mut silent = list.clone();
        silent[0].address.clear();
        silent[1].address.clear();
        assert_eq!(choose_gateway(&silent, None), None, "no public address");
        assert_eq!(choose_gateway(&[], Some(1)), None);
    }

    #[test]
    fn the_list_is_json_as_the_director_writes_it() {
        let list = vec![gateway("gw-a", 3, &[1, 2], 7)];
        let text = serde_json::to_string(&list).expect("encode");
        assert_eq!(
            serde_json::from_str::<Vec<GatewayEntry>>(&text).expect("decode"),
            list
        );
    }
}
