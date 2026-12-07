// SPDX-License-Identifier: AGPL-3.0-or-later
//! Undying (tail1): what is inside the ticks that run late. The mean tick was half the budget at
//! 25 players while 2 to 8 % of the ticks were late, so the late ones are a tail. With
//! `UNDYING_TAIL_TRACE=<file>` the loop writes one line for each late or long tick, the ticks
//! just before it, and one in 100 others: the gap since the last tick and the loop's work in it,
//! the tick's parts, the loop thread's CPU and run-queue wait (`/proc/thread-self/schedstat`),
//! the time it waited for the tick threads, and the counts that explain them. Without the
//! variable nothing is written; the counters cost an atomic add each.
//!
//! `UNDYING_CPUS_LOOP`, `UNDYING_CPUS_WORK`, `UNDYING_CPUS_PATH` and `UNDYING_CPUS_RUNTIME`
//! (lists such as `0` or `1-3`) pin the loop thread, the tick threads, the path search threads
//! and the runtime's threads; `UNDYING_PATH_NICE` (or `UNDYING_PATH_SEARCH_NICE`) lowers the path
//! search threads' priority.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Ticks kept to write before a late one.
const RING: usize = 6;
/// One in this many ticks is written when nothing is late.
const SAMPLE_EVERY: u64 = 100;
/// A trace file this large is rotated to `<file>.1`.
const ROTATE_BYTES: u64 = 100 * 1024 * 1024;
/// A tick whose own work is longer than this (microseconds) is written.
const LONG_WORK_US: u64 = 25_000;
/// A tick that starts this late (microseconds) is written.
const LATE_START_US: u64 = 16_667;

/// Nanoseconds the loop thread waited for the tick threads at the joins.
pub static JOIN_WAIT_NS: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds the loop thread spent starting tick threads.
pub static SPAWN_NS: AtomicU64 = AtomicU64::new(0);
/// Path search answers given to the mobs.
pub static PATHS_APPLIED: AtomicU64 = AtomicU64::new(0);
/// Mob cards drafted.
pub static CARDS: AtomicU64 = AtomicU64::new(0);
/// Awake mobs at the last mob tick.
pub static AWAKE: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds of the mob tick's parts ([`MOB_PART_NAMES`]).
pub static MOB_PARTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
/// Names of [`MOB_PARTS`].
pub const MOB_PART_NAMES: [&str; 8] = [
    "respawn", "wake", "answers", "select", "think", "apply", "aggro", "chase",
];
/// Nanoseconds of the gameplay part's groups ([`PLAY_PART_NAMES`]).
pub static PLAY_PARTS: [AtomicU64; PLAY_GROUPS] = [const { AtomicU64::new(0) }; PLAY_GROUPS];
/// Groups of the gameplay part (tail1: the old quest group split in eight).
pub const PLAY_GROUPS: usize = 13;
/// Names of [`PLAY_PARTS`].
pub const PLAY_PART_NAMES: [&str; PLAY_GROUPS] = [
    "trails", "swings", "tutorials", "quests", "objects", "events", "bosses", "dungeon", "scripts",
    "effects", "pvp", "players", "misc",
];

/// Nanoseconds since `started`.
pub fn nanos_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The loop thread waited for the tick threads since `started`.
/// Join waits by site ([`JOIN_SITES`]), since the last tick start.
pub static JOIN_SITE_NS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The sites of [`JOIN_SITE_NS`].
pub const JOIN_SITES: [&str; 4] = ["think", "cards", "bundles", "half"];
/// Site index: mob minds.
pub const JOIN_THINK: usize = 0;
/// Site index: mob cards.
pub const JOIN_CARDS: usize = 1;
/// Site index: bundles.
pub const JOIN_BUNDLES: usize = 2;
/// Site index: half-tick states.
pub const JOIN_HALF: usize = 3;

/// The loop thread waited for the tick threads of `site` since `started`.
pub fn join_wait(site: usize, started: Instant) {
    let nanos = nanos_since(started);
    JOIN_WAIT_NS.fetch_add(nanos, Ordering::Relaxed);
    if let Some(counter) = JOIN_SITE_NS.get(site) {
        counter.fetch_add(nanos, Ordering::Relaxed);
    }
}

/// The loop thread started tick threads since `started`.
pub fn spawned(started: Instant) {
    SPAWN_NS.fetch_add(nanos_since(started), Ordering::Relaxed);
}

/// The mob tick's part `name` took `nanos`.
pub fn mob_part(name: &str, nanos: u64) {
    if let Some(index) = MOB_PART_NAMES.iter().position(|known| *known == name) {
        MOB_PARTS[index].fetch_add(nanos, Ordering::Relaxed);
    }
}

/// Times the gameplay part's groups one after another.
pub struct PlayClock(Instant);

impl PlayClock {
    /// Starts at now.
    pub fn new() -> Self {
        Self(Instant::now())
    }

    /// Group `index` of [`PLAY_PART_NAMES`] ended now.
    pub fn part(&mut self, index: usize) {
        let now = Instant::now();
        let nanos = u64::try_from(now.duration_since(self.0).as_nanos()).unwrap_or(u64::MAX);
        if let Some(part) = PLAY_PARTS.get(index) {
            part.fetch_add(nanos, Ordering::Relaxed);
        }
        self.0 = now;
    }
}

impl Default for PlayClock {
    fn default() -> Self {
        Self::new()
    }
}

fn take(counter: &AtomicU64) -> u64 {
    counter.swap(0, Ordering::Relaxed)
}

// ---- thread placement ----

/// Which threads a pin is for.
#[derive(Debug, Clone, Copy)]
pub enum Role {
    /// The sim's loop thread.
    Loop,
    /// A tick thread (mob minds, cards, bundles, half-tick states).
    Work,
    /// A path search thread.
    Path,
    /// A thread of the async runtime.
    Runtime,
}

/// The CPU lists of the roles, read once.
fn cpus(role: Role) -> Option<&'static [usize]> {
    static LISTS: OnceLock<[Option<Vec<usize>>; 4]> = OnceLock::new();
    let lists = LISTS.get_or_init(|| {
        ["LOOP", "WORK", "PATH", "RUNTIME"]
            .map(|name| std::env::var(format!("UNDYING_CPUS_{name}")).ok().and_then(|v| cpu_list(&v)))
    });
    let index = match role {
        Role::Loop => 0,
        Role::Work => 1,
        Role::Path => 2,
        Role::Runtime => 3,
    };
    lists[index].as_deref()
}

/// A list such as `0,2-3`; `None` when empty or malformed.
fn cpu_list(text: &str) -> Option<Vec<usize>> {
    let mut out = Vec::new();
    for piece in text.split(',').map(str::trim).filter(|piece| !piece.is_empty()) {
        if let Some((from, to)) = piece.split_once('-') {
            let (from, to): (usize, usize) = (from.parse().ok()?, to.parse().ok()?);
            out.extend(from..=to);
        } else {
            out.push(piece.parse().ok()?);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Pins the calling thread as `role` when its list is set; the path threads also get
/// `UNDYING_PATH_NICE`.
pub fn pin(role: Role) {
    #[cfg(target_os = "linux")]
    {
        if let Some(list) = cpus(role) {
            let mut set = rustix::thread::CpuSet::new();
            for cpu in list {
                set.set(*cpu);
            }
            if let Err(error) = rustix::thread::sched_setaffinity(None, &set) {
                tracing::warn!(%error, ?role, "thread not pinned");
            }
        }
        if matches!(role, Role::Path) {
            static NICE: OnceLock<Option<i32>> = OnceLock::new();
            let nice = *NICE.get_or_init(|| {
                // Undying (t-08): `UNDYING_PATH_SEARCH_NICE` is the same knob.
                std::env::var("UNDYING_PATH_NICE")
                    .or_else(|_| std::env::var("UNDYING_PATH_SEARCH_NICE"))
                    .ok()
                    .and_then(|v| v.parse().ok())
            });
            if let Some(nice) = nice {
                let tid = rustix::thread::gettid();
                if let Err(error) = rustix::process::setpriority_process(Some(tid), nice) {
                    tracing::warn!(%error, "path thread priority not set");
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = cpus(role);
}

// ---- the loop thread's CPU ----

/// CPU and run-queue wait of the loop thread, nanoseconds.
#[derive(Debug, Clone, Copy, Default)]
struct Sched {
    cpu: u64,
    queued: u64,
}

/// Reads the loop thread's `schedstat`, kept open.
struct SchedFile(Option<std::fs::File>);

impl SchedFile {
    fn open() -> Self {
        Self(std::fs::File::open("/proc/thread-self/schedstat").ok())
    }

    fn read(&self) -> Sched {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt as _;
            let Some(file) = &self.0 else {
                return Sched::default();
            };
            let mut buf = [0_u8; 96];
            let Ok(len) = file.read_at(&mut buf, 0) else {
                return Sched::default();
            };
            let text = std::str::from_utf8(&buf[..len]).unwrap_or_default();
            let mut fields = text.split_whitespace().map(|f| f.parse::<u64>().unwrap_or(0));
            Sched {
                cpu: fields.next().unwrap_or(0),
                queued: fields.next().unwrap_or(0),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = &self.0;
            Sched::default()
        }
    }
}

// ---- the trace ----

/// What the loop did between two ticks, by count.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    /// Admits handled.
    pub admits: u32,
    /// Handoff offers and answers handled.
    pub handoffs: u32,
    /// Saves started.
    pub saves_started: u32,
    /// Saves that ended.
    pub saves_done: u32,
    /// Save rounds (every player).
    pub save_rounds: u32,
    /// Input batches.
    pub batches: u32,
    /// Inputs in them.
    pub inputs: u32,
    /// Ghost rounds of other sims.
    pub ghost_rounds: u32,
    /// Loop rounds (`select!` turns).
    pub rounds: u32,
}

/// One tick's line.
#[derive(Debug, Clone, Copy, Default)]
struct Record {
    tick: u64,
    at_ms: u64,
    unix_ms: u64,
    late_us: u64,
    missed: u64,
    gap_us: u64,
    prev_work_us: u64,
    /// Between the last tick's end and this start: wall, loop CPU, run-queue wait.
    between_us: u64,
    between_cpu_us: u64,
    between_queued_us: u64,
    between_join_us: u64,
    /// The loop parts in between (inputs, handoffs, ghosts, half, saves, admits), us.
    loop_parts: [u64; 6],
    counts: Counts,
    work_us: u64,
    world_us: u64,
    work_cpu_us: u64,
    work_queued_us: u64,
    join_us: u64,
    spawn_us: u64,
    join_sites_us: [u64; 3],
    parts_us: [u64; 5],
    mob_parts_us: [u64; 8],
    play_parts_us: [u64; PLAY_GROUPS],
    players: u64,
    awake: u64,
    paths: u64,
    cards: u64,
    messages: u64,
    members: u64,
    handoffs_out: u64,
    written: bool,
}

/// The state of the start of a tick, for [`TailTrace::tick_end`].
pub struct TickMark {
    started: Instant,
    sched: Sched,
    join_ns: u64,
    spawn_ns: u64,
}

/// What the end of a tick hands over.
#[derive(Debug, Clone, Copy, Default)]
pub struct TickFacts {
    /// The world tick's wall time, us.
    pub world_us: u64,
    /// Its parts (ghosts, mobs, gameplay, cards, bundles), us.
    pub parts_us: [u64; 5],
    /// Players in the world.
    pub players: u64,
    /// Messages of the tick.
    pub messages: u64,
    /// Bundle members.
    pub members: u64,
    /// Handoffs offered.
    pub handoffs_out: u64,
}

/// The tail trace of the loop thread; make it on the loop thread.
pub struct TailTrace {
    out: Option<std::sync::mpsc::Sender<String>>,
    sched: SchedFile,
    ring: VecDeque<Record>,
    ticks: u64,
    last_start: Option<Instant>,
    last_end: Option<(Instant, Sched, u64)>,
    last_work_us: u64,
    current: Record,
    every: u64,
    /// Counts since the last tick.
    pub counts: Counts,
}

impl Default for TailTrace {
    fn default() -> Self {
        Self::new()
    }
}

impl TailTrace {
    /// The trace; writes only with `UNDYING_TAIL_TRACE` set.
    pub fn new() -> Self {
        let out = std::env::var("UNDYING_TAIL_TRACE").ok().and_then(|path| {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|error| tracing::warn!(%error, %path, "tail trace off"))
                .ok()?;
            let (send, lines) = std::sync::mpsc::channel::<String>();
            let to = path.clone();
            std::thread::Builder::new()
                .name("tail-trace".to_owned())
                .spawn(move || write_lines(&to, file, &lines))
                .ok()?;
            tracing::info!(%path, "tail trace on");
            Some(send)
        });
        Self {
            out,
            sched: SchedFile::open(),
            ring: VecDeque::with_capacity(RING + 1),
            ticks: 0,
            last_start: None,
            last_end: None,
            last_work_us: 0,
            current: Record::default(),
            every: SAMPLE_EVERY,
            counts: Counts::default(),
        }
    }

    /// Whether lines are written.
    pub fn on(&self) -> bool {
        self.out.is_some()
    }

    /// A tick starts now, `late_us` after its deadline, with `missed` ticks skipped;
    /// `loop_parts` is the loop's busy time by part since the last tick.
    pub fn tick_start(&mut self, at_ms: u64, late_us: u64, missed: u64, loop_parts: [u64; 6]) -> Option<TickMark> {
        if self.out.is_none() {
            return None;
        }
        let started = Instant::now();
        let sched = self.sched.read();
        let join_ns = JOIN_WAIT_NS.load(Ordering::Relaxed);
        let spawn_ns = SPAWN_NS.load(Ordering::Relaxed);
        let unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0));
        let mut record = Record {
            tick: self.ticks,
            at_ms,
            unix_ms,
            late_us,
            missed,
            loop_parts,
            counts: std::mem::take(&mut self.counts),
            prev_work_us: self.last_work_us,
            ..Record::default()
        };
        if let Some(last) = self.last_start {
            record.gap_us = micros(started.duration_since(last).as_nanos());
        }
        if let Some((end, end_sched, end_join)) = self.last_end {
            record.between_us = micros(started.duration_since(end).as_nanos());
            record.between_cpu_us = sched.cpu.saturating_sub(end_sched.cpu) / 1_000;
            record.between_queued_us = sched.queued.saturating_sub(end_sched.queued) / 1_000;
            record.between_join_us = join_ns.saturating_sub(end_join) / 1_000;
        }
        self.ticks += 1;
        self.last_start = Some(started);
        self.current = record;
        // The parts of the last tick's work start from zero.
        for part in MOB_PARTS.iter().chain(PLAY_PARTS.iter()).chain(JOIN_SITE_NS.iter()) {
            part.store(0, Ordering::Relaxed);
        }
        take(&PATHS_APPLIED);
        take(&CARDS);
        Some(TickMark {
            started,
            sched,
            join_ns,
            spawn_ns,
        })
    }

    /// The tick of `mark` ended now.
    pub fn tick_end(&mut self, mark: TickMark, facts: TickFacts) {
        let Some(out) = &self.out else {
            return;
        };
        let now = Instant::now();
        let sched = self.sched.read();
        let join_ns = JOIN_WAIT_NS.load(Ordering::Relaxed);
        let mut record = self.current;
        record.work_us = micros(now.duration_since(mark.started).as_nanos());
        record.work_cpu_us = sched.cpu.saturating_sub(mark.sched.cpu) / 1_000;
        record.work_queued_us = sched.queued.saturating_sub(mark.sched.queued) / 1_000;
        record.join_us = join_ns.saturating_sub(mark.join_ns) / 1_000;
        record.spawn_us = SPAWN_NS.load(Ordering::Relaxed).saturating_sub(mark.spawn_ns) / 1_000;
        record.world_us = facts.world_us;
        record.parts_us = facts.parts_us;
        record.players = facts.players;
        record.messages = facts.messages;
        record.members = facts.members;
        record.handoffs_out = facts.handoffs_out;
        record.awake = AWAKE.load(Ordering::Relaxed);
        record.paths = PATHS_APPLIED.load(Ordering::Relaxed);
        record.cards = CARDS.load(Ordering::Relaxed);
        for (to, from) in record.mob_parts_us.iter_mut().zip(MOB_PARTS.iter()) {
            *to = from.load(Ordering::Relaxed) / 1_000;
        }
        for (to, from) in record.play_parts_us.iter_mut().zip(PLAY_PARTS.iter()) {
            *to = from.load(Ordering::Relaxed) / 1_000;
        }
        for (to, from) in record.join_sites_us.iter_mut().zip(JOIN_SITE_NS.iter()) {
            *to = from.load(Ordering::Relaxed) / 1_000;
        }
        self.last_work_us = record.work_us;
        self.last_end = Some((now, sched, join_ns));
        let flagged = record.missed > 0
            || record.work_us > LONG_WORK_US
            || record.late_us > LATE_START_US;
        let sampled = record.tick % self.every == 0;
        if flagged {
            // The ticks before it, not yet written, show the chain that led here.
            for earlier in self.ring.iter_mut().filter(|earlier| !earlier.written) {
                earlier.written = true;
                let _ = out.send(line(earlier, "pre"));
            }
        }
        if flagged || sampled {
            record.written = true;
            let _ = out.send(line(&record, if flagged { "late" } else { "sample" }));
        }
        self.ring.push_back(record);
        if self.ring.len() > RING {
            self.ring.pop_front();
        }
    }
}

/// Writes the lines to `path`; past [`ROTATE_BYTES`] the file becomes `<path>.1` (the older
/// `.1` goes) and a new one starts, so the trace holds at most about twice that.
fn write_lines(path: &str, file: std::fs::File, lines: &std::sync::mpsc::Receiver<String>) {
    let mut size = file.metadata().map_or(0, |meta| meta.len());
    let mut file = std::io::BufWriter::new(file);
    while let Ok(first) = lines.recv() {
        let mut next = Some(first);
        while let Some(line) = next {
            size += line.len() as u64;
            let _ = file.write_all(line.as_bytes());
            next = lines.try_recv().ok();
        }
        let _ = file.flush();
        if size >= ROTATE_BYTES {
            let _ = std::fs::rename(path, format!("{path}.1"));
            match std::fs::OpenOptions::new().create(true).append(true).open(path) {
                Ok(fresh) => {
                    file = std::io::BufWriter::new(fresh);
                    size = 0;
                }
                Err(_) => return,
            }
        }
    }
}

fn micros(nanos: u128) -> u64 {
    u64::try_from(nanos / 1_000).unwrap_or(u64::MAX)
}

/// One line: `kind tick=.. key=value ...`, times in microseconds.
fn line(record: &Record, kind: &str) -> String {
    let mut text = String::with_capacity(640);
    let r = record;
    let c = &r.counts;
    let _ = write!(
        text,
        "{kind} n={} t={} u={} late={} missed={} gap={} prev={} btw={} btw_cpu={} btw_q={} btw_join={}",
        r.tick, r.at_ms, r.unix_ms, r.late_us, r.missed, r.gap_us, r.prev_work_us, r.between_us,
        r.between_cpu_us, r.between_queued_us, r.between_join_us
    );
    for (name, value) in ["l_in", "l_hand", "l_ghost", "l_half", "l_save", "l_admit"]
        .iter()
        .zip(r.loop_parts)
    {
        let _ = write!(text, " {name}={value}");
    }
    let _ = write!(
        text,
        " work={} world={} cpu={} q={} join={} spawn={}",
        r.work_us, r.world_us, r.work_cpu_us, r.work_queued_us, r.join_us, r.spawn_us
    );
    for (name, value) in JOIN_SITES.iter().zip(r.join_sites_us) {
        let _ = write!(text, " j_{name}={value}");
    }
    for (name, value) in ["p_ghost", "p_mob", "p_play", "p_card", "p_bundle"]
        .iter()
        .zip(r.parts_us)
    {
        let _ = write!(text, " {name}={value}");
    }
    for (name, value) in MOB_PART_NAMES.iter().zip(r.mob_parts_us) {
        let _ = write!(text, " m_{name}={value}");
    }
    for (name, value) in PLAY_PART_NAMES.iter().zip(r.play_parts_us) {
        let _ = write!(text, " g_{name}={value}");
    }
    let _ = writeln!(
        text,
        " players={} awake={} paths={} cards={} msgs={} members={} hand_out={} admits={} hand_in={} \
         saves={} saved={} save_rounds={} batches={} inputs={} ghost_in={} rounds={}",
        r.players, r.awake, r.paths, r.cards, r.messages, r.members, r.handoffs_out, c.admits,
        c.handoffs, c.saves_started, c.saves_done, c.save_rounds, c.batches, c.inputs,
        c.ghost_rounds, c.rounds
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cpu_list_reads_ranges_and_single_cpus() {
        assert_eq!(cpu_list("0"), Some(vec![0]));
        assert_eq!(cpu_list("1-3"), Some(vec![1, 2, 3]));
        assert_eq!(cpu_list("0, 2-3"), Some(vec![0, 2, 3]));
        assert_eq!(cpu_list(""), None);
        assert_eq!(cpu_list("x"), None);
    }

    #[test]
    fn a_line_holds_every_part() {
        let text = line(&Record::default(), "late");
        assert!(text.starts_with("late n=0 "));
        assert!(text.contains(" m_think=0 ") && text.contains(" g_misc=0 "));
        assert!(text.ends_with(" rounds=0\n"));
    }
}
