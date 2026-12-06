//! The keyed per-connection delta stage of live query updates (TG-LIVE-004).
//!
//! Every `QUERY_UPDATE` a client connection is owed goes through its stage
//! instead of straight into the outbound channel. The stage keeps one stream
//! per installed live query registration, keyed by the query id and the
//! registration's allocation. A stream holds at most one entry per row key: a
//! delta for a key that still has an undelivered entry is folded into it in
//! place ([`fold`]). Entries stay structured until they are pumped into the
//! channel, one entry per stream per turn, while the channel has more than a
//! quarter of its slots free; the reserved quarter is left to the frames that
//! do not go through the stage (acknowledgements, snapshots, map and search
//! events). The pump runs on every push, in the writer task before every await
//! of the queue, and when a re-snapshot's hold is released, never on a timer.
//!
//! The stage is bounded in entries and bytes. A push that takes it past
//! either bound discards the stream with the most entries, which is marked
//! for re-snapshot: a fresh `QUERY_RESP` of the same query id, built by the
//! query service from a [`ResnapshotRequest`]. From the mark until the
//! re-snapshot's close the stream drops every push, and from the mark until
//! the writer has written the re-snapshot's last byte the pump takes none of
//! its entries, so on the wire the re-snapshot precedes every later update.
//! The stages of all client connections also share a node budget; a push that
//! takes the node over it re-snapshots the connection with the most staged
//! bytes first, after it released its own stage.
//!
//! Lock order (TG-FAN-001): the stage lock is a leaf. Nothing is taken under
//! it but the channel's own `try_reserve` and the unbounded send of a
//! request; a buffer lock may be held when it is taken (`buffer < stage`), and
//! so may the node's shed mutex (`shed < stage`).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use indexmap::IndexMap;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use topgun_core::messages::base::ChangeEventType;

use super::connection::{encode_query_update, ConnectionId, OutboundMessage};
use crate::service::domain::query::QuerySubscription;

/// The most entries one connection's stage holds: twice the default
/// `max_query_records`.
pub const STAGE_MAX_ENTRIES: u64 = 20_000;

/// The most bytes one connection's stage is charged, in-flight re-snapshots
/// included.
pub const STAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// What an entry is charged besides its value's bytes.
pub const ENTRY_OVERHEAD: u64 = 128;

/// The bytes the stages of all client connections of a node are charged
/// together before the node sheds.
pub const NODE_STAGE_BUDGET: u64 = 1024 * 1024 * 1024;

/// Tombstones a stream keeps beyond its entries before it compacts its maps.
const TOMBSTONE_SLACK: u64 = 64;

/// Staged entries of every client connection of the node.
pub const STAGE_ENTRIES_GAUGE: &str = "topgun_live_stage_entries";
/// Staged bytes of every client connection of the node, in-flight
/// re-snapshots included.
pub const STAGE_BYTES_GAUGE: &str = "topgun_live_stage_bytes";
/// The age of the oldest staged entry of the node, sampled once a second.
pub const STAGE_AGE_GAUGE: &str = "topgun_live_stage_oldest_entry_age_seconds";
/// The fullest outbound channel of the node's client connections, sampled
/// once a second.
pub const QUEUE_DEPTH_GAUGE: &str = "topgun_outbound_queue_depth_max";
/// Deltas folded into a staged entry, by result.
pub const STAGE_FOLDS_COUNTER: &str = "topgun_live_stage_folds_total";
/// Re-snapshots of live queries, by outcome.
pub const RESNAPSHOTS_COUNTER: &str = "topgun_live_resnapshots_total";

/// Describes the stage's series and registers each at zero, so a scrape shows
/// them before the first live query.
pub fn register_stage_metrics() {
    metrics::describe_gauge!(STAGE_ENTRIES_GAUGE, "Live query deltas staged on the node");
    metrics::describe_gauge!(
        STAGE_BYTES_GAUGE,
        "Bytes charged to the node's delta stages, in-flight re-snapshots included"
    );
    metrics::describe_gauge!(
        STAGE_AGE_GAUGE,
        "Age of the node's oldest staged live query delta, sampled once a second"
    );
    metrics::describe_gauge!(
        QUEUE_DEPTH_GAUGE,
        "Occupancy of the fullest client outbound channel, sampled once a second"
    );
    metrics::describe_counter!(
        STAGE_FOLDS_COUNTER,
        "Live query deltas folded into a staged entry of the same key"
    );
    metrics::describe_counter!(
        RESNAPSHOTS_COUNTER,
        "Re-snapshots of live queries whose stage overflowed, by outcome"
    );
    metrics::gauge!(STAGE_ENTRIES_GAUGE).increment(0.0);
    metrics::gauge!(STAGE_BYTES_GAUGE).increment(0.0);
    metrics::gauge!(STAGE_AGE_GAUGE).set(0.0);
    metrics::gauge!(QUEUE_DEPTH_GAUGE).set(0.0);
    for result in ["replaced", "cancelled"] {
        metrics::counter!(STAGE_FOLDS_COUNTER, "result" => result).increment(0);
    }
    for outcome in [
        ResnapshotOutcome::Sent,
        ResnapshotOutcome::Overflow,
        ResnapshotOutcome::Abandoned,
    ] {
        metrics::counter!(RESNAPSHOTS_COUNTER, "outcome" => outcome.as_str()).increment(0);
    }
}

/// How a re-snapshot ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResnapshotOutcome {
    /// Its `QUERY_RESP` was sent.
    Sent,
    /// Its scan's buffer overflowed: the registration was removed and a coded
    /// `QUERY_SNAPSHOT_OVERFLOW` was sent instead.
    Overflow,
    /// It sent nothing: the registration was gone, the connection ended, or
    /// the snapshot could not be built.
    Abandoned,
}

impl ResnapshotOutcome {
    /// The `outcome` label of the re-snapshot counter.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Overflow => "overflow",
            Self::Abandoned => "abandoned",
        }
    }

    /// Counts one re-snapshot that ended this way.
    pub fn count(self) {
        metrics::counter!(RESNAPSHOTS_COUNTER, "outcome" => self.as_str()).increment(1);
    }
}

/// The stage's identity of an installed registration's stream, increasing
/// per stage: a re-registration of the same query id gets a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RegistrationId(pub u64);

/// A stream marked for re-snapshot, sent to the query service's request
/// drain. The registry finds a subscription by `(map, connection, query id)`;
/// `registration` tells whether the one it finds is the marked one.
#[derive(Debug)]
pub struct ResnapshotRequest {
    /// The connection that owns the registration.
    pub connection_id: ConnectionId,
    /// The registration's map.
    pub map_name: String,
    /// The registration's query id.
    pub query_id: String,
    /// The registration itself.
    pub registration: Weak<QuerySubscription>,
}

/// The result of folding a delta `new` into a staged entry `old` of the same
/// key: the change the client is sent instead of both, or `None` when the two
/// cancel out (the client never saw the row).
///
/// It is total over the nine pairs. With a client that upserts on ENTER and
/// UPDATE and removes on LEAVE, delivering the result leaves the same row as
/// delivering both.
#[must_use]
pub fn fold(old: &ChangeEventType, new: &ChangeEventType) -> Option<ChangeEventType> {
    match (old, new) {
        (ChangeEventType::ENTER, ChangeEventType::LEAVE) => None,
        (ChangeEventType::ENTER, _) => Some(ChangeEventType::ENTER),
        (_, ChangeEventType::LEAVE) => Some(ChangeEventType::LEAVE),
        _ => Some(ChangeEventType::UPDATE),
    }
}

/// What an LWW `SERVER_EVENT` does to a client's record of its key, which is
/// all the stage needs to fold it (TG-LIVE-004). OR-Map events never enter
/// the stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapEventKind {
    /// A `PUT` that carries a record: the client merges it.
    Put,
    /// A `REMOVE`: the client forgets the key, unless it has a pending put.
    Remove,
    /// A `PUT` without a record: the client applies nothing.
    Empty,
}

/// One encoded `SERVER_EVENT` of a map-event slot, shared by every
/// connection it is staged for.
struct MapFrame {
    remove: bool,
    bytes: Bytes,
}

/// The undelivered map events of one key: the last `PUT` and the last
/// `REMOVE` folded into it, in the order they arrived, so at most two frames,
/// of different kinds.
struct MapSlot {
    first: MapFrame,
    second: Option<MapFrame>,
    /// When the key's slot was staged; a fold keeps it.
    at: Instant,
}

/// The node's accounts of every client connection's stage.
#[derive(Debug)]
pub struct NodeStageBudget {
    entries: AtomicU64,
    bytes: AtomicU64,
    /// One shed at a time; a push that finds it taken does not wait.
    shed: Mutex<()>,
    max_entries: AtomicU64,
    max_bytes: AtomicU64,
    budget: AtomicU64,
}

impl Default for NodeStageBudget {
    fn default() -> Self {
        Self {
            entries: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            shed: Mutex::new(()),
            max_entries: AtomicU64::new(STAGE_MAX_ENTRIES),
            max_bytes: AtomicU64::new(STAGE_MAX_BYTES),
            budget: AtomicU64::new(NODE_STAGE_BUDGET),
        }
    }
}

impl NodeStageBudget {
    /// Staged entries of the node.
    #[must_use]
    pub fn entries(&self) -> u64 {
        self.entries.load(Ordering::Relaxed)
    }

    /// Bytes charged to the node's stages, in-flight re-snapshots included.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Whether the node's stages are charged more than the node budget.
    #[must_use]
    pub fn over_budget(&self) -> bool {
        self.bytes() > self.budget.load(Ordering::Relaxed)
    }

    /// Takes the shed mutex if no shed runs.
    pub(crate) fn try_shed(&self) -> Option<parking_lot::MutexGuard<'_, ()>> {
        self.shed.try_lock()
    }

    /// Overrides the per-connection bounds and the node budget.
    #[cfg(test)]
    pub fn set_limits(&self, max_entries: u64, max_bytes: u64, budget: u64) {
        self.max_entries.store(max_entries, Ordering::Relaxed);
        self.max_bytes.store(max_bytes, Ordering::Relaxed);
        self.budget.store(budget, Ordering::Relaxed);
    }

    /// Adds signed changes to the node sums and their gauges, exactly.
    fn add(&self, entries: i64, bytes: i64) {
        if entries != 0 {
            apply(&self.entries, entries);
            gauge_add(STAGE_ENTRIES_GAUGE, entries);
        }
        if bytes != 0 {
            apply(&self.bytes, bytes);
            gauge_add(STAGE_BYTES_GAUGE, bytes);
        }
    }
}

fn apply(counter: &AtomicU64, delta: i64) {
    if delta >= 0 {
        counter.fetch_add(delta.unsigned_abs(), Ordering::Relaxed);
    } else {
        counter.fetch_sub(delta.unsigned_abs(), Ordering::Relaxed);
    }
}

#[allow(clippy::cast_precision_loss)]
fn gauge_add(name: &'static str, delta: i64) {
    if delta >= 0 {
        metrics::gauge!(name).increment(delta as f64);
    } else {
        metrics::gauge!(name).decrement(delta.unsigned_abs() as f64);
    }
}

/// What an entry is charged.
fn charge_of(value: &Bytes) -> u64 {
    value.len() as u64 + ENTRY_OVERHEAD
}

#[allow(clippy::cast_possible_wrap)]
fn signed(n: u64) -> i64 {
    n as i64
}

/// One undelivered delta of a key.
struct Entry {
    change_type: ChangeEventType,
    value: Bytes,
    /// When the key's entry was staged; a fold keeps it.
    at: Instant,
}

/// The staged deltas of one registration.
// Its flags are independent states: a stream is marked and held at once
// from its mark until its re-snapshot's close.
#[allow(clippy::struct_excessive_bools)]
struct Stream {
    id: RegistrationId,
    query_id: String,
    map_name: String,
    registration: Weak<QuerySubscription>,
    /// Takes the inserts, oldest first.
    back: IndexMap<String, Option<Entry>>,
    /// Oldest last, so the pump `pop`s it; refilled from `back`, reversed,
    /// when it is empty. `None` is a cancelled entry, which is not counted.
    front: IndexMap<String, Option<Entry>>,
    tombstones: u64,
    entries: u64,
    charge: u64,
    /// Pushes are dropped: from the mark until the re-snapshot's close.
    marked: bool,
    /// Entries are kept but not pumped: from the mark until the
    /// re-snapshot's `QUERY_RESP` is written.
    held: bool,
    /// In the round-robin queue.
    ready: bool,
    /// In the stage's queue of marked streams waiting for their request.
    queued: bool,
}

/// What one change did to a stage's counts.
#[derive(Default)]
struct Change {
    entries: i64,
    query_bytes: i64,
    in_flight_bytes: i64,
}

impl Stream {
    fn new(id: RegistrationId, sub: &Arc<QuerySubscription>) -> Self {
        Self {
            id,
            query_id: sub.query_id.clone(),
            map_name: sub.map_name.clone(),
            registration: Arc::downgrade(sub),
            back: IndexMap::new(),
            front: IndexMap::new(),
            tombstones: 0,
            entries: 0,
            charge: 0,
            marked: false,
            held: false,
            ready: false,
            queued: false,
        }
    }

    fn is(&self, sub: &Arc<QuerySubscription>) -> bool {
        std::ptr::eq(self.registration.as_ptr(), Arc::as_ptr(sub)) && self.query_id == sub.query_id
    }

    /// Folds one delta of `key` in, in place when the key has a slot.
    fn fold_in(
        &mut self,
        key: &str,
        change_type: ChangeEventType,
        value: Bytes,
        change: &mut Change,
    ) {
        let slot = match self.front.get_mut(key) {
            Some(slot) => Some(slot),
            None => self.back.get_mut(key),
        };
        if let Some(slot) = slot {
            if let Some(old) = slot.as_mut() {
                let before = charge_of(&old.value);
                if let Some(folded) = fold(&old.change_type, &change_type) {
                    old.change_type = folded;
                    old.value = value;
                    let after = charge_of(&old.value);
                    self.charge = self.charge - before + after;
                    change.query_bytes += signed(after) - signed(before);
                    metrics::counter!(STAGE_FOLDS_COUNTER, "result" => "replaced").increment(1);
                } else {
                    // The slot stays as a tombstone, so cancelling is O(1).
                    *slot = None;
                    self.tombstones += 1;
                    self.entries -= 1;
                    self.charge -= before;
                    change.entries -= 1;
                    change.query_bytes -= signed(before);
                    metrics::counter!(STAGE_FOLDS_COUNTER, "result" => "cancelled").increment(1);
                }
            } else {
                // A cancelled key's slot: the new delta takes it as it is.
                let added = charge_of(&value);
                *slot = Some(Entry {
                    change_type,
                    value,
                    at: Instant::now(),
                });
                self.tombstones -= 1;
                self.entries += 1;
                self.charge += added;
                change.entries += 1;
                change.query_bytes += signed(added);
            }
        } else {
            let added = charge_of(&value);
            self.back.insert(
                key.to_string(),
                Some(Entry {
                    change_type,
                    value,
                    at: Instant::now(),
                }),
            );
            self.entries += 1;
            self.charge += added;
            change.entries += 1;
            change.query_bytes += signed(added);
        }
        if self.tombstones > self.entries + TOMBSTONE_SLACK {
            self.front.retain(|_, entry| entry.is_some());
            self.back.retain(|_, entry| entry.is_some());
            self.tombstones = 0;
        }
    }

    /// Takes the oldest entry.
    fn pop_oldest(&mut self) -> Option<(String, Entry)> {
        loop {
            if self.front.is_empty() {
                if self.back.is_empty() {
                    return None;
                }
                let before = self.back.len() as u64;
                self.back.retain(|_, entry| entry.is_some());
                self.tombstones -= before - self.back.len() as u64;
                self.back.reverse();
                std::mem::swap(&mut self.front, &mut self.back);
                continue;
            }
            match self.front.pop() {
                Some((key, Some(entry))) => {
                    self.entries -= 1;
                    self.charge -= charge_of(&entry.value);
                    return Some((key, entry));
                }
                Some((_, None)) => self.tombstones -= 1,
                None => return None,
            }
        }
    }

    /// Discards every entry.
    fn clear(&mut self, change: &mut Change) {
        change.entries -= signed(self.entries);
        change.query_bytes -= signed(self.charge);
        self.front.clear();
        self.back.clear();
        self.tombstones = 0;
        self.entries = 0;
        self.charge = 0;
    }

    /// When its oldest entry was staged.
    fn oldest(&self) -> Option<Instant> {
        let front = self.front.values().rev().find_map(Option::as_ref);
        front
            .or_else(|| self.back.values().find_map(Option::as_ref))
            .map(|entry| entry.at)
    }
}

/// The re-snapshot in flight on a connection, at most one.
struct InFlight {
    id: RegistrationId,
    /// Its registration's allocation, which its task reports the end of.
    allocation: usize,
    /// Its encoded size plus the entry overhead, from its close until it ends.
    charge: u64,
    /// Its `QUERY_RESP` is in the channel or being written.
    sent: bool,
}

struct Inner {
    streams: HashMap<RegistrationId, Stream>,
    /// A registration's allocation → its stream.
    by_allocation: HashMap<usize, RegistrationId>,
    /// Streams with entries to pump, round-robin.
    ready: VecDeque<RegistrationId>,
    /// Marked streams whose request waits for the in-flight re-snapshot to end.
    waiting: VecDeque<RegistrationId>,
    next_id: u64,
    entries: u64,
    /// The query streams' charge, in-flight re-snapshots not included.
    charge: u64,
    in_flight: Option<InFlight>,
}

fn allocation(sub: &Arc<QuerySubscription>) -> usize {
    Arc::as_ptr(sub).cast::<()>() as usize
}

impl Inner {
    fn find(&self, sub: &Arc<QuerySubscription>) -> Option<RegistrationId> {
        let id = *self.by_allocation.get(&allocation(sub))?;
        self.streams.get(&id).filter(|s| s.is(sub)).map(|s| s.id)
    }

    fn in_flight_charge(&self) -> u64 {
        self.in_flight.as_ref().map_or(0, |f| f.charge)
    }
}

/// One client connection's delta stage.
pub struct DeltaStage {
    connection_id: ConnectionId,
    /// Weak, so a writer that holds the stage does not keep its own queue
    /// open.
    tx: mpsc::WeakSender<OutboundMessage>,
    node: Arc<NodeStageBudget>,
    requests: mpsc::UnboundedSender<ResnapshotRequest>,
    /// The query streams' charge, read by a node shed without the lock.
    query_bytes: AtomicU64,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for DeltaStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeltaStage")
            .field("connection_id", &self.connection_id)
            .field("query_bytes", &self.query_bytes)
            .finish_non_exhaustive()
    }
}

impl DeltaStage {
    /// An empty stage of `connection_id`, whose channel is `tx`.
    #[must_use]
    pub fn new(
        connection_id: ConnectionId,
        tx: mpsc::WeakSender<OutboundMessage>,
        node: Arc<NodeStageBudget>,
        requests: mpsc::UnboundedSender<ResnapshotRequest>,
    ) -> Self {
        Self {
            connection_id,
            tx,
            node,
            requests,
            query_bytes: AtomicU64::new(0),
            inner: Mutex::new(Inner {
                streams: HashMap::new(),
                by_allocation: HashMap::new(),
                ready: VecDeque::new(),
                waiting: VecDeque::new(),
                next_id: 1,
                entries: 0,
                charge: 0,
                in_flight: None,
            }),
        }
    }

    /// Installs a stream for `sub`, live at once, and returns its id; a
    /// stream it already has is kept as it is.
    pub fn install(&self, sub: &Arc<QuerySubscription>) -> RegistrationId {
        let mut inner = self.inner.lock();
        Self::install_locked(&mut inner, sub)
    }

    fn install_locked(inner: &mut Inner, sub: &Arc<QuerySubscription>) -> RegistrationId {
        if let Some(id) = inner.find(sub) {
            return id;
        }
        let id = RegistrationId(inner.next_id);
        inner.next_id += 1;
        inner.by_allocation.insert(allocation(sub), id);
        inner.streams.insert(id, Stream::new(id, sub));
        id
    }

    /// Whether `sub` has a stream.
    #[must_use]
    pub fn has_stream(&self, sub: &Arc<QuerySubscription>) -> bool {
        self.inner.lock().find(sub).is_some()
    }

    /// Stages `deltas` of `sub` — `(key, change, value bytes)` — and pumps.
    /// Dropped when `sub` has no installed stream, when its stream is marked,
    /// or when the channel is closed. A push that takes the stage past a bound
    /// marks the stream with the most entries for re-snapshot.
    pub fn push<'a>(
        &self,
        tx: &mpsc::Sender<OutboundMessage>,
        sub: &Arc<QuerySubscription>,
        deltas: impl IntoIterator<Item = (&'a str, ChangeEventType, Bytes)>,
    ) {
        if tx.is_closed() {
            return;
        }
        let mut inner = self.inner.lock();
        let Some(id) = inner.find(sub) else {
            return;
        };
        let mut change = Change::default();
        {
            let Inner { streams, ready, .. } = &mut *inner;
            let Some(stream) = streams.get_mut(&id).filter(|s| !s.marked) else {
                return;
            };
            for (key, change_type, value) in deltas {
                stream.fold_in(key, change_type, value, &mut change);
            }
            if stream.entries > 0 && !stream.ready && !stream.held {
                stream.ready = true;
                ready.push_back(id);
            }
        }
        self.settle(&mut inner, &change);
        self.enforce_bounds(&mut inner);
        self.pump_locked(&mut inner, tx);
    }

    /// Marks `sub`'s stream for re-snapshot and discards its entries: a
    /// delta of it could not be encoded.
    pub fn mark(&self, sub: &Arc<QuerySubscription>) {
        let mut inner = self.inner.lock();
        if let Some(id) = inner.find(sub) {
            self.mark_locked(&mut inner, id);
        }
    }

    /// Discards the streams of `query_id`, on `map_name` or on any map: their
    /// registration was removed or replaced.
    pub fn discard(&self, map_name: Option<&str>, query_id: &str) {
        self.discard_where(|s| s.query_id == query_id && map_name.is_none_or(|m| s.map_name == m));
    }

    /// Discards `sub`'s stream: it was removed.
    pub fn discard_registration(&self, sub: &Arc<QuerySubscription>) {
        self.discard_where(|s| s.is(sub));
    }

    fn discard_where(&self, pred: impl Fn(&Stream) -> bool) {
        let mut inner = self.inner.lock();
        let ids: Vec<RegistrationId> = inner
            .streams
            .values()
            .filter(|s| pred(s))
            .map(|s| s.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let mut change = Change::default();
        for id in ids {
            if let Some(mut stream) = inner.streams.remove(&id) {
                stream.clear(&mut change);
                let key = stream.registration.as_ptr().cast::<()>() as usize;
                if inner.by_allocation.get(&key) == Some(&id) {
                    inner.by_allocation.remove(&key);
                }
            }
        }
        self.settle(&mut inner, &change);
    }

    /// Pumps with the stage's own channel handle: the writer's pump.
    pub fn pump(&self) {
        let Some(tx) = self.tx.upgrade() else {
            return;
        };
        self.pump_with(&tx);
    }

    /// Pumps into `tx`.
    pub fn pump_with(&self, tx: &mpsc::Sender<OutboundMessage>) {
        let mut inner = self.inner.lock();
        self.pump_locked(&mut inner, tx);
    }

    /// The re-snapshot's close: `sub`'s stream stops dropping pushes. Its
    /// entries stay held until [`release`](Self::release). Returns the
    /// stream's id, or `None` when `sub` has no stream: its registration was
    /// removed, and nothing is to be sent for it.
    pub fn end_drop(&self, sub: &Arc<QuerySubscription>) -> Option<RegistrationId> {
        let mut inner = self.inner.lock();
        let id = inner.find(sub)?;
        if let Some(stream) = inner.streams.get_mut(&id) {
            stream.marked = false;
        }
        Some(id)
    }

    /// The re-snapshot of `id`, charged `encoded` bytes, is in the channel:
    /// its charge counts until it ends.
    pub fn hold_until_written(&self, id: RegistrationId, encoded: usize) {
        let mut inner = self.inner.lock();
        let cost = encoded as u64 + ENTRY_OVERHEAD;
        // Only the re-snapshot whose request is in flight can close.
        let Some(f) = inner.in_flight.as_mut().filter(|f| f.id == id) else {
            debug_assert!(false, "a re-snapshot closed with no request in flight");
            return;
        };
        f.sent = true;
        let previous = std::mem::replace(&mut f.charge, cost);
        let change = Change {
            in_flight_bytes: signed(cost) - signed(previous),
            ..Change::default()
        };
        self.settle(&mut inner, &change);
        self.enforce_bounds(&mut inner);
    }

    /// The writer wrote the last byte of `id`'s re-snapshot: it ends, the
    /// stream's entries are pumped again, and the next waiting request is
    /// sent.
    pub fn release(&self, id: RegistrationId) {
        let tx = self.tx.upgrade();
        let mut inner = self.inner.lock();
        if inner
            .in_flight
            .as_ref()
            .is_some_and(|f| f.id == id && f.sent)
        {
            self.end_in_flight(&mut inner, tx.as_ref());
        }
    }

    /// The re-snapshot task of `registration` ended without sending a
    /// `QUERY_RESP`.
    pub fn resnapshot_ended(&self, registration: *const QuerySubscription) {
        let tx = self.tx.upgrade();
        let mut inner = self.inner.lock();
        if inner
            .in_flight
            .as_ref()
            .is_some_and(|f| !f.sent && f.allocation == registration.cast::<()>() as usize)
        {
            self.end_in_flight(&mut inner, tx.as_ref());
        }
    }

    /// A node shed's step on this stage: every stream that holds entries is
    /// marked for re-snapshot and its entries are discarded.
    pub fn shed(&self) {
        let mut inner = self.inner.lock();
        let ids: Vec<RegistrationId> = inner
            .streams
            .values()
            .filter(|s| s.entries > 0)
            .map(|s| s.id)
            .collect();
        for id in ids {
            self.mark_locked(&mut inner, id);
        }
    }

    /// The query streams' charge, without the lock.
    #[must_use]
    pub fn query_bytes(&self) -> u64 {
        self.query_bytes.load(Ordering::Relaxed)
    }

    /// Staged entries.
    #[must_use]
    pub fn entries(&self) -> u64 {
        self.inner.lock().entries
    }

    /// The charge: the query streams' and the in-flight re-snapshot's.
    #[must_use]
    pub fn charge(&self) -> u64 {
        let inner = self.inner.lock();
        inner.charge + inner.in_flight_charge()
    }

    /// Whether `sub`'s stream is marked for re-snapshot.
    #[must_use]
    pub fn is_marked(&self, sub: &Arc<QuerySubscription>) -> bool {
        let inner = self.inner.lock();
        inner
            .find(sub)
            .and_then(|id| inner.streams.get(&id))
            .is_some_and(|s| s.marked)
    }

    /// The age of the oldest staged entry.
    #[must_use]
    pub fn oldest_entry_age(&self) -> Option<Duration> {
        let inner = self.inner.lock();
        let oldest = inner.streams.values().filter_map(Stream::oldest).min()?;
        Some(oldest.elapsed())
    }

    fn settle(&self, inner: &mut Inner, change: &Change) {
        apply_signed(&mut inner.entries, change.entries);
        apply_signed(&mut inner.charge, change.query_bytes);
        self.query_bytes.store(inner.charge, Ordering::Relaxed);
        self.node
            .add(change.entries, change.query_bytes + change.in_flight_bytes);
    }

    fn enforce_bounds(&self, inner: &mut Inner) {
        let max_entries = self.node.max_entries.load(Ordering::Relaxed);
        let max_bytes = self.node.max_bytes.load(Ordering::Relaxed);
        while inner.entries > max_entries || inner.charge + inner.in_flight_charge() > max_bytes {
            let victim = inner
                .streams
                .values()
                .filter(|s| s.entries > 0)
                .max_by(|a, b| a.entries.cmp(&b.entries).then(b.id.cmp(&a.id)))
                .map(|s| s.id);
            let Some(victim) = victim else {
                break;
            };
            self.mark_locked(inner, victim);
        }
    }

    fn mark_locked(&self, inner: &mut Inner, id: RegistrationId) {
        let mut change = Change::default();
        let Some(stream) = inner.streams.get_mut(&id) else {
            return;
        };
        stream.clear(&mut change);
        stream.marked = true;
        stream.held = true;
        let queued = stream.queued;
        self.settle(inner, &change);
        match &inner.in_flight {
            None => self.send_request(inner, id),
            // Its own re-snapshot is running and drops its pushes already.
            Some(f) if f.id == id && !f.sent => {}
            // Sent when the in-flight re-snapshot ends.
            Some(_) => {
                if !queued {
                    if let Some(stream) = inner.streams.get_mut(&id) {
                        stream.queued = true;
                    }
                    inner.waiting.push_back(id);
                }
            }
        }
    }

    fn send_request(&self, inner: &mut Inner, id: RegistrationId) {
        let Some(stream) = inner.streams.get(&id) else {
            return;
        };
        inner.in_flight = Some(InFlight {
            id,
            allocation: stream.registration.as_ptr().cast::<()>() as usize,
            charge: 0,
            sent: false,
        });
        let _ = self.requests.send(ResnapshotRequest {
            connection_id: self.connection_id,
            map_name: stream.map_name.clone(),
            query_id: stream.query_id.clone(),
            registration: stream.registration.clone(),
        });
    }

    fn end_in_flight(&self, inner: &mut Inner, tx: Option<&mpsc::Sender<OutboundMessage>>) {
        let Some(done) = inner.in_flight.take() else {
            return;
        };
        let change = Change {
            in_flight_bytes: -signed(done.charge),
            ..Change::default()
        };
        self.settle(inner, &change);
        {
            let Inner { streams, ready, .. } = &mut *inner;
            if let Some(stream) = streams.get_mut(&done.id) {
                if done.sent && !stream.marked {
                    stream.held = false;
                    if stream.entries > 0 && !stream.ready {
                        stream.ready = true;
                        ready.push_back(stream.id);
                    }
                }
            }
        }
        while let Some(next) = inner.waiting.pop_front() {
            let Some(stream) = inner.streams.get_mut(&next) else {
                continue;
            };
            stream.queued = false;
            if stream.marked {
                self.send_request(inner, next);
                break;
            }
        }
        if let Some(tx) = tx {
            self.pump_locked(inner, tx);
        }
    }

    fn pump_locked(&self, inner: &mut Inner, tx: &mpsc::Sender<OutboundMessage>) {
        let reserve = tx.max_capacity() / 4;
        let mut change = Change::default();
        {
            let Inner { streams, ready, .. } = &mut *inner;
            while tx.capacity() > reserve {
                let Some(id) = ready.pop_front() else {
                    break;
                };
                let Some(stream) = streams.get_mut(&id) else {
                    continue;
                };
                stream.ready = false;
                if stream.held {
                    continue;
                }
                let Ok(permit) = tx.try_reserve() else {
                    stream.ready = true;
                    ready.push_front(id);
                    break;
                };
                let Some((key, entry)) = stream.pop_oldest() else {
                    continue;
                };
                change.entries -= 1;
                change.query_bytes -= signed(charge_of(&entry.value));
                if stream.entries > 0 {
                    stream.ready = true;
                    ready.push_back(id);
                }
                permit.send(OutboundMessage::Binary(encode_query_update(
                    &stream.query_id,
                    &key,
                    &entry.value,
                    &entry.change_type,
                )));
            }
        }
        self.settle(inner, &change);
    }
}

fn apply_signed(value: &mut u64, delta: i64) {
    if delta >= 0 {
        *value += delta.unsigned_abs();
    } else {
        *value -= delta.unsigned_abs();
    }
}

impl Drop for DeltaStage {
    fn drop(&mut self) {
        let inner = self.inner.get_mut();
        self.node.add(
            -signed(inner.entries),
            -signed(inner.charge + inner.in_flight_charge()),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;
    use topgun_core::messages::base::Query;
    use topgun_core::messages::Message;

    use super::*;
    use crate::network::config::ConnectionConfig;
    use crate::network::connection::{ConnectionKind, ConnectionRegistry};
    use crate::query::delta_buffer::DeltaBuffer;
    use crate::query::window::LiveWindow;

    type Rx = mpsc::Receiver<OutboundMessage>;
    type Requests = mpsc::UnboundedReceiver<ResnapshotRequest>;

    fn sub(query_id: &str) -> Arc<QuerySubscription> {
        Arc::new(QuerySubscription {
            query_id: query_id.to_string(),
            connection_id: ConnectionId(1),
            map_name: "m".to_string(),
            query: Query::default(),
            live_window: Arc::new(LiveWindow::new(Vec::new(), None)),
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(4)),
        })
    }

    /// A stage over a channel of `capacity`, with its own node accounts.
    fn stage(capacity: usize) -> (DeltaStage, mpsc::Sender<OutboundMessage>, Rx, Requests) {
        let (tx, rx) = mpsc::channel(capacity);
        let (requests_tx, requests) = mpsc::unbounded_channel();
        let stage = DeltaStage::new(ConnectionId(1), tx.downgrade(), Arc::default(), requests_tx);
        (stage, tx, rx, requests)
    }

    fn value(n: i64) -> Bytes {
        Bytes::from(rmp_serde::to_vec_named(&rmpv::Value::from(n)).expect("encodes"))
    }

    fn nil() -> Bytes {
        Bytes::from_static(&[0xc0])
    }

    /// Fills `tx`'s channel up to `n` messages with `Close` frames.
    fn fill(tx: &mpsc::Sender<OutboundMessage>, n: usize) {
        for _ in 0..n {
            tx.try_send(OutboundMessage::Close(None)).expect("a slot");
        }
    }

    /// The `QUERY_UPDATE`s on `rx`, fillers skipped.
    fn updates(rx: &mut Rx) -> Vec<(String, String, ChangeEventType)> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Some(Message::QueryUpdate { payload }) = msg
                .payload()
                .map(|b| rmp_serde::from_slice(b).expect("decodes"))
            {
                out.push((payload.query_id, payload.key, payload.change_type));
            }
        }
        out
    }

    #[test]
    fn the_fold_table_is_total() {
        use ChangeEventType::{ENTER, LEAVE, UPDATE};
        let table = [
            (ENTER, ENTER, Some(ENTER)),
            (ENTER, UPDATE, Some(ENTER)),
            (ENTER, LEAVE, None),
            (UPDATE, ENTER, Some(UPDATE)),
            (UPDATE, UPDATE, Some(UPDATE)),
            (UPDATE, LEAVE, Some(LEAVE)),
            (LEAVE, ENTER, Some(UPDATE)),
            (LEAVE, UPDATE, Some(UPDATE)),
            (LEAVE, LEAVE, Some(LEAVE)),
        ];
        for (old, new, folded) in table {
            assert_eq!(fold(&old, &new), folded, "{old:?} + {new:?}");
        }
    }

    /// The client model: ENTER and UPDATE upsert, LEAVE removes; a delta the
    /// client could not have been sent in that state is an error.
    fn apply_to_client(
        client: &mut HashMap<String, rmpv::Value>,
        key: String,
        change: &ChangeEventType,
        value: rmpv::Value,
    ) -> Result<(), String> {
        let held = client.contains_key(&key);
        match change {
            ChangeEventType::ENTER if held => return Err(format!("ENTER of a held {key}")),
            ChangeEventType::UPDATE | ChangeEventType::LEAVE if !held => {
                return Err(format!("{change:?} of an absent {key}"))
            }
            _ => {}
        }
        if matches!(change, ChangeEventType::LEAVE) {
            client.remove(&key);
        } else {
            client.insert(key, value);
        }
        Ok(())
    }

    fn take_frame(
        msg: &OutboundMessage,
        client: &mut HashMap<String, rmpv::Value>,
    ) -> Result<(), String> {
        let Some(bytes) = msg.payload() else {
            return Ok(());
        };
        let Message::QueryUpdate { payload } = rmp_serde::from_slice(bytes).expect("decodes")
        else {
            return Err("not a QUERY_UPDATE".to_string());
        };
        apply_to_client(client, payload.key, &payload.change_type, payload.value)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2_000))]

        /// For any sequence of a window's deltas and any interleaving of
        /// reads, the folded delivery leaves the client at the rows the
        /// unfolded one does, and never sends a delta the client's state
        /// could not have been sent.
        #[test]
        fn folded_delivery_leaves_the_client_at_the_unfolded_rows(
            ops in proptest::collection::vec((0u8..4, any::<bool>(), 0usize..3), 1..200)
        ) {
            let (stage, tx, mut rx, _requests) = stage(4);
            let s = sub("q");
            stage.install(&s);
            let mut server: HashMap<String, i64> = HashMap::new();
            let mut unfolded: HashMap<String, rmpv::Value> = HashMap::new();
            let mut folded: HashMap<String, rmpv::Value> = HashMap::new();
            for (n, (k, present, reads)) in ops.into_iter().enumerate() {
                let key = format!("k{k}");
                let n = i64::try_from(n).expect("fits");
                let change = match (server.contains_key(&key), present) {
                    (false, true) => Some(ChangeEventType::ENTER),
                    (true, true) => Some(ChangeEventType::UPDATE),
                    (true, false) => Some(ChangeEventType::LEAVE),
                    (false, false) => None,
                };
                if let Some(change) = change {
                    let bytes = if matches!(change, ChangeEventType::LEAVE) {
                        server.remove(&key);
                        nil()
                    } else {
                        server.insert(key.clone(), n);
                        value(n)
                    };
                    let v = if matches!(change, ChangeEventType::LEAVE) {
                        rmpv::Value::Nil
                    } else {
                        rmpv::Value::from(n)
                    };
                    apply_to_client(&mut unfolded, key.clone(), &change, v)
                        .map_err(TestCaseError::fail)?;
                    stage.push(&tx, &s, [(key.as_str(), change, bytes)]);
                }
                for _ in 0..reads {
                    if let Ok(msg) = rx.try_recv() {
                        take_frame(&msg, &mut folded).map_err(TestCaseError::fail)?;
                        stage.pump();
                    }
                }
            }
            loop {
                stage.pump();
                let Ok(msg) = rx.try_recv() else { break };
                take_frame(&msg, &mut folded).map_err(TestCaseError::fail)?;
            }
            prop_assert_eq!(stage.entries(), 0);
            prop_assert_eq!(folded, unfolded);
        }
    }

    /// Streams are pumped round-robin: one stream's single entry leaves
    /// before another's long backlog has drained.
    #[test]
    fn a_short_stream_is_not_queued_behind_a_long_one() {
        let (stage, tx, mut rx, _requests) = stage(8);
        let (a, b) = (sub("a"), sub("b"));
        stage.install(&a);
        stage.install(&b);
        fill(&tx, 6);
        for i in 0..1000 {
            stage.push(
                &tx,
                &a,
                [(format!("k{i}").as_str(), ChangeEventType::ENTER, value(i))],
            );
        }
        stage.push(&tx, &b, [("k", ChangeEventType::ENTER, value(0))]);
        assert_eq!(
            stage.entries(),
            1001,
            "past three quarters everything waits"
        );
        let mut order = Vec::new();
        while order.len() < 1001 {
            stage.pump();
            let msg = rx.try_recv().expect("a frame");
            if let Some(Message::QueryUpdate { payload }) = msg
                .payload()
                .map(|bytes| rmp_serde::from_slice(bytes).expect("decodes"))
            {
                order.push(payload.query_id);
            }
        }
        let b_at = order
            .iter()
            .position(|q| q == "b")
            .expect("b's entry is sent");
        assert!(b_at < 2, "b's entry left at {b_at}, behind a's backlog");
    }

    /// A push of a registration that was replaced lands nowhere, not in the
    /// stream of the registration of the same query id that replaced it.
    #[test]
    fn a_push_of_a_replaced_registration_lands_nowhere() {
        let (stage, tx, mut rx, _requests) = stage(8);
        let old = sub("q");
        stage.install(&old);
        stage.discard(Some("m"), "q");
        let new = sub("q");
        stage.install(&new);
        stage.push(&tx, &old, [("k", ChangeEventType::ENTER, value(1))]);
        assert_eq!(stage.entries(), 0);
        assert!(
            updates(&mut rx).is_empty(),
            "nothing of the old registration is sent"
        );
        stage.push(&tx, &new, [("k", ChangeEventType::ENTER, value(2))]);
        assert_eq!(
            updates(&mut rx).len(),
            1,
            "the new registration's push is sent"
        );
    }

    /// A push into an idle channel is in the channel when the push returns.
    #[test]
    fn a_push_into_an_idle_channel_is_sent_at_once() {
        let (stage, tx, mut rx, _requests) = stage(8);
        let s = sub("q");
        stage.install(&s);
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(1))]);
        assert_eq!(stage.entries(), 0);
        assert_eq!(
            updates(&mut rx),
            [("q".to_string(), "k".to_string(), ChangeEventType::ENTER)]
        );
    }

    /// A push inserts before it pumps: an entry pushed after the writer
    /// drained, but before it pumped, is sent by the push itself.
    #[test]
    fn a_push_after_the_writer_drained_sends_its_own_entry() {
        let (stage, tx, mut rx, _requests) = stage(8);
        let s = sub("q");
        stage.install(&s);
        fill(&tx, 6);
        stage.push(&tx, &s, [("k1", ChangeEventType::ENTER, value(1))]);
        assert_eq!(stage.entries(), 1);
        while rx.try_recv().is_ok() {}
        stage.push(&tx, &s, [("k2", ChangeEventType::ENTER, value(2))]);
        assert_eq!(
            stage.entries(),
            0,
            "nothing stays staged with an idle channel"
        );
        let keys: Vec<String> = updates(&mut rx).into_iter().map(|(_, k, _)| k).collect();
        assert_eq!(keys, ["k1", "k2"]);
    }

    /// Marks `s`, closes its re-snapshot and puts it in the channel charged
    /// `encoded` bytes: the stream is held. Returns its id.
    fn resnapshot_in_flight(
        stage: &DeltaStage,
        requests: &mut Requests,
        s: &Arc<QuerySubscription>,
        encoded: usize,
    ) -> RegistrationId {
        stage.mark(s);
        let request = requests.try_recv().expect("a request");
        assert_eq!(request.query_id, s.query_id);
        let id = stage.end_drop(s).expect("a stream");
        stage.hold_until_written(id, encoded);
        id
    }

    /// The release of a re-snapshot pumps its held entries into an idle
    /// channel.
    #[test]
    fn the_release_of_a_hold_pumps() {
        let (stage, tx, mut rx, mut requests) = stage(8);
        let s = sub("q");
        stage.install(&s);
        let id = resnapshot_in_flight(&stage, &mut requests, &s, 10);
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(1))]);
        assert_eq!(stage.entries(), 1, "held until the re-snapshot is written");
        assert!(updates(&mut rx).is_empty());
        stage.release(id);
        assert_eq!(stage.entries(), 0);
        assert_eq!(
            updates(&mut rx).len(),
            1,
            "the release pumped the held entry"
        );
    }

    /// From the mark until the close, pushes are dropped; after it they are
    /// kept, held.
    #[test]
    fn a_marked_stream_drops_its_pushes_until_the_close() {
        let (stage, tx, mut rx, mut requests) = stage(8);
        let s = sub("q");
        stage.install(&s);
        stage.mark(&s);
        assert!(requests.try_recv().is_ok());
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(1))]);
        assert_eq!(stage.entries(), 0, "dropped while marked");
        let id = stage.end_drop(&s).expect("a stream");
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(2))]);
        assert_eq!(stage.entries(), 1, "kept after the close");
        stage.hold_until_written(id, 0);
        stage.release(id);
        assert_eq!(updates(&mut rx).len(), 1);
    }

    /// An in-flight re-snapshot counts in the node's bytes from its close
    /// until it is written.
    #[test]
    fn an_in_flight_resnapshot_is_charged_until_it_is_written() {
        let (tx, _rx) = mpsc::channel(8);
        let (requests_tx, mut requests) = mpsc::unbounded_channel();
        let node = Arc::new(NodeStageBudget::default());
        let stage = DeltaStage::new(
            ConnectionId(1),
            tx.downgrade(),
            Arc::clone(&node),
            requests_tx,
        );
        let s = sub("q");
        stage.install(&s);
        let id = resnapshot_in_flight(&stage, &mut requests, &s, 1000);
        assert_eq!(node.bytes(), 1000 + ENTRY_OVERHEAD);
        assert_eq!(stage.charge(), 1000 + ENTRY_OVERHEAD);
        stage.release(id);
        assert_eq!(node.bytes(), 0);
    }

    /// The victim of an overflow is the stream with the most entries, not
    /// the one that pushed; also when that stream is held by a re-snapshot,
    /// whose next request then waits for the current one to end.
    #[test]
    fn the_largest_stream_is_the_victim_of_an_overflow() {
        for held in [false, true] {
            let (tx, mut rx) = mpsc::channel(4);
            let (requests_tx, mut requests) = mpsc::unbounded_channel();
            let node = Arc::new(NodeStageBudget::default());
            node.set_limits(6, STAGE_MAX_BYTES, NODE_STAGE_BUDGET);
            let stage = DeltaStage::new(
                ConnectionId(1),
                tx.downgrade(),
                Arc::clone(&node),
                requests_tx,
            );
            let (large, small) = (sub("large"), sub("small"));
            stage.install(&large);
            stage.install(&small);
            let in_flight = held.then(|| resnapshot_in_flight(&stage, &mut requests, &large, 0));
            fill(&tx, 3);
            for i in 0..5 {
                stage.push(
                    &tx,
                    &large,
                    [(format!("k{i}").as_str(), ChangeEventType::ENTER, value(i))],
                );
            }
            stage.push(&tx, &small, [("a", ChangeEventType::ENTER, value(0))]);
            assert_eq!(stage.entries(), 6);
            stage.push(&tx, &small, [("b", ChangeEventType::ENTER, value(0))]);
            assert!(
                stage.is_marked(&large),
                "held={held}: the large stream is the victim"
            );
            assert!(
                !stage.is_marked(&small),
                "held={held}: the pusher keeps its entries"
            );
            assert_eq!(stage.entries(), 2, "held={held}");
            match in_flight {
                None => {
                    let request = requests.try_recv().expect("the victim's request");
                    assert_eq!(request.query_id, "large");
                }
                Some(id) => {
                    assert!(
                        requests.try_recv().is_err(),
                        "it waits for its re-snapshot to end"
                    );
                    while rx.try_recv().is_ok() {}
                    stage.release(id);
                    let request = requests.try_recv().expect("sent once the hold ends");
                    assert_eq!(request.query_id, "large");
                }
            }
        }
    }

    /// One request is in flight per connection; the others wait in order.
    #[test]
    fn one_request_is_in_flight_per_connection() {
        let (stage, _tx, _rx, mut requests) = stage(8);
        let subs: Vec<_> = ["a", "b", "c"].into_iter().map(sub).collect();
        for s in &subs {
            stage.install(s);
            stage.mark(s);
        }
        assert_eq!(requests.try_recv().expect("the first").query_id, "a");
        assert!(requests.try_recv().is_err(), "b and c wait");
        stage.resnapshot_ended(Arc::as_ptr(&subs[0]));
        assert_eq!(requests.try_recv().expect("the second").query_id, "b");
        assert!(requests.try_recv().is_err());
        let id = stage.end_drop(&subs[1]).expect("a stream");
        stage.hold_until_written(id, 0);
        stage.release(id);
        assert_eq!(requests.try_recv().expect("the third").query_id, "c");
    }

    #[test]
    fn the_stage_series_are_registered_at_zero() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let _ = ConnectionRegistry::new();
        });
        let rendered = handle.render();
        for series in [
            "topgun_live_stage_entries 0",
            "topgun_live_stage_bytes 0",
            "topgun_live_stage_oldest_entry_age_seconds 0",
            "topgun_outbound_queue_depth_max 0",
            "topgun_live_stage_folds_total{result=\"replaced\"} 0",
            "topgun_live_stage_folds_total{result=\"cancelled\"} 0",
            "topgun_live_resnapshots_total{outcome=\"sent\"} 0",
            "topgun_live_resnapshots_total{outcome=\"overflow\"} 0",
            "topgun_live_resnapshots_total{outcome=\"abandoned\"} 0",
        ] {
            assert!(
                rendered.lines().any(|line| line == series),
                "{series} in {rendered}"
            );
        }
    }

    fn small_config() -> ConnectionConfig {
        ConnectionConfig {
            outbound_channel_capacity: 4,
            ..ConnectionConfig::default()
        }
    }

    /// A connection's staged entries leave the node's sums when its last
    /// holder drops it, after its writer exited.
    #[test]
    fn a_dropped_connection_returns_its_share_of_the_node_sums() {
        let registry = ConnectionRegistry::new();
        let node = Arc::clone(registry.stage_budget());
        let (handle, rx) = registry.register(ConnectionKind::Client, &small_config());
        let s = sub("q");
        handle.stage.install(&s);
        fill(&handle.tx, 3);
        registry.push_query_updates(&handle, &s, [("k", ChangeEventType::ENTER, value(1))]);
        assert_eq!(node.entries(), 1);
        assert!(node.bytes() > 0);
        drop(rx);
        registry.push_query_updates(&handle, &s, [("k2", ChangeEventType::ENTER, value(1))]);
        assert_eq!(node.entries(), 1, "a closed channel refuses the push");
        registry.remove(handle.id);
        drop(handle);
        assert_eq!(node.entries(), 0);
        assert_eq!(node.bytes(), 0);
    }

    /// Over the node budget, the connection with the most staged bytes is
    /// re-snapshotted, and the other keeps its entries.
    #[test]
    fn the_node_budget_sheds_the_connection_with_the_most_bytes() {
        let registry = ConnectionRegistry::new();
        let node = Arc::clone(registry.stage_budget());
        let charge = charge_of(&value(1));
        node.set_limits(STAGE_MAX_ENTRIES, STAGE_MAX_BYTES, 4 * charge + charge / 2);
        let (a, _a_rx) = registry.register(ConnectionKind::Client, &small_config());
        let (b, _b_rx) = registry.register(ConnectionKind::Client, &small_config());
        let (sa, sb) = (sub("a"), sub("b"));
        a.stage.install(&sa);
        b.stage.install(&sb);
        fill(&a.tx, 3);
        fill(&b.tx, 3);
        for i in 0..3 {
            registry.push_query_updates(
                &a,
                &sa,
                [(format!("k{i}").as_str(), ChangeEventType::ENTER, value(1))],
            );
        }
        registry.push_query_updates(&b, &sb, [("k0", ChangeEventType::ENTER, value(1))]);
        assert!(!a.stage.is_marked(&sa));
        registry.push_query_updates(&b, &sb, [("k1", ChangeEventType::ENTER, value(1))]);
        assert!(
            a.stage.is_marked(&sa),
            "the connection with the most bytes is shed"
        );
        assert_eq!(a.stage.entries(), 0);
        assert!(!b.stage.is_marked(&sb), "the other keeps its entries");
        assert_eq!(b.stage.entries(), 2);
        assert_eq!(node.bytes(), 2 * charge);
    }

    /// Two threads push to two connections at once, both over the node
    /// budget: both pushes return, so the shed runs with no stage lock of
    /// the pusher held.
    #[test]
    fn pushes_that_shed_at_once_both_return() {
        let registry = Arc::new(ConnectionRegistry::new());
        let node = Arc::clone(registry.stage_budget());
        node.set_limits(STAGE_MAX_ENTRIES, STAGE_MAX_BYTES, 1);
        let conns: Vec<_> = (0..2)
            .map(|i| {
                let (handle, rx) = registry.register(ConnectionKind::Client, &small_config());
                let s = sub(&format!("q{i}"));
                handle.stage.install(&s);
                fill(&handle.tx, 3);
                (handle, rx, s)
            })
            .collect();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        for (handle, _, s) in &conns {
            let (registry, handle, s) = (Arc::clone(&registry), Arc::clone(handle), Arc::clone(s));
            let (done_tx, barrier) = (done_tx.clone(), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                for i in 0..200 {
                    registry.push_query_updates(
                        &handle,
                        &s,
                        [(format!("k{i}").as_str(), ChangeEventType::ENTER, value(i))],
                    );
                }
                let _ = done_tx.send(());
            });
        }
        for _ in 0..2 {
            done_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("a push that sheds returns");
        }
    }
}
