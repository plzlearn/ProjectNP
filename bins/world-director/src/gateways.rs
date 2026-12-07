// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (gateway per box): the live gateways from their status messages, with no I/O. A
//! gateway silent for the heartbeat silence is dropped. The director uses them twice: a join
//! through a gateway prefers the layers of that gateway's machine ([`crate::layers`]), and the
//! list of gateways with a public address goes to Valkey each second for `edge-http`
//! ([`nw_login::gateways`]).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use nw_bus::{BusId, GatewayStatus, heartbeat_silence};
use nw_login::gateways::GatewayEntry;

use crate::layers::AreaLoad;

/// The gateways of the world.
#[derive(Debug)]
pub struct GatewayRegistry {
    silence: Duration,
    gateways: BTreeMap<BusId, (GatewayStatus, Instant)>,
}

impl GatewayRegistry {
    /// Gateways silent for `misses` intervals of `interval` are dropped.
    pub fn new(interval: Duration, misses: u32) -> Self {
        Self {
            silence: heartbeat_silence(interval, misses),
            gateways: BTreeMap::new(),
        }
    }

    /// A status came at `now`.
    pub fn status(&mut self, status: GatewayStatus, now: Instant) {
        self.gateways.insert(status.id.clone(), (status, now));
    }

    /// Forgets the gateways silent at `now`; returns them.
    pub fn drop_silent(&mut self, now: Instant) -> Vec<BusId> {
        let silence = self.silence;
        let silent: Vec<BusId> = self
            .gateways
            .iter()
            .filter(|(_, (_, seen))| now.saturating_duration_since(*seen) > silence)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &silent {
            self.gateways.remove(id);
        }
        silent
    }

    /// The layers of `gateway`'s machine; empty for an unknown gateway or one without layers.
    pub fn layers_of(&self, gateway: &BusId) -> Vec<u16> {
        self.gateways
            .get(gateway)
            .map(|(status, _)| status.layers.clone())
            .unwrap_or_default()
    }

    /// The gateways `edge-http` may hand out: those with a public address, each with the free
    /// places under `soft_cap` (the sim's own `max_players` when lower or `None`) on the area
    /// sims of its layers in `loads` (of every layer when it names none).
    pub fn entries(&self, loads: &[AreaLoad], soft_cap: Option<u32>) -> Vec<GatewayEntry> {
        self.gateways
            .values()
            .filter_map(|(status, _)| {
                let address = status.public_address.clone()?;
                let room = loads
                    .iter()
                    .filter(|load| status.layers.is_empty() || status.layers.contains(&load.layer))
                    .map(|load| {
                        let cap = soft_cap.map_or(load.max, |soft| soft.min(load.max));
                        cap.saturating_sub(load.taken)
                    })
                    .fold(0_u32, u32::saturating_add);
                Some(GatewayEntry {
                    id: status.id.to_string(),
                    address,
                    players: status.players,
                    max_players: status.max_players,
                    layers: status.layers.clone(),
                    room,
                })
            })
            .collect()
    }

    /// The live gateways.
    pub fn len(&self) -> usize {
        self.gateways.len()
    }

    /// Whether no gateway is live.
    pub fn is_empty(&self) -> bool {
        self.gateways.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use nw_bus::SimSlot;

    use super::*;

    const INTERVAL: Duration = Duration::from_secs(1);
    const MISSES: u32 = 3;

    fn id(name: &str) -> BusId {
        BusId::try_from(name.to_owned()).expect("id")
    }

    fn status(name: &str, address: Option<&str>, layers: &[u16]) -> GatewayStatus {
        GatewayStatus {
            id: id(name),
            players: 5,
            max_players: 2000,
            public_address: address.map(str::to_owned),
            layers: layers.to_vec(),
        }
    }

    fn load(sim: &str, layer: u16, taken: u32) -> AreaLoad {
        AreaLoad {
            sim: SimSlot {
                id: id(sim),
                generation: 1,
            },
            layer,
            taken,
            max: 60,
        }
    }

    #[test]
    fn a_silent_gateway_is_dropped_and_names_no_layers() {
        let start = Instant::now();
        let mut gateways = GatewayRegistry::new(INTERVAL, MISSES);
        gateways.status(status("gw-w1", Some("203.0.113.1:33435"), &[1]), start);
        gateways.status(status("gw-w2", Some("203.0.113.2:33435"), &[2]), start);
        assert_eq!(gateways.layers_of(&id("gw-w2")), vec![2]);
        let later = start + INTERVAL * MISSES;
        gateways.status(status("gw-w2", Some("203.0.113.2:33435"), &[2]), later);
        assert!(gateways.drop_silent(later).is_empty());
        assert_eq!(gateways.drop_silent(later + INTERVAL), vec![id("gw-w1")]);
        assert_eq!(gateways.len(), 1);
        assert!(gateways.layers_of(&id("gw-w1")).is_empty());
        assert!(gateways.layers_of(&id("gw-x")).is_empty());
    }

    #[test]
    fn only_gateways_with_an_address_are_listed_with_the_room_of_their_layers() {
        let now = Instant::now();
        let mut gateways = GatewayRegistry::new(INTERVAL, MISSES);
        gateways.status(status("gw-1", None, &[]), now);
        gateways.status(status("gw-w1", Some("203.0.113.1:33435"), &[1]), now);
        gateways.status(status("gw-w2", Some("203.0.113.2:33435"), &[2]), now);
        gateways.status(status("gw-any", Some("203.0.113.9:33435"), &[]), now);
        let loads = [
            load("sim-1", 1, 40),
            load("sim-2", 1, 55),
            load("l2-sim-1", 2, 10),
        ];
        let entries = gateways.entries(&loads, Some(50));
        let room: Vec<(&str, u32)> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.room))
            .collect();
        // Soft cap 50: sim-1 has 10, sim-2 none (over it), l2-sim-1 has 40.
        assert_eq!(room, vec![("gw-any", 50), ("gw-w1", 10), ("gw-w2", 40)]);
        assert_eq!(entries[1].address, "203.0.113.1:33435");
        let hard = gateways.entries(&loads, None);
        assert_eq!(hard[1].room, 20 + 5, "no soft cap: the sims' max_players");
        assert!(
            GatewayRegistry::new(INTERVAL, MISSES)
                .entries(&loads, None)
                .is_empty()
        );
    }
}
