// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (Esc menu, 2026-12-06): the stock client's "Submit Feedback" form as a way to the
//! layer list. The button only opens the client's own form (Lua `escapemenu.luac`
//! `OnSubmitFeedbackPressed` sets `UserFeedback.OpenedFromEscMenu`); nothing reaches us on the
//! click. The form's Submit (`feedback.luac` `OnSubmit`: `UiAnalyticsEvent("PlayerFeedback")`,
//! `VitalSend`) puts an analytics event on the Kinesis stream, which edge-http stores in
//! `analytics_event` (global database) with the sender's `attributes.character_id` (Observed: the
//! UI events of our database carry it, and it is our character id). Each sim reads the new ones
//! every [`crate::config::SimConfig::feedback_layer_list_ms`] and answers the sender it holds
//! with the `!layer` list. Anyone could forge an event, so it only ever shows the list.

use std::time::Duration;

use nw_db::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

/// The analytics event type of the feedback form.
pub const FEEDBACK_EVENT: &str = "PlayerFeedback";
/// Records read at most per poll.
const READ_LIMIT: i64 = 200;
/// Characters waiting for the loop; more are dropped (a flood of forged events).
const QUEUE: usize = 256;

/// The new read position and the characters of `rows` (id, `character_id` text), read after
/// `cursor`. A record without a character id is skipped.
pub fn characters_of(cursor: i64, rows: &[(i64, Option<String>)]) -> (i64, Vec<Uuid>) {
    let next = rows.iter().map(|(id, _)| *id).fold(cursor, i64::max);
    let characters = rows
        .iter()
        .filter_map(|(_, character)| Uuid::parse_str(character.as_deref()?.trim()).ok())
        .collect();
    (next, characters)
}

/// Starts the poll on `db` every `interval`; the senders of new feedback come out of the
/// receiver. Records stored before the start are not answered.
pub fn spawn(db: PgPool, interval: Duration) -> mpsc::Receiver<Uuid> {
    let (sender, receiver) = mpsc::channel(QUEUE);
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut cursor: Option<i64> = None;
        loop {
            timer.tick().await;
            if sender.is_closed() {
                return;
            }
            let Some(after) = cursor else {
                match nw_db::latest_analytics_event_id(&db).await {
                    Ok(latest) => cursor = Some(latest),
                    Err(error) => tracing::warn!(%error, "feedback layer list: no start id"),
                }
                continue;
            };
            let rows =
                match nw_db::analytics_characters_after(&db, FEEDBACK_EVENT, after, READ_LIMIT)
                    .await
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        tracing::warn!(%error, "feedback layer list: read failed");
                        continue;
                    }
                };
            let (next, characters) = characters_of(after, &rows);
            cursor = Some(next);
            for character in characters {
                if sender.try_send(character).is_err() {
                    tracing::warn!(%character, "feedback layer list: queue full, dropped");
                }
            }
        }
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cursor_moves_past_every_row_and_bad_ids_are_skipped() {
        let one = Uuid::new_v4();
        let rows = [
            (7, Some(one.to_string())),
            (9, Some("not a uuid".to_owned())),
            (8, None),
        ];
        assert_eq!(characters_of(5, &rows), (9, vec![one]));
        assert_eq!(
            characters_of(5, &[]),
            (5, Vec::new()),
            "no rows: the cursor stays"
        );
    }
}
