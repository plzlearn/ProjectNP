// SPDX-License-Identifier: AGPL-3.0-or-later
//! Saves in order (M4 spec section 7.5), with no I/O: positions, items (admin studio S5), quests
//! (S7) and progression (world migration 0006). At most one save of a character runs at a time,
//! so an older value can never land after a newer one. While it runs, only the newest wanted
//! value waits. A failed save waits for the next retry round, unless a newer value already
//! waits.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::future::Future;

use nw_bus::{CarriedItem, PlayerInventory, PlayerProgression, PlayerQuests};
use uuid::Uuid;

/// The item list of a character to save, with the Unix time it was taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSave {
    /// Every item stack of the character.
    pub items: Vec<CarriedItem>,
    /// Its storage chests and loadouts, saved with the items.
    pub inventory: PlayerInventory,
    /// Unix milliseconds when the list was taken: a save of an older list never overwrites a
    /// newer one.
    pub taken_at_ms: u64,
}

/// The quests of a character to save, with the Unix time they were taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuestSave {
    /// The running quests and the finished objectives.
    pub quests: PlayerQuests,
    /// Unix milliseconds when the state was taken: a save of an older state never overwrites
    /// a newer one.
    pub taken_at_ms: u64,
}

/// The progression of a character to save, with the Unix time it was taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressionSave {
    /// Its account: the season saves there (global migration 0010).
    pub account: Uuid,
    /// Its experience, coins, achievements and loot limit counts.
    pub progression: PlayerProgression,
    /// Unix milliseconds when the state was taken: a save of an older state never overwrites
    /// a newer one.
    pub taken_at_ms: u64,
}

/// The saves of one kind of every character.
#[derive(Debug)]
pub struct SaveQueue<T> {
    running: HashMap<Uuid, T>,
    waiting: HashMap<Uuid, T>,
}

impl<T> Default for SaveQueue<T> {
    fn default() -> Self {
        Self {
            running: HashMap::new(),
            waiting: HashMap::new(),
        }
    }
}

impl<T: Clone> SaveQueue<T> {
    /// `character` should be saved with `value`. Returns the value when the caller must start
    /// the save now; with a save of that character running, it waits.
    pub fn want(&mut self, character: Uuid, value: T) -> Option<T> {
        if self.running.contains_key(&character) {
            self.waiting.insert(character, value);
            return None;
        }
        self.waiting.remove(&character);
        self.running.insert(character, value.clone());
        Some(value)
    }

    /// The running save of `character` ended. Returns the next value to start now, if any.
    pub fn finished(&mut self, character: Uuid, ok: bool) -> Option<T> {
        let done = self.running.remove(&character)?;
        if let Some(next) = self.waiting.remove(&character) {
            self.running.insert(character, next.clone());
            return Some(next);
        }
        if !ok {
            self.waiting.insert(character, done);
        }
        None
    }

    /// Starts every waiting save whose character has none running (the retry round).
    pub fn retry(&mut self) -> Vec<(Uuid, T)> {
        let ready: Vec<Uuid> = self
            .waiting
            .keys()
            .filter(|character| !self.running.contains_key(*character))
            .copied()
            .collect();
        ready
            .into_iter()
            .filter_map(|character| {
                let value = self.waiting.remove(&character)?;
                self.running.insert(character, value.clone());
                Some((character, value))
            })
            .collect()
    }

    /// Undying (loop1): the value to write now for the save of `character` that this queue
    /// counts as running but that waited for the character's other saves ([`CharacterGate`]): a
    /// newer wanted value replaces it, so the old one is never written.
    pub fn newest(&mut self, character: Uuid) -> Option<T> {
        if let Some(newer) = self.waiting.remove(&character) {
            if self.running.contains_key(&character) {
                self.running.insert(character, newer.clone());
                return Some(newer);
            }
            self.waiting.insert(character, newer);
            return None;
        }
        self.running.get(&character).cloned()
    }

    /// The newest value of `character` that may not be in the database yet.
    pub fn latest(&self, character: Uuid) -> Option<&T> {
        self.waiting
            .get(&character)
            .or_else(|| self.running.get(&character))
    }

    /// Whether no save runs.
    pub fn is_idle(&self) -> bool {
        self.running.is_empty()
    }

    /// Values that wait for a retry.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }
}

/// Undying (loop1): one save of a character at a time over every kind. Each kind is its own
/// transaction on the same `player_character` row, so a character's kinds that ran at once
/// waited on each other's row lock while each held a pool connection (VPS 0047, 160 bots:
/// thousands of slow pool acquires). A save that finds one of its character running waits here,
/// in order; a waiting save of the same kind takes the newer one's place.
#[derive(Debug)]
pub struct CharacterGate<S> {
    /// The characters with a save running, with the saves that wait for it, in order.
    held: HashMap<Uuid, VecDeque<S>>,
}

impl<S> Default for CharacterGate<S> {
    fn default() -> Self {
        Self {
            held: HashMap::new(),
        }
    }
}

impl<S> CharacterGate<S> {
    /// `save` of `character` wants to run. Returns it when it may start now; with a save of
    /// that character running it waits, in place of a waiting save that `same` matches.
    pub fn start(
        &mut self,
        character: Uuid,
        save: S,
        same: impl Fn(&S, &S) -> bool,
    ) -> Option<S> {
        match self.held.entry(character) {
            Entry::Vacant(free) => {
                free.insert(VecDeque::new());
                Some(save)
            }
            Entry::Occupied(mut busy) => {
                let waiting = busy.get_mut();
                match waiting.iter_mut().find(|held| same(held, &save)) {
                    Some(held) => *held = save,
                    None => waiting.push_back(save),
                }
                None
            }
        }
    }

    /// The running save of `character` ended. Returns the next one to start now, if any; the
    /// character is then still busy.
    pub fn finished(&mut self, character: Uuid) -> Option<S> {
        let waiting = self.held.get_mut(&character)?;
        let next = waiting.pop_front();
        if next.is_none() {
            self.held.remove(&character);
        }
        next
    }

    /// The characters with a save running.
    pub fn running(&self) -> usize {
        self.held.len()
    }

    /// The saves that wait for another save of their character.
    pub fn waiting(&self) -> usize {
        self.held.values().map(VecDeque::len).sum()
    }
}

/// Undying (loop1): the running save tasks, each with its kind and character, so a task that
/// panics still ends as a failed save of that character: its queue keeps the value for the retry
/// and the [`CharacterGate`] lets the character's next save through.
#[derive(Debug)]
pub struct SaveTasks<K> {
    tasks: tokio::task::JoinSet<(K, Uuid, bool)>,
    running: HashMap<tokio::task::Id, (K, Uuid)>,
}

impl<K> Default for SaveTasks<K> {
    fn default() -> Self {
        Self {
            tasks: tokio::task::JoinSet::new(),
            running: HashMap::new(),
        }
    }
}

impl<K: Copy + Send + 'static> SaveTasks<K> {
    /// Runs `save`, a save of `kind` of `character` that gives whether it stored.
    pub fn spawn(
        &mut self,
        kind: K,
        character: Uuid,
        save: impl Future<Output = bool> + Send + 'static,
    ) {
        let id = self
            .tasks
            .spawn(async move { (kind, character, save.await) })
            .id();
        self.running.insert(id, (kind, character));
    }

    /// The next save that ended: its kind, its character and whether it stored; `None` when
    /// none runs. A task that panicked or was cancelled did not store.
    pub async fn join_next(&mut self) -> Option<(K, Uuid, bool)> {
        let ended = self.tasks.join_next_with_id().await?;
        let id = match &ended {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        let started = self.running.remove(&id);
        match ended {
            Ok((_, result)) => Some(result),
            Err(error) => {
                tracing::error!(%error, "save task failed");
                started.map(|(kind, character)| (kind, character, false))
            }
        }
    }

    /// Whether no save runs.
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use nw_db::SavedPosition;

    use super::*;

    const LEVEL: &str = "newworld_vitaeeterna";

    fn at(x: f64) -> SavedPosition {
        SavedPosition {
            level: LEVEL.to_owned(),
            x,
            y: x,
            z: x,
            yaw: 0.0,
            saved_at_ms: 0,
        }
    }

    #[test]
    fn one_save_per_character_runs_and_the_newest_position_waits() {
        let mut saves = SaveQueue::default();
        let one = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert_eq!(saves.want(one, at(1.0)), Some(at(1.0)));
        assert_eq!(saves.want(other, at(9.0)), Some(at(9.0)));
        assert_eq!(saves.want(one, at(2.0)), None);
        assert_eq!(saves.want(one, at(3.0)), None);
        assert_eq!(saves.latest(one), Some(&at(3.0)));
        assert_eq!(saves.finished(one, true), Some(at(3.0)));
        assert_eq!(saves.finished(one, true), None);
        assert_eq!(saves.latest(one), None);
        assert!(!saves.is_idle());
        assert_eq!(saves.finished(other, true), None);
        assert!(saves.is_idle());
    }

    /// The kinds of the gate tests: a position and the look (no queue, its value waits here).
    #[derive(Debug, Clone, PartialEq)]
    enum Held {
        Position,
        Items,
        Look(u32),
    }

    fn same(held: &Held, save: &Held) -> bool {
        std::mem::discriminant(held) == std::mem::discriminant(save)
    }

    #[test]
    fn a_character_runs_one_save_at_a_time_and_the_others_wait_in_order() {
        let mut gate = CharacterGate::default();
        let one = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert_eq!(gate.start(one, Held::Position, same), Some(Held::Position));
        assert_eq!(gate.start(one, Held::Items, same), None);
        assert_eq!(gate.start(one, Held::Look(1), same), None);
        assert_eq!(gate.start(other, Held::Items, same), Some(Held::Items), "not held by one");
        assert_eq!((gate.running(), gate.waiting()), (2, 2));
        assert_eq!(gate.finished(one), Some(Held::Items));
        assert_eq!(gate.finished(one), Some(Held::Look(1)));
        assert_eq!(gate.finished(one), None);
        assert_eq!(gate.finished(one), None, "an end of nothing running");
        assert_eq!(gate.start(one, Held::Position, same), Some(Held::Position));
        assert_eq!(gate.finished(other), None);
        assert_eq!((gate.running(), gate.waiting()), (1, 0));
    }

    #[test]
    fn a_waiting_save_of_the_same_kind_takes_the_newer_ones_place() {
        let mut gate = CharacterGate::default();
        let one = Uuid::new_v4();
        assert_eq!(gate.start(one, Held::Position, same), Some(Held::Position));
        assert_eq!(gate.start(one, Held::Look(1), same), None);
        assert_eq!(gate.start(one, Held::Items, same), None);
        assert_eq!(gate.start(one, Held::Look(2), same), None);
        assert_eq!(gate.waiting(), 2);
        assert_eq!(gate.finished(one), Some(Held::Look(2)), "in the first one's place");
        assert_eq!(gate.finished(one), Some(Held::Items));
        assert_eq!(gate.finished(one), None);
    }

    /// The loop's use of a queue with the gate: a save of a kind waits behind another kind of
    /// its character, and when its turn comes it writes the newest value of its kind; at no
    /// time do two saves of one character run.
    #[test]
    fn a_held_save_writes_the_newest_value_and_one_save_of_a_character_runs() {
        struct Saves {
            positions: SaveQueue<SavedPosition>,
            gate: CharacterGate<Held>,
            running: Vec<(Uuid, Held, Option<SavedPosition>)>,
        }
        impl Saves {
            fn run(&mut self, character: Uuid, save: Held) {
                let value = match save {
                    Held::Position => self.positions.newest(character),
                    _ => None,
                };
                assert!(
                    self.running.iter().all(|(running, ..)| *running != character),
                    "two saves of one character"
                );
                self.running.push((character, save, value));
            }
            fn want_position(&mut self, character: Uuid, position: SavedPosition) {
                if self.positions.want(character, position).is_some()
                    && let Some(save) = self.gate.start(character, Held::Position, same)
                {
                    self.run(character, save);
                }
            }
            fn want(&mut self, character: Uuid, save: Held) {
                if let Some(save) = self.gate.start(character, save, same) {
                    self.run(character, save);
                }
            }
            /// The running save of `character` ends, as `Loop::saved` ends it.
            fn end(&mut self, character: Uuid) -> (Held, Option<SavedPosition>) {
                let index = self
                    .running
                    .iter()
                    .position(|(running, ..)| *running == character)
                    .expect("running");
                let (_, save, value) = self.running.remove(index);
                let again = (save == Held::Position)
                    .then(|| self.positions.finished(character, true))
                    .flatten();
                if let Some(next) = self.gate.finished(character) {
                    self.run(character, next);
                }
                if again.is_some() {
                    self.want(character, Held::Position);
                }
                (save, value)
            }
        }
        let mut saves = Saves {
            positions: SaveQueue::default(),
            gate: CharacterGate::default(),
            running: Vec::new(),
        };
        let one = Uuid::new_v4();
        let other = Uuid::new_v4();
        saves.want(one, Held::Items);
        saves.want_position(one, at(1.0));
        saves.want_position(other, at(9.0));
        saves.want(one, Held::Look(1));
        saves.want_position(one, at(2.0));
        saves.want_position(one, at(3.0));
        assert_eq!(saves.running.len(), 2, "one save of each character");
        assert_eq!(saves.end(other), (Held::Position, Some(at(9.0))));
        assert_eq!(saves.end(one), (Held::Items, None));
        // The position waited behind the items: it writes 3, never 1 or 2.
        assert_eq!(saves.end(one), (Held::Position, Some(at(3.0))));
        assert_eq!(saves.end(one), (Held::Look(1), None));
        assert!(saves.running.is_empty());
        assert_eq!(saves.positions.latest(one), None, "nothing left to write");
        assert!(saves.positions.is_idle());
        assert_eq!(saves.gate.running(), 0);
    }

    /// A save task that panics ends as a failed save of its character, so the character's gate
    /// opens for its next save and the queue keeps the value for the retry.
    #[tokio::test]
    async fn a_save_task_that_panics_ends_as_a_failed_save_of_its_character() {
        let mut tasks = SaveTasks::default();
        let mut gate = CharacterGate::default();
        let mut positions = SaveQueue::default();
        let one = Uuid::new_v4();
        assert_eq!(positions.want(one, at(1.0)), Some(at(1.0)));
        assert_eq!(gate.start(one, Held::Position, same), Some(Held::Position));
        assert_eq!(gate.start(one, Held::Items, same), None);
        let stored = std::hint::black_box(None::<bool>);
        tasks.spawn(0_u8, one, async move { stored.expect("a save that panics") });
        let (kind, character, ok) = tasks.join_next().await.expect("an end");
        assert_eq!((kind, character, ok), (0_u8, one, false));
        assert_eq!(positions.finished(one, ok), None);
        assert_eq!(positions.latest(one), Some(&at(1.0)), "kept for the retry");
        assert_eq!(gate.finished(one), Some(Held::Items), "the next save goes");
        tasks.spawn(1_u8, one, async { true });
        assert_eq!(tasks.join_next().await, Some((1, one, true)));
        assert!(tasks.is_empty());
        assert_eq!(tasks.join_next().await, None);
    }

    #[test]
    fn a_failed_save_waits_for_the_retry_unless_a_newer_one_waits() {
        let mut saves = SaveQueue::default();
        let one = Uuid::new_v4();
        assert_eq!(saves.want(one, at(1.0)), Some(at(1.0)));
        assert_eq!(saves.finished(one, false), None);
        assert_eq!(saves.latest(one), Some(&at(1.0)));
        assert_eq!(saves.retry(), vec![(one, at(1.0))]);
        assert!(saves.retry().is_empty());
        assert_eq!(saves.finished(one, true), None);
        assert_eq!(saves.want(one, at(2.0)), Some(at(2.0)));
        assert_eq!(saves.want(one, at(3.0)), None);
        assert_eq!(saves.finished(one, false), Some(at(3.0)));
    }
}
