// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (loop3): the bodies of the living mobs for the players' moves, read once while the
//! mobs and the ghosts stay the same. Every input record looked for the mob capsules near its
//! player through every awake mob ([`SimWorld::mob_states`]): with players spread over many mob
//! areas that was most of the input time (100 players beside their mobs: 10.6 of 15 ms a tick,
//! loop3 measure). [`Tracked`] gives a value a new key at every `&mut` use, so a list read
//! under one key is the list the full read would give while the key holds.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};

use nw_sim_core::{CharacterBody, Position};

/// The source of the instance numbers of [`Tracked`] values.
static INSTANCES: AtomicU64 = AtomicU64::new(1);

/// A value and the count of its `&mut` uses; a clone or a new value is another instance.
#[derive(Debug)]
pub(super) struct Tracked<T> {
    value: T,
    instance: u64,
    changes: u64,
}

/// What a [`Tracked`] value was when it was read: its instance and its change count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TrackedKey(u64, u64);

impl<T> Tracked<T> {
    pub(super) fn new(value: T) -> Self {
        Self {
            value,
            instance: INSTANCES.fetch_add(1, Ordering::Relaxed),
            changes: 0,
        }
    }

    /// Its key now: the same key means no `&mut` use since.
    pub(super) const fn key(&self) -> TrackedKey {
        TrackedKey(self.instance, self.changes)
    }
}

impl<T: Default> Default for Tracked<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: Clone> Clone for Tracked<T> {
    fn clone(&self) -> Self {
        Self::new(self.value.clone())
    }
}

impl<T> Deref for Tracked<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> DerefMut for Tracked<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.changes = self.changes.wrapping_add(1);
        &mut self.value
    }
}

impl<'a, T> IntoIterator for &'a Tracked<T>
where
    &'a T: IntoIterator,
{
    type Item = <&'a T as IntoIterator>::Item;
    type IntoIter = <&'a T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&self.value).into_iter()
    }
}

impl<'a, T> IntoIterator for &'a mut Tracked<T>
where
    &'a mut T: IntoIterator,
{
    type Item = <&'a mut T as IntoIterator>::Item;
    type IntoIter = <&'a mut T as IntoIterator>::IntoIter;

    fn into_iter(self) -> Self::IntoIter {
        (&mut **self).into_iter()
    }
}

/// The living mobs' bodies in [`SimWorld::mob_states`] order, and their order by east.
#[derive(Debug, Default)]
pub(super) struct MobBodies {
    /// The keys of the mobs and the ghosts they were read from.
    key: Option<(TrackedKey, TrackedKey)>,
    bodies: Vec<(Position, CharacterBody)>,
    /// (east, index into `bodies`), by east.
    by_x: Vec<(f32, u32)>,
    /// Reads since the start (a measure).
    pub(super) reads: u64,
}

impl MobBodies {
    /// Whether the list was read under `key`.
    pub(super) fn holds(&self, key: (TrackedKey, TrackedKey)) -> bool {
        self.key == Some(key)
    }

    /// The list `bodies` (in `mob_states` order), read under `key`.
    pub(super) fn read(&mut self, key: (TrackedKey, TrackedKey), bodies: Vec<(Position, CharacterBody)>) {
        self.bodies = bodies;
        self.by_x.clear();
        // A NaN place is never near anything: it is left out of the order.
        self.by_x.extend(
            (0_u32..)
                .zip(&self.bodies)
                .filter(|(_, (at, _))| !at.x.is_nan())
                .map(|(index, (at, _))| (at.x, index)),
        );
        self.by_x.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        self.key = Some(key);
        self.reads += 1;
    }

    /// The bodies less than `within_m` (horizontally) from `at`, in list order: those of the
    /// full list that pass the same test.
    pub(super) fn near(&self, at: Position, within_m: f32) -> Vec<CharacterBody> {
        let from = self.by_x.partition_point(|(x, _)| *x < at.x - within_m);
        let mut picked: Vec<u32> = self.by_x[from..]
            .iter()
            .take_while(|(x, _)| *x <= at.x + within_m)
            .map(|(_, index)| *index)
            .collect();
        picked.sort_unstable();
        picked
            .into_iter()
            .map(|index| self.bodies[index as usize])
            .filter(|(place, _)| place.horizontal_distance(at) < within_m)
            .map(|(_, body)| body)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mut_use_or_a_clone_changes_the_key_and_a_read_does_not() {
        let mut tracked = Tracked::new(vec![1]);
        let key = tracked.key();
        assert_eq!(tracked.len(), 1);
        assert_eq!(tracked.key(), key, "a read");
        tracked.push(2);
        assert_ne!(tracked.key(), key, "a push");
        let clone = tracked.clone();
        assert_ne!(clone.key(), tracked.key(), "a clone");
        assert_ne!(
            Tracked::<u8>::default().key(),
            Tracked::<u8>::default().key(),
            "each new value is another instance"
        );
    }

    /// The near bodies are the full list filtered by the distance, in its order, also for
    /// mobs on one spot, far apart, at the edges and at a NaN place.
    #[test]
    fn the_near_bodies_are_those_of_the_full_scan_in_order() {
        let mut seed = 0x9e37_79b9_u32;
        let mut next = move |span: f32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            #[allow(clippy::cast_precision_loss, reason = "a test spread")]
            let unit = seed as f32 / u32::MAX as f32;
            unit * span
        };
        let mut all: Vec<(Position, CharacterBody)> = (0..3000)
            .map(|index| {
                let x = if index % 7 == 0 { 500.0 } else { next(2000.0) };
                let at = Position {
                    x,
                    y: next(300.0),
                    z: 0.0,
                };
                (
                    at,
                    CharacterBody {
                        x: at.x,
                        y: at.y,
                        radius_m: next(3.0),
                    },
                )
            })
            .collect();
        let nan = Position {
            x: f32::NAN,
            y: 1.0,
            z: 0.0,
        };
        all.push((nan, CharacterBody { x: nan.x, y: 1.0, radius_m: 1.0 }));
        let mut bodies = MobBodies::default();
        let key = (Tracked::new(()).key(), Tracked::new(()).key());
        bodies.read(key, all.clone());
        assert!(bodies.holds(key));
        let mut found = 0;
        for index in 0..800 {
            let at = Position {
                x: if index % 5 == 0 { 510.0 } else { next(2000.0) },
                y: next(300.0),
                z: 0.0,
            };
            let scan: Vec<CharacterBody> = all
                .iter()
                .filter(|(place, _)| place.horizontal_distance(at) < 10.0)
                .map(|(_, body)| *body)
                .collect();
            found += scan.len();
            assert_eq!(bodies.near(at, 10.0), scan);
        }
        assert!(found > 1000, "bodies found: {found}");
    }
}
