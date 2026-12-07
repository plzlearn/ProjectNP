// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (T084): before a fresh login, every live sim is asked to give the character up. The
//! sim that still holds it (a crashed client whose connection has not timed out) kicks and saves
//! it and answers once the saves are in the database, so the join reads the newest state.

use std::time::Duration;

use nw_bus::{AdminAction, AdminCommand, AdminReply, Bus, BusId, ConnectionRef, subject};
use tokio::task::JoinSet;
use uuid::Uuid;

/// Longest wait for the sims' answers (a sim waits at most 500 ms for its saves). Inferred: with
/// the admit timeout (3 s) and the account reads (1.1 s) the join stays below the gateway's 5 s
/// (`config/rep-gateway.toml` `join_timeout_ms`).
pub const TAKEOVER_TIMEOUT: Duration = Duration::from_millis(700);

/// What the sims answered.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TakeoverSummary {
    /// The sims that gave the character up, its saves done.
    pub taken: Vec<BusId>,
    /// The sims that gave it up with a save still running, or did not answer.
    pub unsure: Vec<(BusId, String)>,
}

impl TakeoverSummary {
    /// Adds the answer of `sim`.
    pub fn add(&mut self, sim: BusId, answer: Result<AdminReply, String>) {
        match answer {
            Ok(AdminReply::NotMine) => {}
            Ok(AdminReply::Done) => self.taken.push(sim),
            Ok(AdminReply::Failed { reason }) => self.unsure.push((sim, reason)),
            Ok(other) => self.unsure.push((sim, format!("{other:?}"))),
            Err(error) => self.unsure.push((sim, error)),
        }
    }
}

/// Asks every sim of `sims` to give `character` up for the login on `connection`, all at once,
/// and waits for the answers (at most [`TAKEOVER_TIMEOUT`]).
pub async fn take_over_elsewhere(
    bus: &Bus,
    world: Uuid,
    sims: Vec<BusId>,
    character: Uuid,
    connection: &ConnectionRef,
) -> TakeoverSummary {
    let mut asks = JoinSet::new();
    for sim in sims {
        let bus = bus.clone();
        let command = AdminCommand {
            request: Uuid::new_v4(),
            actor: None,
            action: AdminAction::TakeOverCharacter {
                character,
                connection: connection.clone(),
            },
        };
        asks.spawn(async move {
            let answer = bus
                .request::<_, AdminReply>(
                    subject::sim_admin(world, &sim),
                    &command,
                    TAKEOVER_TIMEOUT,
                )
                .await
                .map_err(|error| error.to_string());
            (sim, answer)
        });
    }
    let mut summary = TakeoverSummary::default();
    while let Some(done) = asks.join_next().await {
        match done {
            Ok((sim, answer)) => summary.add(sim, answer),
            Err(error) => tracing::warn!(%error, "take-over task failed"),
        }
    }
    for sim in &summary.taken {
        tracing::info!(%character, %sim, "a login took the character over from another sim");
    }
    for (sim, reason) in &summary.unsure {
        tracing::warn!(%character, %sim, %reason, "take-over not confirmed; the join goes on");
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_sims_that_held_the_character_or_failed_count() {
        let sim = |name: &str| BusId::try_from(name.to_owned()).expect("id");
        let mut summary = TakeoverSummary::default();
        summary.add(sim("sim-1"), Ok(AdminReply::NotMine));
        summary.add(sim("sim-2"), Ok(AdminReply::Done));
        summary.add(
            sim("sim-3"),
            Ok(AdminReply::Failed {
                reason: "a save of the character still runs".to_owned(),
            }),
        );
        summary.add(sim("inst-4"), Err("timed out".to_owned()));
        assert_eq!(summary.taken, vec![sim("sim-2")]);
        assert_eq!(
            summary.unsure.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
            vec![sim("sim-3"), sim("inst-4")]
        );
    }
}
