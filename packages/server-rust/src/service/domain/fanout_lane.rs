//! Fan-out lanes: `SERVER_EVENT` and live-query delivery off the key writer
//! (TG-FAN-001).
//!
//! A write's fan-out entry is pushed, under its key's writer, onto one of `L`
//! bounded FIFOs, chosen by the key-writer stripe of `(map, key)`, so one key
//! always lands on one lane and the lane takes its entries in the order the
//! writer applied them. Each lane has one dedicated consumer OS thread that
//! runs the delivery the writer used to run itself.
//!
//! - **Admission.** Before its stamp and its apply, a write is refused with the
//!   transient `Overloaded` when its key already has `KEY_PENDING_BOUND`
//!   entries pending, or when it would be enqueued and its lane is at its
//!   entries or bytes bound. Admission only tests the counts; the enqueue is
//!   what raises them, and only the return of the entry's delivery lowers them.
//! - **Tickets and the fence.** Every admitted write holds a lane ticket from
//!   its admission until its entry is consumed or it is known not to be
//!   enqueued. `fence` resolves once every ticket taken before its call is given
//!   back, whatever is taken after: each lane keeps its outstanding tickets by
//!   sequence, and the fence's cut on a lane is the sequence the next ticket
//!   would get.
//! - **Panics.** Each entry is delivered under `catch_unwind`; a panic is
//!   counted, every connection holding a query on the entry's map loses an owed
//!   event (`fanout_failed`), and the lane goes on.
//! - **Threads.** The consumers are spawned at the first enqueue and hold the
//!   registry only by `Weak`. Dropping the registry signals them; they are
//!   never joined, since the last `Arc` of the registry may be dropped on a
//!   consumer thread itself.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Once, Weak};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tokio::sync::Notify;
use topgun_core::hlc::Timestamp;
use topgun_core::messages::ServerEventPayload;

use crate::network::connection::{ConnectionId, ConnectionRegistry, OwedLoss};
use crate::service::domain::crdt::broadcast_server_event;
use crate::service::domain::query::QueryRegistry;
use crate::service::operation::OperationError;
use crate::storage::key_writer::stripe_of;
use crate::storage::RecordStoreFactory;

/// Entries a lane holds (enqueued, delivery not yet returned) at which a write
/// that would be enqueued on it is refused.
pub const LANE_ENTRIES_BOUND: usize = 16_384;

/// Charge a lane holds at which a write that would be enqueued on it is
/// refused.
pub const LANE_BYTES_BOUND: u64 = 64 * 1024 * 1024;

/// Pending entries of one key at which a write of that key is refused, whether
/// or not its map has a receiver.
pub const KEY_PENDING_BOUND: u32 = 1024;

/// The most lanes a registry has.
const MAX_LANES: usize = 16;

/// How long an idle consumer waits before it refreshes its age gauge.
const IDLE_REFRESH: Duration = Duration::from_secs(1);

/// Entries a lane holds, enqueued and not yet delivered.
pub const LANE_ENTRIES_GAUGE: &str = "topgun_fanout_lane_entries";
/// The charge of the entries a lane holds.
pub const LANE_BYTES_GAUGE: &str = "topgun_fanout_lane_bytes";
/// Age of a lane's oldest queued entry.
pub const LANE_OLDEST_AGE_GAUGE: &str = "topgun_fanout_lane_oldest_entry_age_seconds";
/// Entries enqueued on a lane.
pub const LANE_ENTRIES_COUNTER: &str = "topgun_fanout_lane_entries_total";
/// Writes refused by a lane, by bound.
pub const LANE_REFUSALS_COUNTER: &str = "topgun_fanout_lane_refusals_total";
/// Entries whose delivery panicked.
pub const LANE_PANICS_COUNTER: &str = "topgun_fanout_lane_panics_total";
/// How long one fence waited.
pub const LANE_FENCE_WAIT_HISTOGRAM: &str = "topgun_fanout_lane_fence_wait_seconds";

/// Which bound refused a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalBound {
    /// The lane holds `LANE_ENTRIES_BOUND` entries.
    Entries,
    /// The lane holds `LANE_BYTES_BOUND` of charge.
    Bytes,
    /// The key has `KEY_PENDING_BOUND` pending entries.
    Key,
}

impl RefusalBound {
    const ALL: [Self; 3] = [Self::Entries, Self::Bytes, Self::Key];

    /// The `bound` label of the refusal counter.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Entries => "entries",
            Self::Bytes => "bytes",
            Self::Key => "key",
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Entries => 0,
            Self::Bytes => 1,
            Self::Key => 2,
        }
    }
}

/// One write's fan-out, waiting on its lane.
pub(crate) struct LaneEntry {
    payload: Arc<ServerEventPayload>,
    exclude: Option<ConnectionId>,
    /// The writing connection and the write's ack stamp, for a write its live
    /// queries confirm (TG-LIVE-008).
    confirm: Option<(ConnectionId, Timestamp)>,
    /// A replayed op's own-only entry (TG-LIVE-008 (c)): no `SERVER_EVENT`,
    /// and only `confirm`'s connection's live queries are visited.
    own_only: bool,
    connections: Arc<ConnectionRegistry>,
    /// Read at delivery, so a value whose TTL passes while it is queued is not
    /// delivered as live (TG-TTL-001).
    clock: Arc<RecordStoreFactory>,
    charge: u64,
    ticket: u64,
    enqueued_at: Instant,
}

/// A write's place in its lane's fence, from its admission until its entry is
/// consumed or it is known not to be enqueued. Dropped unconsumed — the apply
/// failed, nothing was to be enqueued, or a panic unwound — it is given back.
#[must_use]
pub(crate) struct LaneTicket {
    shared: Arc<Shared>,
    lane: usize,
    seq: u64,
    live: bool,
}

impl Drop for LaneTicket {
    fn drop(&mut self) {
        if self.live {
            self.shared.lanes[self.lane].give_back(self.seq);
        }
    }
}

struct LaneState {
    queue: VecDeque<LaneEntry>,
    /// Enqueued and not yet returned from delivery, the one being delivered
    /// included.
    entries: usize,
    charge: u64,
    /// map -> key -> pending entries; a key leaves when its count reaches 0.
    pending: HashMap<String, HashMap<String, u32>>,
    next_ticket: u64,
    outstanding: BTreeSet<u64>,
    #[cfg(any(test, feature = "simulation"))]
    parked: bool,
    /// Entries a parked lane may still take.
    #[cfg(any(test, feature = "simulation"))]
    budget: usize,
}

impl LaneState {
    fn pending_of(&self, map: &str, key: &str) -> u32 {
        self.pending
            .get(map)
            .and_then(|keys| keys.get(key))
            .copied()
            .unwrap_or(0)
    }

    fn take_ticket(&mut self) -> u64 {
        let seq = self.next_ticket;
        self.next_ticket += 1;
        self.outstanding.insert(seq);
        seq
    }

    /// Whether the consumer may take its next entry.
    #[allow(clippy::unused_self)]
    fn may_take(&self) -> bool {
        #[cfg(any(test, feature = "simulation"))]
        {
            !self.parked || self.budget > 0
        }
        #[cfg(not(any(test, feature = "simulation")))]
        {
            true
        }
    }

    /// Counts an entry the consumer took against a parked lane's budget.
    #[allow(clippy::unused_self)]
    fn took(&mut self) {
        #[cfg(any(test, feature = "simulation"))]
        if self.parked {
            self.budget -= 1;
        }
    }

    /// Whether every ticket below `cut` has been given back.
    fn passed(&self, cut: u64) -> bool {
        self.outstanding.first().is_none_or(|&first| first >= cut)
    }
}

struct LaneMetrics {
    entries: metrics::Gauge,
    bytes: metrics::Gauge,
    oldest_age: metrics::Gauge,
    enqueued: metrics::Counter,
    refusals: [metrics::Counter; 3],
    panics: metrics::Counter,
}

impl LaneMetrics {
    /// Registers every series of `lane` at zero.
    fn register(lane: usize) -> Self {
        let label = lane.to_string();
        let metrics = Self {
            entries: metrics::gauge!(LANE_ENTRIES_GAUGE, "lane" => label.clone()),
            bytes: metrics::gauge!(LANE_BYTES_GAUGE, "lane" => label.clone()),
            oldest_age: metrics::gauge!(LANE_OLDEST_AGE_GAUGE, "lane" => label.clone()),
            enqueued: metrics::counter!(LANE_ENTRIES_COUNTER, "lane" => label.clone()),
            refusals: RefusalBound::ALL.map(|bound| {
                metrics::counter!(
                    LANE_REFUSALS_COUNTER,
                    "lane" => label.clone(),
                    "bound" => bound.label()
                )
            }),
            panics: metrics::counter!(LANE_PANICS_COUNTER, "lane" => label),
        };
        metrics.entries.set(0.0);
        metrics.bytes.set(0.0);
        metrics.oldest_age.set(0.0);
        metrics.enqueued.increment(0);
        for counter in &metrics.refusals {
            counter.increment(0);
        }
        metrics.panics.increment(0);
        metrics
    }
}

struct Lane {
    state: Mutex<LaneState>,
    /// Wakes the consumer: an entry was enqueued, the lane was released, or the
    /// registry was dropped.
    wake: Condvar,
    fence: Notify,
    fence_waiters: AtomicUsize,
    metrics: LaneMetrics,
    refusals: [AtomicU64; 3],
    panics: AtomicU64,
}

impl Lane {
    fn new(index: usize) -> Self {
        Self {
            state: Mutex::new(LaneState {
                queue: VecDeque::new(),
                entries: 0,
                charge: 0,
                pending: HashMap::new(),
                next_ticket: 0,
                outstanding: BTreeSet::new(),
                #[cfg(any(test, feature = "simulation"))]
                parked: false,
                #[cfg(any(test, feature = "simulation"))]
                budget: 0,
            }),
            wake: Condvar::new(),
            fence: Notify::new(),
            fence_waiters: AtomicUsize::new(0),
            metrics: LaneMetrics::register(index),
            refusals: Default::default(),
            panics: AtomicU64::new(0),
        }
    }

    /// Waits until `done` holds for the lane state, re-checking whenever a
    /// ticket is given back or an entry settles.
    async fn wait_until(&self, done: impl Fn(&LaneState) -> bool) {
        // Counted for as long as this waits, also when the wait is dropped
        // (a subscribe cancelled by its timeout), so a give-back notifies only
        // while someone waits.
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        self.fence_waiters.fetch_add(1, Ordering::AcqRel);
        let _waiting = Waiting(&self.fence_waiters);
        loop {
            let notified = self.fence.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if done(&self.state.lock()) {
                return;
            }
            notified.await;
        }
    }

    fn give_back(&self, seq: u64) {
        self.state.lock().outstanding.remove(&seq);
        self.notify_fences();
    }

    fn notify_fences(&self) {
        if self.fence_waiters.load(Ordering::Acquire) > 0 {
            self.fence.notify_waiters();
        }
    }

    fn refuse(&self, bound: RefusalBound) -> OperationError {
        self.refusals[bound.index()].fetch_add(1, Ordering::Relaxed);
        self.metrics.refusals[bound.index()].increment(1);
        OperationError::Overloaded
    }

    fn publish(&self, state: &LaneState) {
        #[allow(clippy::cast_precision_loss)]
        {
            self.metrics.entries.set(state.entries as f64);
            self.metrics.bytes.set(state.charge as f64);
        }
    }

    fn publish_age(&self, state: &LaneState) {
        let age = state
            .queue
            .front()
            .map_or(0.0, |entry| entry.enqueued_at.elapsed().as_secs_f64());
        self.metrics.oldest_age.set(age);
    }

    /// Settles a delivered entry: its key's pending count, the lane's entries
    /// and charge, and its ticket. Runs after the delivery's last read of the
    /// subscription registry, under the lane lock an enqueue reads the pending
    /// count under, so an enqueue that sees the count fall also sees what the
    /// delivery read.
    fn settle(&self, entry: &LaneEntry) {
        {
            let mut state = self.state.lock();
            let map = entry.payload.map_name.as_str();
            if let Some(keys) = state.pending.get_mut(map) {
                if let Some(count) = keys.get_mut(entry.payload.key.as_str()) {
                    *count -= 1;
                    if *count == 0 {
                        keys.remove(entry.payload.key.as_str());
                    }
                }
                if keys.is_empty() {
                    state.pending.remove(map);
                }
            }
            state.entries -= 1;
            state.charge -= entry.charge;
            state.outstanding.remove(&entry.ticket);
            self.publish(&state);
        }
        self.notify_fences();
    }
}

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    /// The next `SERVER_EVENT` encode on this registry's lanes fails.
    fail_server_event_encode: std::sync::atomic::AtomicBool,
    /// The delivery of the next entry of this `(map, key)` panics.
    panic_on: Mutex<Option<(String, String)>>,
    /// Replaces `LANE_ENTRIES_BOUND` when non-zero.
    entries_bound: AtomicUsize,
    /// The spawn of this lane's consumer fails.
    fail_spawn_of: Mutex<Option<usize>>,
}

/// Counts the fences begun, so a test can release parked lanes once a
/// subscribe waits on them.
#[cfg(any(test, feature = "simulation"))]
#[derive(Default)]
struct FenceWatch {
    begun: AtomicUsize,
    notify: Notify,
}

struct Shared {
    lanes: Box<[Lane]>,
    closed: std::sync::atomic::AtomicBool,
    live_threads: Mutex<usize>,
    threads_exited: Condvar,
    #[cfg(test)]
    hooks: TestHooks,
    #[cfg(any(test, feature = "simulation"))]
    fences: FenceWatch,
}

impl Shared {
    // Reads the test override only in test builds.
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn entries_bound(&self) -> usize {
        #[cfg(test)]
        {
            let bound = self.hooks.entries_bound.load(Ordering::Relaxed);
            if bound != 0 {
                return bound;
            }
        }
        LANE_ENTRIES_BOUND
    }
}

/// The fan-out lanes of one `QueryRegistry`.
pub(crate) struct FanoutLanes {
    shared: Arc<Shared>,
    started: Once,
}

impl Drop for FanoutLanes {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        for lane in &*self.shared.lanes {
            // Under the lane lock, so a consumer between its check of `closed`
            // and its wait cannot miss the signal.
            let _state = lane.state.lock();
            lane.wake.notify_all();
        }
    }
}

impl FanoutLanes {
    /// `clamp(available_parallelism, 1, 16)` lanes, every series of each
    /// registered at zero.
    pub(crate) fn new() -> Self {
        let count = std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .clamp(1, MAX_LANES);
        describe_metrics();
        Self {
            shared: Arc::new(Shared {
                lanes: (0..count).map(Lane::new).collect(),
                closed: std::sync::atomic::AtomicBool::new(false),
                live_threads: Mutex::new(0),
                threads_exited: Condvar::new(),
                #[cfg(test)]
                hooks: TestHooks::default(),
                #[cfg(any(test, feature = "simulation"))]
                fences: FenceWatch::default(),
            }),
            started: Once::new(),
        }
    }

    /// The lane of `(map, key)`: its key-writer stripe, modulo the lane count,
    /// so one key always lands on one lane.
    pub(crate) fn lane_of(&self, map: &str, key: &str) -> usize {
        stripe_of(map, key) % self.shared.lanes.len()
    }

    /// Admits `n` writes of `(map, key)` at once, before any of them is
    /// stamped or applied, and takes one ticket for each; or refuses all of
    /// them, changing nothing. `subscribed` reads whether the map has a receiver,
    /// a query or a follower; it is read only when the key has no pending entry.
    pub(crate) fn admit(
        &self,
        map: &str,
        key: &str,
        n: usize,
        subscribed: impl FnOnce() -> bool,
    ) -> Result<Vec<LaneTicket>, OperationError> {
        let index = self.lane_of(map, key);
        let lane = &self.shared.lanes[index];
        let mut state = lane.state.lock();
        let pending = state.pending_of(map, key);
        if pending >= KEY_PENDING_BOUND {
            drop(state);
            return Err(lane.refuse(RefusalBound::Key));
        }
        if pending > 0 || subscribed() {
            let bound = if state.entries >= self.shared.entries_bound() {
                Some(RefusalBound::Entries)
            } else if state.charge >= LANE_BYTES_BOUND {
                Some(RefusalBound::Bytes)
            } else {
                None
            };
            if let Some(bound) = bound {
                drop(state);
                return Err(lane.refuse(bound));
            }
        }
        Ok((0..n)
            .map(|_| LaneTicket {
                shared: Arc::clone(&self.shared),
                lane: index,
                seq: state.take_ticket(),
                live: true,
            })
            .collect())
    }

    /// Enqueues an applied write's fan-out when its key has a pending entry
    /// (read first) or `subscribed` says its map has a receiver (for a replay's
    /// own-only entry: a query),
    /// consuming `ticket`; otherwise gives the ticket back. Never blocks and
    /// never refuses: admission already decided. Returns whether it enqueued.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enqueue(
        &self,
        registry: &Arc<QueryRegistry>,
        mut ticket: LaneTicket,
        payload: Arc<ServerEventPayload>,
        exclude: Option<ConnectionId>,
        confirm: Option<(ConnectionId, Timestamp)>,
        own_only: bool,
        connections: Arc<ConnectionRegistry>,
        clock: Arc<RecordStoreFactory>,
        subscribed: impl FnOnce() -> bool,
    ) -> bool {
        debug_assert_eq!(
            ticket.lane,
            self.lane_of(&payload.map_name, &payload.key),
            "a ticket is spent on the lane it was taken on"
        );
        let lane = &self.shared.lanes[ticket.lane];
        let mut state = lane.state.lock();
        if state.pending_of(&payload.map_name, &payload.key) == 0 {
            drop(state);
            if !subscribed() {
                return false;
            }
            state = lane.state.lock();
        }
        if !self.started.is_completed() {
            // Spawned outside the lane lock; the key's pending count cannot move
            // meanwhile, since this task holds the key's writer.
            drop(state);
            self.start(registry);
            state = lane.state.lock();
        }
        let charge = payload_charge(&payload);
        *state
            .pending
            .entry(payload.map_name.clone())
            .or_default()
            .entry(payload.key.clone())
            .or_insert(0) += 1;
        state.entries += 1;
        state.charge += charge;
        ticket.live = false;
        state.queue.push_back(LaneEntry {
            payload,
            exclude,
            confirm,
            own_only,
            connections,
            clock,
            charge,
            ticket: ticket.seq,
            enqueued_at: Instant::now(),
        });
        lane.publish(&state);
        lane.metrics.enqueued.increment(1);
        lane.wake.notify_one();
        true
    }

    /// Resolves once every ticket taken on any lane before the call has been
    /// given back, and does not wait for a ticket taken after it.
    pub(crate) async fn fence(&self) {
        let started = Instant::now();
        let cuts: Vec<u64> = self
            .shared
            .lanes
            .iter()
            .map(|lane| lane.state.lock().next_ticket)
            .collect();
        #[cfg(any(test, feature = "simulation"))]
        {
            self.shared.fences.begun.fetch_add(1, Ordering::SeqCst);
            self.shared.fences.notify.notify_waiters();
        }
        for (lane, cut) in self.shared.lanes.iter().zip(cuts) {
            lane.wait_until(|state| state.passed(cut)).await;
        }
        metrics::histogram!(LANE_FENCE_WAIT_HISTOGRAM).record(started.elapsed().as_secs_f64());
    }

    /// Spawns the consumers once, each holding `registry` by `Weak`. A spawn
    /// that fails stops the process: spawning again would give a lane whose
    /// consumer already runs a second one, and two consumers of one lane break
    /// its keys' order.
    fn start(&self, registry: &Arc<QueryRegistry>) {
        self.started.call_once(|| {
            for index in 0..self.shared.lanes.len() {
                let shared = Arc::clone(&self.shared);
                let registry = Arc::downgrade(registry);
                *self.shared.live_threads.lock() += 1;
                #[cfg(test)]
                let injected = *self.shared.hooks.fail_spawn_of.lock() == Some(index);
                #[cfg(not(test))]
                let injected = false;
                let spawned = if injected {
                    Err(std::io::Error::other("injected spawn failure"))
                } else {
                    std::thread::Builder::new()
                        .name(format!("topgun-fanout-{index}"))
                        .spawn(move || consume(&shared, index, &registry))
                        .map(drop)
                };
                if let Err(error) = spawned {
                    *self.shared.live_threads.lock() -= 1;
                    spawn_failed(index, &error);
                }
            }
        });
    }
}

/// Stops the process after a lane consumer could not be spawned: without it the
/// lane fills and refuses every write that needs it. In test builds it panics
/// instead, which poisons the `Once` of `start`, so the spawn is never retried.
fn spawn_failed(lane: usize, error: &std::io::Error) -> ! {
    tracing::error!(
        lane,
        %error,
        "fan-out fail-stop: a lane consumer could not be spawned, terminating process"
    );
    #[cfg(not(test))]
    std::process::abort();
    #[cfg(test)]
    panic!("cannot spawn the fan-out consumer of lane {lane}: {error}");
}

impl Default for FanoutLanes {
    fn default() -> Self {
        Self::new()
    }
}

fn describe_metrics() {
    metrics::describe_gauge!(
        LANE_ENTRIES_GAUGE,
        "Fan-out entries a lane holds, enqueued and not yet delivered"
    );
    metrics::describe_gauge!(
        LANE_BYTES_GAUGE,
        "The charge of the fan-out entries a lane holds"
    );
    metrics::describe_gauge!(
        LANE_OLDEST_AGE_GAUGE,
        "Age of the oldest queued fan-out entry of a lane"
    );
    metrics::describe_counter!(LANE_ENTRIES_COUNTER, "Fan-out entries enqueued on a lane");
    metrics::describe_counter!(
        LANE_REFUSALS_COUNTER,
        "Writes refused with 429 because their fan-out lane or key was at a bound"
    );
    metrics::describe_counter!(
        LANE_PANICS_COUNTER,
        "Fan-out entries whose delivery panicked; the map's query holders were disconnected"
    );
    metrics::describe_histogram!(
        LANE_FENCE_WAIT_HISTOGRAM,
        "How long a live subscribe waited for the fan-out lanes"
    );
}

/// A consumer: takes its lane's entries in order and delivers each, until the
/// registry is gone.
fn consume(shared: &Shared, index: usize, registry: &Weak<QueryRegistry>) {
    let lane = &shared.lanes[index];
    loop {
        let entry = {
            let mut state = lane.state.lock();
            loop {
                if shared.closed.load(Ordering::Acquire) {
                    break None;
                }
                if state.may_take() {
                    if let Some(entry) = state.queue.pop_front() {
                        state.took();
                        lane.publish_age(&state);
                        break Some(entry);
                    }
                }
                lane.publish_age(&state);
                lane.wake.wait_for(&mut state, IDLE_REFRESH);
            }
        };
        let Some(entry) = entry else { break };
        let Some(registry) = registry.upgrade() else {
            break;
        };
        deliver(shared, lane, &registry, &entry);
        // Dropped before the settle: if it is the registry's last `Arc`, its drop
        // runs here and signals this thread, which then exits.
        drop(registry);
        lane.settle(&entry);
    }
    let mut live = shared.live_threads.lock();
    *live -= 1;
    shared.threads_exited.notify_all();
}

/// Delivers one entry as the writer used to: `SERVER_EVENT`, then the live
/// queries. A `SERVER_EVENT` that cannot be encoded has already disconnected its
/// targets, and the live queries are still delivered. A replay's own-only entry
/// sends no `SERVER_EVENT` and reaches its connection's live queries only
/// (TG-LIVE-008 (c)). A panic is contained to the entry.
fn deliver(shared: &Shared, lane: &Lane, registry: &QueryRegistry, entry: &LaneEntry) {
    #[cfg(not(test))]
    let _ = shared;
    let payload = &*entry.payload;
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        #[cfg(test)]
        {
            let mut panic_on = shared.hooks.panic_on.lock();
            if panic_on
                .as_ref()
                .is_some_and(|(map, key)| *map == payload.map_name && *key == payload.key)
            {
                *panic_on = None;
                drop(panic_on);
                panic!("injected fan-out panic");
            }
        }
        let confirm = entry.confirm.as_ref().map(|(conn, stamp)| (*conn, stamp));
        let now = || entry.clock.now_ms();
        if let Some(confirm) = confirm.filter(|_| entry.own_only) {
            registry.deliver_own_confirm(
                &entry.connections,
                &payload.map_name,
                &payload.key,
                payload.record.as_ref(),
                confirm,
                now,
            );
        } else {
            let _ = broadcast_server_event(registry, &entry.connections, payload, entry.exclude);
            registry.deliver_mutation(
                &entry.connections,
                &payload.map_name,
                &payload.key,
                payload.record.as_ref(),
                confirm,
                now,
            );
        }
    }));
    if outcome.is_err() {
        lane.panics.fetch_add(1, Ordering::Relaxed);
        lane.metrics.panics.increment(1);
        tracing::error!(
            map = %payload.map_name,
            key = %payload.key,
            "a fan-out entry's delivery panicked; disconnecting the map's query holders"
        );
        for id in &registry.subscribers(&payload.map_name).connection_ids {
            if let Some(handle) = entry.connections.get(*id) {
                handle.owed_event_lost(OwedLoss::FanoutFailed);
            }
        }
    }
}

/// An entry's charge: a structural estimate of its value plus its key.
fn payload_charge(payload: &ServerEventPayload) -> u64 {
    let value = payload
        .record
        .as_ref()
        .and_then(|record| record.value.as_ref())
        .or(payload.or_record.as_ref().map(|record| &record.value));
    payload.key.len() as u64 + value.map_or(0, value_charge)
}

/// A structural size estimate of `value`: its scalars at their widest
/// msgpack encoding, its strings and binaries at their length plus a header.
fn value_charge(value: &rmpv::Value) -> u64 {
    match value {
        rmpv::Value::Nil | rmpv::Value::Boolean(_) => 1,
        rmpv::Value::Integer(_) | rmpv::Value::F64(_) => 9,
        rmpv::Value::F32(_) => 5,
        rmpv::Value::String(s) => 5 + s.as_bytes().len() as u64,
        rmpv::Value::Binary(b) => 5 + b.len() as u64,
        rmpv::Value::Ext(_, b) => 6 + b.len() as u64,
        rmpv::Value::Array(items) => 5 + items.iter().map(value_charge).sum::<u64>(),
        rmpv::Value::Map(pairs) => {
            5 + pairs
                .iter()
                .map(|(k, v)| value_charge(k) + value_charge(v))
                .sum::<u64>()
        }
    }
}

#[cfg(any(test, feature = "simulation"))]
impl FanoutLanes {
    /// Stops every consumer from taking its next entry; an entry being
    /// delivered finishes.
    pub(crate) fn park(&self) {
        for lane in &*self.shared.lanes {
            lane.state.lock().parked = true;
        }
    }

    /// Fences begun on these lanes so far.
    pub(crate) fn fences_begun(&self) -> usize {
        self.shared.fences.begun.load(Ordering::SeqCst)
    }

    /// Waits until `n` fences have begun on these lanes.
    pub(crate) async fn wait_fences_begun(&self, n: usize) {
        loop {
            let notified = self.shared.fences.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.fences_begun() >= n {
                return;
            }
            notified.await;
        }
    }

    /// Lets every consumer go on.
    pub(crate) fn release(&self) {
        for lane in &*self.shared.lanes {
            let mut state = lane.state.lock();
            state.parked = false;
            state.budget = 0;
            lane.wake.notify_all();
        }
    }
}

#[cfg(test)]
impl FanoutLanes {
    pub(crate) fn lane_count(&self) -> usize {
        self.shared.lanes.len()
    }

    /// The pending entries of `(map, key)`.
    pub(crate) fn pending(&self, map: &str, key: &str) -> u32 {
        self.shared.lanes[self.lane_of(map, key)]
            .state
            .lock()
            .pending_of(map, key)
    }

    /// The confirms of the queued entries of `(map, key)`, in queue order.
    pub(crate) fn queued_confirms(
        &self,
        map: &str,
        key: &str,
    ) -> Vec<Option<(ConnectionId, Timestamp)>> {
        self.shared.lanes[self.lane_of(map, key)]
            .state
            .lock()
            .queue
            .iter()
            .filter(|entry| entry.payload.map_name == map && entry.payload.key == key)
            .map(|entry| entry.confirm.clone())
            .collect()
    }

    /// The entries `lane` holds.
    pub(crate) fn entries(&self, lane: usize) -> usize {
        self.shared.lanes[lane].state.lock().entries
    }

    /// The tickets outstanding on `lane`.
    pub(crate) fn outstanding(&self, lane: usize) -> usize {
        self.shared.lanes[lane].state.lock().outstanding.len()
    }

    /// Refusals of `lane` at `bound`.
    pub(crate) fn refusals(&self, lane: usize, bound: RefusalBound) -> u64 {
        self.shared.lanes[lane].refusals[bound.index()].load(Ordering::Relaxed)
    }

    /// Panicked deliveries of `lane`.
    pub(crate) fn panics(&self, lane: usize) -> u64 {
        self.shared.lanes[lane].panics.load(Ordering::Relaxed)
    }

    /// `n` keys of `map`, none of them `key`, on `key`'s lane.
    pub(crate) fn keys_on_lane_of(&self, map: &str, key: &str, n: usize) -> Vec<String> {
        let lane = self.lane_of(map, key);
        (0..)
            .map(|i| format!("{key}-mate-{i}"))
            .filter(|candidate| self.lane_of(map, candidate) == lane)
            .take(n)
            .collect()
    }

    /// Lets the parked `lane` take `n` more entries.
    pub(crate) fn allow(&self, lane: usize, n: usize) {
        let lane = &self.shared.lanes[lane];
        lane.state.lock().budget += n;
        lane.wake.notify_all();
    }

    /// Waits until `lane` holds at most `entries` entries.
    pub(crate) async fn wait_entries_at_most(&self, lane: usize, entries: usize) {
        self.shared.lanes[lane]
            .wait_until(|state| state.entries <= entries)
            .await;
    }

    /// Takes a ticket on `lane` directly, as an admission would.
    pub(crate) fn test_ticket(&self, lane: usize) -> LaneTicket {
        LaneTicket {
            shared: Arc::clone(&self.shared),
            lane,
            seq: self.shared.lanes[lane].state.lock().take_ticket(),
            live: true,
        }
    }

    /// Makes the next `SERVER_EVENT` encode of these lanes fail.
    pub(crate) fn fail_next_server_event_encode(&self) {
        self.shared
            .hooks
            .fail_server_event_encode
            .store(true, Ordering::SeqCst);
    }

    /// Consumes the encode failure armed by `fail_next_server_event_encode`.
    pub(crate) fn take_server_event_encode_failure(&self) -> bool {
        self.shared
            .hooks
            .fail_server_event_encode
            .swap(false, Ordering::SeqCst)
    }

    /// Makes the delivery of the next entry of `(map, key)` panic.
    pub(crate) fn panic_on(&self, map: &str, key: &str) {
        *self.shared.hooks.panic_on.lock() = Some((map.to_string(), key.to_string()));
    }

    /// Makes the spawn of `lane`'s consumer fail.
    pub(crate) fn fail_spawn_of(&self, lane: usize) {
        *self.shared.hooks.fail_spawn_of.lock() = Some(lane);
    }

    /// Replaces the entries bound.
    pub(crate) fn set_entries_bound(&self, bound: usize) {
        self.shared
            .hooks
            .entries_bound
            .store(bound, Ordering::Relaxed);
    }

    /// A handle that outlives the registry and counts its live consumers.
    pub(crate) fn thread_watch(&self) -> ThreadWatch {
        ThreadWatch(Arc::clone(&self.shared))
    }
}

/// Counts the live consumers of one registry, after the registry is gone.
#[cfg(test)]
pub(crate) struct ThreadWatch(Arc<Shared>);

#[cfg(test)]
impl ThreadWatch {
    pub(crate) fn live(&self) -> usize {
        *self.0.live_threads.lock()
    }

    /// Waits up to `within` for every consumer to exit; returns how many are
    /// still alive.
    pub(crate) fn wait_exited(&self, within: Duration) -> usize {
        let deadline = Instant::now() + within;
        let mut live = self.0.live_threads.lock();
        while *live > 0 {
            if self
                .0
                .threads_exited
                .wait_until(&mut live, deadline)
                .timed_out()
            {
                break;
            }
        }
        *live
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;

    /// The rendered value of the series `name{labels}`.
    fn series(rendered: &str, name: &str, labels: &str) -> Option<String> {
        let prefix = format!("{name}{{{labels}}} ");
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(&prefix).map(str::to_string))
    }

    /// Every lane series is on the first scrape, at zero, before any write;
    /// the fence histogram appears with the first fence.
    #[test]
    fn every_lane_series_is_registered_at_zero_and_a_fence_is_observed() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let registry = metrics::with_local_recorder(&recorder, QueryRegistry::new);
        let rendered = handle.render();
        let lanes = registry.fanout_lanes().lane_count();
        assert!((1..=MAX_LANES).contains(&lanes), "{lanes} lanes");
        for lane in 0..lanes {
            let label = format!("lane=\"{lane}\"");
            for name in [
                LANE_ENTRIES_GAUGE,
                LANE_BYTES_GAUGE,
                LANE_OLDEST_AGE_GAUGE,
                LANE_ENTRIES_COUNTER,
                LANE_PANICS_COUNTER,
            ] {
                assert_eq!(
                    series(&rendered, name, &label).as_deref(),
                    Some("0"),
                    "{name}{{{label}}} at zero in:\n{rendered}"
                );
            }
            for bound in RefusalBound::ALL {
                let labels = format!("{label},bound=\"{}\"", bound.label());
                assert_eq!(
                    series(&rendered, LANE_REFUSALS_COUNTER, &labels).as_deref(),
                    Some("0"),
                    "{LANE_REFUSALS_COUNTER}{{{labels}}} at zero in:\n{rendered}"
                );
            }
        }
        assert!(
            !rendered.contains(LANE_FENCE_WAIT_HISTOGRAM),
            "the fence histogram appears with the first fence"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        metrics::with_local_recorder(&recorder, || rt.block_on(registry.fence_lanes()));
        let rendered = handle.render();
        assert!(
            rendered
                .lines()
                .any(|line| line == format!("{LANE_FENCE_WAIT_HISTOGRAM}_count 1")),
            "one fence observed:\n{rendered}"
        );
    }

    /// Writers that take a fresh ticket on every lane every millisecond and give
    /// the previous one back only after it (hand over hand) never let a lane's
    /// count of outstanding tickets reach zero, yet a fence resolves once the
    /// tickets taken before it are given back.
    #[test]
    fn the_fence_resolves_under_hand_over_hand_writers_on_every_lane() {
        let lanes = Arc::new(FanoutLanes::new());
        let count = lanes.lane_count();
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let writer = {
            let lanes = Arc::clone(&lanes);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut held: Vec<LaneTicket> = (0..count).map(|l| lanes.test_ticket(l)).collect();
                let _ = ready_tx.send(());
                while !stop.load(Ordering::Relaxed) {
                    for (lane, slot) in held.iter_mut().enumerate() {
                        // The fresh ticket is taken before the held one is dropped.
                        *slot = lanes.test_ticket(lane);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        ready_rx.recv().expect("the writer took its tickets");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        rt.block_on(async {
            for _ in 0..5 {
                assert!(
                    (0..count).all(|lane| lanes.outstanding(lane) > 0),
                    "every lane holds a ticket"
                );
                tokio::time::timeout(Duration::from_secs(1), lanes.fence())
                    .await
                    .expect("the fence resolves under sustained writers");
            }
        });
        stop.store(true, Ordering::Relaxed);
        writer.join().expect("writer");
    }

    /// A consumer that cannot be spawned stops the start for good: a second
    /// start spawns no lane again, so no lane ever has two consumers.
    #[test]
    fn a_failed_consumer_spawn_is_never_retried() {
        let registry = Arc::new(QueryRegistry::new());
        let lanes = registry.fanout_lanes();
        let failing = lanes.lane_count() - 1;
        lanes.fail_spawn_of(failing);
        let watch = lanes.thread_watch();
        let first = catch_unwind(AssertUnwindSafe(|| lanes.start(&registry)));
        assert!(first.is_err(), "the failed spawn stops the start");
        assert_eq!(
            watch.live(),
            failing,
            "the lanes before the failing one run"
        );
        *lanes.shared.hooks.fail_spawn_of.lock() = None;
        let second = catch_unwind(AssertUnwindSafe(|| lanes.start(&registry)));
        assert!(second.is_err(), "the start is not run again");
        assert_eq!(watch.live(), failing, "no lane got a second consumer");
        drop(registry);
        assert_eq!(watch.wait_exited(Duration::from_secs(1)), 0);
    }

    /// The charge of an entry is its value's structural estimate plus its key.
    #[test]
    fn the_charge_walks_the_value_and_adds_the_key() {
        let payload = ServerEventPayload {
            map_name: "m".to_string(),
            key: "key".to_string(),
            record: Some(topgun_core::LWWRecord {
                value: Some(rmpv::Value::Map(vec![(
                    rmpv::Value::from("a"),
                    rmpv::Value::from("xyz"),
                )])),
                timestamp: topgun_core::Timestamp {
                    millis: 1,
                    counter: 0,
                    node_id: String::new(),
                },
                ttl_ms: None,
            }),
            ..ServerEventPayload::default()
        };
        assert_eq!(payload_charge(&payload), 3 + 5 + (5 + 1) + (5 + 3));
        let remove = ServerEventPayload {
            map_name: "m".to_string(),
            key: "key".to_string(),
            ..ServerEventPayload::default()
        };
        assert_eq!(payload_charge(&remove), 3, "a remove is charged its key");
    }
}
