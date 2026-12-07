// SPDX-License-Identifier: AGPL-3.0-or-later
//! Subjects, pattern `nw.<world>.<component>.<id>.<message>` (M4 spec section 6.1).

use uuid::Uuid;

use crate::id::BusId;

/// Gateway to sim: client messages and departures.
pub fn sim_input(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.input")
}

/// Admin tool to one sim, request/reply: a GM command for a target the sim owns.
pub fn sim_admin(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.admin")
}

/// Sim, every second.
pub fn sim_heartbeat(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.heartbeat")
}

/// Sim to gateway: server messages and closes.
pub fn gateway_output(world: Uuid, gateway: &BusId) -> String {
    format!("nw.{world}.gateway.{gateway}.output")
}

/// Gateway, every second.
pub fn gateway_heartbeat(world: Uuid, gateway: &BusId) -> String {
    format!("nw.{world}.gateway.{gateway}.heartbeat")
}

/// Every gateway heartbeat of a world (a NATS wildcard), for `sim`.
pub fn all_gateway_heartbeats(world: Uuid) -> String {
    format!("nw.{world}.gateway.*.heartbeat")
}

/// Undying (gateway per box): gateway to director, every heartbeat: its load and public address
/// ([`crate::message::GatewayStatus`]).
pub fn gateway_status(world: Uuid, gateway: &BusId) -> String {
    format!("nw.{world}.gateway.{gateway}.status")
}

/// Every gateway status of a world (a NATS wildcard), for the director.
pub fn all_gateway_statuses(world: Uuid) -> String {
    format!("nw.{world}.gateway.*.status")
}

/// Gateway to director, request/reply: a player joins or resumes.
pub fn director_join(world: Uuid) -> String {
    format!("nw.{world}.director.join")
}

/// Director, every heartbeat and on change: the cell table.
pub fn director_table(world: Uuid) -> String {
    format!("nw.{world}.director.table")
}

/// Director to sim, request/reply: take a player.
pub fn sim_admit(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.admit")
}

/// Sim to director, request/reply: open or find a group's instance.
pub fn director_instance(world: Uuid) -> String {
    format!("nw.{world}.director.instance")
}

/// Director to an instance sim: open, end or extend its instance (open is request/reply).
pub fn sim_instance(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.instance")
}

/// Director to every sim: a territory war's instance opened ([`crate::instance::WarInstanceNews`]):
/// each open-world sim moves its players of the war's roster in.
pub fn sims_war(world: Uuid) -> String {
    format!("nw.{world}.sims.war")
}

/// A sim or the director to every sim: a run started or ended at a dungeon entrance
/// ([`crate::instance::EntranceRunNews`]).
pub fn sims_entrance_runs(world: Uuid) -> String {
    format!("nw.{world}.sims.entrance_runs")
}

/// Sim to director: the matchmaking queue calls of its players ([`crate::matchmaking`]).
pub fn director_queue(world: Uuid) -> String {
    format!("nw.{world}.director.queue")
}

/// Director to a sim: what happened to its queued players ([`crate::matchmaking`]).
pub fn sim_queue(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.queue")
}

/// Director to the social service, request/reply: the group of a character.
pub fn social_group(world: Uuid) -> String {
    format!("nw.{world}.social.group")
}

/// Sim to sim: handoff offers and cancels.
pub fn sim_handoff(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.handoff")
}

/// Sim to sim, every tick: ghosts.
pub fn sim_ghosts(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.ghosts")
}

/// Sim to sim: hits on the receiver's entities.
pub fn sim_hit(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.hit")
}

/// Undying (T354): sim to sim: the credit of a kill of the sender's mob for the receiver's
/// players ([`crate::message::KillCredit`]).
pub fn sim_kill_credit(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.kill_credit")
}

/// Undying (T354): sim to sim: an open world encounter's event for the receiver's players
/// ([`crate::message::EventCredit`]).
pub fn sim_event_credit(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.event_credit")
}

/// Undying (T354): sim to sim, request and reply: a harvest of a node in the receiver's cells
/// ([`crate::message::GatherClaim`]).
pub fn sim_gather_claim(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.gather_claim")
}

/// Every sim heartbeat of a world (a NATS wildcard), for the director.
pub fn all_sim_heartbeats(world: Uuid) -> String {
    format!("nw.{world}.sim.*.heartbeat")
}

/// Sim to the admin tool: the admin snapshot, at the sim's set interval.
pub fn sim_snapshot(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.snapshot")
}

/// Sim to admin: the run log lines of its scripts.
pub fn sim_script_log(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.script")
}

/// Every sim's script log of a world (a NATS wildcard), for the admin tool.
pub fn all_sim_script_logs(world: Uuid) -> String {
    format!("nw.{world}.sim.*.script")
}

/// Every sim snapshot of a world (a NATS wildcard), for the admin tool.
pub fn all_sim_snapshots(world: Uuid) -> String {
    format!("nw.{world}.sim.*.snapshot")
}

/// Sims to the social service: the social calls and presence of their players.
pub fn social_input(world: Uuid) -> String {
    format!("nw.{world}.social.input")
}

/// Social service to one sim: the social messages for its players.
pub fn sim_social(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.social")
}

/// Social service to one sim, request/reply: move a player's coins (company treasury).
pub fn sim_coins(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.coins")
}

/// Social service to one sim, request/reply: the place and the last refusals of a reported
/// player or its reporter.
pub fn sim_report_proof(world: Uuid, sim: &BusId) -> String {
    format!("nw.{world}.sim.{sim}.report_proof")
}

/// Undying: a game master or the admin tool to every sim: a maintenance countdown starts or is
/// cancelled ([`crate::admin::MaintenanceNotice`]).
pub fn sims_maintenance(world: Uuid) -> String {
    format!("nw.{world}.sims.maintenance")
}

/// Undying (T060): sim to director, request/reply: move a player to another layer
/// ([`crate::layer::LayerMove`]).
pub fn director_layer(world: Uuid) -> String {
    format!("nw.{world}.director.layer")
}

/// Undying (T060, slice 6): sim to director, request/reply: a game master drains or opens a
/// layer ([`crate::layer::LayerDrain`]).
pub fn director_layer_drain(world: Uuid) -> String {
    format!("nw.{world}.director.layer_drain")
}

/// Undying (T060, slice 6): director to every sim, each second: the draining layers
/// ([`crate::layer::LayerStatus`]).
pub fn director_layers(world: Uuid) -> String {
    format!("nw.{world}.director.layers")
}

/// Undying (layer pick): sim to director, request/reply: the layers and how full they are
/// ([`crate::layer::LayerListQuery`]).
pub fn director_layer_list(world: Uuid) -> String {
    format!("nw.{world}.director.layer_list")
}

/// Undying (T060): director to the social service, request/reply: where a character's group
/// members are ([`crate::layer::GroupSimsQuery`]).
pub fn social_group_sims(world: Uuid) -> String {
    format!("nw.{world}.social.group_sims")
}

/// Undying (T355): a sim to every sim, request/reply: a game master's command for a player of
/// another sim ([`crate::admin::GmForward`]); only the sim that holds the player answers.
pub fn sims_gm_command(world: Uuid) -> String {
    format!("nw.{world}.sims.gm_command")
}

/// Undying (T060, slice 5): a sim to every sim, request/reply: a shard invite or a shard look-up
/// for a character of another sim ([`crate::layer::ShardCall`]); only its sim answers.
pub fn sims_shard(world: Uuid) -> String {
    format!("nw.{world}.sims.shard")
}

/// Undying (T060, slice 5): a sim to every sim: a shard invite ended
/// ([`crate::layer::ShardInviteEnd`]).
pub fn sims_shard_end(world: Uuid) -> String {
    format!("nw.{world}.sims.shard_end")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_follow_the_pattern() {
        let world = Uuid::nil();
        let sim = BusId::try_from("sim-1".to_owned()).expect("id");
        let gateway = BusId::try_from("gw-1".to_owned()).expect("id");
        let prefix = "nw.00000000-0000-0000-0000-000000000000";
        assert_eq!(sim_input(world, &sim), format!("{prefix}.sim.sim-1.input"));
        assert_eq!(sim_admin(world, &sim), format!("{prefix}.sim.sim-1.admin"));
        assert_eq!(
            sim_heartbeat(world, &sim),
            format!("{prefix}.sim.sim-1.heartbeat")
        );
        assert_eq!(
            gateway_output(world, &gateway),
            format!("{prefix}.gateway.gw-1.output")
        );
        assert_eq!(
            gateway_heartbeat(world, &gateway),
            format!("{prefix}.gateway.gw-1.heartbeat")
        );
        assert_eq!(
            all_gateway_heartbeats(world),
            format!("{prefix}.gateway.*.heartbeat")
        );
        assert_eq!(
            gateway_status(world, &gateway),
            format!("{prefix}.gateway.gw-1.status")
        );
        assert_eq!(
            all_gateway_statuses(world),
            format!("{prefix}.gateway.*.status")
        );
        assert_eq!(director_join(world), format!("{prefix}.director.join"));
        assert_eq!(director_table(world), format!("{prefix}.director.table"));
        assert_eq!(director_layer(world), format!("{prefix}.director.layer"));
        assert_eq!(
            social_group_sims(world),
            format!("{prefix}.social.group_sims")
        );
        assert_eq!(sim_admit(world, &sim), format!("{prefix}.sim.sim-1.admit"));
        assert_eq!(
            sim_handoff(world, &sim),
            format!("{prefix}.sim.sim-1.handoff")
        );
        assert_eq!(
            sim_ghosts(world, &sim),
            format!("{prefix}.sim.sim-1.ghosts")
        );
        assert_eq!(sim_hit(world, &sim), format!("{prefix}.sim.sim-1.hit"));
        assert_eq!(
            sim_kill_credit(world, &sim),
            format!("{prefix}.sim.sim-1.kill_credit")
        );
        assert_eq!(
            sim_event_credit(world, &sim),
            format!("{prefix}.sim.sim-1.event_credit")
        );
        assert_eq!(
            sim_gather_claim(world, &sim),
            format!("{prefix}.sim.sim-1.gather_claim")
        );
        assert_eq!(
            all_sim_heartbeats(world),
            format!("{prefix}.sim.*.heartbeat")
        );
        assert_eq!(
            sim_snapshot(world, &sim),
            format!("{prefix}.sim.sim-1.snapshot")
        );
        assert_eq!(all_sim_snapshots(world), format!("{prefix}.sim.*.snapshot"));
        assert_eq!(sims_gm_command(world), format!("{prefix}.sims.gm_command"));
        assert_eq!(sims_shard(world), format!("{prefix}.sims.shard"));
        assert_eq!(
            director_layer_drain(world),
            format!("{prefix}.director.layer_drain")
        );
        assert_eq!(director_layers(world), format!("{prefix}.director.layers"));
        assert_eq!(
            director_layer_list(world),
            format!("{prefix}.director.layer_list")
        );
        assert_eq!(sims_shard_end(world), format!("{prefix}.sims.shard_end"));
    }

    #[test]
    fn social_subjects_follow_the_pattern() {
        let world = Uuid::nil();
        let sim = BusId::try_from("sim-1".to_owned()).expect("id");
        let prefix = "nw.00000000-0000-0000-0000-000000000000";
        assert_eq!(social_input(world), format!("{prefix}.social.input"));
        assert_eq!(
            sim_social(world, &sim),
            format!("{prefix}.sim.sim-1.social")
        );
        assert_eq!(sim_coins(world, &sim), format!("{prefix}.sim.sim-1.coins"));
        assert_eq!(
            sim_report_proof(world, &sim),
            format!("{prefix}.sim.sim-1.report_proof")
        );
    }

    #[test]
    fn instance_subjects_follow_the_pattern() {
        let world = Uuid::nil();
        let sim = BusId::try_from("inst-1".to_owned()).expect("id");
        let prefix = "nw.00000000-0000-0000-0000-000000000000";
        assert_eq!(
            director_instance(world),
            format!("{prefix}.director.instance")
        );
        assert_eq!(
            sim_instance(world, &sim),
            format!("{prefix}.sim.inst-1.instance")
        );
        assert_eq!(social_group(world), format!("{prefix}.social.group"));
        assert_eq!(director_queue(world), format!("{prefix}.director.queue"));
        assert_eq!(sim_queue(world, &sim), format!("{prefix}.sim.inst-1.queue"));
    }
}
