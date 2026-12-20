//! The keyed per-connection delta stage of live query updates and LWW map
//! events (TG-LIVE-004).
//!
//! Every `QUERY_UPDATE` a client connection is owed goes through its stage
//! instead of straight into the outbound channel. The stage keeps one stream
//! per installed live query registration, keyed by the query id and the
//! registration's allocation. A stream holds at most one entry per row key: a
//! delta for a key that still has an undelivered entry is folded into it in
//! place, by whether the entry's first delta takes the key as held before it
//! (an UPDATE or a LEAVE — a stamped confirm LEAVE, TG-LIVE-008, included,
//! although the client may not hold the key) and whether the key is held
//! after ([`Entry::change_type`]). Every LWW `SERVER_EVENT` (`PUT`, `REMOVE`) it is owed goes
//! into a map-event stream of its map, keyed by the record key, whose entry
//! holds at most two encoded frames ([`MapEventKind`]); OR-Map events do not
//! enter the stage. Entries stay structured until they are pumped into the
//! channel, one frame per stream per turn, while the channel has more than a
//! quarter of its slots free; the reserved quarter is left to the frames that
//! do not go through the stage (acknowledgements, snapshots, OR-Map and search
//! events). The pump runs on every push, in the writer task before every await
//! of the queue, and when a re-snapshot's hold is released, never on a timer.
//!
//! The stage is bounded in entries and bytes, map events included. A push
//! that takes it past either bound discards the query stream with the most
//! entries, which is marked for re-snapshot: a fresh `QUERY_RESP` of the same
//! query id, built by the query service from a [`ResnapshotRequest`]. From the
//! mark until the re-snapshot's close the stream drops every push, and from
//! the mark until the writer has written the re-snapshot's last byte the pump
//! takes none of its entries, so on the wire the re-snapshot precedes every
//! later update. A map has no re-snapshot of its own: when only map-event
//! streams are left at a bound, and at the fifth shed within 10 s driven by
//! map events, the connection takes an owed loss (`stage_overflow`) instead.
//! The stages of all client connections also share a node budget; a push that
//! takes the node over it re-snapshots the connection with the most staged
//! query bytes first, after it released its own stage, and once no query
//! stream is left, disconnects the one with the most staged map-event bytes.
//!
//! Lock order (TG-FAN-001): the stage lock is a leaf. Nothing is taken under
//! it but the channel's own `try_reserve` and the unbounded send of a
//! request; a buffer lock may be held when it is taken (`buffer < stage`), and
//! so may the node's shed mutex (`shed < stage`).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use indexmap::IndexMap;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use topgun_core::messages::base::ChangeEventType;
use topgun_core::Timestamp;

use super::connection::{
    encode_query_update, ConnectionHandle, ConnectionId, OutboundMessage, OwedLoss,
};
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

/// Map-event-driven sheds a connection may have within [`MAP_SHED_WINDOW`];
/// the next one disconnects it instead.
const MAP_SHED_LIMIT: usize = 4;

/// The window of [`MAP_SHED_LIMIT`].
const MAP_SHED_WINDOW: Duration = Duration::from_secs(10);

/// Staged entries of every client connection of the node: query deltas and
/// map-event slots.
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
/// Staged deltas and map events a stage dropped with no disconnect counted
/// for them, by reason.
pub const STAGE_DROPPED_COUNTER: &str = "topgun_live_stage_dropped_total";

/// The reasons of [`STAGE_DROPPED_COUNTER`].
const DROP_REASONS: [&str; 3] = ["after_loss", "no_owner", "peer_overflow"];

/// Describes the stage's series and registers each at zero, so a scrape shows
/// them before the first live query.
pub fn register_stage_metrics() {
    metrics::describe_gauge!(
        STAGE_ENTRIES_GAUGE,
        "Live query deltas and LWW map events staged on the node"
    );
    metrics::describe_gauge!(
        STAGE_BYTES_GAUGE,
        "Bytes charged to the node's delta stages, in-flight re-snapshots included"
    );
    metrics::describe_gauge!(
        STAGE_AGE_GAUGE,
        "Age of the node's oldest staged live query delta or LWW map event, sampled once a second"
    );
    metrics::describe_gauge!(
        QUEUE_DEPTH_GAUGE,
        "Occupancy of the fullest client outbound channel, sampled once a second"
    );
    metrics::describe_counter!(
        STAGE_FOLDS_COUNTER,
        "Live query deltas and LWW map events folded into a staged entry of the same key"
    );
    metrics::describe_counter!(
        RESNAPSHOTS_COUNTER,
        "Re-snapshots of live queries whose stage overflowed, by outcome"
    );
    metrics::describe_counter!(
        STAGE_DROPPED_COUNTER,
        "Pushes a delta stage dropped with no disconnect counted for them: after its \
         connection's owed loss, at a loss with no connection to signal, or a cluster \
         peer's map events at a bound"
    );
    for reason in DROP_REASONS {
        metrics::counter!(STAGE_DROPPED_COUNTER, "reason" => reason).increment(0);
    }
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

impl MapSlot {
    fn charge(&self) -> u64 {
        self.first.bytes.len() as u64
            + self.second.as_ref().map_or(0, |f| f.bytes.len() as u64)
            + ENTRY_OVERHEAD
    }

    /// Folds `new` in: the slot keeps its frame of the other kind, if it has
    /// one, followed by `new`.
    ///
    /// A client merges a `PUT` and forgets the key on a `REMOVE` unless it
    /// has a pending put of the key. Delivering the last `PUT` and the last
    /// `REMOVE` in their order leaves it at the record the whole sequence
    /// does when the server stamps rise along it: a `REMOVE` before a `PUT`
    /// clears a record whose stamp the `PUT` alone could not beat, and a
    /// `PUT` before a `REMOVE` is what a client with a pending put keeps.
    fn fold(&mut self, new: MapFrame) {
        let first = std::mem::replace(
            &mut self.first,
            MapFrame {
                remove: false,
                bytes: Bytes::new(),
            },
        );
        let other = if first.remove == new.remove {
            self.second.take().filter(|f| f.remove != new.remove)
        } else {
            Some(first)
        };
        if let Some(other) = other {
            self.first = other;
            self.second = Some(new);
        } else {
            self.first = new;
            self.second = None;
        }
    }
}

/// The staged map events of one map, keyed by the record key.
struct MapStream {
    map_name: String,
    /// Takes the inserts, oldest first.
    back: IndexMap<String, MapSlot>,
    /// Oldest last, so the pump takes from its end; refilled from `back`,
    /// reversed, when it is empty.
    front: IndexMap<String, MapSlot>,
    entries: u64,
    charge: u64,
    /// In the round-robin queue.
    ready: bool,
}

impl MapStream {
    fn new(map_name: &str) -> Self {
        Self {
            map_name: map_name.to_string(),
            back: IndexMap::new(),
            front: IndexMap::new(),
            entries: 0,
            charge: 0,
            ready: false,
        }
    }

    /// Folds one event of `key` in, in place when the key has a slot.
    fn fold_in(&mut self, key: &str, kind: MapEventKind, bytes: Bytes, change: &mut Change) {
        let slot = match self.front.get_mut(key) {
            Some(slot) => Some(slot),
            None => self.back.get_mut(key),
        };
        let frame = MapFrame {
            remove: kind == MapEventKind::Remove,
            bytes,
        };
        if let Some(slot) = slot {
            // A `PUT` without a record changes nothing on the client, so the
            // slot stays as it is.
            if kind != MapEventKind::Empty {
                let before = slot.charge();
                slot.fold(frame);
                let after = slot.charge();
                self.charge = self.charge - before + after;
                change.map_bytes += signed(after) - signed(before);
                metrics::counter!(STAGE_FOLDS_COUNTER, "result" => "replaced").increment(1);
            }
        } else {
            let slot = MapSlot {
                first: frame,
                second: None,
                at: Instant::now(),
            };
            let added = slot.charge();
            self.back.insert(key.to_string(), slot);
            self.entries += 1;
            self.charge += added;
            change.map_entries += 1;
            change.map_bytes += signed(added);
        }
    }

    /// Takes the oldest slot's first frame; the slot leaves once it has no
    /// frame left, so its second frame is the stream's next.
    fn pop_frame(&mut self, change: &mut Change) -> Option<Bytes> {
        if self.front.is_empty() {
            self.back.reverse();
            std::mem::swap(&mut self.front, &mut self.back);
        }
        let (_, slot) = self.front.last_mut()?;
        if let Some(second) = slot.second.take() {
            let first = std::mem::replace(&mut slot.first, second);
            let len = first.bytes.len() as u64;
            self.charge -= len;
            change.map_bytes -= signed(len);
            return Some(first.bytes);
        }
        let (_, slot) = self.front.pop()?;
        let cost = slot.charge();
        self.entries -= 1;
        self.charge -= cost;
        change.map_entries -= 1;
        change.map_bytes -= signed(cost);
        Some(slot.first.bytes)
    }

    /// When its oldest slot was staged.
    fn oldest(&self) -> Option<Instant> {
        let front = self.front.values().next_back();
        front
            .or_else(|| self.back.values().next())
            .map(|slot| slot.at)
    }
}

/// A stream's turn in the round-robin queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    Query(RegistrationId),
    Map(u64),
}

/// The node's accounts of every client connection's stage.
#[derive(Debug)]
pub struct NodeStageBudget {
    entries: AtomicU64,
    bytes: AtomicU64,
    /// The in-flight re-snapshots' share of `bytes`, which no shed lowers.
    in_flight: AtomicU64,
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
            in_flight: AtomicU64::new(0),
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

    /// Whether the node's staged entries alone, without the in-flight
    /// re-snapshots, are charged more than the node budget: only then can
    /// dropping a connection's map events bring the node within it.
    #[must_use]
    pub fn staged_over_budget(&self) -> bool {
        self.bytes()
            .saturating_sub(self.in_flight.load(Ordering::Relaxed))
            > self.budget.load(Ordering::Relaxed)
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

    /// Adds signed changes to the node sums and their gauges, exactly;
    /// `in_flight` is the in-flight re-snapshots' share of `bytes`.
    fn add(&self, entries: i64, bytes: i64, in_flight: i64) {
        if in_flight != 0 {
            apply(&self.in_flight, in_flight);
        }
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

fn count_dropped(reason: &'static str, n: u64) {
    metrics::counter!(STAGE_DROPPED_COUNTER, "reason" => reason).increment(n);
}

/// What an entry is charged.
fn charge_of(value: &Bytes) -> u64 {
    value.len() as u64 + ENTRY_OVERHEAD
}

#[allow(clippy::cast_possible_wrap)]
fn signed(n: u64) -> i64 {
    n as i64
}

/// One undelivered delta of a key, or the fold of several.
///
/// A fold keeps what the client's row looks like across the folded deltas —
/// whether the first delta takes the key as held before it (an UPDATE or a
/// LEAVE, a stamped confirm LEAVE included) and whether the client holds it
/// after the latest — and the latest value, so the pumped change follows from the
/// two (TG-LIVE-004): delivering it leaves the client the row delivering
/// every folded delta would, for a client that upserts on ENTER and UPDATE
/// and removes on LEAVE.
struct Entry {
    /// The entry's first delta was an UPDATE or a LEAVE, not an ENTER: the
    /// client held the key before it, except for a stamped confirm LEAVE
    /// (TG-LIVE-008), which is sent also for a key the client does not hold.
    held_before: bool,
    /// The client holds the key after the entry's latest delta: it was an
    /// ENTER or an UPDATE, not a LEAVE.
    held_after: bool,
    value: Bytes,
    /// The highest stamp of the deltas folded into the entry (TG-LIVE-001),
    /// shared by every subscriber of one delivery. The highest, not the
    /// latest: the entry shows the key at or after every write folded into
    /// it, so a client waiting for any of their stamps may stop waiting.
    stamp: Option<Arc<Timestamp>>,
    /// When the key's entry was staged; a fold keeps it.
    at: Instant,
}

impl Entry {
    fn new(change_type: &ChangeEventType, value: Bytes, stamp: Option<Arc<Timestamp>>) -> Self {
        Self {
            held_before: !matches!(change_type, ChangeEventType::ENTER),
            held_after: !matches!(change_type, ChangeEventType::LEAVE),
            value,
            stamp,
            at: Instant::now(),
        }
    }

    /// The entry with `change_type` folded in; `None` when the client held
    /// the key neither before the entry nor after it and no folded delta
    /// carries a stamp, so sending nothing is exact.
    ///
    /// A stamped entry that ends where it began, absent, is kept and pumped
    /// as a LEAVE of a key the client does not hold, a no-op for it: a write
    /// whose stamp vanished from the stream could never be seen to have
    /// passed by a client waiting for it. A later ENTER makes it an ENTER
    /// again; an UPDATE cannot follow it, as a window sends none of a key it
    /// does not show. An entry begun by a confirm LEAVE of a key the client
    /// does not hold and followed by an ENTER is pumped as an UPDATE of that
    /// key, which the client upserts as it would the ENTER (TG-LIVE-004).
    fn fold(
        mut self,
        change_type: &ChangeEventType,
        value: Bytes,
        stamp: Option<Arc<Timestamp>>,
    ) -> Option<Self> {
        self.held_after = !matches!(change_type, ChangeEventType::LEAVE);
        self.value = value;
        self.stamp = self.stamp.max(stamp);
        (self.held_before || self.held_after || self.stamp.is_some()).then_some(self)
    }

    /// The change the client is sent for the entry.
    fn change_type(&self) -> ChangeEventType {
        match (self.held_before, self.held_after) {
            (false, true) => ChangeEventType::ENTER,
            (true, true) => ChangeEventType::UPDATE,
            // Held neither before nor after only when stamped (`fold`).
            (_, false) => ChangeEventType::LEAVE,
        }
    }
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
    map_entries: i64,
    map_bytes: i64,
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
        change_type: &ChangeEventType,
        value: Bytes,
        stamp: Option<Arc<Timestamp>>,
        change: &mut Change,
    ) {
        let slot = match self.front.get_mut(key) {
            Some(slot) => Some(slot),
            None => self.back.get_mut(key),
        };
        if let Some(slot) = slot {
            if let Some(old) = slot.take() {
                let before = charge_of(&old.value);
                if let Some(folded) = old.fold(change_type, value, stamp) {
                    let after = charge_of(&folded.value);
                    *slot = Some(folded);
                    self.charge = self.charge - before + after;
                    change.query_bytes += signed(after) - signed(before);
                    metrics::counter!(STAGE_FOLDS_COUNTER, "result" => "replaced").increment(1);
                } else {
                    // The slot stays as a tombstone, so cancelling is O(1).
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
                *slot = Some(Entry::new(change_type, value, stamp));
                self.tombstones -= 1;
                self.entries += 1;
                self.charge += added;
                change.entries += 1;
                change.query_bytes += signed(added);
            }
        } else {
            let added = charge_of(&value);
            self.back
                .insert(key.to_string(), Some(Entry::new(change_type, value, stamp)));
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
    ready: VecDeque<Turn>,
    /// Marked streams whose request waits for the in-flight re-snapshot to end.
    waiting: VecDeque<RegistrationId>,
    next_id: u64,
    /// The query streams' entries.
    entries: u64,
    /// The query streams' charge, in-flight re-snapshots not included.
    charge: u64,
    in_flight: Option<InFlight>,
    /// A map's name → its map-event stream, which leaves once it is empty.
    maps: HashMap<String, u64>,
    map_streams: HashMap<u64, MapStream>,
    next_map: u64,
    map_entries: u64,
    map_charge: u64,
    /// The last map-event-driven sheds, at most [`MAP_SHED_LIMIT`].
    map_sheds: VecDeque<Instant>,
    /// The connection took an owed loss of its map events: every push is
    /// dropped from then on.
    lost: bool,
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

    fn over(&self, max_entries: u64, max_bytes: u64) -> bool {
        self.entries + self.map_entries > max_entries
            || self.charge + self.map_charge + self.in_flight_charge() > max_bytes
    }

    /// Whether the staged entries alone, without the in-flight re-snapshot's
    /// charge, pass a bound.
    fn over_staged(&self, max_entries: u64, max_bytes: u64) -> bool {
        self.entries + self.map_entries > max_entries || self.charge + self.map_charge > max_bytes
    }
}

/// The connection a stage belongs to.
struct Owner {
    handle: Weak<ConnectionHandle>,
    /// A client connection; a cluster peer is never disconnected by an owed
    /// loss (`TG-LIVE-003`(d)), so its stage never takes one.
    client: bool,
}

/// What a stage dropped under its lock, reported once the lock is released.
#[must_use]
#[derive(Clone, Copy)]
enum Dropped {
    /// The connection took an owed loss of its map events.
    Lost,
    /// A cluster peer's map events at a bound, this many slots.
    PeerMapEvents(u64),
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
    /// The map-event streams' charge, read by a node shed without the lock.
    map_bytes: AtomicU64,
    /// The connection the stage belongs to, which an owed loss of its map
    /// events disconnects.
    owner: OnceLock<Owner>,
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
            map_bytes: AtomicU64::new(0),
            owner: OnceLock::new(),
            inner: Mutex::new(Inner {
                streams: HashMap::new(),
                by_allocation: HashMap::new(),
                ready: VecDeque::new(),
                waiting: VecDeque::new(),
                next_id: 1,
                entries: 0,
                charge: 0,
                in_flight: None,
                maps: HashMap::new(),
                map_streams: HashMap::new(),
                next_map: 1,
                map_entries: 0,
                map_charge: 0,
                map_sheds: VecDeque::new(),
                lost: false,
            }),
        }
    }

    /// Binds the stage to its connection, once. `client` is whether it is a
    /// client connection.
    pub(crate) fn bind_owner(&self, owner: Weak<ConnectionHandle>, client: bool) {
        let _ = self.owner.set(Owner {
            handle: owner,
            client,
        });
    }

    /// Whether the stage belongs to a cluster peer. An unbound stage counts as
    /// a client's, so a loss on it is reported (as `no_owner`).
    fn is_peer(&self) -> bool {
        self.owner.get().is_some_and(|owner| !owner.client)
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

    /// Stages `deltas` of `sub` — `(key, change, value bytes, stamp)` — and
    /// pumps.
    /// Dropped when `sub` has no installed stream, when its stream is marked,
    /// or when the channel is closed. A push that takes the stage past a bound
    /// marks the stream with the most entries for re-snapshot.
    pub fn push<'a>(
        &self,
        tx: &mpsc::Sender<OutboundMessage>,
        sub: &Arc<QuerySubscription>,
        deltas: impl IntoIterator<Item = (&'a str, ChangeEventType, Bytes, Option<Arc<Timestamp>>)>,
    ) {
        if tx.is_closed() {
            return;
        }
        let mut inner = self.inner.lock();
        let Some(id) = inner.find(sub) else {
            return;
        };
        if inner.lost {
            count_dropped("after_loss", 1);
            return;
        }
        let mut change = Change::default();
        {
            let Inner { streams, ready, .. } = &mut *inner;
            let Some(stream) = streams.get_mut(&id).filter(|s| !s.marked) else {
                return;
            };
            for (key, change_type, value, stamp) in deltas {
                stream.fold_in(key, &change_type, value, stamp, &mut change);
            }
            if stream.entries > 0 && !stream.ready && !stream.held {
                stream.ready = true;
                ready.push_back(Turn::Query(id));
            }
        }
        self.settle(&mut inner, &change);
        let dropped = self.enforce_bounds(&mut inner);
        self.pump_locked(&mut inner, tx);
        drop(inner);
        self.report(dropped);
    }

    /// Stages one LWW `SERVER_EVENT` of `key` on `map_name` — its encoded
    /// frame, shared with the event's other targets — and pumps. Dropped when
    /// the channel is closed or the connection lost its map events. A push
    /// that takes the stage past a bound re-snapshots the query stream with
    /// the most entries, and disconnects the connection (`stage_overflow`)
    /// when no query stream holds an entry.
    pub fn push_map_event(
        &self,
        tx: &mpsc::Sender<OutboundMessage>,
        map_name: &str,
        key: &str,
        kind: MapEventKind,
        frame: Bytes,
    ) {
        if tx.is_closed() {
            return;
        }
        let mut inner = self.inner.lock();
        if inner.lost {
            count_dropped("after_loss", 1);
            return;
        }
        let id = if let Some(id) = inner.maps.get(map_name) {
            *id
        } else {
            let id = inner.next_map;
            inner.next_map += 1;
            inner.maps.insert(map_name.to_string(), id);
            inner.map_streams.insert(id, MapStream::new(map_name));
            id
        };
        let mut change = Change::default();
        {
            let Inner {
                map_streams, ready, ..
            } = &mut *inner;
            if let Some(stream) = map_streams.get_mut(&id) {
                stream.fold_in(key, kind, frame, &mut change);
                if stream.entries > 0 && !stream.ready {
                    stream.ready = true;
                    ready.push_back(Turn::Map(id));
                }
            }
        }
        self.settle(&mut inner, &change);
        let dropped = self.enforce_bounds(&mut inner);
        self.pump_locked(&mut inner, tx);
        drop(inner);
        self.report(dropped);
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
        let dropped = self.enforce_bounds(&mut inner);
        drop(inner);
        self.report(dropped);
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

    /// A node shed's first step on this stage: every query stream that holds
    /// entries is marked for re-snapshot and its entries are discarded. One
    /// shed event however many streams it marks; past the rate limit of
    /// map-event-driven sheds the connection is disconnected instead.
    pub fn shed(&self) {
        let mut inner = self.inner.lock();
        let ids: Vec<RegistrationId> = inner
            .streams
            .values()
            .filter(|s| s.entries > 0)
            .map(|s| s.id)
            .collect();
        if ids.is_empty() || inner.lost {
            return;
        }
        if !self.admit_shed(&mut inner) {
            let dropped = self.drop_map_events(&mut inner);
            drop(inner);
            self.report(Some(dropped));
            return;
        }
        for id in ids {
            self.mark_locked(&mut inner, id);
        }
    }

    /// A node shed's second step on this stage, once no connection holds a
    /// query-stream entry: the connection takes an owed loss of its map
    /// events.
    pub fn shed_map_events(&self) {
        let mut inner = self.inner.lock();
        if inner.lost || inner.map_entries == 0 {
            return;
        }
        let dropped = self.drop_map_events(&mut inner);
        drop(inner);
        self.report(Some(dropped));
    }

    /// The query streams' charge, without the lock.
    #[must_use]
    pub fn query_bytes(&self) -> u64 {
        self.query_bytes.load(Ordering::Relaxed)
    }

    /// The map-event streams' charge, without the lock.
    #[must_use]
    pub fn map_bytes(&self) -> u64 {
        self.map_bytes.load(Ordering::Relaxed)
    }

    /// Staged entries, map-event slots included.
    #[must_use]
    pub fn entries(&self) -> u64 {
        let inner = self.inner.lock();
        inner.entries + inner.map_entries
    }

    /// Staged map-event slots.
    #[must_use]
    pub fn map_entries(&self) -> u64 {
        self.inner.lock().map_entries
    }

    /// The charge: the query streams', the map-event streams' and the
    /// in-flight re-snapshot's.
    #[must_use]
    pub fn charge(&self) -> u64 {
        let inner = self.inner.lock();
        inner.charge + inner.map_charge + inner.in_flight_charge()
    }

    /// Whether the connection took an owed loss of its map events.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.inner.lock().lost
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
        let queries = inner.streams.values().filter_map(Stream::oldest);
        let maps = inner.map_streams.values().filter_map(MapStream::oldest);
        let oldest = queries.chain(maps).min()?;
        Some(oldest.elapsed())
    }

    fn settle(&self, inner: &mut Inner, change: &Change) {
        apply_signed(&mut inner.entries, change.entries);
        apply_signed(&mut inner.charge, change.query_bytes);
        apply_signed(&mut inner.map_entries, change.map_entries);
        apply_signed(&mut inner.map_charge, change.map_bytes);
        self.query_bytes.store(inner.charge, Ordering::Relaxed);
        self.map_bytes.store(inner.map_charge, Ordering::Relaxed);
        self.node.add(
            change.entries + change.map_entries,
            change.query_bytes + change.map_bytes + change.in_flight_bytes,
            change.in_flight_bytes,
        );
    }

    /// Brings the stage within its bounds by re-snapshotting query streams,
    /// the one with the most entries first. Returns what it dropped instead,
    /// for the caller to report once it has released the lock: the map
    /// events, when no query stream is left to re-snapshot while the staged
    /// entries alone pass a bound, or when the overflow is a map-event-driven
    /// shed past the rate limit.
    fn enforce_bounds(&self, inner: &mut Inner) -> Option<Dropped> {
        let max_entries = self.node.max_entries.load(Ordering::Relaxed);
        let max_bytes = self.node.max_bytes.load(Ordering::Relaxed);
        if inner.lost {
            return None;
        }
        let mut counted = false;
        while inner.over(max_entries, max_bytes) {
            let victim = inner
                .streams
                .values()
                .filter(|s| s.entries > 0)
                .max_by(|a, b| a.entries.cmp(&b.entries).then(b.id.cmp(&a.id)))
                .map(|s| s.id);
            let Some(victim) = victim else {
                // A map has no resync frame of its own. An in-flight
                // re-snapshot's charge is never shed and ends with its write,
                // so a bound passed only with it is waited out.
                if inner.map_entries == 0 || !inner.over_staged(max_entries, max_bytes) {
                    return None;
                }
                return Some(self.drop_map_events(inner));
            };
            // One overflow is one shed event, however many streams it marks;
            // one passed only with the in-flight charge, which no shed
            // lowers, is not counted toward the rate limit.
            if !counted && inner.over_staged(max_entries, max_bytes) {
                counted = true;
                if !self.admit_shed(inner) {
                    return Some(self.drop_map_events(inner));
                }
            }
            self.mark_locked(inner, victim);
        }
        None
    }

    /// Drops the connection's map events: a client's connection takes the
    /// owed loss; a cluster peer's, which no owed loss disconnects, only
    /// loses the staged map events, counted.
    fn drop_map_events(&self, inner: &mut Inner) -> Dropped {
        if !self.is_peer() {
            self.lose_locked(inner);
            return Dropped::Lost;
        }
        let slots = inner.map_entries;
        let mut change = Change::default();
        for (_, stream) in inner.map_streams.drain() {
            change.map_entries -= signed(stream.entries);
            change.map_bytes -= signed(stream.charge);
        }
        inner.maps.clear();
        inner.ready.retain(|turn| matches!(turn, Turn::Query(_)));
        self.settle(inner, &change);
        Dropped::PeerMapEvents(slots)
    }

    /// Counts one shed event of the connection. Returns `false` when it is
    /// driven by map events — they hold at least half of a bound — and is the
    /// fifth such within the window: its re-snapshots would be refilled by
    /// the same map events over and over.
    fn admit_shed(&self, inner: &mut Inner) -> bool {
        let max_entries = self.node.max_entries.load(Ordering::Relaxed);
        let max_bytes = self.node.max_bytes.load(Ordering::Relaxed);
        // A cluster peer takes no owed loss, so its sheds are not limited.
        if self.is_peer()
            || (inner.map_entries * 2 < max_entries && inner.map_charge * 2 < max_bytes)
        {
            return true;
        }
        let now = Instant::now();
        while inner
            .map_sheds
            .front()
            .is_some_and(|at| now.duration_since(*at) >= MAP_SHED_WINDOW)
        {
            inner.map_sheds.pop_front();
        }
        if inner.map_sheds.len() >= MAP_SHED_LIMIT {
            return false;
        }
        inner.map_sheds.push_back(now);
        true
    }

    /// The connection loses its map events: every staged entry is discarded,
    /// and every later push is dropped (counted as `after_loss`).
    fn lose_locked(&self, inner: &mut Inner) {
        inner.lost = true;
        let mut change = Change::default();
        for stream in inner.streams.values_mut() {
            stream.clear(&mut change);
            stream.ready = false;
        }
        for (_, stream) in inner.map_streams.drain() {
            change.map_entries -= signed(stream.entries);
            change.map_bytes -= signed(stream.charge);
        }
        inner.maps.clear();
        inner.ready.clear();
        self.settle(inner, &change);
    }

    /// Reports what the stage dropped under its lock. Called with no stage
    /// lock held.
    fn report(&self, dropped: Option<Dropped>) {
        match dropped {
            None => {}
            Some(Dropped::Lost) => self.report_loss(),
            Some(Dropped::PeerMapEvents(slots)) => {
                tracing::warn!(
                    conn_id = ?self.connection_id,
                    slots,
                    "a cluster peer's delta stage passed a bound with map events only; \
                     they were dropped"
                );
                count_dropped("peer_overflow", slots);
            }
        }
    }

    /// Disconnects the connection for its lost map events (TG-LIVE-003's
    /// signal, cause `stage_overflow`). A stage whose connection is gone, or
    /// that was never bound to one, has nothing to signal: that is logged and
    /// counted (`no_owner`), so the loss is not silent.
    fn report_loss(&self) {
        if let Some(owner) = self.owner.get().and_then(|o| o.handle.upgrade()) {
            owner.owed_event_lost(OwedLoss::StageOverflow);
        } else {
            tracing::error!(
                conn_id = ?self.connection_id,
                "a delta stage dropped its map events with no connection to disconnect"
            );
            count_dropped("no_owner", 1);
        }
    }

    /// Ages the recorded map-event-driven sheds by `by`.
    #[cfg(test)]
    fn age_map_sheds(&self, by: Duration) {
        let mut inner = self.inner.lock();
        for at in &mut inner.map_sheds {
            *at = at.checked_sub(by).expect("an earlier instant");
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
                        ready.push_back(Turn::Query(stream.id));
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
            let Inner {
                streams,
                ready,
                maps,
                map_streams,
                ..
            } = &mut *inner;
            while tx.capacity() > reserve {
                let Some(turn) = ready.pop_front() else {
                    break;
                };
                match turn {
                    Turn::Query(id) => {
                        let Some(stream) = streams.get_mut(&id) else {
                            continue;
                        };
                        stream.ready = false;
                        if stream.held {
                            continue;
                        }
                        let Ok(permit) = tx.try_reserve() else {
                            stream.ready = true;
                            ready.push_front(turn);
                            break;
                        };
                        let Some((key, entry)) = stream.pop_oldest() else {
                            continue;
                        };
                        change.entries -= 1;
                        change.query_bytes -= signed(charge_of(&entry.value));
                        if stream.entries > 0 {
                            stream.ready = true;
                            ready.push_back(turn);
                        }
                        permit.send(OutboundMessage::Binary(encode_query_update(
                            &stream.query_id,
                            &key,
                            &entry.value,
                            &entry.change_type(),
                            entry.stamp.as_deref(),
                        )));
                    }
                    Turn::Map(id) => {
                        let Some(stream) = map_streams.get_mut(&id) else {
                            continue;
                        };
                        stream.ready = false;
                        let Ok(permit) = tx.try_reserve() else {
                            stream.ready = true;
                            ready.push_front(turn);
                            break;
                        };
                        let Some(frame) = stream.pop_frame(&mut change) else {
                            continue;
                        };
                        if stream.entries > 0 {
                            stream.ready = true;
                            ready.push_back(turn);
                        } else if let Some(stream) = map_streams.remove(&id) {
                            maps.remove(&stream.map_name);
                        }
                        permit.send(OutboundMessage::Shared(frame));
                    }
                }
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
            -signed(inner.entries + inner.map_entries),
            -signed(inner.charge + inner.map_charge + inner.in_flight_charge()),
            -signed(inner.in_flight_charge()),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;
    use topgun_core::messages::base::Query;
    use topgun_core::messages::{Message, ServerEventPayload, ServerEventType};
    use topgun_core::{LWWRecord, Timestamp};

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

    fn ts(millis: u64) -> Timestamp {
        Timestamp {
            millis,
            counter: 0,
            node_id: "n".to_string(),
        }
    }

    /// Pushes `deltas` of one key while the channel is past three quarters
    /// full, so the stage folds them into one entry, then frees the channel
    /// and pumps: the change and the stamp of each frame the entry gives.
    fn folded(deltas: &[(ChangeEventType, Option<u64>)]) -> Vec<(ChangeEventType, Option<u64>)> {
        let (stage, tx, mut rx, _requests) = stage(8);
        let s = sub("q");
        stage.install(&s);
        fill(&tx, 6);
        for (change, stamp) in deltas {
            let stamp = stamp.map(|millis| Arc::new(ts(millis)));
            stage.push(&tx, &s, [("k", change.clone(), value(1), stamp)]);
        }
        while rx.try_recv().is_ok() {}
        stage.pump();
        assert_eq!(stage.entries(), 0, "{deltas:?}");
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Some(Message::QueryUpdate { payload }) = msg
                .payload()
                .map(|b| rmp_serde::from_slice(b).expect("decodes"))
            {
                out.push((payload.change_type, payload.stamp.map(|t| t.millis)));
            }
        }
        out
    }

    /// The nine pairs of unstamped deltas, folded by the stage: the change
    /// the client is sent, or nothing when ENTER and LEAVE cancel out.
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
        for (old, new, result) in table {
            let expected: Vec<_> = result.into_iter().map(|change| (change, None)).collect();
            assert_eq!(
                folded(&[(old.clone(), None), (new.clone(), None)]),
                expected,
                "{old:?} + {new:?}"
            );
        }
    }

    /// A folded entry carries the highest stamp folded into it, whichever
    /// delta carried it.
    #[test]
    fn a_fold_keeps_the_highest_stamp() {
        use ChangeEventType::{LEAVE, UPDATE};
        // Both arms in one assertion, so a failure shows each of them.
        assert_eq!(
            (
                folded(&[(UPDATE, Some(5)), (LEAVE, None)]),
                folded(&[(UPDATE, Some(9)), (UPDATE, Some(5))]),
            ),
            (vec![(LEAVE, Some(5))], vec![(UPDATE, Some(9))]),
            "an unstamped later delta keeps the earlier stamp; the higher stamp, pushed first, \
             is kept"
        );
    }

    /// A stamped ENTER and LEAVE of a key are not cancelled: the client is
    /// sent a LEAVE carrying the highest stamp, and an ENTER carrying it when
    /// the key enters again. Unstamped, the pair still cancels.
    #[test]
    fn a_stamped_pair_that_would_cancel_keeps_a_leave() {
        use ChangeEventType::{ENTER, LEAVE};
        assert_eq!(
            folded(&[(ENTER, Some(1)), (LEAVE, Some(2))]),
            [(LEAVE, Some(2))]
        );
        assert_eq!(
            folded(&[(ENTER, Some(2)), (LEAVE, Some(1))]),
            [(LEAVE, Some(2))]
        );
        assert_eq!(
            folded(&[(ENTER, Some(1)), (LEAVE, None)]),
            [(LEAVE, Some(1))]
        );
        assert_eq!(
            folded(&[(ENTER, Some(1)), (LEAVE, None), (ENTER, None)]),
            [(ENTER, Some(1))],
            "one ENTER, not an UPDATE of a key the client does not hold"
        );
        assert_eq!(
            folded(&[(ENTER, Some(1)), (LEAVE, Some(3)), (ENTER, Some(2))]),
            [(ENTER, Some(3))]
        );
        assert_eq!(folded(&[(ENTER, None), (LEAVE, None)]), [], "cancelled");
        assert_eq!(
            folded(&[(ENTER, None), (LEAVE, None), (ENTER, Some(1))]),
            [(ENTER, Some(1))],
            "a cancelled slot is retaken by the next delta as it is"
        );
    }

    /// The client model: ENTER and UPDATE upsert, LEAVE removes; a delta the
    /// client could not have been sent in that state is an error. A LEAVE of
    /// a key the client does not hold is a no-op it may be sent only when it
    /// carries a stamp: the stage keeps a stamped ENTER and LEAVE as one.
    fn apply_to_client(
        client: &mut HashMap<String, rmpv::Value>,
        key: String,
        change: &ChangeEventType,
        value: rmpv::Value,
        stamped: bool,
    ) -> Result<(), String> {
        let held = client.contains_key(&key);
        match change {
            ChangeEventType::ENTER if held => return Err(format!("ENTER of a held {key}")),
            ChangeEventType::LEAVE if !held && stamped => {}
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

    /// Applies one frame to `client` and raises `stamps` to the frame's
    /// stamp of its key.
    fn take_frame(
        msg: &OutboundMessage,
        client: &mut HashMap<String, rmpv::Value>,
        stamps: &mut HashMap<String, u64>,
    ) -> Result<(), String> {
        let Some(bytes) = msg.payload() else {
            return Ok(());
        };
        let Message::QueryUpdate { payload } = rmp_serde::from_slice(bytes).expect("decodes")
        else {
            return Err("not a QUERY_UPDATE".to_string());
        };
        if let Some(stamp) = &payload.stamp {
            let highest = stamps.entry(payload.key.clone()).or_default();
            *highest = (*highest).max(stamp.millis);
        }
        apply_to_client(
            client,
            payload.key,
            &payload.change_type,
            payload.value,
            payload.stamp.is_some(),
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2_000))]

        /// For any sequence of a window's deltas, each stamped or not, and
        /// any interleaving of reads, the folded delivery leaves the client
        /// at the rows the unfolded one does, never sends a delta the
        /// client's state could not have been sent, and delivers for every
        /// key the highest stamp pushed for it.
        #[test]
        fn folded_delivery_leaves_the_client_at_the_unfolded_rows(
            ops in proptest::collection::vec(
                (0u8..4, any::<bool>(), any::<bool>(), 0usize..3),
                1..200,
            )
        ) {
            let (stage, tx, mut rx, _requests) = stage(4);
            let s = sub("q");
            stage.install(&s);
            let mut server: HashMap<String, i64> = HashMap::new();
            let mut unfolded: HashMap<String, rmpv::Value> = HashMap::new();
            let mut folded: HashMap<String, rmpv::Value> = HashMap::new();
            let mut pushed: HashMap<String, u64> = HashMap::new();
            let mut delivered: HashMap<String, u64> = HashMap::new();
            for (n, (k, present, stamped, reads)) in ops.into_iter().enumerate() {
                let key = format!("k{k}");
                let millis = u64::try_from(n).expect("fits") + 1;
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
                    apply_to_client(&mut unfolded, key.clone(), &change, v, stamped)
                        .map_err(TestCaseError::fail)?;
                    // Stamps rise in push order, as a key's minted stamps do.
                    let stamp = stamped.then(|| {
                        pushed.insert(key.clone(), millis);
                        Arc::new(ts(millis))
                    });
                    stage.push(&tx, &s, [(key.as_str(), change, bytes, stamp)]);
                }
                for _ in 0..reads {
                    if let Ok(msg) = rx.try_recv() {
                        take_frame(&msg, &mut folded, &mut delivered)
                            .map_err(TestCaseError::fail)?;
                        stage.pump();
                    }
                }
            }
            loop {
                stage.pump();
                let Ok(msg) = rx.try_recv() else { break };
                take_frame(&msg, &mut folded, &mut delivered).map_err(TestCaseError::fail)?;
            }
            prop_assert_eq!(stage.entries(), 0);
            prop_assert_eq!(folded, unfolded);
            prop_assert_eq!(delivered, pushed);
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
                [(
                    format!("k{i}").as_str(),
                    ChangeEventType::ENTER,
                    value(i),
                    None,
                )],
            );
        }
        stage.push(&tx, &b, [("k", ChangeEventType::ENTER, value(0), None)]);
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
        stage.push(&tx, &old, [("k", ChangeEventType::ENTER, value(1), None)]);
        assert_eq!(stage.entries(), 0);
        assert!(
            updates(&mut rx).is_empty(),
            "nothing of the old registration is sent"
        );
        stage.push(&tx, &new, [("k", ChangeEventType::ENTER, value(2), None)]);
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
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(1), None)]);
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
        stage.push(&tx, &s, [("k1", ChangeEventType::ENTER, value(1), None)]);
        assert_eq!(stage.entries(), 1);
        while rx.try_recv().is_ok() {}
        stage.push(&tx, &s, [("k2", ChangeEventType::ENTER, value(2), None)]);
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
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(1), None)]);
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
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(1), None)]);
        assert_eq!(stage.entries(), 0, "dropped while marked");
        let id = stage.end_drop(&s).expect("a stream");
        stage.push(&tx, &s, [("k", ChangeEventType::ENTER, value(2), None)]);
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
                    [(
                        format!("k{i}").as_str(),
                        ChangeEventType::ENTER,
                        value(i),
                        None,
                    )],
                );
            }
            stage.push(&tx, &small, [("a", ChangeEventType::ENTER, value(0), None)]);
            assert_eq!(stage.entries(), 6);
            stage.push(&tx, &small, [("b", ChangeEventType::ENTER, value(0), None)]);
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
            "topgun_live_stage_dropped_total{reason=\"after_loss\"} 0",
            "topgun_live_stage_dropped_total{reason=\"no_owner\"} 0",
            "topgun_live_stage_dropped_total{reason=\"peer_overflow\"} 0",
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
        registry.push_query_updates(&handle, &s, [("k", ChangeEventType::ENTER, value(1), None)]);
        assert_eq!(node.entries(), 1);
        assert!(node.bytes() > 0);
        drop(rx);
        registry.push_query_updates(
            &handle,
            &s,
            [("k2", ChangeEventType::ENTER, value(1), None)],
        );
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
                [(
                    format!("k{i}").as_str(),
                    ChangeEventType::ENTER,
                    value(1),
                    None,
                )],
            );
        }
        registry.push_query_updates(&b, &sb, [("k0", ChangeEventType::ENTER, value(1), None)]);
        assert!(!a.stage.is_marked(&sa));
        registry.push_query_updates(&b, &sb, [("k1", ChangeEventType::ENTER, value(1), None)]);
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
                        [(
                            format!("k{i}").as_str(),
                            ChangeEventType::ENTER,
                            value(i),
                            None,
                        )],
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

    // ---------------------------------------------------------------------
    // LWW map events
    // ---------------------------------------------------------------------

    /// The encoded `SERVER_EVENT` of `kind` for `key` of map `m`: a `PUT`
    /// carries `value` stamped `stamp` by the server.
    fn event(kind: MapEventKind, key: &str, stamp: u64, value: i64) -> Bytes {
        let payload = ServerEventPayload {
            map_name: "m".to_string(),
            event_type: if kind == MapEventKind::Remove {
                ServerEventType::REMOVE
            } else {
                ServerEventType::PUT
            },
            key: key.to_string(),
            record: (kind == MapEventKind::Put).then(|| LWWRecord {
                value: Some(rmpv::Value::from(value)),
                timestamp: Timestamp {
                    millis: stamp,
                    counter: 0,
                    node_id: "server".to_string(),
                },
                ttl_ms: None,
            }),
            or_record: None,
            or_tag: None,
        };
        Bytes::from(rmp_serde::to_vec_named(&Message::ServerEvent { payload }).expect("encodes"))
    }

    /// The client's state of one LWW key, as `SyncEngine.applyServerEvent`
    /// keeps it: its record `(stamp, value)` and whether it has a pending put
    /// of the key.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct ClientKey {
        record: Option<(u64, i64)>,
        pending: bool,
    }

    /// Applies one `SERVER_EVENT` frame as the client does: a `PUT` is merged
    /// (a higher stamp wins; a stamp at or below the record's is adopted when
    /// its value is the record's, `adoptServerEcho`), a `PUT` without a record
    /// is nothing, and a `REMOVE` forgets the key unless a put of it is
    /// pending.
    fn apply_event(client: &mut HashMap<String, ClientKey>, bytes: &[u8]) {
        let Message::ServerEvent { payload } = rmp_serde::from_slice(bytes).expect("decodes")
        else {
            panic!("not a SERVER_EVENT");
        };
        let state = client.entry(payload.key).or_insert(ClientKey {
            record: None,
            pending: false,
        });
        match payload.event_type {
            ServerEventType::PUT => {
                let Some(record) = payload.record else { return };
                let stamp = record.timestamp.millis;
                let value = record
                    .value
                    .as_ref()
                    .and_then(rmpv::Value::as_i64)
                    .expect("an integer value");
                let take = match state.record {
                    None => true,
                    Some((held, held_value)) => stamp > held || held_value == value,
                };
                if take {
                    state.record = Some((stamp, value));
                }
            }
            ServerEventType::REMOVE => {
                if !state.pending {
                    state.record = None;
                }
            }
            other => panic!("an OR event {other:?} in the stage"),
        }
    }

    /// The frames on `rx`, applied to `client`, fillers skipped.
    fn take_events(rx: &mut Rx, client: &mut HashMap<String, ClientKey>) -> usize {
        let mut n = 0;
        while let Ok(msg) = rx.try_recv() {
            if let OutboundMessage::Shared(bytes) = &msg {
                apply_event(client, bytes);
                n += 1;
            }
        }
        n
    }

    /// A frame tagged `tag`: a `REMOVE` when it starts with `r`.
    fn frame(tag: &'static str) -> MapFrame {
        MapFrame {
            remove: tag.starts_with('r'),
            bytes: Bytes::from_static(tag.as_bytes()),
        }
    }

    /// The tags of a slot's frames, in order.
    fn slot_tags(slot: &MapSlot) -> Vec<String> {
        std::iter::once(&slot.first)
            .chain(slot.second.as_ref())
            .map(|f| {
                assert_eq!(
                    f.remove,
                    f.bytes.starts_with(b"r"),
                    "a frame keeps its kind"
                );
                String::from_utf8(f.bytes.to_vec()).expect("a tag")
            })
            .collect()
    }

    #[test]
    fn the_map_event_fold_keeps_the_last_put_and_the_last_remove_in_order() {
        // (the slot's frames, the new frame, the folded frames); `p` a PUT, `r` a REMOVE.
        let table: [(&[&'static str], &'static str, &[&str]); 8] = [
            (&["p1"], "p2", &["p2"]),
            (&["p1"], "r2", &["p1", "r2"]),
            (&["r1"], "p2", &["r1", "p2"]),
            (&["r1"], "r2", &["r2"]),
            (&["r1", "p1"], "p2", &["r1", "p2"]),
            (&["r1", "p1"], "r2", &["p1", "r2"]),
            (&["p1", "r1"], "p2", &["r1", "p2"]),
            (&["p1", "r1"], "r2", &["p1", "r2"]),
        ];
        for (old, new, folded) in table {
            let mut slot = MapSlot {
                first: frame(old[0]),
                second: old.get(1).copied().map(frame),
                at: Instant::now(),
            };
            slot.fold(frame(new));
            assert_eq!(slot_tags(&slot), folded, "{old:?} + {new}");
        }
    }

    /// The initial client state of a key: no record, or a record whose stamp
    /// is below every server stamp of the run (`0..100`, any value), or at
    /// any stamp of the run or above it (`100..`, a client's own write
    /// stamped by a clock ahead of the server's) with a value no event
    /// carries.
    fn client_key() -> impl Strategy<Value = ClientKey> {
        (any::<bool>(), 0u64..400, 0i64..3, any::<bool>()).prop_map(
            |(held, stamp, value, pending)| ClientKey {
                record: held.then_some((stamp, if stamp < 100 { value } else { 99 })),
                pending,
            },
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2_000))]

        /// For any sequence of LWW events with rising server stamps, any
        /// interleaving of reads and any client state (a pending put
        /// included), the folded delivery leaves the client at the record
        /// the unfolded delivery does.
        #[test]
        fn folded_map_events_leave_the_client_at_the_unfolded_record(
            initial in proptest::collection::vec(client_key(), 3),
            ops in proptest::collection::vec((0usize..3, 0u8..5, 0i64..3, 0usize..3), 1..200)
        ) {
            let (stage, tx, mut rx, _requests) = stage(4);
            // Three quarters full from the start, so the first events of a key
            // already fold: they are the ones a stale client record meets.
            fill(&tx, 3);
            let start: HashMap<String, ClientKey> = initial
                .into_iter()
                .enumerate()
                .map(|(k, state)| (format!("k{k}"), state))
                .collect();
            let mut unfolded = start.clone();
            let mut folded = start;
            for (n, (k, kind, value, reads)) in ops.into_iter().enumerate() {
                let key = format!("k{k}");
                let kind = match kind {
                    0 | 1 => MapEventKind::Put,
                    2 | 3 => MapEventKind::Remove,
                    _ => MapEventKind::Empty,
                };
                let bytes = event(kind, &key, 100 + n as u64, value);
                apply_event(&mut unfolded, &bytes);
                stage.push_map_event(&tx, "m", &key, kind, bytes);
                for _ in 0..reads {
                    if let Ok(msg) = rx.try_recv() {
                        if let Some(bytes) = msg.payload() {
                            apply_event(&mut folded, bytes);
                        }
                        stage.pump();
                    }
                }
            }
            loop {
                stage.pump();
                let Ok(msg) = rx.try_recv() else { break };
                if let Some(bytes) = msg.payload() {
                    apply_event(&mut folded, bytes);
                }
            }
            prop_assert_eq!(stage.entries(), 0);
            prop_assert_eq!(stage.charge(), 0);
            prop_assert_eq!(folded, unfolded);
        }
    }

    /// A key's `REMOVE` and later `PUT` are pumped `REMOVE` first, in two
    /// frames: the `REMOVE` clears a record whose stamp the `PUT` alone does
    /// not beat, so the client ends at the `PUT`'s record.
    #[test]
    fn a_remove_then_put_is_pumped_remove_first() {
        let (stage, tx, mut rx, _requests) = stage(4);
        fill(&tx, 3);
        let remove = event(MapEventKind::Remove, "k", 5, 0);
        let put = event(MapEventKind::Put, "k", 6, 1);
        stage.push_map_event(&tx, "m", "k", MapEventKind::Remove, remove);
        stage.push_map_event(&tx, "m", "k", MapEventKind::Put, put);
        assert_eq!(stage.entries(), 1, "one slot of two frames");
        while rx.try_recv().is_ok() {}
        let mut client = HashMap::from([(
            "k".to_string(),
            ClientKey {
                record: Some((100, 99)),
                pending: false,
            },
        )]);
        let mut frames = 0;
        loop {
            stage.pump();
            let n = take_events(&mut rx, &mut client);
            if n == 0 {
                break;
            }
            frames += n;
        }
        assert_eq!(frames, 2);
        assert_eq!(
            client["k"].record,
            Some((6, 1)),
            "the client ends at the PUT"
        );
    }

    fn registry_with(
        max_entries: u64,
        max_bytes: u64,
        budget: u64,
    ) -> (Arc<ConnectionRegistry>, Arc<NodeStageBudget>) {
        let registry = Arc::new(ConnectionRegistry::new());
        let node = Arc::clone(registry.stage_budget());
        node.set_limits(max_entries, max_bytes, budget);
        (registry, node)
    }

    /// Stages `n` map events of distinct keys `{prefix}{i}` for `handle`.
    fn push_maps(registry: &ConnectionRegistry, handle: &ConnectionHandle, prefix: &str, n: usize) {
        for i in 0..n {
            let key = format!("{prefix}{i}");
            registry.push_map_events(
                [handle.id],
                "m",
                &key,
                MapEventKind::Put,
                &event(MapEventKind::Put, &key, 1, 1),
            );
        }
    }

    /// The value of the counter `series` (name and labels), 0 when absent.
    fn counter(render: &metrics_exporter_prometheus::PrometheusHandle, series: &str) -> u64 {
        let prefix = format!("{series} ");
        render
            .render()
            .lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()).map(str::to_string))
            .map_or(0, |n| n.parse().expect("a count"))
    }

    fn stage_overflow_losses(render: &metrics_exporter_prometheus::PrometheusHandle) -> u64 {
        counter(
            render,
            "topgun_live_event_loss_disconnects_total{cause=\"stage_overflow\"}",
        )
    }

    fn stage_dropped(render: &metrics_exporter_prometheus::PrometheusHandle, reason: &str) -> u64 {
        counter(
            render,
            &format!("topgun_live_stage_dropped_total{{reason=\"{reason}\"}}"),
        )
    }

    /// Map events alone at a bound: the connection takes an owed loss
    /// (`stage_overflow`) and its stage drops them.
    #[test]
    fn map_events_alone_at_a_bound_disconnect_the_connection() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let (registry, node) = registry_with(5, STAGE_MAX_BYTES, NODE_STAGE_BUDGET);
            let (handle, _rx) = registry.register(ConnectionKind::Client, &small_config());
            fill(&handle.tx, 3);
            push_maps(&registry, &handle, "k", 5);
            assert!(!handle.is_cancelled(), "at the bound, not past it");
            assert_eq!(stage_overflow_losses(&render), 0);
            push_maps(&registry, &handle, "x", 1);
            assert!(handle.is_cancelled(), "past the bound with no query stream");
            assert!(handle.owed_closed());
            assert_eq!(stage_overflow_losses(&render), 1);
            assert_eq!(handle.stage.entries(), 0, "the stage dropped them");
            assert_eq!(node.entries(), 0);
            assert_eq!(node.bytes(), 0);
        });
    }

    /// Map-event entries count in the bound, but the victim is a query
    /// stream, also a smaller one than the map's.
    #[test]
    fn the_victim_of_an_overflow_is_always_a_query_stream() {
        let (registry, _node) = registry_with(5, STAGE_MAX_BYTES, NODE_STAGE_BUDGET);
        let (handle, _rx) = registry.register(ConnectionKind::Client, &small_config());
        let s = sub("q");
        handle.stage.install(&s);
        fill(&handle.tx, 3);
        push_maps(&registry, &handle, "k", 4);
        registry.push_query_updates(&handle, &s, [("a", ChangeEventType::ENTER, value(0), None)]);
        push_maps(&registry, &handle, "x", 1);
        assert!(handle.stage.is_marked(&s), "the query stream is the victim");
        assert_eq!(handle.stage.map_entries(), 5, "the map events are kept");
        assert!(!handle.is_cancelled());
    }

    /// Overflows a connection's stage `rounds` times, each by refilling its
    /// query stream `s` once its previous re-snapshot was written, with
    /// `map_keys` map events staged; returns the re-snapshot requests sent.
    fn overflow_rounds(
        registry: &ConnectionRegistry,
        handle: &ConnectionHandle,
        requests: &mut Requests,
        s: &Arc<QuerySubscription>,
        rounds: usize,
    ) -> usize {
        let mut sent = 0;
        for round in 0..rounds {
            let mut i = 0;
            while !handle.stage.is_marked(s) && !handle.is_cancelled() {
                let key = format!("r{round}-{i}");
                registry.push_query_updates(
                    handle,
                    s,
                    [(key.as_str(), ChangeEventType::ENTER, value(0), None)],
                );
                i += 1;
            }
            if handle.is_cancelled() {
                break;
            }
            let request = requests.try_recv().expect("the victim's request");
            assert_eq!(request.query_id, s.query_id);
            sent += 1;
            let id = handle.stage.end_drop(s).expect("a stream");
            handle.stage.hold_until_written(id, 0);
            handle.stage.release(id);
        }
        sent
    }

    /// The fifth shed driven by map events within 10 s disconnects the
    /// connection (`stage_overflow`) instead of re-snapshotting again; a
    /// shed older than the window no longer counts, and sheds driven by
    /// query updates never count.
    #[test]
    fn the_fifth_map_driven_shed_within_the_window_disconnects() {
        for (map_keys, aged, disconnected) in
            [(12, false, true), (12, true, false), (9, false, false)]
        {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let render = recorder.handle();
            metrics::with_local_recorder(&recorder, || {
                let (registry, _node) = registry_with(20, STAGE_MAX_BYTES, NODE_STAGE_BUDGET);
                let mut requests = registry.take_resnapshot_requests().expect("the receiver");
                let (handle, _rx) = registry.register(ConnectionKind::Client, &small_config());
                let s = sub("q");
                handle.stage.install(&s);
                fill(&handle.tx, 3);
                push_maps(&registry, &handle, "k", map_keys);
                let mut sent = overflow_rounds(&registry, &handle, &mut requests, &s, 4);
                assert_eq!(sent, 4, "map_keys={map_keys}: four re-snapshots");
                if aged {
                    handle.stage.age_map_sheds(MAP_SHED_WINDOW);
                }
                sent += overflow_rounds(&registry, &handle, &mut requests, &s, 1);
                let case = format!("map_keys={map_keys} aged={aged}");
                assert_eq!(handle.is_cancelled(), disconnected, "{case}");
                assert_eq!(
                    stage_overflow_losses(&render),
                    u64::from(disconnected),
                    "{case}"
                );
                assert_eq!(sent, if disconnected { 4 } else { 5 }, "{case}");
            });
        }
    }

    /// Over the node budget with map events only: step 2 disconnects the
    /// connection with the most staged map-event bytes until the node is
    /// within the budget, and the other keeps its entries.
    #[test]
    fn the_node_budget_disconnects_the_connection_with_the_most_map_bytes() {
        let charge = event(MapEventKind::Put, "k0", 1, 1).len() as u64 + ENTRY_OVERHEAD;
        let (registry, node) =
            registry_with(STAGE_MAX_ENTRIES, STAGE_MAX_BYTES, 3 * charge + charge / 2);
        let (a, _a_rx) = registry.register(ConnectionKind::Client, &small_config());
        let (b, _b_rx) = registry.register(ConnectionKind::Client, &small_config());
        fill(&a.tx, 3);
        fill(&b.tx, 3);
        push_maps(&registry, &a, "k", 3);
        assert!(!a.is_cancelled());
        push_maps(&registry, &b, "k", 1);
        assert!(a.is_cancelled(), "the connection with the most map bytes");
        assert_eq!(a.stage.entries(), 0);
        assert!(!b.is_cancelled(), "the other keeps its entries");
        assert_eq!(b.stage.entries(), 1);
        assert!(!node.over_budget());
        assert_eq!(node.bytes(), charge);
    }

    /// A bound passed only with an in-flight re-snapshot's charge is waited
    /// out, also when map events are staged: the charge ends with its write.
    #[test]
    fn an_in_flight_resnapshot_alone_over_the_bound_is_waited_out() {
        let (registry, _node) = registry_with(STAGE_MAX_ENTRIES, 10_000, NODE_STAGE_BUDGET);
        let mut requests = registry.take_resnapshot_requests().expect("the receiver");
        let (handle, _rx) = registry.register(ConnectionKind::Client, &small_config());
        let s = sub("q");
        handle.stage.install(&s);
        fill(&handle.tx, 3);
        let id = resnapshot_in_flight(&handle.stage, &mut requests, &s, 9_000);
        push_maps(&registry, &handle, "k", 1);
        assert!(!handle.is_cancelled());
        // Re-charged past the bound: the in-flight charge alone passes it.
        handle.stage.hold_until_written(id, 20_000);
        assert!(!handle.is_cancelled(), "the in-flight charge is waited out");
        assert!(!handle.stage.is_lost());
        assert_eq!(handle.stage.map_entries(), 1, "the map event waits");
        // Staged entries that pass the bound on their own still disconnect.
        let (other, _other_rx) = registry.register(ConnectionKind::Client, &small_config());
        fill(&other.tx, 3);
        let slots = 10_000 / (event(MapEventKind::Put, "k0", 1, 1).len() as u64 + ENTRY_OVERHEAD);
        push_maps(
            &registry,
            &other,
            "k",
            usize::try_from(slots).expect("fits") + 1,
        );
        assert!(other.is_cancelled());
    }

    /// In-flight re-snapshots are never shed, so the node budget's second
    /// step runs only while the staged entries alone pass the budget: it
    /// disconnects no one for the in-flight share, and stops once the staged
    /// share is within the budget.
    #[test]
    fn in_flight_resnapshots_over_the_node_budget_disconnect_no_one() {
        let charge = event(MapEventKind::Put, "k0", 1, 1).len() as u64 + ENTRY_OVERHEAD;
        let (registry, node) = registry_with(STAGE_MAX_ENTRIES, STAGE_MAX_BYTES, 4 * charge);
        let mut requests = registry.take_resnapshot_requests().expect("the receiver");
        let (c, _c_rx) = registry.register(ConnectionKind::Client, &small_config());
        let s = sub("q");
        c.stage.install(&s);
        let encoded = usize::try_from(20 * charge).expect("fits");
        let _id = resnapshot_in_flight(&c.stage, &mut requests, &s, encoded);
        let (a, _a_rx) = registry.register(ConnectionKind::Client, &small_config());
        let (b, _b_rx) = registry.register(ConnectionKind::Client, &small_config());
        fill(&a.tx, 3);
        fill(&b.tx, 3);
        push_maps(&registry, &a, "k", 2);
        push_maps(&registry, &b, "k", 1);
        assert!(
            node.over_budget(),
            "over the budget with the in-flight charge"
        );
        assert!(!node.staged_over_budget());
        assert!(
            !a.is_cancelled() && !b.is_cancelled(),
            "no one is disconnected"
        );
        assert_eq!(a.stage.map_entries(), 2);
        push_maps(&registry, &a, "x", 3);
        assert!(a.is_cancelled(), "the staged share passed the budget");
        assert!(
            !b.is_cancelled(),
            "and is within it once a's events are dropped"
        );
        assert_eq!(b.stage.map_entries(), 1);
        assert!(!node.staged_over_budget());
    }

    /// The node shed's first step counts toward the rate limit too: with map
    /// events at half a bound, its fifth shed of a connection within 10 s
    /// disconnects it.
    #[test]
    fn the_fifth_map_driven_node_shed_within_the_window_disconnects() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let (registry, node) = registry_with(20, STAGE_MAX_BYTES, NODE_STAGE_BUDGET);
            let mut requests = registry.take_resnapshot_requests().expect("the receiver");
            let (handle, _rx) = registry.register(ConnectionKind::Client, &small_config());
            let s = sub("q");
            handle.stage.install(&s);
            fill(&handle.tx, 3);
            push_maps(&registry, &handle, "k", 12);
            // The second query entry of a round takes the node over its budget,
            // far below the stage's own bound.
            let entry = charge_of(&value(0));
            node.set_limits(20, STAGE_MAX_BYTES, node.bytes() + entry + entry / 2);
            let mut sent = overflow_rounds(&registry, &handle, &mut requests, &s, 4);
            assert_eq!(sent, 4, "four node sheds re-snapshot");
            assert!(!handle.is_cancelled());
            sent += overflow_rounds(&registry, &handle, &mut requests, &s, 1);
            assert_eq!(sent, 4);
            assert!(handle.is_cancelled(), "the fifth disconnects");
            assert_eq!(stage_overflow_losses(&render), 1);
        });
    }

    /// A cluster peer takes no owed loss: at a bound with map events only, they
    /// are dropped, logged and counted, its later pushes are staged, and the
    /// node budget's second step never chooses it.
    #[test]
    fn a_cluster_peers_map_events_are_dropped_and_counted_never_lost() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let (registry, node) = registry_with(5, STAGE_MAX_BYTES, NODE_STAGE_BUDGET);
            let (peer, _rx) = registry.register(ConnectionKind::ClusterPeer, &small_config());
            fill(&peer.tx, 3);
            push_maps(&registry, &peer, "k", 6);
            assert!(!peer.stage.is_lost(), "a peer never enters the lost state");
            assert_eq!(peer.stage.entries(), 0);
            assert_eq!(stage_dropped(&render, "peer_overflow"), 6);
            assert_eq!(stage_overflow_losses(&render), 0);
            push_maps(&registry, &peer, "x", 1);
            assert_eq!(peer.stage.entries(), 1, "a later push is staged");
            node.set_limits(STAGE_MAX_ENTRIES, STAGE_MAX_BYTES, 1);
            push_maps(&registry, &peer, "y", 1);
            assert_eq!(peer.stage.map_entries(), 2, "step 2 does not choose a peer");
            assert_eq!(stage_dropped(&render, "peer_overflow"), 6);
        });
    }

    /// A loss on a stage with no connection to signal is logged and counted,
    /// and so is every push dropped after a loss.
    #[test]
    fn a_loss_with_no_connection_and_the_pushes_after_it_are_counted() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let (tx, _rx) = mpsc::channel(4);
            let (requests_tx, _requests) = mpsc::unbounded_channel();
            let node = Arc::new(NodeStageBudget::default());
            node.set_limits(1, STAGE_MAX_BYTES, NODE_STAGE_BUDGET);
            let stage = DeltaStage::new(ConnectionId(1), tx.downgrade(), node, requests_tx);
            fill(&tx, 3);
            for key in ["a", "b"] {
                let frame = event(MapEventKind::Put, key, 1, 1);
                stage.push_map_event(&tx, "m", key, MapEventKind::Put, frame);
            }
            assert!(stage.is_lost());
            assert_eq!(stage_dropped(&render, "no_owner"), 1);
            let frame = event(MapEventKind::Put, "c", 1, 1);
            stage.push_map_event(&tx, "m", "c", MapEventKind::Put, frame);
            let s = sub("q");
            stage.install(&s);
            stage.push(&tx, &s, [("d", ChangeEventType::ENTER, value(1), None)]);
            assert_eq!(stage_dropped(&render, "after_loss"), 2);
        });
    }

    /// A `PUT` without a record folded into a staged entry changes nothing,
    /// and is not counted as a fold.
    #[test]
    fn an_empty_put_folded_into_an_entry_changes_and_counts_nothing() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let (stage, tx, mut rx, _requests) = stage(4);
            fill(&tx, 3);
            let put = event(MapEventKind::Put, "k", 5, 1);
            stage.push_map_event(&tx, "m", "k", MapEventKind::Put, put);
            let empty = event(MapEventKind::Empty, "k", 6, 0);
            stage.push_map_event(&tx, "m", "k", MapEventKind::Empty, empty);
            assert_eq!(stage.entries(), 1);
            assert_eq!(
                counter(
                    &render,
                    "topgun_live_stage_folds_total{result=\"replaced\"}"
                ),
                0
            );
            while rx.try_recv().is_ok() {}
            let mut client = HashMap::new();
            loop {
                stage.pump();
                if take_events(&mut rx, &mut client) == 0 {
                    break;
                }
            }
            assert_eq!(client["k"].record, Some((5, 1)));
        });
    }

    /// An overflow passed only with an in-flight re-snapshot's charge marks
    /// its victim but is not a shed event: with map events at half the byte
    /// bound, six streams overflowing that way leave the connection
    /// connected.
    #[test]
    fn overflows_of_the_in_flight_charge_alone_do_not_count_toward_the_rate_limit() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let slot = event(MapEventKind::Put, "k0", 1, 1).len() as u64 + ENTRY_OVERHEAD;
            let (registry, _node) = registry_with(STAGE_MAX_ENTRIES, 20 * slot, NODE_STAGE_BUDGET);
            let mut requests = registry.take_resnapshot_requests().expect("the receiver");
            let (handle, _rx) = registry.register(ConnectionKind::Client, &small_config());
            fill(&handle.tx, 3);
            push_maps(&registry, &handle, "k", 10);
            let held = sub("q0");
            handle.stage.install(&held);
            let encoded = usize::try_from(10 * slot - ENTRY_OVERHEAD).expect("fits");
            let _id = resnapshot_in_flight(&handle.stage, &mut requests, &held, encoded);
            for i in 1..=6 {
                let s = sub(&format!("q{i}"));
                handle.stage.install(&s);
                registry.push_query_updates(
                    &handle,
                    &s,
                    [("a", ChangeEventType::ENTER, value(0), None)],
                );
                assert!(handle.stage.is_marked(&s), "stream {i} is re-snapshotted");
            }
            assert!(
                !handle.is_cancelled(),
                "the in-flight charge feeds no rate limit"
            );
            assert_eq!(stage_overflow_losses(&render), 0);
            assert_eq!(handle.stage.map_entries(), 10);
        });
    }

    /// While only in-flight re-snapshots keep the node over its budget, the
    /// node sheds nothing: no shed lowers them, so its first step marks no
    /// stream, counts nothing and disconnects no one.
    #[test]
    fn the_node_budget_sheds_nothing_for_in_flight_bytes_alone() {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            let slot = event(MapEventKind::Put, "k0", 1, 1).len() as u64 + ENTRY_OVERHEAD;
            let (registry, node) = registry_with(20, STAGE_MAX_BYTES, 20 * slot);
            let mut requests = registry.take_resnapshot_requests().expect("the receiver");
            let (c, _c_rx) = registry.register(ConnectionKind::Client, &small_config());
            let held = sub("held");
            c.stage.install(&held);
            let encoded = usize::try_from(30 * slot).expect("fits");
            let _id = resnapshot_in_flight(&c.stage, &mut requests, &held, encoded);
            let (handle, _rx) = registry.register(ConnectionKind::Client, &small_config());
            let s = sub("q");
            handle.stage.install(&s);
            fill(&handle.tx, 3);
            push_maps(&registry, &handle, "k", 12);
            for i in 0..5 {
                registry.push_query_updates(
                    &handle,
                    &s,
                    [(
                        format!("r{i}").as_str(),
                        ChangeEventType::ENTER,
                        value(0),
                        None,
                    )],
                );
            }
            assert!(node.over_budget() && !node.staged_over_budget());
            assert!(!handle.stage.is_marked(&s), "no stream is re-snapshotted");
            assert_eq!(handle.stage.entries(), 17, "every entry stays staged");
            assert!(requests.try_recv().is_err(), "no re-snapshot is requested");
            assert!(!handle.is_cancelled() && !c.is_cancelled());
            assert_eq!(stage_overflow_losses(&render), 0);
        });
    }
}
