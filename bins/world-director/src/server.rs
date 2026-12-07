// SPDX-License-Identifier: AGPL-3.0-or-later
//! The loop of `world-director` (M5 spec sections 3.1, 3.6, 3.7, 6 and 9).
//!
//! One task owns the sim list and the assignment. Each join runs in its own task with a copy of
//! the assignment, so a slow database or sim never stops the heartbeats. A new director waits one
//! silence window to hear every sim before it publishes a table or routes a join.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nw_bus::{
    Bus, BusError, BusId, CellTable, GatewayStatus, Incoming, InstanceRequest, Join, JoinReply,
    LayerDrain, LayerMove, LayerMoveReply, LayerStatus, Publisher, QueueCall, SimHeartbeat,
    heartbeat_silence, subject,
};
use nw_db::PgPool;
use nw_login::layer_memory::{LayerMemory, LayerMemoryStore};
use nw_login::queue::QueueStore;
use nw_sim_core::{CellGrid, Position, TUTORIAL_FOLDER};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::gateways::GatewayRegistry;
use crate::instance_loop::{INSTANCE_QUEUE, InstanceLoop};
use crate::instances::InstanceSettings;
use crate::join::{JoinContext, Placement, route_join, take_pick};
use crate::layers::{LastLayers, LayerSettings, LayerTables, SwitchCooldowns};
use crate::sims::SimRegistry;

/// Tables that may wait for NATS.
const TABLE_QUEUE: usize = 16;
/// Admit reports that may wait for the loop.
const ADMIT_QUEUE: usize = 1024;
/// Metric: live sims.
pub const METRIC_SIMS: &str = "director_sims";
/// Metric: players in the world.
pub const METRIC_PLAYERS: &str = "director_players";
/// Metric: joins by `result`.
pub const METRIC_JOINS: &str = "director_joins_total";
/// Metric: changes of the cell table.
pub const METRIC_TABLE_CHANGES: &str = "director_table_changes_total";
/// Undying (T060, slice 6): metric: players (and admits in flight) of each `layer`.
pub const METRIC_LAYER_PLAYERS: &str = "director_layer_players";
/// Undying (T060, slice 6): metric: open-map sims of each `layer`.
pub const METRIC_LAYER_SIMS: &str = "director_layer_sims";
/// Undying (T060, slice 6): metric: open-world joins placed on each `layer`.
pub const METRIC_LAYER_JOINS: &str = "director_layer_joins_total";
/// Undying (T060, slice 6): metric: layer moves by `result` (`granted`, `drained`, or the
/// refusal: `cooldown`, `full`, `draining`, `no_room`, ...).
pub const METRIC_LAYER_MOVES: &str = "director_layer_moves_total";
/// Undying (T060, slice 6): metric: whether each `layer` drains (1) or not (0).
pub const METRIC_LAYER_DRAINING: &str = "director_layer_draining";
const LAYER_LABEL: &str = "layer";
/// Undying (T060, slice 6): the longest wait for the kept layer memory at the start.
const MEMORY_LOAD_TIMEOUT: Duration = Duration::from_secs(3);
const RESULT_LABEL: &str = "result";
const JOINED: &str = "joined";
/// Join refusal while the director waits for the sims.
const STARTING: &str = "the director is starting";

/// What the loop needs from the configuration.
#[derive(Debug, Clone)]
pub struct DirectorSettings {
    /// The world.
    pub world_id: Uuid,
    /// The open map level.
    pub level: String,
    /// Where characters that were never in the world appear, in turn.
    pub starts: Vec<Position>,
    /// The cells of the level.
    pub grid: CellGrid,
    /// Undying: the stripe borders by count of sims (`stripe_borders_m`); empty for even stripes.
    pub stripe_borders_m: Vec<Vec<f32>>,
    /// Undying: the area maps by count of sims (`area_maps`); they win over the stripes.
    pub area_maps: Vec<crate::sims::AreaMap>,
    /// Longest wait for a sim to take a player.
    pub admit_timeout: Duration,
    /// Time between table publications and free-slot reports.
    pub heartbeat_interval: Duration,
    /// Missed sim heartbeats before its cells move.
    pub heartbeat_misses: u32,
    /// The instances; `None` for a world without them.
    pub instances: Option<InstanceSettings>,
    /// Undying: who goes straight to the open world while the tutorial is on.
    pub tutorial_skip: crate::join::TutorialSkip,
    /// Undying (T060): the `[layers]` settings.
    pub layers: LayerSettings,
}

/// The loop's failure.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// The bus failed.
    #[error(transparent)]
    Bus(#[from] BusError),
}

struct Loop<Q> {
    settings: DirectorSettings,
    context: Arc<JoinContext>,
    store: Q,
    sims: SimRegistry,
    /// Undying (gateway per box): the live gateways.
    gateways: GatewayRegistry,
    /// Undying (T060): the cell table of each layer.
    assignment: Option<Arc<LayerTables>>,
    /// Undying (T060): each character's last layer.
    last_layers: LastLayers,
    /// Undying (T060): the players' last layer switches, for the switch cooldown.
    switch_cooldowns: SwitchCooldowns,
    /// Undying (layer pick): the players' last picked layers, for the pick cooldown.
    pick_cooldowns: SwitchCooldowns,
    /// Undying (T060, slice 6): when each draining layer began to drain.
    drains: BTreeMap<u16, Instant>,
    /// Undying (T060, slice 6): the layers with a metric, so a gone layer's goes to 0.
    metric_layers: BTreeSet<u16>,
    /// Undying (T060, slice 6): the draining layers for the sims.
    layer_status: Publisher<LayerStatus>,
    version: u64,
    tables: Publisher<CellTable>,
    /// Join tasks report each sim that took a player here, with the character and the layer of
    /// an open-world join.
    admits: mpsc::Sender<(BusId, Option<(Uuid, u16)>)>,
    started: Instant,
    /// The expeditions, raids and trials.
    instances: InstanceLoop,
}

/// Serves joins, sim heartbeats, the cell table and the free player slots until `shutdown`
/// finishes.
///
/// # Errors
///
/// Returns [`ServeError`] when a subscription cannot start.
pub async fn serve<Q: QueueStore + LayerMemoryStore>(
    settings: DirectorSettings,
    bus: Bus,
    db: PgPool,
    ranks: Option<PgPool>,
    store: Q,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ServeError> {
    let world_id = settings.world_id;
    let mut joins = bus
        .subscribe::<Join>(subject::director_join(world_id))
        .await?;
    let mut beats = bus
        .subscribe::<SimHeartbeat>(subject::all_sim_heartbeats(world_id))
        .await?;
    let mut instance_requests = bus
        .subscribe::<InstanceRequest>(subject::director_instance(world_id))
        .await?;
    let mut queue_calls = bus
        .subscribe::<QueueCall>(subject::director_queue(world_id))
        .await?;
    let mut layer_moves = bus
        .subscribe::<LayerMove>(subject::director_layer(world_id))
        .await?;
    let mut layer_drains = bus
        .subscribe::<LayerDrain>(subject::director_layer_drain(world_id))
        .await?;
    let mut layer_lists = bus
        .subscribe::<nw_bus::LayerListQuery>(subject::director_layer_list(world_id))
        .await?;
    let mut gateway_statuses = bus
        .subscribe::<GatewayStatus>(subject::all_gateway_statuses(world_id))
        .await?;
    bus.flush().await?;
    // Undying (T060, slice 6): the last layers and switches a former director kept.
    let memory = match tokio::time::timeout(MEMORY_LOAD_TIMEOUT, store.layer_memory(world_id)).await
    {
        Ok(Ok(memory)) => memory,
        Ok(Err(error)) => {
            tracing::warn!(%error, "no kept layer memory: last layers and cooldowns start empty");
            LayerMemory::default()
        }
        Err(_) => {
            tracing::warn!("the kept layer memory did not come in time; it starts empty");
            LayerMemory::default()
        }
    };
    let (admits, mut admitted) = mpsc::channel(ADMIT_QUEUE);
    let (instance_events, mut instance_results) = mpsc::channel(INSTANCE_QUEUE);
    let war_db = db.clone();
    let mut state = Loop {
        context: Arc::new(JoinContext {
            world_id,
            level: settings.level.clone(),
            starts: settings.starts.clone(),
            admit_timeout: settings.admit_timeout,
            db,
            ranks,
            bus: bus.clone(),
            tutorial_skip: settings.tutorial_skip.clone(),
        }),
        sims: SimRegistry::new(settings.heartbeat_interval, settings.heartbeat_misses),
        gateways: GatewayRegistry::new(settings.heartbeat_interval, settings.heartbeat_misses),
        instances: InstanceLoop::new(
            settings.instances.clone(),
            world_id,
            bus.clone(),
            instance_events,
        )
        .with_wars(war_db),
        layer_status: Publisher::start(bus.clone(), TABLE_QUEUE),
        tables: Publisher::start(bus, TABLE_QUEUE),
        drains: BTreeMap::new(),
        metric_layers: BTreeSet::new(),
        last_layers: LastLayers::new(settings.layers.last_layer_ttl),
        switch_cooldowns: SwitchCooldowns::new(settings.layers.switch_cooldown),
        pick_cooldowns: SwitchCooldowns::new(settings.layers.pick_cooldown),
        settings,
        store,
        assignment: None,
        version: 0,
        admits,
        started: Instant::now(),
    };
    state.restore(&memory);
    let mut timer = tokio::time::interval(state.settings.heartbeat_interval);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            () = &mut shutdown => return Ok(()),
            Some(join) = joins.next() => match join {
                Ok(join) => state.join(join),
                Err(error) => tracing::warn!(%error, "bad join message"),
            },
            Some(beat) = beats.next() => match beat {
                Ok(beat) => state.beat(&beat.message),
                Err(error) => tracing::warn!(%error, "bad sim heartbeat"),
            },
            Some((sim, placed)) = admitted.recv() => state.admitted(&sim, placed),
            Some(status) = gateway_statuses.next() => match status {
                Ok(status) => state.gateways.status(status.message, Instant::now()),
                Err(error) => tracing::warn!(%error, "bad gateway status"),
            },
            Some(request) = layer_moves.next() => match request {
                Ok(request) => state.layer_move(request),
                Err(error) => tracing::warn!(%error, "bad layer move"),
            },
            Some(request) = layer_drains.next() => match request {
                Ok(request) => state.layer_drain(request),
                Err(error) => tracing::warn!(%error, "bad layer drain"),
            },
            Some(request) = layer_lists.next() => match request {
                Ok(request) => state.layer_list(request),
                Err(error) => tracing::warn!(%error, "bad layer list query"),
            },
            Some(request) = instance_requests.next() => match request {
                Ok(request) => state.instances.request(request, &state.sims),
                Err(error) => tracing::warn!(%error, "bad instance request"),
            },
            Some(event) = instance_results.recv() => state.instances.event(event, &state.sims),
            Some(call) = queue_calls.next() => match call {
                Ok(call) => state.instances.queue_call(call.message, &state.sims),
                Err(error) => tracing::warn!(%error, "bad queue call"),
            },
            _ = timer.tick() => state.timer(),
        }
    }
}

impl<Q: QueueStore + LayerMemoryStore> Loop<Q> {
    fn silence(&self) -> Duration {
        heartbeat_silence(
            self.settings.heartbeat_interval,
            self.settings.heartbeat_misses,
        )
    }

    /// Routes a join in its own task; before the first table it is refused.
    fn join(&self, join: Incoming<Join>) {
        let context = Arc::clone(&self.context);
        let assignment = self.assignment.clone();
        let tutorial = self.sims.least_loaded(TUTORIAL_FOLDER);
        let admits = self.admits.clone();
        let instances = self.instances.table();
        // Undying (T060): the loads and the last layer as the join came in.
        let now = Instant::now();
        let mut placement = Placement {
            loads: self.sims.area_loads(&self.context.level),
            settings: self.settings.layers.clone(),
            last: self.last_layers.get(join.message.character, now),
            local: self.gateways.layers_of(&join.message.connection.gateway),
            pick: None,
        };
        // Undying (world list layers): a fresh login takes the layer row it came through.
        let pick_store = join.message.resume.is_none().then(|| self.store.clone());
        let switched_lately = self
            .switch_cooldowns
            .left(join.message.character, now)
            .is_some();
        // Undying (T084): a fresh login first takes the character over from any sim.
        let others = join.message.resume.is_none().then(|| self.sims.ids());
        tokio::spawn(async move {
            if let Some(store) = pick_store {
                placement.pick = take_pick(
                    &store,
                    context.world_id,
                    join.message.character,
                    switched_lately,
                )
                .await;
            }
            let reply = match assignment {
                Some(assignment) => {
                    if let Some(others) = others {
                        crate::takeover::take_over_elsewhere(
                            &context.bus,
                            context.world_id,
                            others,
                            join.message.character,
                            &join.message.connection,
                        )
                        .await;
                    }
                    let routed = route_join(
                        &context,
                        &assignment,
                        &placement,
                        &instances,
                        tutorial.as_ref(),
                        &join.message,
                    )
                    .await;
                    match routed {
                        Ok((sim, entity, game_master, layer)) => {
                            metrics::counter!(METRIC_JOINS, RESULT_LABEL => JOINED).increment(1);
                            tracing::info!(character = %join.message.character, sim = %sim.id, ?layer, "joined");
                            // The loop may have stopped; then the count no longer matters.
                            let placed = layer.map(|layer| (join.message.character, layer));
                            let _ = admits.send((sim.id.clone(), placed)).await;
                            JoinReply::Joined {
                                sim: sim.id,
                                generation: sim.generation,
                                entity,
                                game_master,
                            }
                        }
                        Err(refusal) => {
                            metrics::counter!(METRIC_JOINS, RESULT_LABEL => refusal.label())
                                .increment(1);
                            tracing::warn!(character = %join.message.character, %refusal, "join refused");
                            JoinReply::Refused {
                                reason: refusal.to_string(),
                            }
                        }
                    }
                }
                None => JoinReply::Refused {
                    reason: STARTING.to_owned(),
                },
            };
            if let Err(error) = context.bus.reply(&join, &reply).await {
                tracing::warn!(%error, "join reply failed");
            }
        });
    }

    fn beat(&mut self, beat: &SimHeartbeat) {
        if self.sims.beat(beat, Instant::now()) {
            tracing::info!(sim = %beat.id, generation = beat.started_at_ms, "sim joined the world");
            self.reassign();
        }
    }

    /// Drops silent sims, publishes the table and reports the free slots, once the start window
    /// is over.
    fn timer(&mut self) {
        let silent = self.sims.drop_silent(Instant::now());
        for sim in &silent {
            tracing::warn!(%sim, "sim silent; its cells move");
        }
        if !silent.is_empty() {
            self.reassign();
        }
        self.instances.timer(&self.sims);
        if self.assignment.is_none() && self.started.elapsed() >= self.silence() {
            self.reassign_now();
        }
        if self.sims.all_silent(Instant::now()) {
            // Most likely this director lost NATS: the sims keep their last table.
            tracing::warn!("no sim heartbeat in the silence window; the table stays");
            return;
        }
        self.last_layers.prune(Instant::now());
        self.switch_cooldowns.prune(Instant::now());
        self.pick_cooldowns.prune(Instant::now());
        let Some(assignment) = &self.assignment else {
            return;
        };
        for table in assignment.tables() {
            self.publish(table);
        }
        self.layer_timer(Instant::now());
        metrics::gauge!(METRIC_SIMS).set(self.sims.count() as f64);
        metrics::gauge!(METRIC_PLAYERS).set(f64::from(self.sims.players()));
        let store = self.store.clone();
        let (world_id, free, ttl) = (
            self.settings.world_id,
            self.sims.free_slots(),
            self.silence(),
        );
        // Undying (gateway per box): the gateways edge-http may hand out; none while no gateway
        // has a public address, so the world's rep_address stays.
        for gateway in self.gateways.drop_silent(Instant::now()) {
            tracing::warn!(%gateway, "gateway silent; logins no longer go there");
        }
        let loads = self.sims.area_loads(&self.context.level);
        let gateways = self.gateways.entries(&loads, self.settings.layers.soft_cap);
        // Undying (world list layers): each layer's players for the world list.
        let counts = self
            .assignment
            .as_ref()
            .map(|tables| crate::layers::layer_counts(tables, &loads, &self.settings.layers))
            .unwrap_or_default();
        tokio::spawn(async move {
            let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
            if let Err(error) = store.set_free_slots(world_id, free, ttl_ms).await {
                tracing::warn!(%error, "free slots not reported");
            }
            if let Err(error) = store.set_layer_counts(world_id, &counts, ttl_ms).await {
                tracing::warn!(%error, "layer counts not reported");
            }
            if !gateways.is_empty()
                && let Err(error) = store.set_gateways(world_id, &gateways, ttl_ms).await
            {
                tracing::warn!(%error, "gateways not reported");
            }
        });
    }

    /// A new assignment when the director is past its start window.
    fn reassign(&mut self) {
        if self.assignment.is_some() {
            self.reassign_now();
        }
    }

    fn reassign_now(&mut self) {
        self.version += 1;
        // Undying (T060): one table per layer.
        let assignment = LayerTables::new(
            self.version,
            self.settings.grid,
            &self.sims,
            &self.context.level,
            &self.settings.stripe_borders_m,
            &self.settings.area_maps,
        );
        for layer in assignment.assignments() {
            // Undying: an area map has no x range per sim; its cell count and box instead.
            if layer.is_area_map() {
                for (sim, cells, [min_x, min_y, max_x, max_y]) in layer.areas() {
                    tracing::info!(sim = %sim.id, layer = layer.layer(), cells, min_x, min_y, max_x, max_y, version = self.version, "cells assigned by area map");
                }
                continue;
            }
            for (sim, from_x, to_x) in layer.x_ranges() {
                tracing::info!(sim = %sim.id, layer = layer.layer(), from_x, to_x, version = self.version, "cells assigned");
            }
        }
        metrics::counter!(METRIC_TABLE_CHANGES).increment(1);
        for table in assignment.tables() {
            self.publish(table);
        }
        self.assignment = Some(Arc::new(assignment));
    }

    /// A join task's sim took a player; an open-world join notes the character's layer.
    fn admitted(&mut self, sim: &BusId, placed: Option<(Uuid, u16)>) {
        self.sims.admitted(sim);
        if let Some((character, layer)) = placed {
            self.last_layers.note(character, layer, Instant::now());
            self.keep(character, layer, false);
            metrics::counter!(METRIC_LAYER_JOINS, LAYER_LABEL => layer.to_string()).increment(1);
        }
    }

    /// Undying (T060, slice 6): the kept memory of a former director, with its time left.
    fn restore(&mut self, memory: &LayerMemory) {
        let now = Instant::now();
        for (character, layer, left_ms) in &memory.last {
            let left = Duration::from_millis(*left_ms);
            self.last_layers.restore(*character, *layer, left, now);
        }
        for (character, left_ms) in &memory.switched {
            let left = Duration::from_millis(*left_ms);
            self.switch_cooldowns.restore(*character, left, now);
        }
        tracing::info!(
            last_layers = memory.last.len(),
            switches = memory.switched.len(),
            "layer memory restored"
        );
    }

    /// Undying (T060, slice 6): keeps `character`'s last layer (and its switch) in Valkey, so a
    /// new director has them.
    fn keep(&self, character: Uuid, layer: u16, switched: bool) {
        let store = self.store.clone();
        let world_id = self.settings.world_id;
        let millis = |time: Duration| u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
        let ttl_ms = millis(self.last_layers.ttl());
        let cooldown_ms = millis(self.switch_cooldowns.cooldown());
        tokio::spawn(async move {
            if let Err(error) = store
                .note_last_layer(world_id, character, layer, ttl_ms)
                .await
            {
                tracing::warn!(%error, "last layer not kept");
            }
            if switched
                && let Err(error) = store
                    .note_layer_switch(world_id, character, cooldown_ms)
                    .await
            {
                tracing::warn!(%error, "layer switch not kept");
            }
        });
    }

    /// Undying (T060, slice 6): each second: the draining layers to the sims (past the grace:
    /// their sims move their players out), a gone layer stops draining, the layer metrics.
    fn layer_timer(&mut self, now: Instant) {
        let live: BTreeSet<u16> = self
            .assignment
            .as_ref()
            .map(|tables| tables.layers().collect())
            .unwrap_or_default();
        self.drains.retain(|layer, _| live.contains(layer));
        self.settings
            .layers
            .draining
            .retain(|layer| live.contains(layer));
        let grace = self.settings.layers.drain_grace;
        let status = LayerStatus {
            draining: self.drains.keys().copied().collect(),
            moving_out: self
                .drains
                .iter()
                .filter(|(_, since)| now.saturating_duration_since(**since) >= grace)
                .map(|(layer, _)| *layer)
                .collect(),
        };
        if !self
            .layer_status
            .send(subject::director_layers(self.settings.world_id), status)
        {
            tracing::warn!("layer status dropped; NATS is behind");
        }
        let mut players: BTreeMap<u16, (u32, u32)> =
            live.iter().map(|layer| (*layer, (0, 0))).collect();
        for load in self.sims.area_loads(&self.context.level) {
            let entry = players.entry(load.layer).or_default();
            entry.0 = entry.0.saturating_add(load.taken);
            entry.1 = entry.1.saturating_add(1);
        }
        for layer in self.metric_layers.difference(&live) {
            let label = layer.to_string();
            metrics::gauge!(METRIC_LAYER_PLAYERS, LAYER_LABEL => label.clone()).set(0.0);
            metrics::gauge!(METRIC_LAYER_SIMS, LAYER_LABEL => label.clone()).set(0.0);
            metrics::gauge!(METRIC_LAYER_DRAINING, LAYER_LABEL => label).set(0.0);
        }
        for (layer, (taken, sims)) in &players {
            let label = layer.to_string();
            let draining = if self.drains.contains_key(layer) {
                1.0
            } else {
                0.0
            };
            metrics::gauge!(METRIC_LAYER_PLAYERS, LAYER_LABEL => label.clone())
                .set(f64::from(*taken));
            metrics::gauge!(METRIC_LAYER_SIMS, LAYER_LABEL => label.clone()).set(f64::from(*sims));
            metrics::gauge!(METRIC_LAYER_DRAINING, LAYER_LABEL => label).set(draining);
        }
        self.metric_layers = players.into_keys().collect();
    }

    /// Undying (T060, slice 6): a game master drains or opens a layer; the answer is its line.
    fn layer_drain(&mut self, request: Incoming<LayerDrain>) {
        let LayerDrain { layer, draining } = request.message;
        let live: BTreeSet<u16> = self
            .assignment
            .as_ref()
            .map(|tables| tables.layers().collect())
            .unwrap_or_default();
        let open = live
            .iter()
            .filter(|live| !self.drains.contains_key(live))
            .count();
        let line = if !live.contains(&layer) {
            format!("There is no layer {layer}.")
        } else if !draining {
            self.drains.remove(&layer);
            self.settings.layers.draining.remove(&layer);
            format!("Layer {layer} is open again.")
        } else if self.drains.contains_key(&layer) {
            format!("Layer {layer} drains already.")
        } else if open <= 1 {
            format!("Layer {layer} is the last open layer; it does not drain.")
        } else {
            self.drains.insert(layer, Instant::now());
            self.settings.layers.draining.insert(layer);
            let minutes = self.settings.layers.drain_grace.as_secs().div_ceil(60);
            format!(
                "Layer {layer} drains: no new players; its players move to other layers in {minutes} min."
            )
        };
        tracing::info!(layer, draining, %line, "layer drain");
        let bus = self.context.bus.clone();
        tokio::spawn(async move {
            if let Err(error) = bus.reply(&request, &line).await {
                tracing::warn!(%error, "layer drain reply failed");
            }
        });
    }

    /// Undying (layer pick): the layers with their players and the owners of the asked spot.
    fn layer_list(&mut self, request: Incoming<nw_bus::LayerListQuery>) {
        let list = match self.assignment.clone() {
            Some(tables) => crate::layers::layer_list(
                &tables,
                &self.sims.area_loads(&self.context.level),
                &self.settings.layers,
                Position::from(request.message.position),
            ),
            None => nw_bus::LayerList::default(),
        };
        let bus = self.context.bus.clone();
        tokio::spawn(async move {
            if let Err(error) = bus.reply(&request, &list).await {
                tracing::warn!(%error, "layer list reply failed");
            }
        });
    }

    /// Undying (T060): a layer move ([`crate::layers::grant_layer_move`], with the switch
    /// cooldown); a granted move counts as an admit of the taker and notes the new layer.
    fn layer_move(&mut self, request: Incoming<LayerMove>) {
        let now = Instant::now();
        let message = &request.message;
        let reply = match self.assignment.clone() {
            Some(tables) => {
                let loads = self.sims.area_loads(&self.context.level);
                let draining = &self.settings.layers.draining;
                // Undying (T060, slice 6): a draining layer's player goes where the director
                // finds room, with no cooldown.
                // t-09: a drain ask from an open layer is a full border sim's overflow ask.
                let overflow = crate::layers::is_overflow(draining, message);
                // Layer pick: a hand-picked layer has its own cooldown.
                let cooldowns = if message.pick {
                    &mut self.pick_cooldowns
                } else {
                    &mut self.switch_cooldowns
                };
                let result =
                    crate::layers::answer_move(&tables, &loads, draining, message, cooldowns, now);
                let label = match &result {
                    Ok(_) if overflow => "overflow",
                    Err(_) if overflow => "overflow_refused",
                    Ok(_) if message.drain => "drained",
                    Ok(_) if message.pick => "picked",
                    Ok(_) => "granted",
                    Err(refusal) => refusal.label(),
                };
                metrics::counter!(METRIC_LAYER_MOVES, RESULT_LABEL => label).increment(1);
                match result {
                    Ok((layer, sim)) => {
                        self.sims.admitted(&sim.id);
                        self.last_layers.note(message.character, layer, now);
                        let switched = !message.game_master && !message.drain && !message.pick;
                        self.keep(message.character, layer, switched);
                        LayerMoveReply::Go { sim }
                    }
                    Err(refusal) => LayerMoveReply::Refused {
                        reason: refusal.line(),
                    },
                }
            }
            None => LayerMoveReply::Refused {
                reason: STARTING.to_owned(),
            },
        };
        tracing::info!(character = %request.message.character, from = request.message.from, to = request.message.to, drain = request.message.drain, ?reply, "layer move");
        let bus = self.context.bus.clone();
        tokio::spawn(async move {
            if let Err(error) = bus.reply(&request, &reply).await {
                tracing::warn!(%error, "layer move reply failed");
            }
        });
    }

    fn publish(&self, table: CellTable) {
        let subject = subject::director_table(self.settings.world_id);
        if !self.tables.send(subject, table) {
            tracing::warn!("table dropped; NATS is behind");
        }
    }
}

#[cfg(all(test, feature = "infra"))]
mod tests {
    use std::sync::{Arc, Mutex};

    use nw_bus::test_support::test_bus;
    use nw_bus::{
        Admit, AdmitReply, BusId, CellTable, ConnectionRef, Join, JoinReply, ResumeOf,
        SimHeartbeat, Subscription, subject,
    };
    use nw_db::test_db::with_test_schema;
    use nw_db::{
        NewCharacter, PgPool, SavedPosition, WORLD_MIGRATOR, insert_character,
        save_character_position,
    };
    use nw_login::queue::{QueueAction, QueueSettings, QueueStatus, QueueStore, QueueTime};
    use nw_login::test_support::test_valkey_url;
    use nw_login::valkey::Valkey;
    use nw_sim_core::{CellGrid, Position};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;
    use uuid::Uuid;

    use super::*;

    const LEVEL: &str = "newworld_vitaeeterna";
    const LEVEL_M: f32 = 14_336.0;
    const CELL_M: f32 = 2048.0;
    const HEARTBEAT: Duration = Duration::from_millis(100);
    const MISSES: u32 = 2;
    const ADMIT_TIMEOUT: Duration = Duration::from_millis(500);
    const WAIT: Duration = Duration::from_secs(5);
    const MAX_PLAYERS: u32 = 50;
    const RESUMED_ENTITY: u64 = 42;
    const RESUMED_HANDOFFS: u64 = 1 << 32;
    const RESUMED_BUNDLES: u64 = 900;
    const CONNECTION: u64 = 7;
    /// West of the border between two sims (column 3 starts at 6144 m).
    const WEST: Position = Position {
        x: 1000.0,
        y: 7000.0,
        z: 100.0,
    };
    const EAST_X: f64 = 12_000.0;
    const ENTRY_LIMIT: u32 = 10;
    const STALE_AFTER_MS: u64 = 60_000;
    const NO_YAW: f32 = 0.0;

    fn id(prefix: &str) -> BusId {
        BusId::try_from(format!("{prefix}-{}", Uuid::new_v4().simple())).expect("id")
    }

    fn settings(world_id: Uuid) -> DirectorSettings {
        DirectorSettings {
            world_id,
            level: LEVEL.to_owned(),
            starts: vec![WEST],
            grid: CellGrid::new(LEVEL_M, LEVEL_M, CELL_M).expect("grid"),
            stripe_borders_m: Vec::new(),
            area_maps: Vec::new(),
            admit_timeout: ADMIT_TIMEOUT,
            heartbeat_interval: HEARTBEAT,
            heartbeat_misses: MISSES,
            instances: None,
            tutorial_skip: crate::join::TutorialSkip::default(),
            layers: LayerSettings::default(),
        }
    }

    async fn valkey() -> Valkey {
        Valkey::connect(&test_valkey_url())
            .await
            .expect("connect to Valkey")
    }

    /// A sim that beats and answers every admit; it records the admits.
    struct FakeSim {
        id: BusId,
        admits: Arc<Mutex<Vec<Admit>>>,
        beats: JoinHandle<()>,
    }

    impl FakeSim {
        async fn start(bus: &Bus, world_id: Uuid, name: &str, started_at_ms: u64) -> Self {
            let id = id(name);
            let admits = Arc::new(Mutex::new(Vec::new()));
            let mut requests = bus
                .subscribe::<Admit>(subject::sim_admit(world_id, &id))
                .await
                .expect("admits");
            bus.flush().await.expect("flush");
            let answerer = bus.clone();
            let seen = Arc::clone(&admits);
            tokio::spawn(async move {
                while let Some(Ok(admit)) = requests.next().await {
                    seen.lock().expect("lock").push(admit.message.clone());
                    answerer
                        .reply(&admit, &AdmitReply::Admitted)
                        .await
                        .expect("reply");
                }
            });
            let beater = bus.clone();
            let beat = SimHeartbeat {
                id: id.clone(),
                started_at_ms,
                players: 0,
                max_players: MAX_PLAYERS,
                level: LEVEL.to_owned(),
                instance: None,
                layer: 1,
            };
            let beats = tokio::spawn(async move {
                loop {
                    let subject = subject::sim_heartbeat(world_id, &beat.id);
                    beater.publish(subject, &beat).await.expect("beat");
                    tokio::time::sleep(HEARTBEAT).await;
                }
            });
            Self { id, admits, beats }
        }

        fn admits(&self) -> Vec<Admit> {
            self.admits.lock().expect("lock").clone()
        }
    }

    struct Running {
        bus: Bus,
        world_id: Uuid,
        tables: Subscription<CellTable>,
        stop: oneshot::Sender<()>,
        server: JoinHandle<Result<(), ServeError>>,
    }

    async fn run(db: &PgPool) -> Running {
        let bus = test_bus().await;
        let world_id = Uuid::new_v4();
        let tables = bus
            .subscribe::<CellTable>(subject::director_table(world_id))
            .await
            .expect("tables");
        bus.flush().await.expect("flush");
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            settings(world_id),
            bus.clone(),
            db.clone(),
            None,
            valkey().await,
            async {
                let _ = stopped.await;
            },
        ));
        Running {
            bus,
            world_id,
            tables,
            stop,
            server,
        }
    }

    impl Running {
        /// The next table with exactly these sims.
        async fn table_with(&mut self, sims: &[&BusId]) -> CellTable {
            let wanted = async {
                loop {
                    let table = self
                        .tables
                        .next()
                        .await
                        .expect("open")
                        .expect("decode")
                        .message;
                    let ids: Vec<&BusId> = table.sims.iter().map(|slot| &slot.id).collect();
                    let mut expected = sims.to_vec();
                    expected.sort();
                    if ids == expected {
                        return table;
                    }
                }
            };
            tokio::time::timeout(WAIT, wanted)
                .await
                .expect("table in time")
        }

        async fn join(&self, join: &Join) -> JoinReply {
            self.bus
                .request(subject::director_join(self.world_id), join, WAIT)
                .await
                .expect("join reply")
        }

        async fn stop(self) {
            let _ = self.stop.send(());
            self.server.await.expect("join").expect("serve");
        }
    }

    /// A character of a new account: (account, character).
    async fn character(db: &PgPool, name: &str) -> (Uuid, Uuid) {
        let account = Uuid::new_v4();
        let character = insert_character(
            db,
            &NewCharacter {
                id: Uuid::new_v4(),
                account_id: account,
                name: name.to_owned(),
                appearance: serde_json::json!({}),
            },
        )
        .await
        .expect("character");
        (account, character.id)
    }

    fn join(account: Uuid, character: Uuid, resume: Option<ResumeOf>) -> Join {
        Join {
            connection: ConnectionRef {
                gateway: BusId::try_from("gw-1".to_owned()).expect("id"),
                connection: CONNECTION,
            },
            account,
            character,
            resume,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn joins_wait_for_the_start_window_then_go_to_the_owner_of_the_cell() {
        with_test_schema(async |db| {
            WORLD_MIGRATOR.run(db).await.expect("migrate");
            let mut director = run(db).await;
            let (account, new) = character(db, "Westa").await;
            assert!(matches!(
                director.join(&join(account, new, None)).await,
                JoinReply::Refused { .. }
            ));
            let west = FakeSim::start(&director.bus, director.world_id, "sim-a", 1).await;
            let east = FakeSim::start(&director.bus, director.world_id, "sim-b", 1).await;
            director.table_with(&[&west.id, &east.id]).await;

            let reply = director.join(&join(account, new, None)).await;
            let JoinReply::Joined { sim, entity, .. } = reply else {
                panic!("expected joined, got {reply:?}");
            };
            assert_eq!(sim, west.id);
            let admit = west.admits()[0].clone();
            assert!(admit.login);
            assert_eq!(admit.entity, entity);
            assert_eq!((admit.position.x, admit.position.z), (WEST.x, WEST.z));

            let (account, saved) = character(db, "Easta").await;
            let position = SavedPosition {
                level: LEVEL.to_owned(),
                x: EAST_X,
                y: f64::from(WEST.y),
                z: f64::from(WEST.z),
                yaw: NO_YAW,
                saved_at_ms: 1,
            };
            save_character_position(db, saved, &position)
                .await
                .expect("save");
            let reply = director.join(&join(account, saved, None)).await;
            let JoinReply::Joined {
                sim, entity: next, ..
            } = reply
            else {
                panic!("expected joined, got {reply:?}");
            };
            assert_eq!(sim, east.id);
            assert!(next > entity, "entity numbers rise");
            director.stop().await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_resume_sends_no_login_and_keeps_the_number() {
        with_test_schema(async |db| {
            WORLD_MIGRATOR.run(db).await.expect("migrate");
            let mut director = run(db).await;
            let sim = FakeSim::start(&director.bus, director.world_id, "sim-a", 1).await;
            director.table_with(&[&sim.id]).await;
            let (account, character) = character(db, "Resuma").await;
            let resume = ResumeOf {
                entity: RESUMED_ENTITY,
                handoffs: RESUMED_HANDOFFS,
                bundles_sent: RESUMED_BUNDLES,
            };
            let reply = director.join(&join(account, character, Some(resume))).await;
            assert!(matches!(
                reply,
                JoinReply::Joined {
                    entity: RESUMED_ENTITY,
                    ..
                }
            ));
            let admit = sim.admits()[0].clone();
            assert!(!admit.login);
            assert_eq!(admit.entity, RESUMED_ENTITY);
            assert_eq!(admit.handoffs, RESUMED_HANDOFFS);
            assert_eq!(admit.bundles_sent, RESUMED_BUNDLES);
            director.stop().await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_join_for_another_account_or_character_is_refused() {
        with_test_schema(async |db| {
            WORLD_MIGRATOR.run(db).await.expect("migrate");
            let mut director = run(db).await;
            let (_, character) = character(db, "Othera").await;
            let sim = FakeSim::start(&director.bus, director.world_id, "sim-a", 1).await;
            director.table_with(&[&sim.id]).await;
            assert!(matches!(
                director.join(&join(Uuid::new_v4(), character, None)).await,
                JoinReply::Refused { .. }
            ));
            assert!(matches!(
                director
                    .join(&join(Uuid::new_v4(), Uuid::new_v4(), None))
                    .await,
                JoinReply::Refused { .. }
            ));
            assert!(sim.admits().is_empty());
            director.stop().await;
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_table_follows_the_sims_and_free_slots_reach_valkey() {
        with_test_schema(async |db| {
            WORLD_MIGRATOR.run(db).await.expect("migrate");
            let mut director = run(db).await;
            let first = FakeSim::start(&director.bus, director.world_id, "sim-a", 1).await;
            let second = FakeSim::start(&director.bus, director.world_id, "sim-b", 1).await;
            let table = director.table_with(&[&first.id, &second.id]).await;
            assert_eq!(table.owners.len(), 49);

            let queue = QueueSettings {
                world_id: director.world_id,
                capacity: ENTRY_LIMIT,
                stale_after_ms: STALE_AFTER_MS,
            };
            let admitted = async {
                loop {
                    let status = valkey()
                        .await
                        .update(
                            &queue,
                            Uuid::new_v4(),
                            QueueAction::Join {
                                character_id: Uuid::new_v4(),
                                new_ticket_id: Uuid::new_v4().to_string(),
                            },
                            QueueTime::StoreClock,
                        )
                        .await
                        .expect("queue");
                    if matches!(status, Some(QueueStatus::Admitted(_))) {
                        return;
                    }
                    tokio::time::sleep(HEARTBEAT).await;
                }
            };
            tokio::time::timeout(WAIT, admitted)
                .await
                .expect("free slots in time");

            second.beats.abort();
            director.table_with(&[&first.id]).await;
            director.stop().await;
        })
        .await;
    }
}
