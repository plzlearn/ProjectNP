// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (t-04, t-05): the tick threads take small pieces of a site's work from a shared
//! counter, in place of one fixed chunk each. With fixed chunks one slow chunk (a mob whose think
//! judges walk map cells) held the join while the other threads stood idle: 9.6 ms of join wait
//! a late tick at the think site (150 spread bots, 2026-12-05). Here a free thread takes the next
//! piece, the loop thread works pieces too, and the results come back in the items' order, so
//! the output is the same as on one thread.
//!
//! t-05: the helpers are the threads of one rayon pool, made once at the sim's start
//! ([`start`]) and kept for the whole process, so a tick starts no threads (1.2 ms of thread
//! starts in a late tick before).
//!
//! `UNDYING_TICK_POOL`: unset (default) for the standing pool, `scoped` for t-04's threads
//! started per site, `0` for the old fixed chunks. `UNDYING_TICK_PIECE_THINK`, `_CARDS`,
//! `_BUNDLES` and `_HALF` set the items of a piece; without them a mind piece is
//! [`THINK_PIECE`] mobs and the others make [`PIECES_PER_THREAD`] pieces a thread.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

use crate::tail_trace::{JOIN_BUNDLES, JOIN_CARDS, JOIN_HALF, JOIN_THINK};

/// Mobs in a piece of the minds (our engineering limit: a mind step is 5 to 500 us, so a few
/// mobs a piece keep a slow one from holding many others).
pub const THINK_PIECE: usize = 4;
/// Pieces a thread of the cards, bundles and half-tick states, when no size is set: a bundle
/// piece shares its remote state groups only inside itself, so more pieces cost CPU.
pub const PIECES_PER_THREAD: usize = 4;

/// How the tick sites share their work out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Shared pieces on the standing pool's threads (default).
    Standing,
    /// Shared pieces on threads started per site (t-04).
    Scoped,
    /// One fixed chunk a thread, threads started per site (before t-04).
    Fixed,
}

/// The mode `UNDYING_TICK_POOL` asks for.
fn mode_from(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("0" | "off" | "false") => Mode::Fixed,
        Some("scoped") => Mode::Scoped,
        _ => Mode::Standing,
    }
}

#[cfg(test)]
thread_local! {
    /// A test's choice for its own thread.
    static FORCED: std::cell::Cell<Option<Mode>> = const { std::cell::Cell::new(None) };
    /// Shared-piece runs on this thread.
    static RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// How the tick sites share their work out, read once.
pub fn mode() -> Mode {
    #[cfg(test)]
    if let Some(forced) = FORCED.with(std::cell::Cell::get) {
        return forced;
    }
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = mode_from(std::env::var("UNDYING_TICK_POOL").ok().as_deref());
        tracing::info!(?mode, "tick threads");
        mode
    })
}

/// Whether the tick sites hand out shared pieces (standing pool or scoped threads).
pub fn on() -> bool {
    mode() != Mode::Fixed
}

/// Runs `body` in `mode` on this thread (tests).
#[cfg(test)]
pub fn with_mode<R>(mode: Mode, body: impl FnOnce() -> R) -> R {
    let before = FORCED.with(|forced| forced.replace(Some(mode)));
    let out = body();
    FORCED.with(|forced| forced.set(before));
    out
}

/// Runs `body` with the standing pool (`true`) or the fixed chunks on this thread (tests).
#[cfg(test)]
pub fn with_pool<R>(on: bool, body: impl FnOnce() -> R) -> R {
    with_mode(if on { Mode::Standing } else { Mode::Fixed }, body)
}

/// Shared-piece runs on this thread so far (tests).
#[cfg(test)]
pub fn runs() -> u64 {
    RUNS.with(std::cell::Cell::get)
}

/// Threads the standing pool has started since the process began.
static POOL_THREADS_STARTED: AtomicUsize = AtomicUsize::new(0);

/// The standing pool, made at its first use with `helpers` threads (at least one); `None` when
/// its threads could not start (the sites then start their own).
fn pool(helpers: usize) -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = helpers.max(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("tick-{index}"))
            .start_handler(|_| {
                POOL_THREADS_STARTED.fetch_add(1, Ordering::Relaxed);
                crate::tail_trace::pin(crate::tail_trace::Role::Work);
            })
            .build()
            .inspect(|_| tracing::info!(threads, "standing tick pool"))
            .map_err(|error| tracing::warn!(%error, "no standing tick pool"))
            .ok()
    })
    .as_ref()
}

/// Makes the standing pool at the sim's start: the loop thread and `tick_threads - 1` helpers.
pub fn start(tick_threads: usize) {
    if mode() == Mode::Standing {
        let _ = pool(tick_threads.saturating_sub(1));
    }
}

/// Items of a piece at `site` for `len` items on `threads` threads.
pub fn piece(site: usize, len: usize, threads: usize) -> usize {
    static SET: OnceLock<[Option<usize>; 4]> = OnceLock::new();
    let set = SET.get_or_init(|| {
        let mut set = [None; 4];
        for (site, name) in [
            (JOIN_THINK, "THINK"),
            (JOIN_CARDS, "CARDS"),
            (JOIN_BUNDLES, "BUNDLES"),
            (JOIN_HALF, "HALF"),
        ] {
            set[site] = std::env::var(format!("UNDYING_TICK_PIECE_{name}"))
                .ok()
                .and_then(|value| value.trim().parse().ok())
                .filter(|&value: &usize| value > 0);
        }
        set
    });
    match set.get(site).copied().flatten() {
        Some(size) => size,
        None if site == JOIN_THINK => THINK_PIECE,
        None => len.div_ceil(threads.max(1) * PIECES_PER_THREAD).max(1),
    }
}

/// The results of `work` on the pieces of `piece` items of `items`, in their order, on up to
/// `threads` threads with this one; each thread takes the next piece when it is free.
pub fn map_pieces<T: Send, R: Send>(
    site: usize,
    items: Vec<T>,
    threads: usize,
    piece: usize,
    work: impl Fn(Vec<T>) -> R + Sync,
) -> Vec<R> {
    map_pieces_around(site, items, threads, piece, |run| run(), work)
}

/// [`map_pieces`], each thread's share inside `around` (once a thread, around all its pieces).
pub fn map_pieces_around<T: Send, R: Send>(
    site: usize,
    items: Vec<T>,
    threads: usize,
    piece: usize,
    around: impl Fn(&mut dyn FnMut()) + Sync,
    work: impl Fn(Vec<T>) -> R + Sync,
) -> Vec<R> {
    #[cfg(test)]
    RUNS.with(|runs| runs.set(runs.get() + 1));
    let piece = piece.max(1);
    let mut pieces: Vec<Mutex<Option<Vec<T>>>> = Vec::with_capacity(items.len().div_ceil(piece));
    let mut items = items.into_iter();
    loop {
        let part: Vec<T> = items.by_ref().take(piece).collect();
        if part.is_empty() {
            break;
        }
        pieces.push(Mutex::new(Some(part)));
    }
    let results: Vec<Mutex<Option<R>>> = pieces.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let drain = || {
        around(&mut || {
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(slot) = pieces.get(index) else {
                    break;
                };
                let part = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some(part) = part {
                    let out = work(part);
                    *results[index].lock().unwrap_or_else(PoisonError::into_inner) = Some(out);
                }
            }
        });
    };
    let helpers = threads.min(pieces.len()).saturating_sub(1);
    let standing = if helpers > 0 && mode() == Mode::Standing {
        pool(helpers)
    } else {
        None
    };
    if helpers == 0 {
        drain();
    } else if let Some(pool) = standing {
        let drain = &drain;
        // The loop thread runs its share here; the scope's end waits for the pool's tasks.
        let waiting = pool.in_place_scope(|scope| {
            let spawning = Instant::now();
            for _ in 0..helpers {
                scope.spawn(move |_| drain());
            }
            crate::tail_trace::spawned(spawning);
            drain();
            Instant::now()
        });
        // Only the time this thread has no piece left and waits for the last ones.
        crate::tail_trace::join_wait(site, waiting);
    } else {
        let drain = &drain;
        std::thread::scope(|scope| {
            let spawning = Instant::now();
            let handles: Vec<_> = (0..helpers)
                .map(|_| {
                    scope.spawn(move || {
                        crate::tail_trace::pin(crate::tail_trace::Role::Work);
                        drain();
                    })
                })
                .collect();
            crate::tail_trace::spawned(spawning);
            drain();
            // Only the time this thread has no piece left and waits for the last ones.
            let waiting = Instant::now();
            for handle in handles {
                handle
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            }
            crate::tail_trace::join_wait(site, waiting);
        });
    }
    results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .expect("every piece ran")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::*;

    /// The modes with shared pieces.
    const SHARED: [Mode; 2] = [Mode::Standing, Mode::Scoped];

    /// Busy work of `micros`, kept from the optimiser.
    fn spin(micros: u64) -> u64 {
        let until = Instant::now() + Duration::from_micros(micros);
        let mut turns = 0_u64;
        while Instant::now() < until {
            turns = std::hint::black_box(turns.wrapping_add(1));
        }
        turns
    }

    #[test]
    fn the_switch_reads_the_three_modes() {
        assert_eq!(mode_from(None), Mode::Standing);
        assert_eq!(mode_from(Some("1")), Mode::Standing);
        assert_eq!(mode_from(Some("")), Mode::Standing);
        assert_eq!(mode_from(Some("scoped")), Mode::Scoped);
        assert_eq!(mode_from(Some("0")), Mode::Fixed);
        assert_eq!(mode_from(Some(" off")), Mode::Fixed);
        assert_eq!(mode_from(Some("false")), Mode::Fixed);
        assert!(with_pool(false, || !on()));
        assert!(with_pool(true, on));
        assert!(with_mode(Mode::Scoped, on));
    }

    #[test]
    fn the_standing_pool_starts_its_threads_once() {
        let names = Mutex::new(std::collections::BTreeSet::new());
        let run = || {
            with_mode(Mode::Standing, || {
                map_pieces(JOIN_THINK, (0..64).collect::<Vec<u32>>(), 4, 1, |part| {
                    spin(20);
                    if let Some(name) = std::thread::current()
                        .name()
                        .filter(|name| name.starts_with("tick-"))
                    {
                        names
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .insert(name.to_owned());
                    }
                    part[0]
                })
            })
        };
        assert_eq!(run(), (0..64).collect::<Vec<u32>>());
        let threads = pool(3).expect("the standing pool").current_num_threads();
        let until = Instant::now() + Duration::from_secs(10);
        while POOL_THREADS_STARTED.load(Ordering::SeqCst) < threads && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        let started = POOL_THREADS_STARTED.load(Ordering::SeqCst);
        assert_eq!(started, threads, "the pool's threads started");
        for _ in 0..50 {
            assert_eq!(run(), (0..64).collect::<Vec<u32>>());
        }
        assert_eq!(
            POOL_THREADS_STARTED.load(Ordering::SeqCst),
            started,
            "no thread starts per run"
        );
        let names = names.into_inner().unwrap_or_else(PoisonError::into_inner);
        assert!(!names.is_empty(), "the pool's threads took pieces");
        assert!(names.len() <= threads, "{names:?} on {threads} threads");
    }

    #[test]
    fn uneven_pieces_give_the_serial_results_in_order() {
        for mode in SHARED {
            for len in [0_usize, 1, 2, 7, 33, 100] {
                let items: Vec<usize> = (0..len).collect();
                let serial: Vec<usize> = items.iter().map(|item| item * 3 + 1).collect();
                for threads in [1, 2, 3, 6] {
                    for piece in [1, 2, 4, 7, 200] {
                        let out: Vec<usize> = with_mode(mode, || {
                            map_pieces(JOIN_THINK, items.clone(), threads, piece, |part| {
                                part.into_iter()
                                    .map(|item| {
                                        // Every fifth item is slow, so the threads finish out of
                                        // order.
                                        if item % 5 == 0 {
                                            spin(300);
                                        }
                                        item * 3 + 1
                                    })
                                    .collect::<Vec<_>>()
                            })
                        })
                        .into_iter()
                        .flatten()
                        .collect();
                        assert_eq!(
                            out, serial,
                            "{mode:?}, {len} items, {threads} threads, piece {piece}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_slow_piece_does_not_hold_the_others() {
        // The first piece waits until every other piece is done; with fixed chunks its thread
        // would hold its own share and this would time out.
        const PIECES: usize = 64;
        for mode in SHARED {
            let done = AtomicUsize::new(0);
            let released = AtomicBool::new(false);
            let out = with_mode(mode, || {
                map_pieces(JOIN_THINK, (0..PIECES).collect::<Vec<_>>(), 4, 1, |part| {
                    let item = part[0];
                    if item == 0 {
                        let until = Instant::now() + Duration::from_secs(20);
                        while done.load(Ordering::SeqCst) < PIECES - 1 && Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        released.store(done.load(Ordering::SeqCst) == PIECES - 1, Ordering::SeqCst);
                    } else {
                        spin(50);
                        done.fetch_add(1, Ordering::SeqCst);
                    }
                    (item, std::thread::current().id())
                })
            });
            assert!(
                released.load(Ordering::SeqCst),
                "{mode:?}: the other pieces ran while one was slow"
            );
            assert_eq!(
                out.iter().map(|(item, _)| *item).collect::<Vec<_>>(),
                (0..PIECES).collect::<Vec<_>>()
            );
            let slow = out[0].1;
            assert!(
                out[1..].iter().all(|(_, thread)| *thread != slow),
                "{mode:?}: the slow thread took no more"
            );
        }
    }

    #[test]
    fn each_thread_runs_inside_around_once() {
        for mode in SHARED {
            let arounds = AtomicUsize::new(0);
            let out = with_mode(mode, || {
                map_pieces_around(
                    JOIN_CARDS,
                    (0..40).collect::<Vec<u32>>(),
                    3,
                    2,
                    |run| {
                        arounds.fetch_add(1, Ordering::SeqCst);
                        run();
                    },
                    |part| part.iter().sum::<u32>(),
                )
            });
            assert_eq!(out.iter().sum::<u32>(), (0..40).sum::<u32>());
            assert_eq!(arounds.load(Ordering::SeqCst), 3, "{mode:?}");
        }
    }

    #[test]
    fn a_panic_in_a_piece_reaches_the_caller() {
        for mode in SHARED {
            let caught = std::panic::catch_unwind(|| {
                with_mode(mode, || {
                    map_pieces(JOIN_HALF, (0..20).collect::<Vec<u32>>(), 3, 1, |part| {
                        assert!(part[0] != 13, "piece 13");
                        part[0]
                    })
                })
            });
            assert!(caught.is_err(), "{mode:?}");
        }
    }

    #[test]
    fn the_piece_sizes() {
        assert_eq!(piece(JOIN_THINK, 1000, 6), THINK_PIECE);
        assert_eq!(piece(JOIN_BUNDLES, 150, 6), 150_usize.div_ceil(6 * PIECES_PER_THREAD));
        assert_eq!(piece(JOIN_HALF, 0, 6), 1);
    }

    /// A micro-benchmark, not a server measure: 240 items, one in 40 of 2 ms and the rest of
    /// 40 us, on 6 threads: fixed round-robin chunks (the t-02 think) against shared pieces of
    /// 4 on scoped threads (t-04) and on the standing pool (t-05). Run with `cargo test
    /// --release -p sim --lib tick_pool::tests::micro -- --ignored --nocapture`.
    #[test]
    #[ignore = "a micro-benchmark: prints fixed chunks against shared pieces"]
    #[allow(clippy::print_stdout, reason = "a measure")]
    fn micro_benchmark_fixed_chunks_against_shared_pieces() {
        const ITEMS: usize = 240;
        const THREADS: usize = 6;
        const ROUNDS: usize = 40;
        // The standing pool as the sim makes it: five helpers next to the caller.
        let _ = pool(THREADS - 1);
        let cost = |item: usize| if item % 40 == 7 || item % 40 == 13 { 2_000 } else { 40 };
        let fixed = || {
            let mut parts: Vec<Vec<usize>> = (0..THREADS).map(|_| Vec::new()).collect();
            for item in 0..ITEMS {
                parts[item % THREADS].push(item);
            }
            std::thread::scope(|scope| {
                let handles: Vec<_> = parts
                    .into_iter()
                    .map(|part| {
                        scope.spawn(move || part.into_iter().map(|item| spin(cost(item))).sum::<u64>())
                    })
                    .collect();
                handles.into_iter().map(|handle| handle.join().expect("join")).sum::<u64>()
            })
        };
        let shared = |mode| {
            with_mode(mode, || {
                map_pieces(JOIN_THINK, (0..ITEMS).collect(), THREADS, THINK_PIECE, |part| {
                    part.into_iter().map(|item| spin(cost(item))).sum::<u64>()
                })
            })
            .into_iter()
            .sum::<u64>()
        };
        let scoped = || shared(Mode::Scoped);
        let standing = || shared(Mode::Standing);
        let mut times = [Vec::new(), Vec::new(), Vec::new()];
        for round in 0..ROUNDS {
            for (kind, run) in [
                (0, &fixed as &dyn Fn() -> u64),
                (1, &scoped),
                (2, &standing),
            ] {
                let started = Instant::now();
                std::hint::black_box(run());
                if round > 2 {
                    times[kind].push(started.elapsed());
                }
            }
        }
        let names = [
            "fixed round-robin chunks",
            "shared pieces of 4, scoped threads",
            "shared pieces of 4, standing pool",
        ];
        for (name, mut list) in names.into_iter().zip(times) {
            list.sort_unstable();
            println!(
                "micro-benchmark, {ITEMS} items (12 of 2 ms, rest 40 us), {THREADS} threads, {name}: median {:?}, worst {:?}",
                list[list.len() / 2],
                list[list.len() - 1]
            );
        }
    }

    /// A micro-benchmark, not a server measure: the cost of handing out a tiny job (6 threads,
    /// 24 pieces of almost nothing) on scoped threads against the standing pool, as `spawn`
    /// and `join` see it.
    #[test]
    #[ignore = "a micro-benchmark: prints the hand-out cost of the scoped threads and the pool"]
    #[allow(clippy::print_stdout, reason = "a measure")]
    fn micro_benchmark_hand_out_cost() {
        const ROUNDS: usize = 500;
        let _ = pool(5);
        for mode in SHARED {
            let mut list = Vec::with_capacity(ROUNDS);
            for _ in 0..ROUNDS {
                let started = Instant::now();
                std::hint::black_box(with_mode(mode, || {
                    map_pieces(JOIN_THINK, (0..24_u32).collect(), 6, 1, |part| part[0])
                }));
                list.push(started.elapsed());
            }
            list.sort_unstable();
            println!(
                "micro-benchmark, hand-out of 24 tiny pieces on 6 threads, {mode:?}: median {:?}, p99 {:?}",
                list[ROUNDS / 2],
                list[ROUNDS * 99 / 100]
            );
        }
    }
}
