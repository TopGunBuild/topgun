//! Interleaving searches of the sequence fence (`TG-WB-001`).
//!
//! The production kernel, [`SequenceFence`], runs here over shuttle's mutex
//! and atomic, so shuttle can switch tasks at every lock acquire, lock release
//! and atomic operation of the kernel. Writers, readers and a syncer model the
//! callers: a writer counts its commit before it resolves its sequence, as the
//! engine counts a commit before it returns and `settle_stored` resolves after
//! that; the syncer raises the durable count to the returned count it read.
//! The callers' own order is modelled here, not searched.
//!
//! Once every task has ended, each execution closes with one sync (`Counters`)
//! and one read. Each execution appends to an event log, and five oracles check
//! it at the end of the execution, computing what they expect only from the log's
//! reference events (never from the kernel's pending set or its state):
//!
//! - O1: no returned or published value is above a sequence assigned and not
//!   yet resolved at that point (the frontier is exclusive, so equal is fine).
//! - O2 (`Counters`): published values never decrease (O2a), and of two reads
//!   that do not overlap, the later one returns no less (O2b).
//! - O3 (`Counters`): a published `p` is covered by a durable point logged
//!   before it for every commit of a sequence below `p`.
//! - O4 (`Counters`): a returned value is at most the largest value published
//!   before it, so O3 covers what a caller gets and not only what the kernel
//!   keeps. It is sound at `ReadEnd`: a read's value is the one its own fence
//!   step logged, and that step precedes the read's end. Applying O3 at
//!   `ReadEnd` would be sound too but weaker: a sync that lands between the
//!   return and its record would excuse an uncovered value.
//! - O5: the closing read returns the number of assigned sequences, so a fence
//!   that is safe because it never moves is red. The closing sync covers every
//!   commit and no other task is left, so one read is enough even when a value
//!   is still held.
//!
//! Where shuttle can switch: before an atomic operation, and at a mutex's
//! acquire and again at its release. A log record is atomic with the shuttle
//! step before it only when no release lies between them. `AssignStart`,
//! `ResolveStart` and `ReadStart` precede the kernel call; `Committed` and
//! `Durable` follow their atomic directly; `Published` is logged under the
//! fence lock. `Assigned` and `ReadEnd` follow the kernel's last release, so
//! other tasks may run in between: that only exempts more in O1 and compares
//! fewer pairs in O2b, and no oracle uses the position of `Assigned`.
//!
//! The log lives in a thread-local slot: `Runner::run` runs every task of an
//! execution on the calling OS thread, so the slot is per test and per
//! execution. A runner that spawns threads (`PortfolioRunner`) must not be
//! used here. Shuttle does not see the log's mutex; it is never held across a
//! shuttle operation.
//!
//! Shuttle is sequentially consistent, so these searches check interleavings,
//! not memory orderings.

use std::collections::{BTreeSet, HashMap};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::time::Instant;

use shuttle::scheduler::{DfsScheduler, PctScheduler};
use shuttle::sync::atomic::{AtomicU64, Ordering::SeqCst};
use shuttle::sync::{Arc, Mutex};
use shuttle::{thread, Config, Runner};

use super::seq_fence::{FenceCounter, FenceLock, FenceState, FenceSync, SequenceFence};
use crate::storage::map_data_store::CommitDurability;

/// Bound of the exhaustive search. It finishes in about 8.7 k executions; a
/// count near this bound means the harness has yield points the kernel does
/// not, which is a modelling error, not a reason to raise it.
const DFS_BOUND: usize = 100_000;
/// The PCT search for two overlapping `watermark` calls; depth 4 is what
/// finds a stomped publication with every seed tried.
const COALESCER_SEED: u64 = 1;
const COALESCER_DEPTH: usize = 4;
/// At least ten times the iteration at which the stomped-publication mutant
/// first goes red with `COALESCER_SEED`, and at least 10 000.
const COALESCER_ITERS: usize = 10_000;
const WIDE_SEED: u64 = 1;
const WIDE_DEPTH: usize = 3;
const WIDE_ITERS: usize = 10_000;
/// Shuttle's default coroutine stack, enough for a debug build of this harness.
const STACK_SIZE: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Resolve {
    Stored,
    Retired,
}

// The task ids and the resolve kind are read only through `Debug`, in the log a
// violation prints.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
enum Event {
    AssignStart(usize),
    Assigned(usize, u64),
    ResolveStart(u64, Resolve),
    /// `(seq, index)`: `index` is the returned count after this commit.
    Committed(u64, u64),
    Durable(u64),
    Published(u64),
    ReadStart(usize),
    ReadEnd(usize, u64),
}

std::thread_local! {
    static LOG: std::sync::Mutex<Vec<Event>> = const { std::sync::Mutex::new(Vec::new()) };
}

fn record(event: Event) {
    LOG.with(|log| log.lock().expect("event log").push(event));
}

fn take_log() -> Vec<Event> {
    LOG.with(|log| std::mem::take(&mut *log.lock().expect("event log")))
}

/// The kernel over shuttle's primitives.
enum ShuttleFenceSync {}

impl FenceSync for ShuttleFenceSync {
    type Pending = Mutex<BTreeSet<u64>>;
    type Published = LoggedFence;
    type Counter = AtomicU64;
}

impl<T: Send> FenceLock<T> for Mutex<T> {
    fn new(value: T) -> Self {
        Mutex::new(value)
    }

    fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.lock().expect("no task panics under a fence lock"))
    }
}

/// A plain mutex that logs the published value after every fence step, while
/// it still holds the lock, so the record is atomic with the step.
struct LoggedFence(Mutex<FenceState>);

impl FenceLock<FenceState> for LoggedFence {
    fn new(value: FenceState) -> Self {
        Self(Mutex::new(value))
    }

    fn with<R>(&self, f: impl FnOnce(&mut FenceState) -> R) -> R {
        let mut fence = self.0.lock().expect("no task panics under a fence lock");
        let result = f(&mut fence);
        record(Event::Published(fence.published()));
        result
    }
}

impl FenceCounter for AtomicU64 {
    fn new(value: u64) -> Self {
        AtomicU64::new(value)
    }

    fn fetch_add_one(&self) -> u64 {
        self.fetch_add(1, SeqCst)
    }

    fn load(&self) -> u64 {
        AtomicU64::load(self, SeqCst)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// An inner store with commit counters (`EngineMapDataStore`).
    Counters,
    /// An inner store whose commits are durable on return: no counters.
    NoCounters,
}

/// The kernel and the inner store's commit counters, `returned` and
/// `durable`, as `EngineMapDataStore` keeps them.
struct Model {
    fence: SequenceFence<ShuttleFenceSync>,
    returned: AtomicU64,
    durable: AtomicU64,
    mode: Mode,
}

impl Model {
    fn new(mode: Mode) -> Self {
        Self {
            fence: SequenceFence::new(0),
            returned: AtomicU64::new(0),
            durable: AtomicU64::new(0),
            mode,
        }
    }

    /// `returned` first, then `durable`, as the engine store reads them.
    fn durability(&self) -> Option<CommitDurability> {
        match self.mode {
            Mode::NoCounters => None,
            Mode::Counters => {
                let returned = self.returned.load(SeqCst);
                let durable = self.durable.load(SeqCst);
                Some(CommitDurability { returned, durable })
            }
        }
    }

    fn assign(&self, task: usize) -> u64 {
        record(Event::AssignStart(task));
        let seq = self.fence.assign();
        record(Event::Assigned(task, seq));
        seq
    }

    fn commit(&self, seq: u64) {
        let index = self.returned.fetch_add(1, SeqCst) + 1;
        record(Event::Committed(seq, index));
    }

    fn resolve(&self, seq: u64, kind: Resolve) {
        record(Event::ResolveStart(seq, kind));
        self.fence.resolve(seq);
    }

    fn read(&self, read: usize) {
        record(Event::ReadStart(read));
        let watermark = self.fence.watermark(|| self.durability());
        record(Event::ReadEnd(read, watermark));
    }

    /// An engine sync: the returned count it began after becomes durable.
    fn sync(&self) {
        let returned = self.returned.load(SeqCst);
        let previous = self.durable.fetch_max(returned, SeqCst);
        record(Event::Durable(previous.max(returned)));
    }
}

/// Commits, then resolves.
fn writer(model: &Model, task: usize) {
    let seq = model.assign(task);
    model.commit(seq);
    model.resolve(seq, Resolve::Stored);
}

/// Two writes of one key: the second retires the first, which is resolved
/// with no commit; the second is then committed and resolved.
fn coalescing_writer(model: &Model, task: usize) {
    let first = model.assign(task);
    let second = model.assign(task);
    model.resolve(first, Resolve::Retired);
    model.commit(second);
    model.resolve(second, Resolve::Stored);
}

#[derive(Clone, Copy)]
struct Shape {
    writers: usize,
    coalescers: usize,
    readers: usize,
    reads: usize,
    syncs: usize,
}

const ONE_WRITER_ONE_READER: Shape = Shape {
    writers: 1,
    coalescers: 0,
    readers: 1,
    reads: 1,
    syncs: 0,
};
const COALESCER_TWO_READERS: Shape = Shape {
    writers: 0,
    coalescers: 1,
    readers: 2,
    reads: 1,
    syncs: 0,
};
const WRITERS_READERS_SYNCER: Shape = Shape {
    writers: 2,
    coalescers: 1,
    readers: 2,
    reads: 2,
    syncs: 2,
};

/// One execution: spawns the shape's tasks over a fresh model and log, joins
/// them, and checks the oracles over the log.
fn execution(mode: Mode, shape: Shape) -> impl Fn() + Send + Sync + 'static {
    move || {
        take_log();
        let model = Arc::new(Model::new(mode));
        let mut tasks = Vec::new();
        for task in 0..shape.writers + shape.coalescers {
            let model = Arc::clone(&model);
            tasks.push(thread::spawn(move || {
                if task < shape.writers {
                    writer(&model, task);
                } else {
                    coalescing_writer(&model, task);
                }
            }));
        }
        for reader in 0..shape.readers {
            let model = Arc::clone(&model);
            tasks.push(thread::spawn(move || {
                for read in 0..shape.reads {
                    model.read(reader * shape.reads + read);
                }
            }));
        }
        if shape.syncs > 0 {
            let model = Arc::clone(&model);
            tasks.push(thread::spawn(move || {
                for _ in 0..shape.syncs {
                    model.sync();
                }
            }));
        }
        for task in tasks {
            task.join().expect("a task panicked");
        }
        // Only this task is left, so these steps add no interleaving.
        if mode == Mode::Counters {
            model.sync();
        }
        model.read(shape.readers * shape.reads);
        check(mode, &take_log());
    }
}

fn violated(mode: Mode, log: &[Event], oracle: &str, detail: &str) -> ! {
    panic!("{oracle} violated ({mode:?}): {detail}\nlog: {log:?}")
}

fn check(mode: Mode, log: &[Event]) {
    let assigned: Vec<u64> = log
        .iter()
        .filter_map(|event| match *event {
            Event::Assigned(_, seq) => Some(seq),
            _ => None,
        })
        .collect();
    let resolve_starts: HashMap<u64, usize> = log
        .iter()
        .enumerate()
        .filter_map(|(at, event)| match *event {
            Event::ResolveStart(seq, _) => Some((seq, at)),
            _ => None,
        })
        .collect();

    // O1, at every returned value and every publication.
    for (at, event) in log.iter().enumerate() {
        let value = match *event {
            Event::ReadEnd(_, watermark) => watermark,
            Event::Published(published) => published,
            _ => continue,
        };
        for &seq in &assigned {
            let resolved_before = resolve_starts.get(&seq).is_some_and(|&start| start < at);
            if !resolved_before && value > seq {
                violated(
                    mode,
                    log,
                    "O1",
                    &format!("{event:?} at {at} is above sequence {seq}, not resolved there"),
                );
            }
        }
    }

    // O5: the closing read.
    let last_read = log.iter().rev().find_map(|event| match *event {
        Event::ReadEnd(_, watermark) => Some(watermark),
        _ => None,
    });
    if last_read != Some(assigned.len() as u64) {
        violated(
            mode,
            log,
            "O5",
            &format!(
                "the closing read returned {last_read:?} after {} assigns",
                assigned.len()
            ),
        );
    }
    if mode == Mode::Counters {
        check_publication(log);
    }
}

/// O2 to O4, over an inner store with commit counters.
fn check_publication(log: &[Event]) {
    // O2a: publication transitions, in lock order.
    let mut last_published = 0;
    for (at, event) in log.iter().enumerate() {
        if let Event::Published(published) = *event {
            if published < last_published {
                violated(
                    Mode::Counters,
                    log,
                    "O2a",
                    &format!("Published({published}) at {at} after Published({last_published})"),
                );
            }
            last_published = published;
        }
    }

    // O2b: of two reads that do not overlap, the later returns no less.
    let mut reads: HashMap<usize, (usize, usize, u64)> = HashMap::new();
    for (at, event) in log.iter().enumerate() {
        match *event {
            Event::ReadStart(read) => {
                reads.insert(read, (at, usize::MAX, 0));
            }
            Event::ReadEnd(read, watermark) => {
                let entry = reads.get_mut(&read).expect("a read ends after it starts");
                entry.1 = at;
                entry.2 = watermark;
            }
            _ => {}
        }
    }
    for (first, &(_, first_end, first_value)) in &reads {
        for (second, &(second_start, _, second_value)) in &reads {
            if first_end < second_start && first_value > second_value {
                violated(
                    Mode::Counters,
                    log,
                    "O2b",
                    &format!(
                        "read {first} returned {first_value}, \
                         the later read {second} {second_value}"
                    ),
                );
            }
        }
    }

    // O3: every commit below a publication is covered by a durable point
    // logged before it.
    let mut durable = 0;
    for (at, event) in log.iter().enumerate() {
        match *event {
            Event::Durable(point) => durable = durable.max(point),
            Event::Published(published) => {
                for committed in log {
                    if let Event::Committed(seq, index) = *committed {
                        if seq < published && index > durable {
                            violated(
                                Mode::Counters,
                                log,
                                "O3",
                                &format!(
                                    "Published({published}) at {at} covers {committed:?}, \
                                     but the durable point before it is {durable}"
                                ),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // O4: no read returns more than was published before it ended.
    let mut largest_published = 0;
    for (at, event) in log.iter().enumerate() {
        match *event {
            Event::Published(published) => largest_published = largest_published.max(published),
            Event::ReadEnd(_, watermark) if watermark > largest_published => violated(
                Mode::Counters,
                log,
                "O4",
                &format!(
                    "{event:?} at {at}, but the largest value published before it is \
                     {largest_published}"
                ),
            ),
            _ => {}
        }
    }
}

fn config() -> Config {
    let mut config = Config::new();
    config.stack_size = STACK_SIZE;
    config
}

/// Runs `search` in each mode, so a red mode does not hide the other one.
/// The first failure is re-raised with `resume_unwind`, which skips the panic
/// hook: a panic outside an execution would make shuttle's hook print the last
/// execution's schedule, which need not be a failing one.
fn search_each_mode(search: impl Fn(Mode)) {
    let mut red: Vec<_> = [Mode::Counters, Mode::NoCounters]
        .into_iter()
        .filter_map(|mode| {
            catch_unwind(AssertUnwindSafe(|| search(mode)))
                .err()
                .map(|panic| (mode, panic))
        })
        .collect();
    if !red.is_empty() {
        let modes: Vec<Mode> = red.iter().map(|(mode, _)| *mode).collect();
        eprintln!("the search went red in {modes:?}");
        resume_unwind(red.swap_remove(0).1);
    }
}

#[test]
fn seq_fence_exhaustive_one_writer_one_reader() {
    search_each_mode(|mode| {
        let started = Instant::now();
        let executions = Runner::new(DfsScheduler::new(Some(DFS_BOUND), false), config())
            .run(execution(mode, ONE_WRITER_ONE_READER));
        println!(
            "seq_fence DFS 1 writer 1 reader ({mode:?}): {executions} executions, {:.2} s",
            started.elapsed().as_secs_f64()
        );
        assert!(
            executions < DFS_BOUND,
            "the DFS stopped at its bound, so it is not exhaustive"
        );
    });
}

#[test]
fn seq_fence_pct_coalescer_two_readers() {
    let iterations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = {
        let iterations = std::sync::Arc::clone(&iterations);
        let body = execution(Mode::Counters, COALESCER_TWO_READERS);
        move || {
            iterations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            body();
        }
    };
    let started = Instant::now();
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        Runner::new(
            PctScheduler::new_from_seed(COALESCER_SEED, COALESCER_DEPTH, COALESCER_ITERS),
            config(),
        )
        .run(counted)
    }));
    let ran = iterations.load(std::sync::atomic::Ordering::Relaxed);
    if let Err(panic) = outcome {
        eprintln!("seq_fence PCT coalescer: red at iteration {ran} of {COALESCER_ITERS}");
        resume_unwind(panic);
    }
    println!(
        "seq_fence PCT coalescer 2 readers: {ran} iterations, {:.2} s",
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn seq_fence_pct_writers_readers_syncer() {
    search_each_mode(|mode| {
        let started = Instant::now();
        let iterations = Runner::new(
            PctScheduler::new_from_seed(WIDE_SEED, WIDE_DEPTH, WIDE_ITERS),
            config(),
        )
        .run(execution(mode, WRITERS_READERS_SYNCER));
        println!(
            "seq_fence PCT writers readers syncer ({mode:?}): {iterations} iterations, {:.2} s",
            started.elapsed().as_secs_f64()
        );
    });
}
