//! Query domain service for live query subscriptions.
//!
//! Manages an in-memory `QueryRegistry` of standing query subscriptions,
//! evaluates queries against `RecordStore` contents, and pushes incremental
//! `QUERY_UPDATE` messages (ENTER/UPDATE/LEAVE) to subscribers through
//! [`QueryRegistry::deliver_mutation`], the one live-delivery path, which the
//! registry's fan-out lanes run for every applied write `CrdtService` enqueues
//! on them (TG-FAN-001).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use dashmap::DashMap;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use topgun_core::hlc::Timestamp;
use topgun_core::LWWRecord;
use tower::Service;

use topgun_core::messages::base::{ChangeEventType, Query};
use topgun_core::messages::query::{
    KeyStamp, QueryRespMessage, QueryRespPayload, QueryResultEntry,
};
use topgun_core::messages::vector::{
    VectorSearchPayload, VectorSearchRespPayload, VectorSearchResult,
};
use topgun_core::messages::{Message, ServerEventPayload};
use topgun_core::vector::distance::DistanceMetric;

use crate::dag::coordinator::{run_dag_local, ClusterQueryCoordinator};
use crate::dag::types::QueryConfig;
use crate::query::cursor::{
    build_next_cursor, classify_cursor_status, cursor_query_hashes, decode_cursor, SortValue,
};
use crate::query::delta_buffer::{
    Captured, Closing, DeltaBuffer, DeltaEntry, QUERY_SNAPSHOT_OVERFLOW,
};
use crate::query::sub_index::{Candidates, MapIndex, Placement, Removed, Subscribers};
use crate::query::window::{LiveWindow, WindowDelta};

use tracing::Instrument;

#[cfg(test)]
use crate::query::sub_index::Step;

use crate::network::connection::{
    ConnectionHandle, ConnectionId, ConnectionRegistry, OutboundMessage, OwedLoss,
};
use crate::network::delta_stage::{ResnapshotOutcome, ResnapshotRequest};
use crate::service::dispatch::OPERATION_PANICS_TOTAL;
use crate::service::domain::crdt::panic_payload_message;
use crate::service::domain::fanout_lane::{FanoutLanes, LaneTicket};
use crate::service::domain::index::attribute::AttributeExtractor;
use crate::service::domain::index::query_optimizer::index_aware_evaluate;
use crate::service::domain::index::IndexObserverFactory;
use crate::service::domain::predicate::{
    execute_query as predicate_execute_query, matches_query, patterns_of, value_to_rmpv,
    QueryPatterns, MAX_PREDICATE_COMPILED, TURN,
};
use crate::service::operation::{
    service_names, Operation, OperationError, OperationResponse, SubscribeSlot, ALL_ERROR_KINDS,
};
use crate::service::registry::{ManagedService, ServiceContext};
use crate::storage::expiry::lww_is_live;
use crate::storage::record::RecordValue;
use crate::storage::RecordStoreFactory;

/// Machine-distinguishable `SqlQueryResp.code` returned when SQL is unavailable
/// (the `datafusion` feature is compiled out, or compiled in without a wired
/// backend). Clients match on this code rather than the human-readable message.
pub const SQL_FEATURE_DISABLED_CODE: &str = "FEATURE_DISABLED";

/// Distinct keys a live subscribe's snapshot buffer captures before it
/// overflows (TG-LIVE-001(c)).
const SNAPSHOT_BUFFER_CAPACITY: usize = 4096;

/// `QUERY_RESP.code` of a `QUERY_SUB` that failed, other than by a live
/// subscribe shed or timed out before its registration (TG-LIVE-006).
pub const QUERY_FAILED: &str = "QUERY_FAILED";

/// Subscribe tasks a node admits at once: the capacity of the global worker's
/// inbox, which bounded the subscribes waiting for it before their scans left
/// it. One past the bound is refused with the transient `Overloaded`
/// (TG-LIVE-006).
pub(crate) const SUBSCRIBE_TASKS_MAX: usize = 256;

/// Subscribe slots of one connection: the `QUERY_SUB`s it may have admitted or
/// waiting at once, so that one connection cannot take every node-wide subscribe
/// task and have other connections' subscribes refused (TG-LIVE-006).
pub(crate) const SUBSCRIBE_SLOTS_PER_CONNECTION: usize = 32;

const _: () = assert!(SUBSCRIBE_SLOTS_PER_CONNECTION < SUBSCRIBE_TASKS_MAX);

/// The most subscribe and re-snapshot scans a node runs at once, whatever its
/// cores: each scan materialises up to `max_query_records` rows on the runtime
/// threads the partition workers use.
const SCAN_PERMITS_MAX: usize = 16;

/// Gauge of the subscribe tasks running.
const SUBSCRIBE_TASKS: &str = "topgun_query_subscribe_tasks";
/// Counter of the error answers sent to a `QUERY_SUB`, by error kind.
const QUERY_SUB_FAILURES_TOTAL: &str = "topgun_query_sub_failures_total";
/// The `kind` of a `QUERY_SUB` this server could not read.
const UNREADABLE_QUERY: &str = "unreadable_query";
/// Gauge of the scans waiting for a scan permit.
const SCAN_WAITERS: &str = "topgun_query_scan_waiters";
/// Gauge of how long the oldest waiting scan has waited, in seconds.
const SCAN_OLDEST_WAIT_SECONDS: &str = "topgun_query_scan_oldest_wait_seconds";
/// Gauge of the node's `QUERY_SUB`s, summed over its connections, waiting for
/// a subscribe slot of their own connection.
const SUBSCRIBE_SLOT_WAITERS_GAUGE: &str = "topgun_query_subscribe_slot_waiters";
/// Gauge of how long the node's oldest `QUERY_SUB` waiting for a subscribe slot
/// of its connection has waited, in seconds.
const SUBSCRIBE_SLOT_OLDEST_WAIT_SECONDS: &str = "topgun_query_subscribe_slot_oldest_wait_seconds";
/// Gauge of the subscribe tasks waiting for a node permit again after their
/// client's outbound queue freed a slot.
const SUBSCRIBE_TASK_WAITERS: &str = "topgun_query_subscribe_task_waiters";
/// Gauge of how long the oldest of them has waited, in seconds.
const SUBSCRIBE_TASK_OLDEST_WAIT_SECONDS: &str = "topgun_query_subscribe_task_oldest_wait_seconds";

/// Scan permits of a node: its cores, between 1 and [`SCAN_PERMITS_MAX`].
fn default_scan_permits() -> usize {
    std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .clamp(1, SCAN_PERMITS_MAX)
}

/// Describes the subscribe-task, scan-permit and subscribe-slot series and
/// registers every one at zero, `topgun_query_sub_failures_total` with each error kind, so the
/// first scrape shows them. The gauges are process-wide and set to zero by
/// every `QueryService::new`: a process runs one query service; one that
/// builds several (tests) reads them per recorder.
fn register_query_sub_metrics() {
    metrics::describe_gauge!(SUBSCRIBE_TASKS, "QUERY_SUB tasks running on this node");
    metrics::describe_counter!(
        QUERY_SUB_FAILURES_TOTAL,
        "Error answers sent to a QUERY_SUB, by error kind"
    );
    metrics::describe_gauge!(SCAN_WAITERS, "Query scans waiting for a scan permit");
    metrics::describe_gauge!(
        SCAN_OLDEST_WAIT_SECONDS,
        "How long the oldest query scan waiting for a scan permit has waited"
    );
    metrics::describe_gauge!(
        SUBSCRIBE_SLOT_WAITERS_GAUGE,
        "QUERY_SUBs of the node, summed over its connections, waiting for a subscribe slot of their own connection"
    );
    metrics::describe_gauge!(
        SUBSCRIBE_SLOT_OLDEST_WAIT_SECONDS,
        "How long the oldest QUERY_SUB of the node waiting for a subscribe slot of its connection has waited"
    );
    metrics::describe_gauge!(
        SUBSCRIBE_TASK_WAITERS,
        "QUERY_SUB tasks waiting for a node permit again after their client's outbound queue freed a slot"
    );
    metrics::describe_gauge!(
        SUBSCRIBE_TASK_OLDEST_WAIT_SECONDS,
        "How long the oldest QUERY_SUB task waiting for a node permit again has waited"
    );
    metrics::gauge!(SUBSCRIBE_TASKS).set(0.0);
    metrics::gauge!(SCAN_WAITERS).set(0.0);
    metrics::gauge!(SCAN_OLDEST_WAIT_SECONDS).set(0.0);
    metrics::gauge!(SUBSCRIBE_SLOT_WAITERS_GAUGE).set(0.0);
    metrics::gauge!(SUBSCRIBE_SLOT_OLDEST_WAIT_SECONDS).set(0.0);
    metrics::gauge!(SUBSCRIBE_TASK_WAITERS).set(0.0);
    metrics::gauge!(SUBSCRIBE_TASK_OLDEST_WAIT_SECONDS).set(0.0);
    // `UNREADABLE_QUERY` is no error an operation ends with, so it is not among them.
    for kind in ALL_ERROR_KINDS.into_iter().chain([UNREADABLE_QUERY]) {
        metrics::counter!(QUERY_SUB_FAILURES_TOTAL, "kind" => kind).increment(0);
    }
}

/// The answer to a `QUERY_SUB` that failed with `error`: its query id and
/// `QUERY_FAILED`, with a fixed text naming only the error kind, never the
/// error's message, which may name a map, a tenant or an internal detail
/// (TG-LIVE-006). The transport and the subscribe task both build it here.
#[must_use]
pub(crate) fn query_sub_failed_frame(query_id: &str, error: &OperationError) -> Message {
    query_resp(query_sub_failed(query_id, error))
}

/// The payload of [`query_sub_failed_frame`], which is also the item of a query
/// that failed over HTTP `/sync`.
pub(crate) fn query_sub_failed(query_id: &str, error: &OperationError) -> QueryRespPayload {
    query_failed(
        query_id,
        format!("the query could not be served: {}", error.error_kind()),
    )
}

/// `QUERY_FAILED` for `query_id`; `error` is a text of the server's own.
fn query_failed(query_id: &str, error: String) -> QueryRespPayload {
    QueryRespPayload {
        query_id: query_id.to_string(),
        error: Some(error),
        code: Some(QUERY_FAILED.to_string()),
        ..Default::default()
    }
}

fn query_resp(payload: QueryRespPayload) -> Message {
    Message::QueryResp(QueryRespMessage { payload })
}

/// Why a `QUERY_SUB` cannot be read by this server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnreadableQuery {
    /// It does not decode, such as one with an operator the server does not know.
    Frame,
    /// A `regex` or `like` pattern in it does not compile or is to be read from the
    /// record, or its patterns are too many or too large.
    Pattern,
}

/// The answer to a `QUERY_SUB` this server cannot read, counted under a kind of
/// its own. The text says which of the two it is and holds nothing of the
/// request (TG-LIVE-006).
pub(crate) fn unreadable_query_frame(query_id: &str, why: UnreadableQuery) -> Message {
    query_resp(unreadable_query(query_id, why))
}

/// The payload of [`unreadable_query_frame`], counted as it is built.
pub(crate) fn unreadable_query(query_id: &str, why: UnreadableQuery) -> QueryRespPayload {
    metrics::counter!(QUERY_SUB_FAILURES_TOTAL, "kind" => UNREADABLE_QUERY).increment(1);
    let error = match why {
        UnreadableQuery::Frame => "the query could not be read by this server",
        UnreadableQuery::Pattern => {
            "a regular expression of the query is invalid, or its patterns are too many or too large"
        }
    };
    query_failed(query_id, error.to_string())
}

/// Counts one error answer sent to a `QUERY_SUB`.
pub(crate) fn count_query_sub_failure(error: &OperationError) {
    metrics::counter!(QUERY_SUB_FAILURES_TOTAL, "kind" => error.error_kind()).increment(1);
}

/// Counts a running subscribe task while it lives.
struct SubscribeTaskCount;

impl SubscribeTaskCount {
    fn enter() -> Self {
        metrics::gauge!(SUBSCRIBE_TASKS).increment(1.0);
        Self
    }
}

impl Drop for SubscribeTaskCount {
    fn drop(&mut self) {
        metrics::gauge!(SUBSCRIBE_TASKS).decrement(1.0);
    }
}

/// The waiters of one permit queue (scans, `QUERY_SUB`s waiting for a
/// subscribe slot, or subscribe tasks waiting for a node permit again), by
/// arrival, with when each began to wait; published as
/// the waiter count and the oldest wait under the queue's two gauges, so the
/// queue's depth and head age are both visible (TG-LIVE-006).
pub(crate) struct Waiters {
    depth_gauge: &'static str,
    oldest_gauge: &'static str,
    waiting: parking_lot::Mutex<(u64, BTreeMap<u64, Instant>)>,
}

impl Waiters {
    fn new(depth_gauge: &'static str, oldest_gauge: &'static str) -> Self {
        Self {
            depth_gauge,
            oldest_gauge,
            waiting: parking_lot::Mutex::default(),
        }
    }

    /// Waits for a permit of `permits` as a metered waiter (TG-LIVE-006).
    /// `None` if `cancel` is or becomes cancelled, or if the permits were
    /// closed, which nothing does.
    pub(crate) async fn acquire(
        self: &Arc<Self>,
        permits: &Arc<Semaphore>,
        cancel: Option<&CancellationToken>,
    ) -> Option<OwnedSemaphorePermit> {
        // Checked before the fast path: a dead connection is admitted nothing,
        // also not by a free permit.
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        // A free permit means nobody waits: the semaphore hands a released
        // permit to its first waiter.
        if let Ok(permit) = Arc::clone(permits).try_acquire_owned() {
            return Some(permit);
        }
        let _waiter = self.enter();
        // One acquire for the whole wait: a new one per tick would give up the
        // waiter's place in the semaphore's queue every second.
        let acquire = Arc::clone(permits).acquire_owned();
        tokio::pin!(acquire);
        let cancelled = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(cancelled);
        let period = Duration::from_secs(1);
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        loop {
            tokio::select! {
                biased;
                () = &mut cancelled => return None,
                permit = &mut acquire => return permit.ok(),
                _ = tick.tick() => self.refresh(),
            }
        }
    }

    /// Enters a waiter, left when the returned entry drops.
    fn enter(self: &Arc<Self>) -> Waiter {
        let mut waiting = self.waiting.lock();
        waiting.0 += 1;
        let seq = waiting.0;
        waiting.1.insert(seq, Instant::now());
        self.publish(&waiting.1);
        Waiter {
            waiters: Arc::clone(self),
            seq,
        }
    }

    fn refresh(&self) {
        self.publish(&self.waiting.lock().1);
    }

    /// Sets both gauges; the first entry is the oldest, its key the smallest.
    #[allow(clippy::cast_precision_loss)]
    fn publish(&self, waiting: &BTreeMap<u64, Instant>) {
        metrics::gauge!(self.depth_gauge).set(waiting.len() as f64);
        let oldest = waiting
            .values()
            .next()
            .map_or(0.0, |since| since.elapsed().as_secs_f64());
        metrics::gauge!(self.oldest_gauge).set(oldest);
    }
}

/// One waiter of a permit queue; it leaves on drop, also when its task is
/// aborted.
struct Waiter {
    waiters: Arc<Waiters>,
    seq: u64,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut waiting = self.waiters.waiting.lock();
        waiting.1.remove(&self.seq);
        self.waiters.publish(&waiting.1);
    }
}

/// The `QUERY_SUB`s waiting for a subscribe slot of their connection. It is
/// process-wide because the WebSocket transport, which waits on it, has no
/// handle on the query service; its gauges are process-wide anyway.
pub(crate) static SUBSCRIBE_SLOT_WAITERS: std::sync::LazyLock<Arc<Waiters>> =
    std::sync::LazyLock::new(|| {
        Arc::new(Waiters::new(
            SUBSCRIBE_SLOT_WAITERS_GAUGE,
            SUBSCRIBE_SLOT_OLDEST_WAIT_SECONDS,
        ))
    });

/// Waits for one of a connection's subscribe slots, as a metered waiter
/// (TG-LIVE-006). `None` means the connection's token was cancelled: a
/// cancelled wait admits nothing.
pub(crate) async fn acquire_subscribe_slot(
    slots: &Arc<Semaphore>,
    cancel: &CancellationToken,
) -> Option<OwnedSemaphorePermit> {
    SUBSCRIBE_SLOT_WAITERS.acquire(slots, Some(cancel)).await
}

// ---------------------------------------------------------------------------
// QuerySubscription
// ---------------------------------------------------------------------------

/// A standing query subscription registered by a client.
pub struct QuerySubscription {
    /// Unique identifier for this subscription.
    pub query_id: String,
    /// Connection that owns this subscription.
    pub connection_id: ConnectionId,
    /// Map being queried.
    pub map_name: String,
    /// The query parameters (filter, sort, pagination).
    pub query: Query,
    /// Sorted top-N window maintaining live membership for this subscription.
    ///
    /// Interior-mutable (its state lives behind a `Mutex`), so mutations route through
    /// `apply_mutation(&self, …)` over the `Arc<QuerySubscription>` with no `&mut` path.
    /// This is the single authoritative window algorithm — live delivery and the
    /// snapshot fold derive every ENTER/UPDATE/LEAVE (including top-N displacement
    /// and promotion) from it, through [`QuerySubscription::apply_and_project`].
    pub live_window: Arc<LiveWindow>,
    /// Optional field projection list. When `Some`, only these fields are
    /// included in `QUERY_RESP` and `QUERY_UPDATE` payloads sent to this subscriber.
    pub fields: Option<Vec<String>>,
    /// The snapshot buffer (TG-LIVE-001): active from before the subscription
    /// is registered until its subscribe enqueues the snapshot. While active,
    /// live delivery records every write of the map in it, the subscriber's
    /// own included, and the subscribe folds them into the snapshot.
    pub delta_buffer: Arc<DeltaBuffer>,
}

impl QuerySubscription {
    /// Runs writes through this subscription's window at once (one write on
    /// the live path, every captured write in the snapshot fold) and returns
    /// the deltas the subscriber is sent: the window's delta set (ENTER,
    /// displacement LEAVE, promotion ENTER, in-window UPDATE, delete LEAVE),
    /// with ENTER and UPDATE values projected to `fields` and LEAVE values
    /// `Nil`. A paged subscription's window holds no row at or before its
    /// cursor, so a row moved there leaves through an ordinary LEAVE.
    ///
    /// Live delivery and the snapshot fold share it, so a write folded into
    /// the snapshot leaves the window and the rows exactly as the live path
    /// would have (TG-LIVE-001(b)).
    #[must_use]
    pub fn apply_and_project<'a>(
        &self,
        mutations: impl IntoIterator<Item = (&'a str, Option<&'a rmpv::Value>, bool)>,
    ) -> Vec<WindowDelta> {
        self.apply_and_project_then(mutations, |deltas| deltas)
    }

    /// [`apply_and_project`](Self::apply_and_project), with `then` run on the
    /// projected deltas through [`LiveWindow::apply_batch_then`].
    pub fn apply_and_project_then<'a, R>(
        &self,
        mutations: impl IntoIterator<Item = (&'a str, Option<&'a rmpv::Value>, bool)>,
        then: impl FnOnce(Vec<WindowDelta>) -> R,
    ) -> R {
        self.live_window.apply_batch_then(mutations, |mut deltas| {
            if let Some(fields) = &self.fields {
                for delta in &mut deltas {
                    if !matches!(delta.event, ChangeEventType::LEAVE) {
                        delta.value = project_fields(fields, &delta.value);
                    }
                }
            }
            then(deltas)
        })
    }
}

/// msgpack `nil`, the value of every `LEAVE`.
const ENCODED_NIL: &[u8] = &[0xc0];

#[cfg(test)]
thread_local! {
    /// Values [`encode_value`] encoded on this thread.
    static VALUE_ENCODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Whether [`encode_value`] fails on this thread, standing in for a
    /// serializer error no `rmpv::Value` triggers.
    static VALUE_ENCODE_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Encodes a `QUERY_UPDATE` value with the serializer the whole message would
/// use, as [`encode_query_update`](crate::network::connection::encode_query_update)
/// requires; `None` (logged) if it fails.
fn encode_value(map_name: &str, key: &str, value: &rmpv::Value) -> Option<Bytes> {
    #[cfg(test)]
    VALUE_ENCODES.with(|n| n.set(n.get() + 1));
    let encoded = rmp_serde::to_vec_named(value);
    #[cfg(test)]
    let encoded = if VALUE_ENCODE_FAILS.with(std::cell::Cell::get) {
        Err(rmp_serde::encode::Error::Syntax("injected".to_string()))
    } else {
        encoded
    };
    match encoded {
        Ok(bytes) => Some(Bytes::from(bytes)),
        Err(error) => {
            tracing::error!(
                map = map_name,
                key,
                kind = "query_update",
                %error,
                "a live query update could not be encoded; \
                 re-snapshotting the subscriptions it was owed to"
            );
            None
        }
    }
}

// ---------------------------------------------------------------------------
// QueryRegistry
// ---------------------------------------------------------------------------

/// A test's hold between a delivery's `route` and its window apply.
#[cfg(test)]
type RouteHold = Arc<dyn Fn(&str) + Send + Sync>;

/// A test's hold between a delivery's window apply and its first push or
/// mark, with the written key and the apply's deltas. It must not call into
/// the window: everything it checks is passed to it.
#[cfg(test)]
pub(crate) type ApplyHold = Arc<dyn Fn(&str, &[WindowDelta]) + Send + Sync>;

/// In-memory registry of standing query subscriptions.
///
/// Keyed by `map_name`, then, inside the map's index, by the owning connection
/// and the client-chosen `query_id`: two connections may pick the same id, and
/// neither may replace or remove the other's subscription. The index answers
/// which subscriptions a write can concern (TG-LIVE-005).
///
/// Lock order: TG-FAN-001 states it, for this registry, its indexes, the
/// windows, the buffers and the lanes.
pub struct QueryRegistry {
    subscriptions: DashMap<String, Arc<MapIndex>>,
    /// The maps each connection queries or follows, so that what ends a query or
    /// a connection visits no other map. A map enters and leaves a list under the
    /// outer guard of its entry, where the connection's place in it changes too.
    maps_of: DashMap<ConnectionId, HashSet<String>>,
    /// The entries the removals visited so far.
    #[cfg(test)]
    visited: std::sync::atomic::AtomicUsize,
    /// Query ids a live subscribe has reserved and not yet registered, by
    /// `(map, connection, query id)` (TG-LIVE-006). Taken before any index
    /// guard and any buffer lock by every path that touches both, so no
    /// conversion interleaves with an unsubscribe; no path that holds another
    /// lock takes it.
    reservations: parking_lot::Mutex<HashMap<ReservationKey, Arc<Reservation>>>,
    /// The lanes that deliver the writes of this registry's maps (TG-FAN-001).
    lanes: FanoutLanes,
    /// Registrations a test registered with an inactive buffer: live at once,
    /// with no subscribe whose close installs their stream.
    #[cfg(test)]
    live_at_register: parking_lot::Mutex<Vec<std::sync::Weak<QuerySubscription>>>,
    /// The hold a test may set between a delivery's `route` and its window
    /// apply, with the delivery's key.
    #[cfg(test)]
    route_hold: parking_lot::RwLock<Option<RouteHold>>,
    /// The hold a test may set between a delivery's window apply and its
    /// first push or mark.
    #[cfg(test)]
    apply_hold: parking_lot::RwLock<Option<ApplyHold>>,
}

impl QueryRegistry {
    /// Creates a new empty registry, with every fan-out lane series registered
    /// at zero.
    #[must_use]
    pub fn new() -> Self {
        Self {
            subscriptions: DashMap::new(),
            maps_of: DashMap::new(),
            #[cfg(test)]
            visited: std::sync::atomic::AtomicUsize::default(),
            reservations: parking_lot::Mutex::default(),
            lanes: FanoutLanes::new(),
            #[cfg(test)]
            live_at_register: parking_lot::Mutex::default(),
            #[cfg(test)]
            route_hold: parking_lot::RwLock::default(),
            #[cfg(test)]
            apply_hold: parking_lot::RwLock::default(),
        }
    }

    /// Whether `map_name` holds a query subscription.
    fn holds_subscription(&self, map_name: &str) -> bool {
        self.subscriptions
            .get(map_name)
            .is_some_and(|index| index.len() > 0)
    }

    /// Whether `map_name` has a receiver of its `SERVER_EVENT`s: a query
    /// subscription or a follower.
    fn has_receiver(&self, map_name: &str) -> bool {
        self.subscriptions
            .get(map_name)
            .is_some_and(|index| index.has_receiver())
    }

    /// Makes `connection_id` a follower of `map_name`: from now until its
    /// connection ends it receives every `SERVER_EVENT` of the map
    /// (TG-SYNC-006). A second call changes nothing.
    ///
    /// Call it before reading anything of the map for the connection. A write
    /// asks for the map's receivers after its apply, so one that misses the
    /// follower was applied before this call, and the read shows it.
    pub(crate) fn follow(&self, map_name: &str, connection_id: ConnectionId) {
        // Under the guard of the map's entry, as `register` does: a removal of the
        // emptied entry runs before it or finds the follower.
        let entry = self.subscriptions.entry(map_name.to_string()).or_default();
        let outdated = entry.follow(connection_id);
        self.list_map(connection_id, map_name);
        drop(entry);
        drop(outdated);
    }

    /// Puts `map_name` on `connection_id`'s list. The caller holds the outer
    /// guard of the map's entry.
    fn list_map(&self, connection_id: ConnectionId, map_name: &str) {
        let mut maps = self.maps_of.entry(connection_id).or_default();
        if !maps.contains(map_name) {
            maps.insert(map_name.to_string());
        }
    }

    /// The maps `connection_id` queries or follows.
    fn listed_maps(&self, connection_id: ConnectionId) -> Vec<String> {
        self.maps_of
            .get(&connection_id)
            .map(|maps| maps.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Admits one write of `(map_name, key)` to its fan-out lane and takes its
    /// ticket, or refuses it with the transient `Overloaded` (TG-FAN-001). The
    /// caller holds the key's writer and has neither stamped nor applied the
    /// write.
    ///
    /// # Errors
    ///
    /// `OperationError::Overloaded` when the key or its lane is at a bound.
    pub(crate) fn admit_fanout(
        &self,
        map_name: &str,
        key: &str,
    ) -> Result<LaneTicket, OperationError> {
        let mut tickets = self.admit_fanout_many(map_name, key, 1)?;
        tickets.pop().ok_or_else(|| {
            OperationError::Internal(anyhow::anyhow!("admission of one write returned no ticket"))
        })
    }

    /// Admits `n` writes of `(map_name, key)` together, as [`admit_fanout`]
    /// does one: all of them or none.
    ///
    /// # Errors
    ///
    /// `OperationError::Overloaded` when the key or its lane is at a bound.
    ///
    /// [`admit_fanout`]: Self::admit_fanout
    pub(crate) fn admit_fanout_many(
        &self,
        map_name: &str,
        key: &str,
        n: usize,
    ) -> Result<Vec<LaneTicket>, OperationError> {
        self.lanes
            .admit(map_name, key, n, || self.has_receiver(map_name))
    }

    /// Enqueues an applied write's fan-out on its lane, spending `ticket`, when
    /// its key has a pending entry or its map has a receiver; else gives the
    /// ticket back. The caller still holds the key's writer, so one
    /// key's entries are enqueued in apply order. `confirm` is the writing
    /// connection and the write's ack stamp, for a write its live queries
    /// confirm (TG-LIVE-008). Returns whether it enqueued.
    pub(crate) fn enqueue_fanout(
        self: &Arc<Self>,
        ticket: LaneTicket,
        payload: Arc<ServerEventPayload>,
        exclude: Option<ConnectionId>,
        confirm: Option<(ConnectionId, Timestamp)>,
        connections: Arc<ConnectionRegistry>,
        clock: Arc<RecordStoreFactory>,
    ) -> bool {
        let map_name = payload.map_name.clone();
        self.lanes.enqueue(
            self,
            ticket,
            payload,
            exclude,
            confirm,
            false,
            connections,
            clock,
            || self.has_receiver(&map_name),
        )
    }

    /// Enqueues a replayed op's own-only entry on its key's lane, spending
    /// `ticket`, as [`enqueue_fanout`](Self::enqueue_fanout) enqueues a write
    /// (TG-LIVE-008 (c)), but not for a map that has only followers, since only a
    /// live query is confirmed: `payload` is the key's current record and `confirm`
    /// the replaying connection and the replay's cover stamp. Its delivery
    /// sends no `SERVER_EVENT` and visits only `confirm`'s connection
    /// ([`deliver_own_confirm`](Self::deliver_own_confirm)). Returns whether it
    /// enqueued.
    pub(crate) fn enqueue_own_confirm(
        self: &Arc<Self>,
        ticket: LaneTicket,
        payload: Arc<ServerEventPayload>,
        confirm: (ConnectionId, Timestamp),
        connections: Arc<ConnectionRegistry>,
        clock: Arc<RecordStoreFactory>,
    ) -> bool {
        let map_name = payload.map_name.clone();
        self.lanes.enqueue(
            self,
            ticket,
            payload,
            Some(confirm.0),
            Some(confirm),
            true,
            connections,
            clock,
            || self.holds_subscription(&map_name),
        )
    }

    /// Resolves once every fan-out ticket taken before the call has been given
    /// back — its write delivered, or known not to be enqueued — and waits for
    /// no ticket taken after it (TG-FAN-001). Once it resolves, every write
    /// applied before the call has reached every receiver it is sent to.
    pub async fn fence_lanes(&self) {
        self.lanes.fence().await;
    }

    /// Runs the test's probe of `map_name`'s index, if one is set.
    #[cfg(test)]
    fn probe(&self, map_name: &str, step: Step, id: &str) {
        if let Some(index) = self.index(map_name) {
            index.probe(step, id);
        }
    }

    /// The fan-out lanes, for tests.
    #[cfg(test)]
    pub(crate) fn fanout_lanes(&self) -> &FanoutLanes {
        &self.lanes
    }

    /// Stops the fan-out lanes from taking their next entry, so writes stay
    /// queued until [`release_fanout_lanes`](Self::release_fanout_lanes).
    #[cfg(any(test, feature = "simulation"))]
    pub fn park_fanout_lanes(&self) {
        self.lanes.park();
    }

    /// Lets the fan-out lanes go on.
    #[cfg(any(test, feature = "simulation"))]
    pub fn release_fanout_lanes(&self) {
        self.lanes.release();
    }

    /// The fences begun on this registry's lanes so far.
    #[cfg(any(test, feature = "simulation"))]
    #[must_use]
    pub fn fanout_fences_begun(&self) -> usize {
        self.lanes.fences_begun()
    }

    /// Waits until `n` fences have begun on this registry's lanes.
    #[cfg(any(test, feature = "simulation"))]
    pub async fn wait_fanout_fences_begun(&self, n: usize) {
        self.lanes.wait_fences_begun(n).await;
    }

    /// The index of `map_name`, with no registry guard held.
    fn index(&self, map_name: &str) -> Option<Arc<MapIndex>> {
        self.subscriptions
            .get(map_name)
            .map(|index| Arc::clone(&index))
    }

    /// Registers a standing query subscription, replacing one of the same
    /// connection with the same `query_id` on the same map.
    pub fn register(&self, sub: QuerySubscription) {
        let sub = Arc::new(sub);
        // Takes the buffer's lock, so before any registry guard.
        let capturing = sub.delta_buffer.is_active();
        // Reads the whole filter, which a client chose: no write of another map
        // waits for it.
        let placement = Placement::choose(&sub.query, self.index(&sub.map_name).as_deref());
        let entry = self.subscriptions.entry(sub.map_name.clone()).or_default();
        let replaced = entry.register(&sub, placement, capturing);
        self.list_map(sub.connection_id, &sub.map_name);
        drop(entry);
        replaced.detach();
        #[cfg(test)]
        if !capturing {
            self.live_at_register.lock().push(Arc::downgrade(&sub));
        }
    }

    /// Removes `connection_id`'s subscription `query_id`, registered or only
    /// reserved, on every map. Returns `true` if it found one; another
    /// connection's subscription of the same id is untouched.
    #[must_use]
    pub fn unregister(&self, connection_id: ConnectionId, query_id: &str) -> bool {
        // Held across the removal of the registration, so a reservation cannot
        // turn into a registration in between (TG-LIVE-006).
        let mut reservations = self.reservations.lock();
        let before = reservations.len();
        reservations.retain(|(_, connection, id), _| {
            *connection != connection_id || id.as_str() != query_id
        });
        let reserved = reservations.len() != before;
        let id = (connection_id, query_id.to_string());
        let mut registered = false;
        for map_name in self.listed_maps(connection_id) {
            registered |= self.remove_from(&map_name, connection_id, |index| {
                index.holds(&id).then(|| index.remove(&id, |_| true))
            });
        }
        drop(reservations);
        reserved || registered
    }

    /// Reserves `connection_id`'s `query_id` on `map_name` for a live
    /// subscribe that has not yet taken its scan permit, replacing what the
    /// id held on that map: a registration, which is removed as a `register`
    /// replaces one, or an earlier reservation. A reservation captures nothing
    /// and no fan-out sees it; [`register_reserved`](Self::register_reserved)
    /// turns it into the capturing registration (TG-LIVE-006).
    pub(crate) fn reserve(
        &self,
        map_name: &str,
        connection_id: ConnectionId,
        query_id: &str,
    ) -> Arc<Reservation> {
        let reservation = Arc::new(Reservation(()));
        let mut reservations = self.reservations.lock();
        reservations.insert(
            (map_name.to_string(), connection_id, query_id.to_string()),
            Arc::clone(&reservation),
        );
        self.remove_where(map_name, connection_id, query_id, |_| true);
        drop(reservations);
        reservation
    }

    /// Registers `sub` if `reservation` still holds its id, switching its
    /// buffer on first, and drops the reservation. Returns `false`, having
    /// registered nothing, when an unsubscribe, a disconnect or a replacing
    /// subscribe took the reservation away (TG-LIVE-006).
    pub(crate) fn register_reserved(
        &self,
        reservation: &Arc<Reservation>,
        sub: QuerySubscription,
    ) -> bool {
        let mut reservations = self.reservations.lock();
        let key = (
            sub.map_name.clone(),
            sub.connection_id,
            sub.query_id.clone(),
        );
        if !reservations
            .get(&key)
            .is_some_and(|held| Arc::ptr_eq(held, reservation))
        {
            return false;
        }
        reservations.remove(&key);
        // Active before it is registered: a fan-out that finds the registration
        // must find a capturing buffer, or its update could precede the snapshot.
        sub.delta_buffer.activate();
        // `register` takes no reservation lock: it is not reentrant.
        self.register(sub);
        drop(reservations);
        true
    }

    /// Drops the reservation of `key` if it is still `reservation`; returns
    /// whether it was.
    fn release_reservation(&self, key: &ReservationKey, reservation: &Arc<Reservation>) -> bool {
        let mut reservations = self.reservations.lock();
        let own = reservations
            .get(key)
            .is_some_and(|held| Arc::ptr_eq(held, reservation));
        if own {
            reservations.remove(key);
        }
        own
    }

    /// Whether `connection_id`'s `query_id` is reserved on `map_name`.
    #[cfg(test)]
    pub(crate) fn is_reserved(
        &self,
        map_name: &str,
        connection_id: ConnectionId,
        query_id: &str,
    ) -> bool {
        self.reservations.lock().contains_key(&(
            map_name.to_string(),
            connection_id,
            query_id.to_string(),
        ))
    }

    /// Removes `connection_id`'s subscription `query_id` on `map_name` only if
    /// it is still the registration that owns `buffer`, so a subscribe that
    /// gives up never removes a newer registration of the same id, nor one of
    /// the same id on another map. Returns whether it removed one; drops the
    /// map's entry once it has no receiver.
    pub fn remove_if_same(
        &self,
        map_name: &str,
        connection_id: ConnectionId,
        query_id: &str,
        buffer: &Arc<DeltaBuffer>,
    ) -> bool {
        self.remove_where(map_name, connection_id, query_id, |sub| {
            Arc::ptr_eq(&sub.delta_buffer, buffer)
        })
    }

    /// Removes `connection_id`'s subscription `query_id` on `map_name` if
    /// `which` holds for it; drops the map's entry once it has no receiver.
    /// Returns whether it removed one.
    fn remove_where(
        &self,
        map_name: &str,
        connection_id: ConnectionId,
        query_id: &str,
        which: impl Fn(&QuerySubscription) -> bool,
    ) -> bool {
        let id = (connection_id, query_id.to_string());
        self.remove_from(map_name, connection_id, |index| {
            Some(index.remove(&id, |sub| which(sub)))
        })
    }

    /// Removes all subscriptions for a disconnected connection, registered or
    /// only reserved, and everything it follows.
    pub fn unregister_by_connection(&self, conn_id: ConnectionId) {
        let mut reservations = self.reservations.lock();
        reservations.retain(|(_, connection, _), _| *connection != conn_id);
        for map_name in self.listed_maps(conn_id) {
            self.remove_from(&map_name, conn_id, |index| {
                Some(index.remove_connection(conn_id))
            });
        }
        drop(reservations);
    }

    /// Runs `remove`, which takes something of `connection_id` out, on the index
    /// of `map_name`; takes the map off the connection's list once the connection
    /// has nothing in it, and drops the map's entry once it has no receiver.
    /// `None` of `remove` says that it found nothing to take. Returns whether a
    /// subscription was removed.
    fn remove_from(
        &self,
        map_name: &str,
        connection_id: ConnectionId,
        remove: impl FnOnce(&MapIndex) -> Option<Removed>,
    ) -> bool {
        // The outer read guard must be gone before the outer `remove_if` below,
        // which takes the write lock of the same shard: DashMap shard locks are
        // not reentrant.
        let removed = {
            let Some(index) = self.subscriptions.get(map_name) else {
                return false;
            };
            #[cfg(test)]
            self.visited
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(removed) = remove(&index) else {
                return false;
            };
            if !index.holds_connection(connection_id) {
                self.maps_of.remove_if_mut(&connection_id, |_, maps| {
                    maps.remove(map_name);
                    maps.is_empty()
                });
            }
            removed
        };
        // Dropped here, where no guard is held, and before the windows are
        // detached: an emptied index takes its reverse index with it.
        drop(
            self.subscriptions
                .remove_if(map_name, |_, index| !index.has_receiver()),
        );
        let any = removed.any();
        removed.detach();
        any
    }

    /// Makes `sub` a candidate of every write of its map, whatever the write's
    /// value, until [`clear_capturing`](Self::clear_capturing): called before
    /// its buffer captures for another scan. A no-op once it is removed.
    pub fn mark_capturing(&self, sub: &Arc<QuerySubscription>) {
        if let Some(index) = self.index(&sub.map_name) {
            index.mark_capturing(sub);
        }
    }

    /// Ends what its registration with an active buffer, or
    /// [`mark_capturing`](Self::mark_capturing), began. Called by the close,
    /// under the buffer's lock, after the fold (TG-LIVE-005). A no-op once `sub`
    /// is removed.
    pub fn clear_capturing(&self, sub: &Arc<QuerySubscription>) {
        if let Some(index) = self.index(&sub.map_name) {
            index.clear_capturing(sub);
        }
    }

    /// Empties `sub`'s window together with its part of the reverse index. A
    /// no-op once it is removed.
    pub fn reset_tracking(&self, sub: &Arc<QuerySubscription>) {
        sub.live_window.reset();
    }

    /// The receivers of `map_name`'s `SERVER_EVENT`s, the connections that own a
    /// subscription of it or follow it, each once, as one shared handle; no
    /// registry guard is held once it returns. It carries the connection of every
    /// `register` and `follow` that returned before the call, and none whose
    /// removal from both did.
    #[must_use]
    pub(crate) fn subscribers(&self, map_name: &str) -> Arc<Subscribers> {
        self.index(map_name)
            .map(|index| index.subscribers())
            .unwrap_or_default()
    }

    /// Delivers one applied write of `key` in `map_name` to every live query
    /// of the map it can concern (TG-LIVE-001, TG-LIVE-005). It runs on the
    /// key's fan-out lane, which takes one key's entries in the order the store
    /// applied them (TG-FAN-001).
    ///
    /// `new_record` is the write event's record: the stored record of an LWW
    /// put, value-less for a null-valued put, and `None` for an LWW remove, an
    /// expiry remove and an OR add or remove; a value-less record and `None`
    /// are both a non-match. So is a record already expired at `now()`, the
    /// store clock (TG-TTL-001), as the fold treats it; the clock is read only
    /// when the map has a live subscription.
    ///
    /// Per candidate the write is first offered to its snapshot buffer: a
    /// subscription whose snapshot is still being built captures it, the
    /// writer's own included, and the snapshot carries it — a write of the
    /// subscription's own connection with its confirm stamp, which the
    /// snapshot names in `ownStamps` (TG-LIVE-008). Otherwise the
    /// window applies it and its deltas are sent as `QUERY_UPDATE`s, to the
    /// writing connection as to every other: the writer's window follows its
    /// own writes and the writer learns from the stream that its write reached
    /// the query (TG-LIVE-001). Only the `SERVER_EVENT` leaves the writer out.
    /// The candidates are collected before any buffer lock is taken, and no
    /// registry guard is held after.
    ///
    /// Every delta of the written key carries `new_record`'s timestamp when
    /// there is a record, so a client can tell which of its writes the stream
    /// has passed: for a server-minted stamp it is the value `OP_ACK.stamps`
    /// carries for the op (TG-LWW-002). Deltas of other keys carry none, and
    /// so does every delta of a write without a record, except on the
    /// subscriptions of `confirm`'s connection. The stamp is one `Arc` per
    /// delivery, shared by every subscriber's staged entry instead of cloning
    /// its node id per subscriber.
    ///
    /// `confirm` is the writing connection and the write's ack stamp, for a
    /// write its live queries confirm (TG-LIVE-008): on that connection's
    /// subscriptions the written key's deltas carry the ack stamp, a REMOVE's
    /// included.
    pub fn deliver_mutation(
        &self,
        connections: &ConnectionRegistry,
        map_name: &str,
        key: &str,
        new_record: Option<&LWWRecord<rmpv::Value>>,
        confirm: Option<(ConnectionId, &Timestamp)>,
        now: impl FnOnce() -> u64,
    ) {
        self.deliver_entry(connections, map_name, key, new_record, confirm, false, now);
    }

    /// Delivers a replayed op's own-only entry (TG-LIVE-008 (c)) as
    /// [`deliver_mutation`](Self::deliver_mutation) delivers a write of the
    /// replaying connection `confirm.0`, to that connection's live queries of
    /// the map only: every other candidate is skipped before its `route`.
    /// `new_record` is the key's current record, which every earlier write of
    /// the key, delivered before it on the lane, already brought to each
    /// window, so the apply only re-yields what a window shows; the written
    /// key's frames carry `confirm.1`, the cover stamp.
    pub(crate) fn deliver_own_confirm(
        &self,
        connections: &ConnectionRegistry,
        map_name: &str,
        key: &str,
        new_record: Option<&LWWRecord<rmpv::Value>>,
        confirm: (ConnectionId, &Timestamp),
        now: impl FnOnce() -> u64,
    ) {
        self.deliver_entry(
            connections,
            map_name,
            key,
            new_record,
            Some(confirm),
            true,
            now,
        );
    }

    /// The body of [`deliver_mutation`](Self::deliver_mutation); `own_only`
    /// visits only `confirm`'s connection's candidates.
    // Kept whole: every subscription's apply, push and confirm reads the one
    // candidate set and stamp of the delivery, in the order TG-LIVE-001(b)
    // states, which split helpers would have to thread through.
    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn deliver_entry(
        &self,
        connections: &ConnectionRegistry,
        map_name: &str,
        key: &str,
        new_record: Option<&LWWRecord<rmpv::Value>>,
        confirm: Option<(ConnectionId, &Timestamp)>,
        own_only: bool,
        now: impl FnOnce() -> u64,
    ) {
        let Some(index) = self.index(map_name).filter(|index| index.len() > 0) else {
            return;
        };
        let now = now();
        let stamp = new_record.map(|r| Arc::new(r.timestamp.clone()));
        // The writer's subscriptions carry the ack stamp also on a REMOVE's
        // deltas, which have no record; for a PUT it is the record's stamp, so
        // its `Arc` is shared (TG-LIVE-001, TG-LWW-002).
        let confirm = confirm.map(|(conn, c)| {
            let c = match &stamp {
                Some(stamp) if **stamp == *c => Arc::clone(stamp),
                _ => Arc::new(c.clone()),
            };
            (conn, c)
        });
        let new_value = new_record
            .filter(|r| lww_is_live(&r.timestamp, r.ttl_ms, now))
            .and_then(|r| r.value.as_ref());
        // The written key's value encoded once per projection, shared by every
        // subscription that sends it; `None` is a failed encode, which marks
        // every one of them for re-snapshot (TG-LIVE-004).
        let mut written: HashMap<Option<&[String]>, Option<Bytes>> = HashMap::new();
        let candidates = index.candidates(key, new_value, confirm.as_ref().map(|(conn, _)| *conn));
        // The writer's subscriptions met as candidates: each is confirmed on
        // the candidate path, the others after it (TG-LIVE-008).
        let mut own_candidates: Vec<*const QuerySubscription> = Vec::new();
        for sub in candidates.iter() {
            // The confirm's stamp when `sub` is the writer's: the written key's
            // deltas carry it on the writer's own subscriptions only, so every
            // other connection is sent what it was sent before
            // (TG-LIVE-001(i)).
            let own = match &confirm {
                Some((conn, c)) if *conn == sub.connection_id => {
                    own_candidates.push(Arc::as_ptr(sub));
                    Some(Arc::clone(c))
                }
                _ => None,
            };
            // A replay's own-only entry reaches the replaying connection alone
            // (TG-LIVE-008 (c)).
            if own_only && own.is_none() {
                continue;
            }
            let matches = new_value.is_some_and(|v| matches_query(&sub.query, Some(key), v));
            if sub
                .delta_buffer
                .route(key, new_record, matches, own.as_deref())
            {
                continue;
            }
            #[cfg(test)]
            self.pass_route_hold(key);
            let key_stamp = own.clone().or_else(|| stamp.clone());
            // Everything that takes a registry lock or encodes the write's own
            // value is done before the window lock, which is held through the
            // push: under it only the connection's stage lock may be taken
            // (`TG-FAN-001`). The apply itself runs with or without a handle, so
            // the window follows every write.
            let handle = connections.get(sub.connection_id);
            if handle.as_ref().is_some_and(|handle| !handle.owed_closed()) {
                #[cfg(test)]
                if let Some(handle) = &handle {
                    self.install_live_at_register(handle, sub);
                }
                // The written key's ENTER or UPDATE carries the write's value, so
                // it is encoded here, once per projection, and a large write does
                // not lengthen the window's critical section.
                if let Some(value) = new_value.filter(|_| matches) {
                    written
                        .entry(sub.fields.as_deref())
                        .or_insert_with(|| match &sub.fields {
                            Some(fields) => {
                                encode_value(map_name, key, &project_fields(fields, value))
                            }
                            None => encode_value(map_name, key, value),
                        });
                }
            }
            // The deltas are pushed under the window lock that applied them, so
            // one window's deltas reach its stage in the order of its applies
            // (`TG-LIVE-001`(b)); the node shed takes other connections' stages
            // and runs only after the lock is released.
            let pushed = sub.apply_and_project_then([(key, new_value, matches)], |deltas| {
                #[cfg(test)]
                self.pass_apply_hold(key, &deltas);
                if deltas.is_empty() && own.is_none() {
                    return false;
                }
                let Some(handle) = &handle else {
                    return false;
                };
                // A connection that lost an owed event is being torn down and its
                // subscriptions end with it: nothing more is encoded for it
                // (`TG-LIVE-003`).
                if handle.owed_closed() {
                    return false;
                }
                let mut encoded = Vec::with_capacity(deltas.len());
                for delta in &deltas {
                    // Only the written key's ENTER or UPDATE carries the same value in
                    // every window (the write's, projected, encoded above); a promoted
                    // row carries the value its own window retained, under its own
                    // projection, so it is encoded here, per window.
                    let value = if matches!(delta.event, ChangeEventType::LEAVE) {
                        Some(Bytes::from_static(ENCODED_NIL))
                    } else if delta.key == key {
                        // Always filled before the lock: the written key has an
                        // ENTER or UPDATE only when it matches, and the pre-lock
                        // encode ran under the same handle and `owed_closed`
                        // checks. The fallback only keeps a drifted gate correct.
                        written
                            .entry(sub.fields.as_deref())
                            .or_insert_with(|| encode_value(map_name, key, &delta.value))
                            .clone()
                    } else {
                        encode_value(map_name, &delta.key, &delta.value)
                    };
                    let Some(value) = value else {
                        break;
                    };
                    let delta_stamp = if delta.key == key {
                        key_stamp.clone()
                    } else {
                        None
                    };
                    encoded.push((delta.key.as_str(), delta.event.clone(), value, delta_stamp));
                }
                if encoded.len() == deltas.len() {
                    // A writer's subscription the apply gives no delta of the
                    // key still gets one frame of it stamped with the ack
                    // stamp, the confirm entry: a LEAVE, since the window shows
                    // the key neither before nor after the write (TG-LIVE-008).
                    if let Some(c) = own.filter(|_| deltas.iter().all(|d| d.key != key)) {
                        encoded.push((
                            key,
                            ChangeEventType::LEAVE,
                            Bytes::from_static(ENCODED_NIL),
                            Some(c),
                        ));
                    }
                    handle.stage.push(&handle.tx, sub, encoded);
                } else {
                    handle.stage.mark(sub);
                }
                true
            });
            if pushed {
                connections.shed_if_over_budget();
            }
        }
        if let Some((conn, c)) = &confirm {
            self.confirm_non_candidates(connections, &candidates, &own_candidates, *conn, key, c);
        }
    }

    /// Stages the confirm entry — a `LEAVE` of `key`, value nil, stamped `c` —
    /// in each subscription of the writing connection `conn` that was not a
    /// candidate of the write (TG-LIVE-008). Such a subscription's window
    /// does not show the key: it was not capturing, its predicate rejects the
    /// written value and its window did not track the key when the candidates
    /// were read, and only this delivery or a later write's re-snapshot seed
    /// can add it (TG-LIVE-005). The push runs inside an empty window apply,
    /// under the window lock, so it is ordered with the window's applies and
    /// re-snapshots like any delta (TG-LIVE-001(b)); the node shed runs after.
    // `self` carries the test apply hold, so outside tests it is unused.
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn confirm_non_candidates(
        &self,
        connections: &ConnectionRegistry,
        candidates: &Candidates,
        own_candidates: &[*const QuerySubscription],
        conn: ConnectionId,
        key: &str,
        c: &Arc<Timestamp>,
    ) {
        let mut others = candidates
            .writer()
            .filter(|sub| !own_candidates.contains(&Arc::as_ptr(sub)))
            .peekable();
        if others.peek().is_none() {
            return;
        }
        // Looked up before any window lock: under one only the connection's
        // stage lock may be taken (TG-FAN-001).
        let handle = connections.get(conn);
        for sub in others {
            let pushed = sub.live_window.apply_batch_then(std::iter::empty(), |_| {
                #[cfg(test)]
                self.pass_apply_hold(key, &[]);
                let Some(handle) = &handle else {
                    return false;
                };
                if handle.owed_closed() {
                    return false;
                }
                let confirm = (
                    key,
                    ChangeEventType::LEAVE,
                    Bytes::from_static(ENCODED_NIL),
                    Some(Arc::clone(c)),
                );
                handle.stage.push(&handle.tx, sub, [confirm]);
                true
            });
            if pushed {
                connections.shed_if_over_budget();
            }
        }
    }

    /// Installs the stream of a registration a test registered live, with no
    /// subscribe to install it, while it is still registered.
    #[cfg(test)]
    fn install_live_at_register(&self, handle: &ConnectionHandle, sub: &Arc<QuerySubscription>) {
        if handle.stage.has_stream(sub) {
            return;
        }
        let listed = self
            .live_at_register
            .lock()
            .iter()
            .any(|listed| std::ptr::eq(listed.as_ptr(), Arc::as_ptr(sub)));
        let current = self
            .get_subscription(&sub.map_name, sub.connection_id, &sub.query_id)
            .is_some_and(|current| Arc::ptr_eq(&current, sub));
        if listed && current {
            handle.stage.install(sub);
        }
    }

    /// Runs the test's hold between a delivery's `route` and its window apply.
    #[cfg(test)]
    fn pass_route_hold(&self, key: &str) {
        let hold = self.route_hold.read().clone();
        if let Some(hold) = hold {
            hold(key);
        }
    }

    /// Sets the hold every delivery passes between its `route` and its window
    /// apply.
    #[cfg(test)]
    pub(crate) fn set_route_hold(&self, hold: Option<RouteHold>) {
        *self.route_hold.write() = hold;
    }

    /// Runs the test's hold between a delivery's window apply and its first
    /// push or mark.
    #[cfg(test)]
    fn pass_apply_hold(&self, key: &str, deltas: &[WindowDelta]) {
        let hold = self.apply_hold.read().clone();
        if let Some(hold) = hold {
            hold(key, deltas);
        }
    }

    /// Sets the hold every delivery passes between its window apply and its
    /// first push or mark, with the written key and the apply's deltas, also
    /// when they are empty. The hold runs with the window's lock held, so it
    /// must not call any method of the window: the lock is not reentrant.
    ///
    /// The contract the hold observes (`TG-LIVE-001`(b)): every stage push or
    /// mark a window apply causes for its subscription is made inside that
    /// apply's [`LiveWindow::apply_batch_then`] continuation, under the window
    /// lock, through `handle.stage.push` / `handle.stage.mark`; the node shed
    /// ([`ConnectionRegistry::shed_if_over_budget`]) runs after the
    /// continuation returns, so `ConnectionRegistry::push_query_updates` is
    /// never called inside one. A push for a delivery whose apply produced no
    /// delta is made in the same continuation, which is reached with empty
    /// deltas too; a subscription with nothing to apply enters the same section
    /// through `apply_batch_then(std::iter::empty(), ..)`. Inside a
    /// continuation only the connection's stage lock may be taken: no
    /// `.await`, no registry, buffer, index or lane lock, and no node shed.
    #[cfg(test)]
    pub(crate) fn set_apply_hold(&self, hold: Option<ApplyHold>) {
        *self.apply_hold.write() = hold;
    }

    /// Looks up `connection_id`'s subscription `query_id` on `map_name`.
    #[must_use]
    pub fn get_subscription(
        &self,
        map_name: &str,
        connection_id: ConnectionId,
        query_id: &str,
    ) -> Option<Arc<QuerySubscription>> {
        self.index(map_name)?
            .get(&(connection_id, query_id.to_string()))
    }

    /// Total subscription count across all maps (for testing).
    #[must_use]
    pub fn subscription_count(&self) -> usize {
        self.subscriptions
            .iter()
            .map(|entry| entry.value().len())
            .sum()
    }
}

impl Default for QueryRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Live subscribe: registration guard and snapshot fold
// ---------------------------------------------------------------------------

/// Owns a live subscribe's registration from `register` until the snapshot is
/// delivered or refused. Dropped while armed — the handler returned an error,
/// was cancelled by the pipeline's timeout, or its future was dropped — it
/// seals the buffer and removes the registration by identity, so a subscribe
/// that ends before delivery leaves no registration (TG-LIVE-001(d)).
///
/// It records in `owned_at_end` whether its removal found this registration
/// still in place, so the subscribe task answers a failure only for a query the
/// client has not unsubscribed or replaced meanwhile (TG-LIVE-006).
struct SubscribeGuard {
    registry: Arc<QueryRegistry>,
    map_name: String,
    connection_id: ConnectionId,
    query_id: String,
    buffer: Arc<DeltaBuffer>,
    armed: bool,
    owned_at_end: Arc<AtomicBool>,
}

impl Drop for SubscribeGuard {
    fn drop(&mut self) {
        if self.armed {
            // Seal first and release the buffer lock before the registry lock
            // (lock order: buffer before registry, never the other way round).
            self.buffer.seal();
            let removed = self.registry.remove_if_same(
                &self.map_name,
                self.connection_id,
                &self.query_id,
                &self.buffer,
            );
            self.owned_at_end.store(removed, AtomicOrdering::Release);
        }
    }
}

/// `(map, connection, query id)` of a reservation.
type ReservationKey = (String, ConnectionId, String);

/// A live subscribe's claim on its query id between its ordered prefix and
/// its capturing registration (TG-LIVE-006). Only its identity matters; it
/// has no `Drop`, so the registry may drop one under its reservation lock.
pub(crate) struct Reservation(());

/// Owns a reservation until the subscribe task registers it. Dropped while
/// armed — the task was cancelled while it waited for its scan permit, or
/// panicked — it removes the reservation if it is still this one.
struct ReservationGuard {
    registry: Arc<QueryRegistry>,
    key: ReservationKey,
    reservation: Arc<Reservation>,
    armed: bool,
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.registry
                .release_reservation(&self.key, &self.reservation);
        }
    }
}

/// What a `QuerySubscribe`'s prefix decided.
enum SubscribeStart {
    /// Answered without a task: a refused live aggregate, or `Empty` for a
    /// connection that is gone.
    Answered(OperationResponse),
    /// Admitted: the rest runs in a subscribe task.
    Admitted(Box<AdmittedSubscribe>),
}

/// Where a subscribe's answer goes. Its end is also what ends the task: nobody
/// is left to read the answer, so the scan stops and its permits go back
/// (TG-LIVE-006).
enum Asker {
    /// The connection that sent the `QUERY_SUB`, by its id and its cancel token
    /// (not its handle, which would keep its channel open past its teardown).
    Connection(ConnectionId, CancellationToken),
    /// The caller of a one-shot query who has no connection and waits for this
    /// one answer. Dropped unsent, the sender tells it that none will come.
    Caller(tokio::sync::oneshot::Sender<QueryRespPayload>),
}

impl Asker {
    /// Resolves once nobody waits for the answer any more.
    async fn gone(&mut self) {
        match self {
            Self::Connection(_, cancel) => cancel.cancelled().await,
            Self::Caller(answer) => answer.closed().await,
        }
    }
}

/// An admitted subscribe: its tail, its subscribe-task permit and who asked.
struct AdmittedSubscribe {
    tail: SubscribeTail,
    task_permit: OwnedSemaphorePermit,
    /// The connection's subscribe slot, if the operation carried one; held
    /// until the subscribe task has answered or been cancelled.
    connection_slot: Option<OwnedSemaphorePermit>,
    asker: Asker,
}

/// What the tail of a subscribe needs.
struct SubscribeTail {
    query_id: String,
    map_name: String,
    query: Query,
    fields: Option<Vec<String>>,
    input_cursor: Option<crate::query::cursor::CursorData>,
    /// A live subscribe's window, inactive buffer and reservation.
    live: Option<LiveReservation>,
}

/// A live subscribe's parts, built and reserved by its prefix.
struct LiveReservation {
    connection_id: ConnectionId,
    window: Arc<LiveWindow>,
    buffer: Arc<DeltaBuffer>,
    reservation: Arc<Reservation>,
    guard: ReservationGuard,
}

/// How a subscribe's tail ended.
enum TailOutcome {
    /// It ran: the response the operation answered before the tail left the
    /// global worker, or its error.
    Done(Result<OperationResponse, OperationError>),
    /// Its reservation was gone when it would have registered it: it sent and
    /// registered nothing.
    ReservationLost,
}

/// Whose subscribe task a test's tail-end signal is of: its connection, `None`
/// for a caller without one, and its query id.
#[cfg(test)]
type TailEndKey = (Option<ConnectionId>, String);

/// How a subscribe task ended, as a test observes it.
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum TailEnd {
    /// The tail ran, with what it answered.
    Completed(Result<OperationResponse, OperationError>),
    /// The tail panicked.
    Panicked,
    /// Its connection's token was cancelled, or its caller had left, first.
    Cancelled,
    /// The reservation was gone at the registration.
    ReservationLost,
}

/// The frames of `response`, encoded as the transport encodes them.
fn encode_response_frames(
    response: &OperationResponse,
) -> Result<Vec<Vec<u8>>, rmp_serde::encode::Error> {
    match response {
        OperationResponse::Message(message) => Ok(vec![rmp_serde::to_vec_named(message.as_ref())?]),
        OperationResponse::Messages(messages) => {
            messages.iter().map(rmp_serde::to_vec_named).collect()
        }
        _ => Ok(Vec::new()),
    }
}

/// The counted `QUERY_FAILED` answer of `query_id` for `error`, encoded.
fn failure_frames(query_id: &str, error: &OperationError) -> Vec<Vec<u8>> {
    count_query_sub_failure(error);
    rmp_serde::to_vec_named(&query_sub_failed_frame(query_id, error))
        .into_iter()
        .collect()
}

/// Folds the writes captured during a subscribe's scan into its snapshot
/// rows: they go through the window in one batch, which leaves it as the
/// live path would applying them one by one, and the deltas edit `results` — ENTER and UPDATE upsert the projected value
/// by key (an existing key keeps its position, a new key is appended), LEAVE
/// removes the key. A captured value expired at `now` (TG-TTL-001) is folded as
/// "no row", as the scan would have left it out. The rows' order is then the
/// caller's to restore.
fn fold_captured(
    results: &mut Vec<QueryResultEntry>,
    sub: &QuerySubscription,
    entries: &[(String, DeltaEntry)],
    now: u64,
) {
    let mut slots: Vec<Option<QueryResultEntry>> = results.drain(..).map(Some).collect();
    let mut index: HashMap<String, usize> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, slot)| slot.as_ref().map(|e| (e.key.clone(), i)))
        .collect();
    let mutations = entries.iter().map(|(key, entry)| {
        let live_value = entry.record.as_ref().and_then(|record| {
            record
                .value
                .as_ref()
                .filter(|_| lww_is_live(&record.timestamp, record.ttl_ms, now))
        });
        (
            key.as_str(),
            live_value,
            live_value.is_some() && entry.matches,
        )
    });
    for delta in sub.apply_and_project(mutations) {
        match delta.event {
            ChangeEventType::ENTER | ChangeEventType::UPDATE => {
                let row = QueryResultEntry {
                    key: delta.key,
                    value: delta.value,
                };
                if let Some(&i) = index.get(&row.key) {
                    slots[i] = Some(row);
                } else {
                    index.insert(row.key.clone(), slots.len());
                    slots.push(Some(row));
                }
            }
            ChangeEventType::LEAVE => {
                if let Some(&i) = index.get(&delta.key) {
                    slots[i] = None;
                }
            }
        }
    }
    results.extend(slots.into_iter().flatten());
}

/// Why a live subscribe answered with `QUERY_SNAPSHOT_OVERFLOW`.
#[derive(Clone, Copy)]
enum OverflowReason {
    /// More distinct keys were written during the scan than the buffer holds.
    Buffer,
}

impl OverflowReason {
    /// The `reason` label of `topgun_query_snapshot_overflow_total`.
    fn label(self) -> &'static str {
        match self {
            Self::Buffer => "buffer",
        }
    }

    /// The overflow frame's error text.
    fn error(self) -> &'static str {
        match self {
            Self::Buffer => {
                "Too many concurrent writes during snapshot; \
                 please resubscribe to get a fresh snapshot."
            }
        }
    }
}

/// The frame a subscriber is sent for `snapshot` with the `entries` captured
/// during its scan folded in, and the captured own stamps in `ownStamps`,
/// sorted by key. Runs under the snapshot buffer's lock.
fn folded_snapshot_frame(
    mut snapshot: QueryRespPayload,
    page_cursor: &PageCursor,
    sub: &QuerySubscription,
    entries: &[(String, DeltaEntry)],
    now: u64,
) -> Result<Vec<u8>, rmp_serde::encode::Error> {
    fold_captured(&mut snapshot.results, sub, entries, now);
    // The own writes the buffer captured, which the watermark may not cover:
    // the snapshot names each by its highest own stamp (TG-LIVE-008).
    let mut own: Vec<KeyStamp> = entries
        .iter()
        .filter_map(|(key, e)| e.own.clone().map(|ts| KeyStamp::new(key.clone(), ts)))
        .collect();
    own.sort_unstable_by(|a, b| a.key.cmp(&b.key));
    snapshot.own_stamps = (!own.is_empty()).then_some(own);
    // Also when no row of the page changed: a capture past the page means
    // more rows follow it.
    page_cursor.repaginate(&mut snapshot, &sub.live_window);
    rmp_serde::to_vec_named(&Message::QueryResp(QueryRespMessage { payload: snapshot }))
}

/// What a snapshot page's `next_cursor` is built from, kept so that a fold
/// that changes the page can rebuild it.
struct PageCursor {
    limit: Option<u32>,
    template: Vec<SortValue>,
    predicate_hash: u64,
    sort_hash: u64,
    now_ms: i64,
}

impl PageCursor {
    /// The cursor after `last`, the page's last row in the query's order, when
    /// more rows follow a page of a sorted, limited query.
    fn next(&self, has_more: Option<bool>, last: Option<&QueryResultEntry>) -> Option<String> {
        if has_more != Some(true) || self.limit.is_none() || self.template.is_empty() {
            return None;
        }
        last.map(|last| {
            build_next_cursor(
                &last.key,
                &last.value,
                &self.template,
                self.predicate_hash,
                self.sort_hash,
                self.now_ms,
            )
        })
    }

    /// Restores a folded page: its rows in the window's order (of the
    /// unprojected values), `has_more` raised when the window holds rows past
    /// the page, and the cursor after its new last row, so paging on from it
    /// skips no row. `has_more` is never lowered: rows past the page removed
    /// during the scan are not seen without the store.
    fn repaginate(&self, page: &mut QueryRespPayload, window: &LiveWindow) {
        let ranks = window.ranks();
        page.results
            .sort_by_key(|row| ranks.get(&row.key).copied().unwrap_or(usize::MAX));
        if window.holds_past_limit() {
            page.has_more = Some(true);
        }
        page.next_cursor = self.next(page.has_more, page.results.last());
    }
}

/// Which close [`QueryService::deliver_live_snapshot`] runs.
enum CloseBy<'a> {
    /// A live subscribe's, with the slot it waited for and its connection.
    Subscribe {
        permit: tokio::sync::mpsc::Permit<'a, OutboundMessage>,
        handle: &'a Arc<ConnectionHandle>,
    },
    /// A re-snapshot's, with the slot it reserved first and its connection.
    Resnapshot {
        permit: tokio::sync::mpsc::Permit<'a, OutboundMessage>,
        handle: &'a Arc<ConnectionHandle>,
    },
}

/// What a close did.
struct Closed {
    /// A subscribe's answer on the response path.
    response: Result<OperationResponse, OperationError>,
    /// A re-snapshot's outcome.
    resnapshot: ResnapshotOutcome,
}

/// Drains the stages' re-snapshot requests, each started as its own task,
/// and samples once a second the gauges that walk the connections. Ends
/// with its service.
async fn resnapshot_drain(
    svc: std::sync::Weak<QueryService>,
    mut requests: tokio::sync::mpsc::UnboundedReceiver<ResnapshotRequest>,
) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            request = requests.recv() => {
                let (Some(request), Some(svc)) = (request, svc.upgrade()) else {
                    return;
                };
                svc.start_resnapshot(&request);
            }
            _ = tick.tick() => {
                let Some(svc) = svc.upgrade() else {
                    return;
                };
                svc.connection_registry.sample_stage_gauges();
            }
        }
    }
}

/// What a scan read: its rows, clamped and unprojected, and whether more
/// rows follow them.
struct Scanned {
    results: Vec<QueryResultEntry>,
    has_more: Option<bool>,
}

/// The snapshot page of `scanned`: seeds `window`, a live query's, from its
/// rows (before the projection, so sort fields are present), projects them
/// to `fields`, and computes the page cursor and the cursor status at the
/// current time.
fn snapshot_page(
    query_id: &str,
    query: &Query,
    fields: Option<&[String]>,
    input_cursor: Option<&crate::query::cursor::CursorData>,
    scanned: Scanned,
    window: Option<&LiveWindow>,
) -> (QueryRespPayload, PageCursor) {
    let Scanned {
        mut results,
        has_more,
    } = scanned;
    let (predicate_hash, sort_hash) = cursor_query_hashes(query);
    let sort_values_template: Vec<SortValue> = query
        .sort
        .as_ref()
        .map(|sf| {
            sf.iter()
                .map(|f| SortValue {
                    field: f.field.clone(),
                    value: serde_json::Value::Null,
                    direction: f.direction.clone(),
                })
                .collect()
        })
        .unwrap_or_default();

    if let Some(window) = window {
        let _ = window.apply_batch(
            results
                .iter()
                .map(|entry| (entry.key.as_str(), Some(&entry.value), true)),
        );
    }

    if let Some(proj_fields) = fields {
        for entry in &mut results {
            entry.value = project_fields(proj_fields, &entry.value);
        }
    }

    // Cursor emission.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0);

    let page_cursor = PageCursor {
        limit: query.limit,
        template: sort_values_template,
        predicate_hash,
        sort_hash,
        now_ms,
    };
    let next_cursor = page_cursor.next(has_more, results.last());

    let cursor_status = Some(classify_cursor_status(
        input_cursor,
        now_ms,
        predicate_hash,
        sort_hash,
    ));

    let snapshot = QueryRespPayload {
        query_id: query_id.to_string(),
        results,
        next_cursor,
        has_more,
        cursor_status,
        // Per-query Merkle is retired for full-scans; root hash is omitted.
        merkle_root_hash: None,
        ..Default::default()
    };
    (snapshot, page_cursor)
}

// ---------------------------------------------------------------------------
// QueryService
// ---------------------------------------------------------------------------

/// Real query domain service handling `QuerySubscribe` and `QueryUnsubscribe`.
///
/// Replaces the `domain_stub!(QueryService, ...)` macro-generated stub.
/// Evaluates queries against `RecordStore` contents, registers standing
/// subscriptions in `QueryRegistry`, and returns initial results.
pub struct QueryService {
    query_registry: Arc<QueryRegistry>,
    record_store_factory: Arc<RecordStoreFactory>,
    /// The connections a live subscribe enqueues its snapshot on.
    connection_registry: Arc<ConnectionRegistry>,
    /// Maximum records returned in a single `QUERY_RESP`. Queries matching more
    /// records are clamped to this limit with `has_more: true`.
    max_query_records: u32,
    /// The index registries. Read by `VECTOR_SEARCH` and by the tests-only
    /// linear engine; the production DAG and cluster coordinator paths do not
    /// read it, so passing it changes no scalar query result. `None` on
    /// sim/test call sites, where `VECTOR_SEARCH` answers with an error.
    index_observer_factory: Option<Arc<IndexObserverFactory>>,
    #[cfg(feature = "datafusion")]
    sql_query_backend: Option<Arc<dyn crate::service::domain::query_backend::SqlQueryBackend>>,
    /// Optional DAG coordinator, reserved for distributed (cluster) execution.
    /// `None` in single-node mode; the single-node WS path runs the DAG locally
    /// via `run_dag_local` and does not require a coordinator.
    coordinator: Option<Arc<ClusterQueryCoordinator>>,
    /// Tests-only opt-out: when `true`, the handler uses the linear predicate
    /// engine (single-field sort, optional index acceleration) instead of the
    /// canonical local DAG engine. Defaults to `false` — prod and most tests run
    /// the DAG. Set via `with_linear_engine_for_tests()` only where a unit test
    /// must exercise the linear path.
    linear_engine_for_tests: bool,
    /// The node clock its `WriteAdmission` mints op stamps with, from which a
    /// live snapshot's watermark is minted before its lane fence
    /// (TG-LIVE-008). `None` (tests) sends every snapshot without one.
    node_hlc: Option<Arc<parking_lot::Mutex<topgun_core::HLC>>>,
    /// Set once the re-snapshot request drain is spawned (TG-LIVE-004).
    resnapshot_drain: std::sync::OnceLock<()>,
    /// The subscribe tasks admitted and not yet ended, at most
    /// [`SUBSCRIBE_TASKS_MAX`] (TG-LIVE-006).
    subscribe_tasks: Arc<Semaphore>,
    /// The subscribe tasks waiting for one of `subscribe_tasks` again.
    subscribe_task_waiters: Arc<Waiters>,
    /// The subscribe and re-snapshot scans that may run at once (TG-LIVE-006).
    scan_permits: Arc<Semaphore>,
    /// The scans waiting for one of `scan_permits`.
    scan_waiters: Arc<Waiters>,
    /// The tail-end signal a test armed, per `(connection, query id)`.
    #[cfg(test)]
    tail_ends: parking_lot::Mutex<HashMap<TailEndKey, tokio::sync::oneshot::Sender<TailEnd>>>,
    /// Query ids whose next live snapshot fails to encode, once each.
    #[cfg(test)]
    snapshot_encode_fails: parking_lot::Mutex<HashSet<String>>,
    /// Query ids whose next subscribe task panics after its scan, once each.
    #[cfg(test)]
    tail_panics: parking_lot::Mutex<HashSet<String>>,
    /// The hold a test may set inside a re-snapshot's close, before its
    /// stream stops dropping pushes, with the query id.
    #[cfg(test)]
    close_hold: parking_lot::RwLock<Option<RouteHold>>,
    /// Re-snapshot tasks running per connection, and the most seen at once.
    #[cfg(test)]
    resnapshots_running: parking_lot::Mutex<(HashMap<ConnectionId, usize>, usize)>,
    #[cfg(test)]
    /// The hold a test may arm between two patterns of a subscribe's check.
    pattern_hold: DrainHold,
    #[cfg(test)]
    /// The hold a test may arm right after a live subscribe registers, before
    /// its scan.
    register_hold: DrainHold,
    #[cfg(test)]
    /// The hold a test may arm between the end of a subscribe's scan and its
    /// page; a live one's buffer is active and its window not yet seeded.
    scan_hold: DrainHold,
}

/// Environment variable naming the sentinel file of the query-hold seam.
#[cfg(feature = "fault-injection")]
const FAULT_QUERY_DRAIN_HOLD_FILE_ENV: &str = "TOPGUN_FAULT_QUERY_DRAIN_HOLD_FILE";

/// The sentinel path of the query-hold seam, read from the environment once per
/// process, so the hold and the boot line cannot observe different answers.
/// The boot line is logged by the same first read, so it appears once per
/// process however many `QueryService`s are built.
#[cfg(feature = "fault-injection")]
fn fault_query_hold_path() -> Option<&'static std::path::Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let path = std::env::var_os(FAULT_QUERY_DRAIN_HOLD_FILE_ENV).map(std::path::PathBuf::from);
        if let Some(path) = &path {
            tracing::warn!(
                hold_file = %path.display(),
                "fault-injection build: live subscribes are held while the query-hold sentinel file exists"
            );
        } else {
            tracing::warn!(
                "fault-injection build: no query-hold sentinel file is configured, a live subscribe is never held"
            );
        }
        path
    })
    .as_deref()
}

/// Holds a live subscribe between the end of its scan and the seeding of its
/// window, with its snapshot buffer active, while the query-hold sentinel file
/// exists. The file is polled with an async sleep: the hold runs in the
/// subscribe's task, and a blocking sleep would pin a runtime thread. No
/// operation timeout ends it; the connection's close does, and its subscribe
/// guard then removes the registration (TG-LIVE-001, TG-LIVE-006).
#[cfg(feature = "fault-injection")]
async fn fault_query_hold(query_id: &str) {
    let Some(path) = fault_query_hold_path() else {
        return;
    };
    if !path.exists() {
        return;
    }
    tracing::warn!(
        query_id,
        "fault-injection build: a live subscribe is held while the sentinel file exists"
    );
    while path.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// `QUERY_RESP.code` of a refused live subscription that carries a non-empty
/// `group_by` or `aggregations`: the live fan-out sends per-record deltas, which
/// would mix raw records into a grouped result.
pub const QUERY_LIVE_AGGREGATE_UNSUPPORTED: &str = "QUERY_LIVE_AGGREGATE_UNSUPPORTED";

/// Whether a query groups or aggregates. Non-empty is the DAG's own test: an empty
/// `group_by` / `aggregations` changes nothing in the result, so it stays live.
fn is_live_aggregate(query: &Query) -> bool {
    query.group_by.as_ref().is_some_and(|g| !g.is_empty())
        || query.aggregations.as_ref().is_some_and(|a| !a.is_empty())
}

/// Maps raw DAG output rows to `QueryResultEntry` values.
///
/// `ScanProcessor` injects the real record key as `_key` into every row, and wraps
/// non-Map (scalar) record values as `{_key, _value}`. GROUP BY aggregate rows instead
/// carry `__key` (the bucket key). This recovers the entry key (preferring the real
/// `_key`, then the group `__key`, then a synthetic `row-{i}`) and strips the internal
/// `_key`/`_value` fields so the returned value equals the originally stored value.
fn map_dag_rows_to_entries(raw: Vec<rmpv::Value>) -> Vec<QueryResultEntry> {
    raw.into_iter()
        .enumerate()
        .map(|(i, val)| match val {
            rmpv::Value::Map(pairs) => {
                let mut real_key: Option<String> = None;
                let mut group_key: Option<String> = None;
                let mut unwrapped_value: Option<rmpv::Value> = None;
                let mut kept: Vec<(rmpv::Value, rmpv::Value)> = Vec::with_capacity(pairs.len());

                for (k, v) in pairs {
                    // Own the field name so we can move (k, v) into `kept` without
                    // holding a borrow of `k` across the match.
                    let kname = k.as_str().map(std::string::ToString::to_string);
                    match kname.as_deref() {
                        Some("_key") => real_key = v.as_str().map(str::to_string),
                        Some("_value") => unwrapped_value = Some(v),
                        Some("__key") => {
                            // Keep `__key` in the value for GROUP BY aggregate rows.
                            group_key = v.as_str().map(str::to_string);
                            kept.push((k, v));
                        }
                        _ => kept.push((k, v)),
                    }
                }

                let key = real_key.or(group_key).unwrap_or_else(|| format!("row-{i}"));
                // A `_value` wrapper means the original record value was a scalar;
                // unwrap it. Otherwise the value is the row minus internal `_key`.
                let value = unwrapped_value.unwrap_or(rmpv::Value::Map(kept));
                QueryResultEntry { key, value }
            }
            other => QueryResultEntry {
                key: format!("row-{i}"),
                value: other,
            },
        })
        .collect()
}

impl QueryService {
    /// Creates a new `QueryService` with its required dependencies.
    ///
    /// `index_observer_factory` drives `VECTOR_SEARCH` and the tests-only
    /// linear engine; the production DAG and cluster coordinator paths do not
    /// read it, so it changes no scalar query result. With `None` (sim/test
    /// call sites) `VECTOR_SEARCH` answers with an error.
    #[must_use]
    pub fn new(
        query_registry: Arc<QueryRegistry>,
        record_store_factory: Arc<RecordStoreFactory>,
        connection_registry: Arc<ConnectionRegistry>,
        max_query_records: u32,
        index_observer_factory: Option<Arc<IndexObserverFactory>>,
        #[cfg(feature = "datafusion")] sql_query_backend: Option<
            Arc<dyn crate::service::domain::query_backend::SqlQueryBackend>,
        >,
    ) -> Self {
        // A build that can hold a live subscribe on demand must say so at boot,
        // whether or not the seam is configured.
        #[cfg(feature = "fault-injection")]
        let _ = fault_query_hold_path();
        register_query_sub_metrics();
        Self {
            query_registry,
            record_store_factory,
            connection_registry,
            max_query_records,
            index_observer_factory,
            #[cfg(feature = "datafusion")]
            sql_query_backend,
            coordinator: None,
            linear_engine_for_tests: false,
            node_hlc: None,
            resnapshot_drain: std::sync::OnceLock::new(),
            subscribe_tasks: Arc::new(Semaphore::new(SUBSCRIBE_TASKS_MAX)),
            subscribe_task_waiters: Arc::new(Waiters::new(
                SUBSCRIBE_TASK_WAITERS,
                SUBSCRIBE_TASK_OLDEST_WAIT_SECONDS,
            )),
            scan_permits: Arc::new(Semaphore::new(default_scan_permits())),
            scan_waiters: Arc::new(Waiters::new(SCAN_WAITERS, SCAN_OLDEST_WAIT_SECONDS)),
            #[cfg(test)]
            tail_ends: parking_lot::Mutex::default(),
            #[cfg(test)]
            snapshot_encode_fails: parking_lot::Mutex::default(),
            #[cfg(test)]
            tail_panics: parking_lot::Mutex::default(),
            #[cfg(test)]
            close_hold: parking_lot::RwLock::default(),
            #[cfg(test)]
            resnapshots_running: parking_lot::Mutex::default(),
            #[cfg(test)]
            pattern_hold: DrainHold::default(),
            #[cfg(test)]
            register_hold: DrainHold::default(),
            #[cfg(test)]
            scan_hold: DrainHold::default(),
        }
    }

    /// Attaches a `ClusterQueryCoordinator` to enable GROUP BY (DAG) queries.
    ///
    /// Uses a builder pattern so existing `new()` call sites require no modification.
    #[must_use]
    pub fn with_coordinator(mut self, coordinator: Arc<ClusterQueryCoordinator>) -> Self {
        self.coordinator = Some(coordinator);
        self
    }

    /// Gives the service the node clock, the one its `WriteAdmission` mints op
    /// stamps with, so a live snapshot's watermark orders against those stamps
    /// (TG-LIVE-008). Never a private clock or the wall clock.
    #[must_use]
    pub fn with_node_hlc(mut self, hlc: Arc<parking_lot::Mutex<topgun_core::HLC>>) -> Self {
        self.node_hlc = Some(hlc);
        self
    }

    /// Tests-only: forces the handler onto the linear predicate engine instead of
    /// the canonical local DAG engine. Used by unit tests that specifically exercise
    /// the linear path (single-field sort, index-accelerated evaluation).
    #[must_use]
    pub fn with_linear_engine_for_tests(mut self) -> Self {
        self.linear_engine_for_tests = true;
        self
    }

    /// Returns a reference to the underlying `QueryRegistry`.
    #[must_use]
    pub fn registry(&self) -> &Arc<QueryRegistry> {
        &self.query_registry
    }

    /// Returns a clone of the inner `Arc<QueryRegistry>`.
    ///
    /// Used by production wiring in `build_app()` so `AppState` can hold an
    /// `Arc<QueryRegistry>` directly without going through the service at
    /// disconnect time (avoids racing with service shutdown).
    #[must_use]
    pub fn query_registry_arc(&self) -> Arc<QueryRegistry> {
        Arc::clone(&self.query_registry)
    }
}

// ---------------------------------------------------------------------------
// ManagedService implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl ManagedService for QueryService {
    fn name(&self) -> &'static str {
        service_names::QUERY
    }

    async fn init(&self, _ctx: &ServiceContext) -> anyhow::Result<()> {
        Ok(())
    }

    async fn reset(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn shutdown(&self, _terminate: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// tower::Service<Operation> implementation
// ---------------------------------------------------------------------------

impl Service<Operation> for Arc<QueryService> {
    type Response = OperationResponse;
    type Error = OperationError;
    type Future = Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, op: Operation) -> Self::Future {
        let svc = Arc::clone(self);
        let service_name = op.ctx().service_name;
        let call_id = op.ctx().call_id;
        let caller_origin = format!("{:?}", op.ctx().caller_origin);

        let span = tracing::info_span!(
            "domain_op",
            service = service_name,
            call_id = call_id,
            caller_origin = %caller_origin,
        );

        Box::pin(
            async move {
                match op {
                    Operation::QuerySubscribe { ctx, payload } => {
                        svc.ensure_resnapshot_drain();
                        // Inside the returned future, never in `call`'s body: a
                        // layer that drops the future (the authorization gate,
                        // the timeout) must leave nothing reserved or spawned.
                        match svc.subscribe_prefix(&ctx, &payload) {
                            Ok(SubscribeStart::Admitted(admitted)) => {
                                svc.spawn_subscribe_task(*admitted);
                                Ok(OperationResponse::Empty)
                            }
                            Ok(SubscribeStart::Answered(response)) => {
                                #[cfg(test)]
                                svc.forget_tail_end(ctx.connection_id, &payload.payload.query_id);
                                Ok(response)
                            }
                            Err(error) => {
                                #[cfg(test)]
                                svc.forget_tail_end(ctx.connection_id, &payload.payload.query_id);
                                Err(error)
                            }
                        }
                    }
                    Operation::QueryUnsubscribe { ctx, payload } => {
                        svc.handle_query_unsubscribe(&ctx, &payload)
                    }
                    Operation::QuerySyncInit { ctx, payload } => {
                        svc.handle_query_sync_init(&ctx, payload).await
                    }
                    Operation::SqlQuery { ctx, payload } => {
                        svc.handle_sql_query(&ctx, &payload).await
                    }
                    Operation::VectorSearch { ctx, payload } => {
                        svc.handle_vector_search(&ctx, &payload).await
                    }
                    _ => Err(OperationError::WrongService),
                }
            }
            .instrument(span),
        )
    }
}

// ---------------------------------------------------------------------------
// Handler implementations
// ---------------------------------------------------------------------------

impl QueryService {
    /// The ordered prefix of a `QuerySubscribe`, run on the global worker
    /// inside the operation's future (TG-LIVE-006). It awaits nothing.
    ///
    /// A live request (no `snapshot_only`) that groups or aggregates is refused
    /// first with `QUERY_LIVE_AGGREGATE_UNSUPPORTED`; a cursor that does not
    /// decode is refused; a connection with no handle, or a caller that has left,
    /// is answered `Empty`. A one-shot query is answered to the caller whose
    /// place for an answer the context carries, which then needs no connection;
    /// every other subscribe needs one. Then
    /// it takes a subscribe-task permit (none free: `Overloaded`) and, for a
    /// live request, builds the window and the inactive buffer and reserves the
    /// query id, so a later `QUERY_UNSUB` of the id, which runs on the same
    /// worker after it, finds the reservation. Nothing captures for a
    /// reservation: the task registers it once it holds its scan permit.
    fn subscribe_prefix(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: &topgun_core::messages::query::QuerySubMessage,
    ) -> Result<SubscribeStart, OperationError> {
        let snapshot_only = payload.payload.snapshot_only;
        let slot = ctx.subscribe_slot.as_ref();
        // Only a one-shot has a single answer; a live subscribe goes on sending.
        let caller = slot
            .filter(|_| snapshot_only)
            .and_then(SubscribeSlot::take_answer);
        let connection_id = match &caller {
            Some(_) => None,
            None => Some(ctx.connection_id.ok_or_else(|| {
                OperationError::Internal(anyhow::anyhow!(
                    "QuerySubscribe requires connection_id in OperationContext"
                ))
            })?),
        };

        let query_id = payload.payload.query_id.clone();
        let map_name = payload.payload.map_name.clone();
        let query = payload.payload.query.clone();
        let fields = payload.payload.fields.clone();

        // A live subscription's fan-out sends per-record deltas, which cannot keep a
        // grouped result coherent; refuse it before anything is built or registered,
        // so a refusal leaves no subscription (and no buffer) behind. A one-shot
        // request (`snapshot_only`) is served: it is never registered.
        if !snapshot_only && is_live_aggregate(&query) {
            return Ok(SubscribeStart::Answered(OperationResponse::Message(
                Box::new(Message::QueryResp(QueryRespMessage {
                    payload: QueryRespPayload {
                        query_id,
                        error: Some(
                            "a live query cannot carry groupBy or aggregations; run it as a \
                             one-shot query (queryOnce / queryOncePaged)"
                                .to_string(),
                        ),
                        code: Some(QUERY_LIVE_AGGREGATE_UNSUPPORTED.to_string()),
                        ..Default::default()
                    },
                })),
            )));
        }

        // A value-ORDER-BY without a LIMIT is an in-memory sort over the matched set.
        // It is O(result) — the same memory profile as a no-LIMIT full scan, which is
        // allowed — and is soft-capped by `max_query_records`. Rejecting it outright
        // (while permitting the equally-O(N) no-LIMIT scan) was an asymmetric overreach,
        // so it is permitted here. The genuine OOM exposure is sorting over a
        // non-resident / larger-than-RAM match set, which is the streaming-source
        // problem (TODO-532, the TODO-530 family): the protection belongs there as a
        // SIZE/RESIDENCY-gated reject, not as a blanket reject of the sort clause. The
        // `QUERY_UNBOUNDED_SORT` code is retained for that gated reject.

        // A cursor is decoded once, before anything is registered; one that does
        // not decode is refused, as the scan refuses it for a one-shot request.
        let input_cursor = match query.cursor.as_deref() {
            None => None,
            Some(cursor) => Some(decode_cursor(cursor).ok_or_else(|| {
                OperationError::Internal(anyhow::anyhow!("query cursor: failed to decode cursor"))
            })?),
        };

        // The task sends through the connection, so one that is gone gets
        // nothing, and nothing is reserved for it. A caller that left while the
        // operation was in the worker's inbox gets no scan either.
        let connection = connection_id.and_then(|id| Some((id, self.connection_registry.get(id)?)));
        let asker = match (caller, &connection) {
            (Some(caller), _) if !caller.is_closed() => Asker::Caller(caller),
            (None, Some((id, handle))) => Asker::Connection(*id, handle.cancel.clone()),
            _ => return Ok(SubscribeStart::Answered(OperationResponse::Empty)),
        };
        let task_permit = Arc::clone(&self.subscribe_tasks)
            .try_acquire_owned()
            .map_err(|_| OperationError::Overloaded)?;
        // The slot is taken only once the subscribe is admitted: every earlier
        // return leaves it in the context, and the dispatch releases it there.
        let connection_slot = slot.and_then(SubscribeSlot::take);

        // A one-shot request needs no window, buffer or registration: nothing is
        // registered for it, so no live update can follow its snapshot, and a
        // subscription already registered under the same id is left untouched.
        let live = if let (false, Some((connection_id, handle))) = (snapshot_only, connection) {
            let mut live_window =
                LiveWindow::new(query.sort.clone().unwrap_or_default(), query.limit);
            if let Some(cursor) = &input_cursor {
                live_window = live_window.after_cursor(cursor.clone());
            }
            let reservation = self
                .query_registry
                .reserve(&map_name, connection_id, &query_id);
            let guard = ReservationGuard {
                registry: Arc::clone(&self.query_registry),
                key: (map_name.clone(), connection_id, query_id.clone()),
                reservation: Arc::clone(&reservation),
                armed: true,
            };
            // A registration this one replaced takes its staged updates with
            // it; this one's stream is installed by its close (TG-LIVE-004).
            handle.stage.discard(Some(&map_name), &query_id);
            Some(LiveReservation {
                connection_id,
                window: Arc::new(live_window),
                buffer: Arc::new(DeltaBuffer::new(SNAPSHOT_BUFFER_CAPACITY)),
                reservation,
                guard,
            })
        } else {
            None
        };

        Ok(SubscribeStart::Admitted(Box::new(AdmittedSubscribe {
            tail: SubscribeTail {
                query_id,
                map_name,
                query,
                fields,
                input_cursor,
                live,
            },
            task_permit,
            connection_slot,
            asker,
        })))
    }

    /// Runs the rest of an admitted subscribe in a task bounded by the lifetime
    /// of its connection, or of the caller who waits for its one answer, not by
    /// the operation timeout (TG-LIVE-006). An outer task runs the tail as an
    /// inner task and waits for it or for the end of the connection or the
    /// caller: then it aborts the tail and sends nothing. The node permit goes
    /// with the tail and is gone once the tail is joined, so no send below waits
    /// on the client while holding it. Otherwise it sends what the tail answered
    /// to whoever asked — its response, or `QUERY_FAILED` for an error or a
    /// panic, unless the failed live registration was no longer its own — and
    /// counts a panic as the dispatcher does (TG-DISP-002).
    fn spawn_subscribe_task(self: &Arc<Self>, admitted: AdmittedSubscribe) {
        let count = SubscribeTaskCount::enter();
        let svc = Arc::clone(self);
        let AdmittedSubscribe {
            tail,
            task_permit,
            connection_slot,
            mut asker,
        } = admitted;
        #[cfg(test)]
        let tail_end = {
            let connection_id = match &asker {
                Asker::Connection(id, _) => Some(*id),
                Asker::Caller(_) => None,
            };
            let key = (connection_id, tail.query_id.clone());
            self.tail_ends.lock().remove(&key)
        };
        tokio::spawn(async move {
            let query_id = tail.query_id.clone();
            let live = tail.live.is_some();
            let owned_at_end = Arc::new(AtomicBool::new(false));
            let mut inner = tokio::spawn(Arc::clone(&svc).subscribe_tail(
                tail,
                task_permit,
                Arc::clone(&owned_at_end),
            ));
            let joined = tokio::select! {
                biased;
                () = asker.gone() => None,
                joined = &mut inner => Some(joined),
            };
            // A live failure is answered only if its registration was still its
            // own when the guard removed it: a client that unsubscribed, or
            // reused the id, must not get a failure of the old subscription.
            let answer_failure = || !live || owned_at_end.load(AtomicOrdering::Acquire);
            let end = match joined {
                None => {
                    inner.abort();
                    // The tail's guards, waiter entry and scan permit are gone
                    // once it is joined, before this task gives back its place.
                    let _ = inner.await;
                    TailEnd::Cancelled
                }
                Some(Ok(TailOutcome::ReservationLost)) => TailEnd::ReservationLost,
                Some(Ok(TailOutcome::Done(result))) => {
                    TailEnd::Completed(if result.is_ok() || answer_failure() {
                        svc.answer(asker, &query_id, result).await
                    } else {
                        result
                    })
                }
                Some(Err(joined)) if joined.is_panic() => {
                    let payload = joined.into_panic();
                    metrics::counter!(OPERATION_PANICS_TOTAL).increment(1);
                    // The message may hold a client's value: cut, and
                    // Debug-formatted so that a line break in it cannot forge a
                    // log line. The query id is the client's: only its length.
                    let panic_message: String = panic_payload_message(payload.as_ref())
                        .chars()
                        .take(256)
                        .collect();
                    tracing::error!(
                        task = "query-subscribe",
                        query_id_len = query_id.len(),
                        ?panic_message,
                        "a query subscribe task panicked; the query is answered with an \
                         internal error"
                    );
                    // A payload's own `Drop` may panic.
                    if let Err(second) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
                    {
                        std::mem::forget(second);
                    }
                    if answer_failure() {
                        let error = OperationError::Internal(anyhow::anyhow!(
                            "the query subscribe task panicked"
                        ));
                        let _ = svc.answer(asker, &query_id, Err(error)).await;
                    }
                    TailEnd::Panicked
                }
                // Aborted from outside, by the runtime's shutdown.
                Some(Err(_)) => TailEnd::Cancelled,
            };
            drop(connection_slot);
            drop(count);
            #[cfg(test)]
            if let Some(tail_end) = tail_end {
                let _ = tail_end.send(end);
            }
            #[cfg(not(test))]
            drop(end);
        });
    }

    /// Sends what a subscribe's tail answered to whoever asked, and counts the
    /// failure it builds (TG-LIVE-006). Returns `result` for the test's tail-end
    /// signal, with the payload a caller was given taken out of it.
    async fn answer(
        &self,
        asker: Asker,
        query_id: &str,
        mut result: Result<OperationResponse, OperationError>,
    ) -> Result<OperationResponse, OperationError> {
        match asker {
            Asker::Connection(connection_id, cancel) => {
                let frames = match &result {
                    // An answer that cannot be encoded would leave the client
                    // waiting for it: it gets the failure instead.
                    Ok(response) => encode_response_frames(response).unwrap_or_else(|e| {
                        failure_frames(query_id, &OperationError::Internal(anyhow::anyhow!("{e}")))
                    }),
                    Err(error) => failure_frames(query_id, error),
                };
                self.send_to_connection(connection_id, &cancel, frames)
                    .await;
            }
            Asker::Caller(caller) => {
                let payload = match &mut result {
                    Ok(OperationResponse::Message(message)) => match message.as_mut() {
                        Message::QueryResp(resp) => Some(std::mem::take(&mut resp.payload)),
                        _ => None,
                    },
                    Ok(_) => None,
                    Err(error) => {
                        count_query_sub_failure(error);
                        Some(query_sub_failed(query_id, error))
                    }
                };
                // Without a payload the sender is dropped, which the caller
                // answers as a failure of its own.
                if let Some(payload) = payload {
                    let _ = caller.send(payload);
                }
            }
        }
        result
    }

    /// Sends `frames` through `connection_id`'s channel, looked up now; stops
    /// when the connection is gone, its channel closed or its token cancelled.
    /// Only the channel's sender is held across the wait, never the handle.
    async fn send_to_connection(
        &self,
        connection_id: ConnectionId,
        cancel: &CancellationToken,
        frames: Vec<Vec<u8>>,
    ) {
        if frames.is_empty() {
            return;
        }
        let Some(tx) = self
            .connection_registry
            .get(connection_id)
            .map(|handle| handle.tx.clone())
        else {
            return;
        };
        for bytes in frames {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                sent = tx.send(OutboundMessage::Binary(bytes)) => {
                    if sent.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// The tail of an admitted subscribe, in its own task (TG-LIVE-001,
    /// TG-LIVE-006). Before the steps it compiles the query's regular
    /// expressions, one at a time; one that does not compile ends it, with
    /// `QUERY_FAILED` for a one-shot and for a live subscribe whose reservation
    /// is still its own, and so does the time limit of a scan. Then:
    /// 1. For a live subscribe, waits for a slot on its connection's outbound
    ///    queue, holding no node permit while it waits, then, for every
    ///    subscribe, for a scan permit. The node permit is dropped with the
    ///    tail, before any answer is sent.
    /// 2. For a live subscribe, registers its reservation with the buffer
    ///    switched on, if the reservation is still its own, so every fan-out
    ///    that finds the registration finds a capturing buffer; else ends
    ///    having sent nothing. A guard armed right after removes the
    ///    registration if the tail ends before step 5.
    /// 3. Scans the map (DAG scan — no per-query Merkle on the full-scan path)
    ///    and clamps to `max_query_records`.
    /// 4. Seeds the window from the snapshot rows, projects them, gives the
    ///    scan permit back; a one-shot returns its `QUERY_RESP` here.
    /// 5. Waits for the fan-out fence, then closes the buffer under its lock:
    ///    checks that this registration is still the registered one, folds the
    ///    captured writes into the snapshot and sends it through the slot of
    ///    step 1. A write routed meanwhile waits on the lock and is sent live
    ///    after the snapshot. Returns `Empty`: the snapshot is already
    ///    enqueued.
    /// 6. On a buffer overflow, seals the buffer, removes this registration and
    ///    returns `[scan snapshot, QUERY_SNAPSHOT_OVERFLOW]`; on a connection
    ///    that is gone or a closed channel, or a registration that is gone,
    ///    sends nothing; on closed subscribe-task permits, fails.
    #[expect(clippy::too_many_lines)]
    async fn subscribe_tail(
        self: Arc<Self>,
        tail: SubscribeTail,
        task_permit: OwnedSemaphorePermit,
        owned_at_end: Arc<AtomicBool>,
    ) -> TailOutcome {
        let SubscribeTail {
            query_id,
            map_name,
            query,
            fields,
            input_cursor,
            live,
        } = tail;

        // Evaluated, a bad pattern would match nothing without a word, and one that
        // is too large could hold up every other query (TG-PRED-001). One frame
        // can hold thousands of patterns that take long to compile, so this is
        // not the prefix's: the global worker would run nobody's subscribe
        // meanwhile. The yield lets this thread's other tasks run, and the
        // connection's end or the limit stop this one, after every pattern. The
        // limit is a scan's: the check holds a node permit too.
        let limit = Duration::from_millis(QueryConfig::default().timeout_ms);
        let checked = tokio::time::timeout(limit, async {
            let Some(predicate) = query.predicate.as_ref() else {
                return true;
            };
            let Some((patterns, share)) = patterns_of(predicate) else {
                return false;
            };
            // The sum is judged here too: a map without records compiles none for a
            // scan, and the live query would be registered with any number of large ones.
            let mut bytes = 0;
            for pattern in patterns {
                let Some(compiled) = pattern.compile(share, &Arc::default()) else {
                    return false;
                };
                bytes += compiled.bytes();
                if bytes > MAX_PREDICATE_COMPILED {
                    return false;
                }
                drop(compiled);
                #[cfg(test)]
                self.pattern_hold.pass(&query_id).await;
                tokio::task::yield_now().await;
            }
            true
        })
        .await;
        if !matches!(checked, Ok(true)) {
            if let Some(LiveReservation {
                reservation,
                mut guard,
                ..
            }) = live
            {
                guard.armed = false;
                if !self
                    .query_registry
                    .release_reservation(&guard.key, &reservation)
                {
                    return TailOutcome::ReservationLost;
                }
                owned_at_end.store(true, AtomicOrdering::Release);
            }
            return TailOutcome::Done(if checked.is_ok() {
                Ok(OperationResponse::Message(Box::new(
                    unreadable_query_frame(&query_id, UnreadableQuery::Pattern),
                )))
            } else {
                Err(OperationError::Internal(anyhow::anyhow!(
                    "the check of the query's regular expressions ran into its limit"
                )))
            });
        }

        // A live subscribe waits for its snapshot's frame slot, with no
        // timeout, as a re-snapshot does: a slow reader's queue drains, so a
        // full one is no reason to refuse the query, and refusing it would
        // send the client into resubscribes that meet the same queue
        // (TG-LIVE-001). The wait holds only this task and one of its own
        // connection's subscribe slots (TG-LIVE-006). It ends when the
        // connection's token is cancelled, because the subscribe task then
        // aborts this tail, which also drops the handle held here, so the
        // handle never keeps the channel open past the teardown. It comes
        // before the scan permit, so a slow reader never holds one, and before
        // the registration, so nothing is captured while it waits: the scan
        // reads what is written meanwhile.
        let connection = live
            .as_ref()
            .and_then(|live| self.connection_registry.get(live.connection_id));
        let (live, _task_permit) = match live {
            None => (None, task_permit),
            Some(mut reservation) => {
                // A connection that is gone, or whose channel closed, gets
                // nothing; the reservation's guard removes the reservation.
                let Some(handle) = connection.as_ref() else {
                    return TailOutcome::Done(Ok(OperationResponse::Empty));
                };
                // The node permit bounds a subscribe's work, not its wait on
                // the client: a stalled reader must not hold it, or a few such
                // connections would refuse every other one's subscribes for as
                // long as they stay (TG-LIVE-006). So it is given back for the
                // wait and waited for again after it; an admitted subscribe is
                // never refused. A free slot keeps it, so a burst does not
                // churn it.
                let (permit, task_permit) = if let Ok(permit) = handle.tx.try_reserve() {
                    (permit, task_permit)
                } else {
                    drop(task_permit);
                    let Ok(permit) = handle.tx.reserve().await else {
                        return TailOutcome::Done(Ok(OperationResponse::Empty));
                    };
                    let Some(again) = self
                        .subscribe_task_waiters
                        .acquire(&self.subscribe_tasks, None)
                        .await
                    else {
                        // Only closed permits end this wait, and nothing closes
                        // them; an admitted subscribe must still be answered
                        // rather than left to its client's timeout, so it fails,
                        // answered while its reservation is still its own.
                        reservation.guard.armed = false;
                        let own = self
                            .query_registry
                            .release_reservation(&reservation.guard.key, &reservation.reservation);
                        owned_at_end.store(own, AtomicOrdering::Release);
                        return TailOutcome::Done(Err(OperationError::Internal(anyhow::anyhow!(
                            "the subscribe-task permits were closed"
                        ))));
                    };
                    (permit, again)
                };
                (Some((reservation, handle, permit)), task_permit)
            }
        };

        let scan_permit = self.acquire_scan_permit().await;

        let live = match live {
            None => None,
            Some((
                LiveReservation {
                    connection_id,
                    window,
                    buffer,
                    reservation,
                    mut guard,
                },
                handle,
                permit,
            )) => {
                let registered = self.query_registry.register_reserved(
                    &reservation,
                    QuerySubscription {
                        query_id: query_id.clone(),
                        connection_id,
                        map_name: map_name.clone(),
                        query: query.clone(),
                        live_window: Arc::clone(&window),
                        fields: fields.clone(),
                        delta_buffer: Arc::clone(&buffer),
                    },
                );
                if !registered {
                    return TailOutcome::ReservationLost;
                }
                guard.armed = false;
                let subscribe_guard = SubscribeGuard {
                    registry: Arc::clone(&self.query_registry),
                    map_name: map_name.clone(),
                    connection_id,
                    query_id: query_id.clone(),
                    buffer: Arc::clone(&buffer),
                    armed: true,
                    owned_at_end,
                };
                #[cfg(test)]
                self.register_hold.pass(&query_id).await;
                Some((window, buffer, subscribe_guard, handle, permit))
            }
        };

        let scanned = match self
            .scan(&query_id, &map_name, &query, live.is_some())
            .await
        {
            Ok(scanned) => scanned,
            Err(error) => return TailOutcome::Done(Err(error)),
        };
        #[cfg(test)]
        assert!(
            !self.tail_panics.lock().remove(&query_id),
            "injected panic of a query subscribe task"
        );
        let (snapshot, page_cursor) = snapshot_page(
            &query_id,
            &query,
            fields.as_deref(),
            input_cursor.as_ref(),
            scanned,
            live.as_ref().map(|(window, ..)| window.as_ref()),
        );
        // Never held across the fence, the close or a send.
        drop(scan_permit);

        let Some((_, delta_buffer, mut guard, handle, permit)) = live else {
            return TailOutcome::Done(Ok(OperationResponse::Message(Box::new(
                Message::QueryResp(QueryRespMessage { payload: snapshot }),
            ))));
        };

        let mut snapshot = snapshot;
        snapshot.watermark = self.mint_watermark();
        // Every write the scan read took its lane ticket before its apply: once
        // the fence passes, each is delivered, and captured if its delivery ran
        // while the buffer was open, so no queued older value of a key can be
        // folded over a newer one the scan read (TG-LIVE-001, TG-FAN-001).
        self.query_registry.fence_lanes().await;
        #[cfg(test)]
        self.query_registry
            .probe(&map_name, Step::Fenced, &query_id);

        let closed = self.deliver_live_snapshot(
            snapshot,
            &page_cursor,
            &delta_buffer,
            (&map_name, guard.connection_id, &query_id),
            CloseBy::Subscribe { permit, handle },
        );
        // A close that did not run leaves the registration to the guard, which
        // removes it by identity; after a close that ran, that is a no-op.
        guard.armed = closed.response.is_err();
        TailOutcome::Done(closed.response)
    }

    /// A live snapshot's watermark, minted from the node clock after its scan
    /// and immediately before its lane fence (TG-LIVE-008): every write stamped
    /// below it was admitted to its lane before this mint, so the fence
    /// delivers it before the close; no write ever gets this stamp itself.
    /// `None` without the node clock (tests).
    fn mint_watermark(&self) -> Option<Timestamp> {
        self.node_hlc.as_ref().map(|hlc| hlc.lock().now())
    }

    /// The node clock the service mints watermarks with, for the wiring test.
    #[cfg(test)]
    pub(crate) fn node_hlc(&self) -> Option<&Arc<parking_lot::Mutex<topgun_core::HLC>>> {
        self.node_hlc.as_ref()
    }

    /// Waits for a scan permit, as a metered waiter (TG-LIVE-006). `None` only
    /// if the permits were closed, which nothing does.
    async fn acquire_scan_permit(&self) -> Option<OwnedSemaphorePermit> {
        self.scan_waiters.acquire(&self.scan_permits, None).await
    }

    /// Delivers a live subscribe's or a re-snapshot's snapshot (TG-LIVE-001,
    /// TG-LIVE-004): closes the buffer and, under its lock, either enqueues
    /// the snapshot with the captured writes folded in, or refuses the
    /// registration.
    ///
    /// Both send through the slot they waited for before their scan. A
    /// subscribe answers a buffer overflow on the response path; its delivery
    /// installs the registration's stream. A re-snapshot sends a buffer
    /// overflow as one coded `QUERY_SNAPSHOT_OVERFLOW`, its snapshot as a
    /// [`OutboundMessage::Resnapshot`], ending its stream's drop and holding
    /// the stream until the frame is written.
    #[allow(clippy::too_many_lines)]
    fn deliver_live_snapshot(
        &self,
        snapshot: QueryRespPayload,
        page_cursor: &PageCursor,
        delta_buffer: &Arc<DeltaBuffer>,
        (map_name, connection_id, query_id): (&str, ConnectionId, &str),
        by: CloseBy<'_>,
    ) -> Closed {
        let resnapshot = matches!(by, CloseBy::Resnapshot { .. });
        let mut closed = Closed {
            response: Ok(OperationResponse::Empty),
            resnapshot: ResnapshotOutcome::Abandoned,
        };

        // Serialized outside the lock: when nothing was captured, these bytes are
        // what is sent, so no serialization runs under the lock.
        let scan_msg = Message::QueryResp(QueryRespMessage { payload: snapshot });
        let scan_bytes = rmp_serde::to_vec_named(&scan_msg);
        #[cfg(test)]
        let scan_bytes = if self.snapshot_encode_fails.lock().remove(query_id) {
            Err(rmp_serde::encode::Error::Syntax("injected".to_string()))
        } else {
            scan_bytes
        };
        let scan_bytes = match scan_bytes {
            Ok(bytes) => bytes,
            Err(e) => {
                closed.response = Err(OperationError::Internal(anyhow::anyhow!("{e}")));
                return closed;
            }
        };
        let Message::QueryResp(QueryRespMessage { payload: snapshot }) = scan_msg else {
            closed.response = Err(OperationError::Internal(anyhow::anyhow!(
                "a live snapshot is a QUERY_RESP"
            )));
            return closed;
        };

        let mut overflow_reason: Option<OverflowReason> = None;
        let remove = || {
            self.query_registry
                .remove_if_same(map_name, connection_id, query_id, delta_buffer);
        };
        let overflow_frame = |reason: OverflowReason| {
            Message::QueryResp(QueryRespMessage {
                payload: QueryRespPayload {
                    query_id: query_id.to_string(),
                    error: Some(reason.error().to_string()),
                    code: Some(QUERY_SNAPSHOT_OVERFLOW.to_string()),
                    ..Default::default()
                },
            })
        };
        let (CloseBy::Subscribe { permit, handle } | CloseBy::Resnapshot { permit, handle }) = by;

        // Nothing below awaits: every writer of this map waits on the buffer lock.
        delta_buffer.close(|captured| {
            // An unsubscribe or a disconnect removed this registration during the
            // scan (or a resubscribe replaced it): send nothing and remove nothing.
            let Some(sub) = self
                .query_registry
                .get_subscription(map_name, connection_id, query_id)
                .filter(|sub| Arc::ptr_eq(&sub.delta_buffer, delta_buffer))
            else {
                return Closing::Sealed;
            };
            let entries = match captured {
                Captured::Overflowed => {
                    remove();
                    overflow_reason = Some(OverflowReason::Buffer);
                    if resnapshot {
                        handle.stage.discard_registration(&sub);
                        match rmp_serde::to_vec_named(&overflow_frame(OverflowReason::Buffer)) {
                            Ok(bytes) => permit.send(OutboundMessage::Binary(bytes)),
                            // The client would keep a query the server dropped.
                            Err(_) => {
                                handle.owed_event_lost(OwedLoss::EncodeFailed);
                            }
                        }
                        closed.resnapshot = ResnapshotOutcome::Overflow;
                    } else {
                        // The captured writes are dropped, so the scan rows
                        // cover no write by the watermark: the leading frame
                        // goes without it (TG-LIVE-008).
                        let snapshot = QueryRespPayload {
                            watermark: None,
                            own_stamps: None,
                            ..snapshot
                        };
                        closed.response = Ok(OperationResponse::Messages(vec![
                            Message::QueryResp(QueryRespMessage { payload: snapshot }),
                            overflow_frame(OverflowReason::Buffer),
                        ]));
                    }
                    return Closing::Sealed;
                }
                Captured::Entries(entries) => entries,
            };
            let bytes = if entries.is_empty() {
                scan_bytes
            } else {
                let now = self.record_store_factory.now_ms();
                match folded_snapshot_frame(snapshot, page_cursor, &sub, &entries, now) {
                    Ok(bytes) => bytes,
                    // The sealed registration is removed by its owner: the
                    // subscribe's guard, which so learns that it was still its
                    // own (TG-LIVE-006), or the failed re-snapshot.
                    Err(e) => {
                        handle.stage.discard_registration(&sub);
                        closed.response = Err(OperationError::Internal(anyhow::anyhow!("{e}")));
                        return Closing::Sealed;
                    }
                }
            };
            if resnapshot {
                // From here the stream keeps the pushes of deliveries that
                // route after this close, held until the frame is written.
                #[cfg(test)]
                self.pass_close_hold(query_id);
                // `None`: an unsubscribe or a replacing subscribe, which take
                // no buffer lock, removed the registration and discarded its
                // stream after the check above; nothing is sent for it.
                let Some(registration) = handle.stage.end_drop(&sub) else {
                    return Closing::Sealed;
                };
                handle.stage.hold_until_written(registration, bytes.len());
                permit.send(OutboundMessage::Resnapshot {
                    bytes,
                    registration,
                });
                closed.resnapshot = ResnapshotOutcome::Sent;
            } else {
                handle.stage.install(&sub);
                permit.send(OutboundMessage::Binary(bytes));
                // An unsubscribe that removed the registration after the check
                // above may have discarded before the install.
                if !self.is_current(&sub) {
                    handle.stage.discard_registration(&sub);
                }
            }
            #[cfg(test)]
            self.query_registry.probe(map_name, Step::Folded, query_id);
            // After the fold, whose keys are in the reverse index by now, and
            // before the buffer stops capturing (TG-LIVE-005).
            self.query_registry.clear_capturing(&sub);
            Closing::Live
        });

        if let Some(reason) = overflow_reason {
            metrics::counter!("topgun_query_snapshot_overflow_total", "reason" => reason.label())
                .increment(1);
        }
        closed
    }

    /// Whether `sub` is still its `(map, connection, query id)`'s
    /// registration.
    fn is_current(&self, sub: &Arc<QuerySubscription>) -> bool {
        self.query_registry
            .get_subscription(&sub.map_name, sub.connection_id, &sub.query_id)
            .is_some_and(|current| Arc::ptr_eq(&current, sub))
    }

    /// Spawns, once, the task that drains the stages' re-snapshot requests
    /// and samples the gauges that walk the connections (TG-LIVE-004). Called
    /// at a live subscribe, on a runtime thread: no request can come before
    /// the first registration.
    fn ensure_resnapshot_drain(self: &Arc<Self>) {
        self.resnapshot_drain.get_or_init(|| {
            if let Some(requests) = self.connection_registry.take_resnapshot_requests() {
                tokio::spawn(resnapshot_drain(Arc::downgrade(self), requests));
            } else {
                tracing::error!(
                    "the re-snapshot requests of this connection registry are drained by \
                     another query service; this one's overflowing live queries wait on it"
                );
            }
        });
    }

    /// Starts the re-snapshot `request` asks for, if its registration is
    /// still the current one.
    fn start_resnapshot(self: Arc<Self>, request: &ResnapshotRequest) {
        let Some(handle) = self.connection_registry.get(request.connection_id) else {
            // The stage ends with the connection.
            return;
        };
        let current = request.registration.upgrade().filter(|sub| {
            self.query_registry
                .get_subscription(&request.map_name, request.connection_id, &request.query_id)
                .is_some_and(|current| Arc::ptr_eq(&current, sub))
        });
        let Some(sub) = current else {
            ResnapshotOutcome::Abandoned.count();
            handle.stage.resnapshot_ended(request.registration.as_ptr());
            return;
        };
        tokio::spawn(async move {
            #[cfg(test)]
            self.count_running(handle.id, true);
            let outcome = self.resnapshot(&handle, &sub).await;
            #[cfg(test)]
            self.count_running(handle.id, false);
            outcome.count();
            if outcome != ResnapshotOutcome::Sent {
                handle.stage.resnapshot_ended(Arc::as_ptr(&sub));
            }
        });
    }

    /// Re-snapshots `sub`, whose stream was discarded and marked: a fresh
    /// `QUERY_RESP` of the same query id, built as a subscribe builds its
    /// snapshot (TG-LIVE-004, TG-LIVE-001).
    async fn resnapshot(
        &self,
        handle: &Arc<ConnectionHandle>,
        sub: &Arc<QuerySubscription>,
    ) -> ResnapshotOutcome {
        // 1. A slot for the frame, waited for as long as the connection lives.
        let permit = tokio::select! {
            permit = handle.tx.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return ResnapshotOutcome::Abandoned,
            },
            () = handle.cancel.cancelled() => return ResnapshotOutcome::Abandoned,
        };
        // A scan permit, after the frame slot, so a slow reader's socket never
        // holds one, and before the capture opens, so no write is captured
        // while it waits (TG-LIVE-006). Held until the seed.
        let scan_permit = tokio::select! {
            permit = self.acquire_scan_permit() => permit,
            () = handle.cancel.cancelled() => return ResnapshotOutcome::Abandoned,
        };
        // 2. Every write delivered from here is captured, not pushed.
        sub.delta_buffer.activate();
        // 3. Every write of the map is a candidate, whatever its value, so a
        // write that moves a row out of the predicate between the scan and
        // the seed is captured (TG-LIVE-005).
        self.query_registry.mark_capturing(sub);
        // 4. The window is rebuilt from the scan.
        self.query_registry.reset_tracking(sub);
        if !self.is_current(sub) {
            return ResnapshotOutcome::Abandoned;
        }
        // 5. The scan.
        let input_cursor = sub.query.cursor.as_deref().and_then(decode_cursor);
        let scanned = match self
            .scan(&sub.query_id, &sub.map_name, &sub.query, true)
            .await
        {
            Ok(scanned) => scanned,
            Err(error) => return self.resnapshot_failed(handle, sub, &error),
        };
        // 6. The seed.
        let (snapshot, page_cursor) = snapshot_page(
            &sub.query_id,
            &sub.query,
            sub.fields.as_deref(),
            input_cursor.as_ref(),
            scanned,
            Some(&sub.live_window),
        );
        drop(scan_permit);
        let mut snapshot = snapshot;
        snapshot.watermark = self.mint_watermark();
        // 7. Every write the scan read is delivered, or captured.
        self.query_registry.fence_lanes().await;
        // 8. The close.
        let closed = self.deliver_live_snapshot(
            snapshot,
            &page_cursor,
            &sub.delta_buffer,
            (&sub.map_name, sub.connection_id, &sub.query_id),
            CloseBy::Resnapshot { permit, handle },
        );
        match closed.response {
            Err(error) => self.resnapshot_failed(handle, sub, &error),
            Ok(_) => closed.resnapshot,
        }
    }

    /// Runs the test's hold inside a re-snapshot's close.
    #[cfg(test)]
    fn pass_close_hold(&self, query_id: &str) {
        let hold = self.close_hold.read().clone();
        if let Some(hold) = hold {
            hold(query_id);
        }
    }

    /// Counts a re-snapshot task of `connection` that begins or ends.
    #[cfg(test)]
    fn count_running(&self, connection: ConnectionId, begins: bool) {
        let mut running = self.resnapshots_running.lock();
        let (per_connection, most) = &mut *running;
        let n = per_connection.entry(connection).or_default();
        if begins {
            *n += 1;
            *most = (*most).max(*n);
        } else {
            *n -= 1;
        }
    }

    /// The most re-snapshot tasks of one connection seen running at once.
    #[cfg(test)]
    fn most_resnapshots_running(&self) -> usize {
        self.resnapshots_running.lock().1
    }

    /// A re-snapshot that cannot be built: the client would keep a view it is
    /// never told about, so its registration is removed and it is
    /// disconnected (TG-LIVE-003).
    fn resnapshot_failed(
        &self,
        handle: &ConnectionHandle,
        sub: &Arc<QuerySubscription>,
        error: &OperationError,
    ) -> ResnapshotOutcome {
        tracing::error!(
            map = %sub.map_name,
            query_id = %sub.query_id,
            %error,
            "a live query's re-snapshot could not be built; disconnecting its client"
        );
        sub.delta_buffer.seal();
        self.query_registry.remove_if_same(
            &sub.map_name,
            sub.connection_id,
            &sub.query_id,
            &sub.delta_buffer,
        );
        handle.stage.discard_registration(sub);
        handle.owed_event_lost(OwedLoss::EncodeFailed);
        ResnapshotOutcome::Abandoned
    }

    /// The scan of a subscribe and of a re-snapshot: the query's rows with the
    /// engine the service runs (the linear test engine, the coordinator or the
    /// local DAG), clamped to `max_query_records`, unprojected, and whether
    /// more follow. After it every scan passes the test's hold and a live one the
    /// fault build's, a live one with its buffer active.
    #[cfg_attr(not(feature = "fault-injection"), allow(unused_variables))]
    async fn scan(
        &self,
        query_id: &str,
        map_name: &str,
        query: &Query,
        live: bool,
    ) -> Result<Scanned, OperationError> {
        // Stream the snapshot (no per-query Merkle on the full-scan path).
        // Per-query Merkle is retired for full-scans (SYNC/QUERY separation).
        // The map-level Merkle tree-walk SYNC is a separate track.
        let query_limit = query.limit;
        let stores = self.record_store_factory.get_all_for_map(map_name);

        let mut coordinator_has_more = false;
        let mut local_has_more = false;

        let mut results: Vec<QueryResultEntry> = if self.linear_engine_for_tests {
            // The linear test engine evaluates predicates directly over a flat
            // in-memory snapshot. Only this path needs the materialised entry list;
            // the production DAG and coordinator paths re-scan via the streaming
            // `ScanProcessor`, so collecting `entries` for them would be a wasted
            // O(resident) copy.
            let mut entries: Vec<(String, rmpv::Value)> = Vec::new();
            for store in &stores {
                store.for_each_boxed(
                    &mut |key, record| {
                        if let RecordValue::Lww { ref value, .. } = record.value {
                            entries.push((key.to_string(), value_to_rmpv(value)));
                        }
                    },
                    false,
                );
            }
            // Tests only. The indexes do not answer as the evaluator does: a
            // `like` pattern is looked up as one word, for one. Before a
            // production path uses them, the vectors of TG-PRED-001 have to pass
            // through them.
            let entries = if let (Some(factory), Some(predicate)) = (
                self.index_observer_factory.as_ref(),
                query.predicate.as_ref(),
            ) {
                if let Some(registry) = factory.get_registry(map_name) {
                    let entry_map: std::collections::HashMap<&str, &rmpv::Value> =
                        entries.iter().map(|(k, v)| (k.as_str(), v)).collect();
                    let all_keys: Vec<String> = entries.iter().map(|(k, _)| k.clone()).collect();
                    let matching_keys =
                        index_aware_evaluate(&registry, predicate, &all_keys, |key| {
                            entry_map.get(key).map(|v| (*v).clone())
                        });
                    let matching_set: HashSet<&str> =
                        matching_keys.iter().map(String::as_str).collect();
                    entries
                        .into_iter()
                        .filter(|(k, _)| matching_set.contains(k.as_str()))
                        .collect()
                } else {
                    entries
                }
            } else {
                entries
            };
            predicate_execute_query(entries, query)
        } else if let Some(ref coordinator) = self.coordinator {
            let dist_result = coordinator
                .execute_distributed(query, map_name)
                .await
                .map_err(|e| OperationError::Internal(anyhow::anyhow!("{e}")))?;
            coordinator_has_more = dist_result.has_more;
            map_dag_rows_to_entries(dist_result.rows)
        } else {
            let partition_ids: Vec<u32> = stores.iter().map(|s| s.partition_id()).collect();
            let raw = run_dag_local(
                query,
                map_name,
                partition_ids,
                Arc::clone(&self.record_store_factory),
                &QueryConfig::default(),
            )
            .await
            .map_err(|e| OperationError::Internal(anyhow::anyhow!("{e}")))?;

            let (raw_truncated, more) = if let Some(lim) = query_limit {
                let has_sentinel = raw.len() > lim as usize;
                let mut r = raw;
                r.truncate(lim as usize);
                (r, has_sentinel)
            } else {
                (raw, false)
            };
            local_has_more = more;
            map_dag_rows_to_entries(raw_truncated)
        };

        let page_has_more = coordinator_has_more || local_has_more;

        // Apply max_query_records clamping.
        let total_count = results.len();
        let max = self.max_query_records as usize;
        let has_more = if total_count > max {
            tracing::info!(
                query_id = %query_id,
                total_count = total_count,
                max_query_records = max,
                "Clamping query results to max_query_records limit"
            );
            results.truncate(max);
            Some(true)
        } else if page_has_more {
            Some(true)
        } else {
            None
        };

        #[cfg(test)]
        self.scan_hold.pass(query_id).await;
        #[cfg(feature = "fault-injection")]
        if live {
            fault_query_hold(query_id).await;
        }
        Ok(Scanned { results, has_more })
    }

    /// Handles a `QueryUnsubscribe` operation: removes the calling
    /// connection's subscription of that id. An id the caller does not hold —
    /// another connection's, or none at all — is a no-op with the same answer.
    #[allow(clippy::unnecessary_wraps)]
    fn handle_query_unsubscribe(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: &topgun_core::messages::query::QueryUnsubMessage,
    ) -> Result<OperationResponse, OperationError> {
        if let Some(connection_id) = ctx.connection_id {
            let _ = self
                .query_registry
                .unregister(connection_id, &payload.payload.query_id);
            // Its staged updates go with it (TG-LIVE-004).
            if let Some(handle) = self.connection_registry.get(connection_id) {
                handle.stage.discard(None, &payload.payload.query_id);
            }
        }
        Ok(OperationResponse::Empty)
    }

    /// Handles a `QuerySyncInit` operation.
    ///
    /// The per-query Merkle sync path was retired when QUERY switched to bounded
    /// streaming full-scan (SYNC/QUERY separation). The wire operation is still
    /// dispatched for protocol compatibility; the handler is a no-op stub.
    #[allow(clippy::unused_async)]
    async fn handle_query_sync_init(
        &self,
        _ctx: &crate::service::operation::OperationContext,
        _payload: topgun_core::messages::query::QuerySyncInitMessage,
    ) -> Result<OperationResponse, OperationError> {
        Ok(OperationResponse::Empty)
    }

    /// Handles a `SqlQuery` operation.
    ///
    /// When the `datafusion` feature is enabled and a `SqlQueryBackend` is
    /// configured, executes the SQL string and converts Arrow `RecordBatch`es
    /// to `rmpv::Value` rows for wire transport.
    ///
    /// When SQL is not available — the `datafusion` feature is compiled out, or
    /// it is compiled in but no `SqlQueryBackend` is wired — this returns a
    /// `SqlQueryResp` carrying `code = FEATURE_DISABLED` rather than an
    /// `OperationError`. That distinction matters: a single-message dispatch
    /// error is logged and dropped (the client would hang until its request
    /// timeout, indistinguishable from a network stall), whereas a `SqlQueryResp`
    /// is correlated back to the caller by `query_id` and surfaces immediately as
    /// a machine-distinguishable "feature disabled" signal — not an opaque
    /// "internal error".
    #[cfg(feature = "datafusion")]
    async fn handle_sql_query(
        &self,
        _ctx: &crate::service::operation::OperationContext,
        payload: &topgun_core::messages::query::SqlQueryPayload,
    ) -> Result<OperationResponse, OperationError> {
        let Some(sql_backend) = self.sql_query_backend.as_ref() else {
            return Ok(Self::sql_feature_disabled_resp(
                &payload.query_id,
                "SQL is not available: the DataFusion backend is not configured on this server",
            ));
        };

        match sql_backend.execute_sql(&payload.sql).await {
            Ok(batches) => {
                let (columns, rows) = record_batches_to_rows(&batches);
                let resp_payload = topgun_core::messages::query::SqlQueryRespPayload {
                    query_id: payload.query_id.clone(),
                    columns,
                    rows,
                    error: None,
                    code: None,
                };
                Ok(OperationResponse::Message(Box::new(
                    Message::SqlQueryResp {
                        payload: resp_payload,
                    },
                )))
            }
            Err(e) => {
                let resp_payload = topgun_core::messages::query::SqlQueryRespPayload {
                    query_id: payload.query_id.clone(),
                    columns: vec![],
                    rows: vec![],
                    error: Some(e.to_string()),
                    code: None,
                };
                Ok(OperationResponse::Message(Box::new(
                    Message::SqlQueryResp {
                        payload: resp_payload,
                    },
                )))
            }
        }
    }

    /// Handles a `SqlQuery` operation when the `datafusion` feature is disabled.
    ///
    /// Returns a `SqlQueryResp` with `code = FEATURE_DISABLED` (see the
    /// feature-enabled variant for why this is a response, not an error).
    #[cfg(not(feature = "datafusion"))]
    #[allow(clippy::unused_async)]
    async fn handle_sql_query(
        &self,
        _ctx: &crate::service::operation::OperationContext,
        payload: &topgun_core::messages::query::SqlQueryPayload,
    ) -> Result<OperationResponse, OperationError> {
        Ok(Self::sql_feature_disabled_resp(
            &payload.query_id,
            "SQL is not available: this server was built without the datafusion feature",
        ))
    }

    /// Builds a `SqlQueryResp` signalling that SQL is unavailable, tagged with the
    /// machine-distinguishable `FEATURE_DISABLED` code so the client can tell a
    /// disabled feature apart from a query/execution failure without string
    /// matching the human-readable message.
    fn sql_feature_disabled_resp(query_id: &str, message: &str) -> OperationResponse {
        OperationResponse::Message(Box::new(Message::SqlQueryResp {
            payload: topgun_core::messages::query::SqlQueryRespPayload {
                query_id: query_id.to_string(),
                columns: vec![],
                rows: vec![],
                error: Some(message.to_string()),
                code: Some(SQL_FEATURE_DISABLED_CODE.to_string()),
            },
        }))
    }

    /// Handles a `VectorSearch` operation.
    ///
    /// Resolves the vector index from `IndexObserverFactory`, runs HNSW ANN
    /// search, converts distance → score per metric, applies `min_score`
    /// and optional post-filter, populates `value` per `include_value`, and
    /// returns a `VectorSearchResp` with top-k results sorted descending by score.
    #[allow(clippy::too_many_lines)]
    pub(crate) async fn handle_vector_search(
        &self,
        _ctx: &crate::service::operation::OperationContext,
        payload: &VectorSearchPayload,
    ) -> Result<OperationResponse, OperationError> {
        // Elapsed milliseconds, saturated to u64::MAX (unreachable for any realistic request).
        fn elapsed_ms(start: std::time::Instant) -> u64 {
            u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
        }

        let start = std::time::Instant::now();

        // Helper macro that uses `start` for timing.
        macro_rules! error_resp {
            ($msg:expr) => {{
                return Ok(OperationResponse::Message(Box::new(
                    Message::VectorSearchResp {
                        payload: VectorSearchRespPayload {
                            id: payload.id.clone(),
                            results: vec![],
                            total_candidates: 0,
                            search_time_ms: elapsed_ms(start),
                            error: Some($msg.to_string()),
                        },
                    },
                )));
            }};
        }

        // 1. Require index registry. An error response, not an `Err`: a failed
        // dispatch is dropped and the client would wait for its timeout.
        let Some(factory) = self.index_observer_factory.as_ref() else {
            error_resp!(
                "vector search is not available on this server: no index registry is configured"
            );
        };
        let Some(registry) = factory.get_registry(&payload.map_name) else {
            error_resp!(format!(
                "map not registered for indexing: {}",
                payload.map_name
            ));
        };

        // 2. Resolve vector index attribute.
        let attribute = if let Some(ref attr) = payload.index_name {
            attr.clone()
        } else {
            // Auto-resolve: need exactly one vector index.
            let count = registry.vector_index_count();
            if count == 0 {
                error_resp!(format!("no vector index on map {}", payload.map_name));
            }
            if count > 1 {
                error_resp!(format!(
                    "map {} has multiple vector indexes; specify indexName",
                    payload.map_name
                ));
            }
            match registry.first_vector_index_attribute() {
                Some(a) => a,
                None => error_resp!(format!("no vector index on map {}", payload.map_name)),
            }
        };

        // 3. Fetch vector index handle.
        let Some(vector_index) = registry.get_vector_index(&attribute) else {
            error_resp!(format!("attribute {attribute} is not a vector index"));
        };

        // 4. Decode query vector.
        let dim = vector_index.dimension();
        let query_f32 = match payload.decode_query_vector(Some(dim)) {
            Ok(v) => v,
            Err(e) => error_resp!(e),
        };
        // With such a value every distance is meaningless (TG-SRCH-003).
        if !query_f32.iter().all(|value| value.is_finite()) {
            error_resp!(crate::service::domain::search::HybridSearchError::VectorNotFinite);
        }
        let filter = payload.options.as_ref().and_then(|o| o.filter.as_ref());
        let filter = match filter {
            Some(filter) => match QueryPatterns::compile(filter).await {
                Some(patterns) => Some((filter, patterns)),
                None => error_resp!(crate::service::domain::search::HybridSearchError::Pattern),
            },
            None => None,
        };

        // 5. Run ANN search in spawn_blocking to keep tokio worker responsive.
        let k = payload.k as usize;
        let ef = payload.ef_search.map_or(k * 2, |v| v as usize).max(k);
        let overfetch = (k * 4).max(k);
        let raw: Vec<(String, f64)> = tokio::task::spawn_blocking({
            let vi = Arc::clone(&vector_index);
            let qf = query_f32.clone();
            move || vi.search_nearest(&qf, overfetch, ef)
        })
        .await
        .map_err(|e| OperationError::Internal(anyhow::anyhow!("vector search task join: {e}")))?;
        let total_candidates = u32::try_from(raw.len()).unwrap_or(u32::MAX);

        // 6. Convert distance → score per metric (R3 policy).
        let metric = vector_index.distance_metric();
        let mut scored: Vec<(String, f64)> = raw
            .into_iter()
            .map(|(key, dist)| {
                let score = match metric {
                    DistanceMetric::Cosine => 1.0 - dist,
                    DistanceMetric::Euclidean | DistanceMetric::Manhattan => 1.0 / (1.0 + dist),
                    DistanceMetric::DotProduct => -dist,
                };
                (key, score)
            })
            .collect();

        // 7. Apply min_score filter.
        let min_score = payload.options.as_ref().and_then(|o| o.min_score);
        if let Some(threshold) = min_score {
            scored.retain(|(_, score)| *score >= threshold);
        }

        // 8. Sort by descending score, then point-read the candidates in that
        // order until `k` are visible at `now` and pass the filter
        // (TG-VEC-001, TG-TTL-001). Only candidate keys are read, resident or
        // stored; an absent, deleted, expired or unreadable key is dropped
        // before the cut and never takes a slot.
        let include_value = payload
            .options
            .as_ref()
            .and_then(|o| o.include_value)
            .unwrap_or(true);
        let include_vectors = payload
            .options
            .as_ref()
            .and_then(|o| o.include_vectors)
            .unwrap_or(false);
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));
        let now = self.record_store_factory.now_ms();
        let mut kept: Vec<(String, f64, rmpv::Value)> = Vec::with_capacity(k.min(scored.len()));
        let mut turn = std::time::Instant::now();
        for (key, score) in scored {
            if kept.len() == k {
                break;
            }
            // Else the limit of the operation could not end the walk.
            if turn.elapsed() >= TURN {
                tokio::task::yield_now().await;
                turn = std::time::Instant::now();
            }
            let Some(RecordValue::Lww { value, .. }) =
                crate::service::domain::search::read_visible(
                    &self.record_store_factory,
                    &payload.map_name,
                    &key,
                    now,
                )
                .await
            else {
                continue;
            };
            let value = value_to_rmpv(&value);
            if (filter.as_ref())
                .is_some_and(|(filter, patterns)| !patterns.matches(filter, None, &value))
            {
                continue;
            }
            kept.push((key, score, value));
        }

        // 9. Build result entries.
        let extractor = AttributeExtractor::new(attribute.clone());
        let results: Vec<VectorSearchResult> = kept
            .into_iter()
            .map(|(key, score, value)| {
                let vector = if include_vectors {
                    extract_vector_bytes_le(&value, &extractor)
                } else {
                    None
                };
                let value = include_value.then_some(value);
                VectorSearchResult {
                    key,
                    score,
                    value,
                    vector,
                }
            })
            .collect();

        let resp_payload = VectorSearchRespPayload {
            id: payload.id.clone(),
            results,
            total_candidates,
            search_time_ms: elapsed_ms(start),
            error: None,
        };
        Ok(OperationResponse::Message(Box::new(
            Message::VectorSearchResp {
                payload: resp_payload,
            },
        )))
    }
}

// ---------------------------------------------------------------------------
// Vector extraction helper
// ---------------------------------------------------------------------------

/// Extracts the vector attribute binary from a record and returns its raw
/// little-endian f32 bytes, suitable for `VectorSearchResult.vector`.
///
/// Returns `None` (with a warn log) on any failure: missing attribute,
/// non-Binary field, or `MsgPack` decode error. Non-fatal: callers continue
/// building the response with `vector: None` for that row.
fn extract_vector_bytes_le(
    record: &rmpv::Value,
    extractor: &AttributeExtractor,
) -> Option<Vec<u8>> {
    let field = extractor.extract(record);
    let bytes = if let rmpv::Value::Binary(b) = &field {
        b.as_slice()
    } else {
        tracing::warn!(
            attribute = extractor.attribute_name(),
            "include_vectors: attribute field is not Binary"
        );
        return None;
    };
    match rmp_serde::from_slice::<topgun_core::vector::Vector>(bytes) {
        Ok(v) => Some(v.to_f32_bytes_le()),
        Err(e) => {
            tracing::warn!(
                attribute = extractor.attribute_name(),
                error = %e,
                "include_vectors: failed to decode vector binary"
            );
            None
        }
    }
}

// ---------------------------------------------------------------------------
// RecordBatch to MsgPack row conversion
// ---------------------------------------------------------------------------

/// Converts Arrow `RecordBatch`es to column names and rows of `rmpv::Value`.
///
/// Used to serialize SQL query results for wire transport via `rmpv::Value`
/// rows instead of Arrow IPC, ensuring cross-language client compatibility.
#[cfg(feature = "datafusion")]
fn record_batches_to_rows(
    batches: &[arrow::array::RecordBatch],
) -> (Vec<String>, Vec<Vec<rmpv::Value>>) {
    if batches.is_empty() {
        return (vec![], vec![]);
    }

    let schema = batches[0].schema();
    let columns: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
    let mut rows: Vec<Vec<rmpv::Value>> = Vec::new();

    for batch in batches {
        let num_rows = batch.num_rows();
        for row_idx in 0..num_rows {
            let mut row = Vec::with_capacity(batch.num_columns());
            for col_idx in 0..batch.num_columns() {
                let col = batch.column(col_idx);
                let value = arrow_value_to_rmpv(col.as_ref(), row_idx);
                row.push(value);
            }
            rows.push(row);
        }
    }

    (columns, rows)
}

/// Converts a single Arrow array value at `row_idx` to `rmpv::Value`.
#[cfg(feature = "datafusion")]
fn arrow_value_to_rmpv(array: &dyn arrow::array::Array, row_idx: usize) -> rmpv::Value {
    use arrow::array::{
        BinaryArray, BooleanArray, Float32Array, Float64Array, Int32Array, Int64Array,
        LargeStringArray, StringArray, TimestampMicrosecondArray, UInt32Array, UInt64Array,
    };
    use arrow::datatypes::DataType;

    if array.is_null(row_idx) {
        return rmpv::Value::Nil;
    }

    match array.data_type() {
        DataType::Int32 => {
            let arr = array.as_any().downcast_ref::<Int32Array>().unwrap();
            rmpv::Value::Integer(i64::from(arr.value(row_idx)).into())
        }
        DataType::Int64 => {
            let arr = array.as_any().downcast_ref::<Int64Array>().unwrap();
            rmpv::Value::Integer(arr.value(row_idx).into())
        }
        DataType::UInt32 => {
            let arr = array.as_any().downcast_ref::<UInt32Array>().unwrap();
            rmpv::Value::Integer(u64::from(arr.value(row_idx)).into())
        }
        DataType::UInt64 => {
            let arr = array.as_any().downcast_ref::<UInt64Array>().unwrap();
            rmpv::Value::Integer(arr.value(row_idx).into())
        }
        DataType::Float32 => {
            let arr = array.as_any().downcast_ref::<Float32Array>().unwrap();
            rmpv::Value::F64(f64::from(arr.value(row_idx)))
        }
        DataType::Float64 => {
            let arr = array.as_any().downcast_ref::<Float64Array>().unwrap();
            rmpv::Value::F64(arr.value(row_idx))
        }
        DataType::Boolean => {
            let arr = array.as_any().downcast_ref::<BooleanArray>().unwrap();
            rmpv::Value::Boolean(arr.value(row_idx))
        }
        DataType::Utf8 => {
            let arr = array.as_any().downcast_ref::<StringArray>().unwrap();
            rmpv::Value::String(arr.value(row_idx).into())
        }
        DataType::LargeUtf8 => {
            let arr = array.as_any().downcast_ref::<LargeStringArray>().unwrap();
            rmpv::Value::String(arr.value(row_idx).into())
        }
        DataType::Binary => {
            let arr = array.as_any().downcast_ref::<BinaryArray>().unwrap();
            rmpv::Value::Binary(arr.value(row_idx).to_vec())
        }
        DataType::Timestamp(arrow::datatypes::TimeUnit::Microsecond, _) => {
            let arr = array
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .unwrap();
            rmpv::Value::Integer(arr.value(row_idx).into())
        }
        // Fallback: use debug representation for unsupported types
        _ => {
            let fmt_opts = arrow::util::display::FormatOptions::default();
            match arrow::util::display::ArrayFormatter::try_new(array, &fmt_opts) {
                Ok(fmt) => {
                    let display = fmt.value(row_idx);
                    rmpv::Value::String(display.to_string().into())
                }
                Err(_) => {
                    rmpv::Value::String(format!("<unsupported: {:?}>", array.data_type()).into())
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Field projection helper
// ---------------------------------------------------------------------------

/// Projects a record to include only the specified fields.
///
/// Strips non-projected fields from a Map value, returning the projected subset.
/// If the record is not a Map, returns it unchanged (cloned).
#[must_use]
pub(crate) fn project_fields(fields: &[String], record: &rmpv::Value) -> rmpv::Value {
    let Some(map) = record.as_map() else {
        return record.clone();
    };

    let projected: Vec<(rmpv::Value, rmpv::Value)> = map
        .iter()
        .filter(|(k, _)| {
            k.as_str()
                .is_some_and(|key_str| fields.iter().any(|f| f == key_str))
        })
        .cloned()
        .collect();

    rmpv::Value::Map(projected)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
/// The held subscribe's ends of the two signals of a hold: it sends "reached"
/// and awaits "release".
type DrainHoldGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
/// At most one armed hold, for one `query_id`, at one point of a live
/// subscribe, so a test can write while the snapshot buffer is active,
/// deterministically. It belongs to one service, so tests running side by side
/// in one process cannot consume each other's hold. A held subscribe runs in
/// its own task, so no operation timeout ends the hold; its connection's
/// close does.
#[derive(Default)]
pub(crate) struct DrainHold(std::sync::Mutex<Option<(String, DrainHoldGate)>>);

#[cfg(test)]
impl DrainHold {
    /// Holds the caller iff the hold is armed for this query id: reports
    /// "reached", then waits until the test releases it or drops its end. The
    /// gate is taken out of the slot, which is what makes the hold fire once.
    pub(crate) async fn pass(&self, query_id: &str) {
        let gate = {
            let mut slot = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot.as_ref().is_some_and(|(id, _)| id.as_str() == query_id) {
                slot.take().map(|(_, gate)| gate)
            } else {
                None
            }
        };
        if let Some((reached, release)) = gate {
            let _ = reached.send(());
            let _ = release.await;
        }
    }

    /// Arms the hold for the next caller that passes it with `id`, replacing
    /// any hold armed before.
    pub(crate) fn arm(&self, id: &str) -> DrainHoldHandle {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((id.to_string(), (reached_tx, release_rx)));
        DrainHoldHandle {
            reached: Some(reached_rx),
            release: Some(release_tx),
        }
    }
}

#[cfg(test)]
/// The test's side of a hold. Dropping it releases the held subscribe,
/// so a failing test never leaves a task held.
pub(crate) struct DrainHoldHandle {
    reached: Option<tokio::sync::oneshot::Receiver<()>>,
    release: Option<tokio::sync::oneshot::Sender<()>>,
}

#[cfg(test)]
impl DrainHoldHandle {
    /// Waits until the subscribe is held; panics after two seconds, which means
    /// the setup never reached the hold point.
    pub(crate) async fn wait_reached(&mut self) {
        let reached = self.reached.take().expect("wait_reached called once");
        tokio::time::timeout(std::time::Duration::from_secs(2), reached)
            .await
            .expect("the subscribe never reached the hold")
            .expect("hold dropped before it was reached");
    }

    /// Whether the subscribe has reached the hold, without waiting.
    pub(crate) fn is_reached(&mut self) -> bool {
        self.reached
            .as_mut()
            .is_some_and(|reached| reached.try_recv().is_ok())
    }

    pub(crate) fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

#[cfg(test)]
impl QueryService {
    /// Arms the hold for the next subscribe of `query_id` on this service: it
    /// stops right after its scan (after the `max_query_records` clamp), with the
    /// scan rows fixed, holding its permits; a live one with the buffer active
    /// and the window still empty.
    pub(crate) fn test_hold_after_scan(&self, query_id: &str) -> DrainHoldHandle {
        self.scan_hold.arm(query_id)
    }

    /// Arms the hold for the next subscribe of `query_id` on this service: it
    /// stops after the first regular expression it has compiled.
    pub(crate) fn test_hold_in_pattern_check(&self, query_id: &str) -> DrainHoldHandle {
        self.pattern_hold.arm(query_id)
    }

    /// Arms the hold for the next live subscribe of `query_id` on this service:
    /// it stops right after `register`, before the scan, with the buffer active.
    pub(crate) fn test_hold_after_register(&self, query_id: &str) -> DrainHoldHandle {
        self.register_hold.arm(query_id)
    }

    /// Sets how many subscribe tasks this service admits at once.
    #[must_use]
    pub(crate) fn with_subscribe_tasks_max(mut self, n: usize) -> Self {
        self.subscribe_tasks = Arc::new(Semaphore::new(n));
        self
    }

    /// Sets how many scans this service runs at once.
    #[must_use]
    pub(crate) fn with_scan_permits(mut self, n: usize) -> Self {
        self.scan_permits = Arc::new(Semaphore::new(n));
        self
    }

    /// Makes the next live snapshot of `query_id` fail to encode, once.
    pub(crate) fn fail_snapshot_encode_once(&self, query_id: &str) {
        self.snapshot_encode_fails
            .lock()
            .insert(query_id.to_string());
    }

    /// Makes the next subscribe task of `query_id` panic after its scan, once.
    pub(crate) fn panic_tail_once(&self, query_id: &str) {
        self.tail_panics.lock().insert(query_id.to_string());
    }

    /// Arms the signal of the end of the next subscribe task of
    /// `(connection_id, query_id)`, `None` for a caller without a connection;
    /// arm it before the subscribe is sent. The task sends it as its last action, after every frame it sends. Panics if
    /// one is armed already.
    pub(crate) fn test_tail_end(
        &self,
        connection_id: impl Into<Option<ConnectionId>>,
        query_id: &str,
    ) -> TailEndHandle {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let previous = self
            .tail_ends
            .lock()
            .insert((connection_id.into(), query_id.to_string()), tx);
        assert!(
            previous.is_none(),
            "a tail-end signal is armed already for {query_id}"
        );
        TailEndHandle {
            rx: Some(rx),
            ended: None,
        }
    }

    /// Drops the tail-end signal of a subscribe whose prefix spawned no task,
    /// so a test waiting on it fails at once instead of hanging.
    fn forget_tail_end(&self, connection_id: Option<ConnectionId>, query_id: &str) {
        self.tail_ends
            .lock()
            .remove(&(connection_id, query_id.to_string()));
    }
}

#[cfg(test)]
/// The test's side of a tail-end signal.
pub(crate) struct TailEndHandle {
    rx: Option<tokio::sync::oneshot::Receiver<TailEnd>>,
    ended: Option<TailEnd>,
}

#[cfg(test)]
impl TailEndHandle {
    /// Waits for the subscribe task to end; panics after ten seconds, or at
    /// once when no task was spawned.
    pub(crate) async fn ended(mut self) -> TailEnd {
        if let Some(ended) = self.ended.take() {
            return ended;
        }
        let rx = self.rx.take().expect("not yet received");
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .expect("the subscribe task did not end within 10 s")
            .expect("no subscribe task was spawned")
    }

    /// Whether the subscribe task has ended.
    pub(crate) fn is_ended(&mut self) -> bool {
        if self.ended.is_none() {
            if let Some(rx) = self.rx.as_mut() {
                if let Ok(ended) = rx.try_recv() {
                    self.ended = Some(ended);
                    self.rx = None;
                }
            }
        }
        self.ended.is_some()
    }
}

/// Waits up to 5 s for the first `QUERY_RESP` of `query_id` on `rx`, skipping
/// the frames before it; panics naming the id if none comes or the channel
/// closes.
#[cfg(test)]
pub(crate) async fn recv_query_resp(
    rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>,
    query_id: &str,
) -> QueryRespMessage {
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = rx.recv().await {
            let Some(bytes) = frame.payload() else {
                continue;
            };
            match rmp_serde::from_slice::<Message>(bytes) {
                Ok(Message::QueryResp(resp)) if resp.payload.query_id == query_id => {
                    return Some(resp);
                }
                Ok(Message::QueryUpdate { payload }) if payload.query_id == query_id => {
                    panic!("a QUERY_UPDATE precedes the snapshot: {payload:?}")
                }
                _ => {}
            }
        }
        None
    })
    .await
    .unwrap_or_else(|_| panic!("no QUERY_RESP of {query_id} within 5 s"));
    found.unwrap_or_else(|| panic!("the channel closed before a QUERY_RESP of {query_id}"))
}

#[cfg(test)]
#[allow(
    clippy::doc_markdown,
    clippy::doc_lazy_continuation,
    clippy::uninlined_format_args
)]
mod tests {
    use crate::storage::key_writer::KeyWriteToken;
    use std::collections::BTreeMap;

    use topgun_core::hlc::Timestamp;
    use topgun_core::messages::base::{PredicateNode, PredicateOp, Query};
    use topgun_core::messages::query::{
        QuerySubMessage, QuerySubPayload, QueryUnsubMessage, QueryUnsubPayload,
    };
    use topgun_core::types::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::network::config::ConnectionConfig;
    use crate::network::connection::{
        ConnectionHandle, ConnectionId, ConnectionKind, ConnectionRegistry,
    };
    use crate::service::operation::{service_names, OperationContext};
    use crate::storage::datastores::NullDataStore;
    use crate::storage::impls::StorageConfig;
    use crate::storage::record::RecordValue;
    use crate::storage::RecordStoreFactory;
    use topgun_core::messages::client_events::QueryUpdatePayload;

    fn make_timestamp() -> Timestamp {
        Timestamp {
            millis: 1_700_000_000_000,
            counter: 0,
            node_id: "test-node".to_string(),
        }
    }

    fn make_ctx(conn_id: Option<ConnectionId>) -> OperationContext {
        let mut ctx = OperationContext::new(1, service_names::QUERY, make_timestamp(), 5000);
        ctx.connection_id = conn_id;
        ctx
    }

    fn make_value_map(pairs: Vec<(&str, Value)>) -> Value {
        let mut map = BTreeMap::new();
        for (k, v) in pairs {
            map.insert(k.to_string(), v);
        }
        Value::Map(map)
    }

    fn make_factory() -> Arc<RecordStoreFactory> {
        Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ))
    }

    fn test_config() -> ConnectionConfig {
        ConnectionConfig::default()
    }

    /// Builds a `live_window` for a test subscription whose membership matches the supplied
    /// pre-existing keys, so a test can say "this key was already in the result set": live
    /// delivery derives ENTER/UPDATE/LEAVE from the window, and an empty window would make it
    /// emit ENTER where the test expects UPDATE/LEAVE. Placeholder values are sufficient because
    /// these tests use unbounded (`limit = None`) queries where membership is presence-only.
    fn seeded_window(query: &Query, present_keys: &[&str]) -> Arc<LiveWindow> {
        let window = Arc::new(LiveWindow::new(
            query.sort.clone().unwrap_or_default(),
            query.limit,
        ));
        for key in present_keys {
            let _ = window.apply_mutation(key, Some(&rmpv::Value::Nil), true);
        }
        window
    }

    /// Returns a new inactive `DeltaBuffer` for test subscriptions that do not
    /// exercise the register-first → fence → drain lifecycle. The buffer is
    /// capacity 64 (generous for any in-test write count).
    fn inactive_buffer() -> Arc<DeltaBuffer> {
        Arc::new(DeltaBuffer::new(64))
    }

    /// The snapshot a live subscribe enqueued on its connection. The handler
    /// returns `Empty` (TG-LIVE-001): the `QUERY_RESP` is on the receiver, and
    /// no `QUERY_UPDATE` of the query precedes it.
    fn live_snapshot(
        resp: &OperationResponse,
        rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>,
    ) -> QueryRespMessage {
        assert!(
            matches!(resp, OperationResponse::Empty),
            "a live subscribe enqueues its snapshot itself"
        );
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else { break };
            match rmp_serde::from_slice::<Message>(bytes).expect("decodes") {
                Message::QueryResp(resp) => return resp,
                Message::QueryUpdate { payload } => {
                    panic!("a QUERY_UPDATE precedes the snapshot: {payload:?}")
                }
                _ => {}
            }
        }
        panic!("no QUERY_RESP was enqueued")
    }

    // ---- QueryRegistry tests ----

    #[test]
    fn registry_register_and_count() {
        let registry = QueryRegistry::new();
        assert_eq!(registry.subscription_count(), 0);

        let sub = QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: ConnectionId(1),
            map_name: "users".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query::default(),
            fields: None,
            delta_buffer: inactive_buffer(),
        };
        registry.register(sub);
        assert_eq!(registry.subscription_count(), 1);
    }

    #[test]
    fn registry_unregister_returns_true_when_found() {
        let registry = QueryRegistry::new();
        registry.register(QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: ConnectionId(1),
            map_name: "users".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query::default(),
            fields: None,
            delta_buffer: inactive_buffer(),
        });

        assert!(!registry.unregister(ConnectionId(2), "q-1"));
        assert!(registry.unregister(ConnectionId(1), "q-1"));
        assert_eq!(registry.subscription_count(), 0);
    }

    #[test]
    fn registry_unregister_returns_false_when_not_found() {
        let registry = QueryRegistry::new();
        assert!(!registry.unregister(ConnectionId(1), "nonexistent"));
    }

    #[test]
    fn registry_unregister_by_connection() {
        let registry = QueryRegistry::new();
        registry.register(QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: ConnectionId(1),
            map_name: "users".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query::default(),
            fields: None,
            delta_buffer: inactive_buffer(),
        });
        registry.register(QuerySubscription {
            query_id: "q-2".to_string(),
            connection_id: ConnectionId(2),
            map_name: "users".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query::default(),
            fields: None,
            delta_buffer: inactive_buffer(),
        });
        registry.register(QuerySubscription {
            query_id: "q-3".to_string(),
            connection_id: ConnectionId(1),
            map_name: "orders".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query::default(),
            fields: None,
            delta_buffer: inactive_buffer(),
        });

        registry.unregister_by_connection(ConnectionId(1));
        assert_eq!(registry.subscription_count(), 1);

        let subs = registry.subscribers("users");
        assert_eq!(subs.connection_ids, HashSet::from([ConnectionId(2)]));
        assert!(registry
            .get_subscription("users", ConnectionId(2), "q-2")
            .is_some());
    }

    // ---- QueryService tests ----

    #[tokio::test]
    async fn query_service_managed_service_name() {
        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let svc = QueryService::new(
            registry,
            factory,
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        );
        assert_eq!(svc.name(), "query");
    }

    /// SQL is not wired by default (no `SqlQueryBackend`), and the default build
    /// has the `datafusion` feature compiled out. Either way `handle_sql_query`
    /// must return a `SqlQueryResp` tagged `FEATURE_DISABLED` — correlated by
    /// `query_id` — rather than an `OperationError` that single-message dispatch
    /// would silently drop (leaving the client to hang until its timeout).
    #[tokio::test]
    async fn sql_query_unavailable_returns_feature_disabled_resp() {
        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let svc = QueryService::new(
            registry,
            factory,
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        );

        let ctx = make_ctx(None);
        let payload = topgun_core::messages::query::SqlQueryPayload {
            sql: "SELECT * FROM users".to_string(),
            query_id: "sq-test-1".to_string(),
        };

        let resp = svc
            .handle_sql_query(&ctx, &payload)
            .await
            .expect("unavailable SQL must be a response, not an error");

        match resp {
            OperationResponse::Message(msg) => match *msg {
                Message::SqlQueryResp { payload: p } => {
                    assert_eq!(p.query_id, "sq-test-1");
                    assert!(p.columns.is_empty());
                    assert!(p.rows.is_empty());
                    assert_eq!(p.code.as_deref(), Some(SQL_FEATURE_DISABLED_CODE));
                    assert!(p.error.is_some(), "human-readable message must be set");
                }
                other => panic!("expected SqlQueryResp, got: {other:?}"),
            },
            other => panic!("expected a single Message response, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn query_service_wrong_operation_returns_wrong_service() {
        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(QueryService::new(
            registry,
            factory,
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));

        let ctx = OperationContext::new(1, service_names::QUERY, make_timestamp(), 5000);
        let op = Operation::GarbageCollect { ctx };
        let result = svc.oneshot(op).await;
        assert!(matches!(result, Err(OperationError::WrongService)));
    }

    #[tokio::test]
    async fn query_subscribe_missing_connection_id_returns_error() {
        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(QueryService::new(
            registry,
            factory,
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));

        let ctx = make_ctx(None); // no connection_id
        let payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q-1".to_string(),
                map_name: "users".to_string(),
                query: Query::default(),
                fields: None,
                snapshot_only: false,
            },
        };
        let op = Operation::QuerySubscribe { ctx, payload };
        let result = svc.oneshot(op).await;
        assert!(matches!(result, Err(OperationError::Internal(_))));
    }

    #[tokio::test]
    async fn query_subscribe_empty_store_returns_empty_results() {
        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let config = test_config();
        let (handle, mut rx) = conn_registry.register(ConnectionKind::Client, &config);
        let conn_id = handle.id;

        let svc = Arc::new(QueryService::new(
            registry.clone(),
            factory,
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));

        let ctx = make_ctx(Some(conn_id));
        let payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q-1".to_string(),
                map_name: "users".to_string(),
                query: Query::default(),
                fields: None,
                snapshot_only: false,
            },
        };
        let op = Operation::QuerySubscribe { ctx, payload };
        let resp = live_snapshot(&subscribe(&svc, op).await.unwrap(), &mut rx);
        assert_eq!(resp.payload.query_id, "q-1");
        assert!(resp.payload.results.is_empty());

        // Subscription should be registered
        assert_eq!(registry.subscription_count(), 1);
    }

    /// End-to-end through the handler: a multi-field sort query runs via the local
    /// DAG engine (`run_dag_local`) and returns real record keys, clean values, and
    /// the correct lexicographic multi-field order (group asc, then rank asc).
    ///
    /// This exercises the production path `Operation::QuerySubscribe` →
    /// `subscribe_tail` → `run_dag_local` with NO coordinator (single-node
    /// default) — unlike the sim test, which calls the coordinator directly. It is
    /// the capability Phase 1 adds to the WS single-node path: multi-field sort,
    /// which the linear predicate engine cannot do.
    #[tokio::test]
    async fn query_subscribe_multi_field_sort_via_dag() {
        use crate::storage::record_store::CallerProvenance;
        use topgun_core::messages::base::{SortDirection, SortField};

        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let map_name = "events";

        // Tie in the primary field (group) broken by the secondary (rank).
        // Insertion order is deliberately NOT the sorted order.
        let rows = [
            ("k-a2", "a", 2i64),
            ("k-b1", "b", 1),
            ("k-a1", "a", 1),
            ("k-a3", "a", 3),
            ("k-b0", "b", 0),
        ];
        for (key, group, rank) in rows {
            let partition_id = topgun_core::hash_to_partition(key);
            let value = make_value_map(vec![
                ("group", Value::String(group.to_string())),
                ("rank", Value::Int(rank)),
            ]);
            factory
                .get_or_create(map_name, partition_id)
                .put(
                    &KeyWriteToken::for_test(map_name, key),
                    key,
                    RecordValue::Lww {
                        value,
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    },
                    CallerProvenance::Client,
                )
                .await
                .expect("put should succeed");
        }

        let conn_registry = Arc::new(ConnectionRegistry::new());
        let config = test_config();
        let (handle, mut rx) = conn_registry.register(ConnectionKind::Client, &config);
        let conn_id = handle.id;

        // No coordinator → single-node `run_dag_local` is the engine.
        let svc = Arc::new(QueryService::new(
            registry,
            factory,
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));

        let ctx = make_ctx(Some(conn_id));
        let payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "ms-1".to_string(),
                map_name: map_name.to_string(),
                query: Query {
                    sort: Some(vec![
                        SortField {
                            field: "group".to_string(),
                            direction: SortDirection::Asc,
                        },
                        SortField {
                            field: "rank".to_string(),
                            direction: SortDirection::Asc,
                        },
                    ]),
                    // Bounded top-N: a limit exercises the bounded-heap scan path.
                    limit: Some(100),
                    ..Query::default()
                },
                fields: None,
                snapshot_only: false,
            },
        };
        let op = Operation::QuerySubscribe { ctx, payload };
        let resp = live_snapshot(&subscribe(&svc, op).await.unwrap(), &mut rx);

        let results = resp.payload.results;
        assert_eq!(results.len(), 5);

        // Real record keys recovered from `_key` (not synthetic `row-{i}`),
        // ordered by group asc then rank asc.
        let keys: Vec<&str> = results.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            keys,
            vec!["k-a1", "k-a2", "k-a3", "k-b0", "k-b1"],
            "multi-field sort (group asc, rank asc) with real record keys"
        );

        // Values are clean: the internal `_key` field must be stripped.
        for e in &results {
            match &e.value {
                rmpv::Value::Map(pairs) => assert!(
                    pairs.iter().all(|(k, _)| k.as_str() != Some("_key")),
                    "internal _key must be stripped from the returned value"
                ),
                other => panic!("expected map value, got: {other:?}"),
            }
        }
    }

    /// SPEC-322b F1 reproduce / SPEC-322c acceptance guard.
    ///
    /// A full-scan QUERY over a map whose durable record set exceeds the in-memory
    /// RAM ceiling must surface EVERY durable key (the TODO-530 completeness
    /// invariant) WITHOUT materialising the whole map resident at once (the L2
    /// RAM-ceiling invariant). The executor now uses `scan_via_datastore` to stream
    /// records directly from the durable backend without making them resident first,
    /// so completeness no longer requires full residency. This guard asserts the
    /// streaming end-state (SPEC-322c): all N keys returned AND peak residency
    /// bounded well below N.
    #[tokio::test(flavor = "multi_thread")]
    async fn full_scan_over_oversized_map_streams_within_ceiling() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::map_data_store::MapDataStore;

        const N: usize = 400;
        // "One batch worth" — peak residency must NOT scale with the durable set.
        const RESIDENT_BOUND: usize = N / 4;

        let dir = tempfile::tempdir().expect("tempdir");
        let data_store =
            Arc::new(RedbDataStore::new(dir.path().join("oversized.redb")).expect("redb open"));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            data_store.clone(),
            Vec::new(),
        ));
        let map_name = "oversized";

        // Durable-but-non-resident: written straight to the datastore, not the engine.
        for i in 0..N {
            let value = RecordValue::Lww {
                value: Value::String(format!("v{i:04}")),
                timestamp: make_timestamp(),
                ttl_ms: None,
            };
            data_store
                .add(map_name, &format!("k{i:04}"), &value, 1000)
                .await
                .expect("durable write");
        }

        let conn_registry = Arc::new(ConnectionRegistry::new());
        let config = test_config();
        let (handle, mut rx) = conn_registry.register(ConnectionKind::Client, &config);
        let conn_id = handle.id;

        let svc = Arc::new(QueryService::new(
            Arc::new(QueryRegistry::new()),
            factory.clone(),
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));

        let ctx = make_ctx(Some(conn_id));
        let payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "oversized-1".to_string(),
                map_name: map_name.to_string(),
                query: Query::default(), // full-scan: no predicate, sort, or limit
                fields: None,
                snapshot_only: false,
            },
        };
        let op = Operation::QuerySubscribe { ctx, payload };
        let resp = live_snapshot(&subscribe(&svc, op).await.unwrap(), &mut rx);

        // (1) COMPLETENESS — the TODO-530 invariant (holds for both designs).
        assert_eq!(
            resp.payload.results.len(),
            N,
            "full-scan must surface every durable key"
        );

        // (2) BOUNDEDNESS — the L2 RAM-ceiling invariant. Surfacing all N keys must
        // NOT require holding all N resident. hydrate-then-scan FAILS here
        // (residency == N); a datastore-streaming response (SPEC-322c) keeps peak
        // residency bounded by one batch.
        let resident: usize = factory.all_stores().iter().map(|s| s.size()).sum();
        assert!(
            resident <= RESIDENT_BOUND,
            "F1: full-scan made {resident} of {N} records resident — completeness is \
             coupled to full residency, so the RAM ceiling cannot hold for maps larger \
             than it. SPEC-322c must stream from the datastore (peak residency <= {RESIDENT_BOUND})."
        );
    }

    /// Bounded top-N companion to the AC1 gate: a LIMIT query over a map whose durable
    /// set is far larger than the page returns the correct page (first `LIMIT` keys in
    /// ascending key order) sourced from non-resident records, WITHOUT making the whole
    /// map resident and WITHOUT buffering every non-resident row. The scan feeds the
    /// streamed datastore rows through a capacity-(limit+1) heap, so the page is
    /// produced from O(resident)+O(limit)+one batch — never O(durable map). The
    /// pre-fix behaviour materialised all N rows in the scan buffer to return a 10-row
    /// page; this test pins the bounded end-state (SPEC-322c C1 / Review v3).
    #[tokio::test(flavor = "multi_thread")]
    async fn bounded_full_scan_limit_returns_topn_without_full_residency() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::map_data_store::MapDataStore;

        const N: usize = 400;
        const LIMIT: u32 = 10;
        const RESIDENT_BOUND: usize = N / 4;

        let dir = tempfile::tempdir().expect("tempdir");
        let data_store =
            Arc::new(RedbDataStore::new(dir.path().join("bounded.redb")).expect("redb open"));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            data_store.clone(),
            Vec::new(),
        ));
        let map_name = "bounded";

        // Durable-but-non-resident records, written straight to the datastore.
        for i in 0..N {
            let value = RecordValue::Lww {
                value: Value::String(format!("v{i:04}")),
                timestamp: make_timestamp(),
                ttl_ms: None,
            };
            data_store
                .add(map_name, &format!("k{i:04}"), &value, 1000)
                .await
                .expect("durable write");
        }

        let conn_registry = Arc::new(ConnectionRegistry::new());
        let config = test_config();
        let (handle, mut rx) = conn_registry.register(ConnectionKind::Client, &config);
        let conn_id = handle.id;

        let svc = Arc::new(QueryService::new(
            Arc::new(QueryRegistry::new()),
            factory.clone(),
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));

        // LIMIT without sort/filter/cursor → the planner pushes the limit into the
        // scan (ascending key order).
        let query = Query {
            limit: Some(LIMIT),
            ..Query::default()
        };
        let ctx = make_ctx(Some(conn_id));
        let payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "bounded-1".to_string(),
                map_name: map_name.to_string(),
                query,
                fields: None,
                snapshot_only: false,
            },
        };
        let op = Operation::QuerySubscribe { ctx, payload };
        let resp = live_snapshot(&subscribe(&svc, op).await.unwrap(), &mut rx);

        // (1) PAGE CORRECTNESS — exactly LIMIT rows, the first LIMIT keys ascending.
        let keys: Vec<String> = resp.payload.results.iter().map(|e| e.key.clone()).collect();
        let expected: Vec<String> = (0..LIMIT as usize).map(|i| format!("k{i:04}")).collect();
        assert_eq!(
            keys, expected,
            "bounded page must be the first LIMIT keys ascending"
        );
        assert_eq!(
            resp.payload.has_more,
            Some(true),
            "more pages exist beyond LIMIT"
        );

        // (2) BOUNDEDNESS — returning the page did NOT hydrate the whole map; engine
        // residency stays at one batch, never the full durable set.
        let resident: usize = factory.all_stores().iter().map(|s| s.size()).sum();
        assert!(
            resident <= RESIDENT_BOUND,
            "bounded top-N page made {resident} of {N} records resident — the page must \
             stream from the datastore through the bounded heap (peak residency <= {RESIDENT_BOUND})."
        );
    }

    /// The tests-only linear-engine opt-out (`with_linear_engine_for_tests`) routes
    /// the handler through the predicate engine instead of the DAG, still returning
    /// real keys and clean values for a simple filter query.
    #[tokio::test]
    async fn query_subscribe_linear_engine_opt_out_filters() {
        use crate::storage::record_store::CallerProvenance;

        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let map_name = "people";

        for (key, age) in [("p-young", 15i64), ("p-old", 40)] {
            let partition_id = topgun_core::hash_to_partition(key);
            let value = make_value_map(vec![("age", Value::Int(age))]);
            factory
                .get_or_create(map_name, partition_id)
                .put(
                    &KeyWriteToken::for_test(map_name, key),
                    key,
                    RecordValue::Lww {
                        value,
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    },
                    CallerProvenance::Client,
                )
                .await
                .expect("put should succeed");
        }

        let conn_registry = Arc::new(ConnectionRegistry::new());
        let config = test_config();
        let (handle, mut rx) = conn_registry.register(ConnectionKind::Client, &config);
        let conn_id = handle.id;

        let svc = Arc::new(
            QueryService::new(
                registry,
                factory,
                conn_registry,
                10_000,
                None,
                #[cfg(feature = "datafusion")]
                None,
            )
            .with_linear_engine_for_tests(),
        );

        let ctx = make_ctx(Some(conn_id));
        let payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "lin-1".to_string(),
                map_name: map_name.to_string(),
                query: Query {
                    predicate: Some(PredicateNode {
                        op: PredicateOp::Gte,
                        attribute: Some("age".to_string()),
                        value: Some(rmpv::Value::Integer(18.into())),
                        ..Default::default()
                    }),
                    ..Query::default()
                },
                fields: None,
                snapshot_only: false,
            },
        };
        let resp = live_snapshot(
            &subscribe(&svc, Operation::QuerySubscribe { ctx, payload })
                .await
                .unwrap(),
            &mut rx,
        );

        assert_eq!(resp.payload.results.len(), 1);
        assert_eq!(resp.payload.results[0].key, "p-old");
    }

    /// AC1: `QuerySubscribe` returns `QUERY_RESP` with initial matching results.
    ///
    /// Since `RecordStoreFactory::create()` returns independent stores per call
    /// (each with its own `HashMapStorage`), this test verifies the subscribe
    /// handler by putting data into the factory-created store and then testing
    /// `execute_query` directly. The end-to-end integration with a shared backing
    /// store is tested at a higher integration level.
    #[test]
    fn query_subscribe_execute_query_returns_matching_results() {
        use super::super::predicate::execute_query;

        // Simulate entries as (key, rmpv::Value) that would come from for_each_boxed
        let entries = vec![
            (
                "user-1".to_string(),
                rmpv::Value::Map(vec![
                    (
                        rmpv::Value::String("name".into()),
                        rmpv::Value::String("Alice".into()),
                    ),
                    (
                        rmpv::Value::String("age".into()),
                        rmpv::Value::Integer(30.into()),
                    ),
                ]),
            ),
            (
                "user-2".to_string(),
                rmpv::Value::Map(vec![
                    (
                        rmpv::Value::String("name".into()),
                        rmpv::Value::String("Bob".into()),
                    ),
                    (
                        rmpv::Value::String("age".into()),
                        rmpv::Value::Integer(15.into()),
                    ),
                ]),
            ),
        ];

        let query = Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Gte,
                attribute: Some("age".to_string()),
                value: Some(rmpv::Value::Integer(18.into())),
                ..Default::default()
            }),
            ..Query::default()
        };

        let results = execute_query(entries, &query);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].key, "user-1");
    }

    #[tokio::test]
    async fn query_unsubscribe_removes_subscription() {
        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let config = test_config();
        let (handle, _rx) = conn_registry.register(ConnectionKind::Client, &config);
        let conn_id = handle.id;

        // First subscribe
        let svc = Arc::new(QueryService::new(
            registry.clone(),
            factory,
            conn_registry,
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));

        let ctx = make_ctx(Some(conn_id));
        let sub_payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q-1".to_string(),
                map_name: "users".to_string(),
                query: Query::default(),
                fields: None,
                snapshot_only: false,
            },
        };
        let op = Operation::QuerySubscribe {
            ctx: ctx.clone(),
            payload: sub_payload,
        };
        let _ = subscribe(&svc, op).await.unwrap();
        assert_eq!(registry.subscription_count(), 1);

        // Now unsubscribe
        let unsub_payload = QueryUnsubMessage {
            payload: QueryUnsubPayload {
                query_id: "q-1".to_string(),
            },
        };
        let op = Operation::QueryUnsubscribe {
            ctx,
            payload: unsub_payload,
        };
        let result = svc.oneshot(op).await.unwrap();
        assert!(matches!(result, OperationResponse::Empty));
        assert_eq!(registry.subscription_count(), 0);
    }

    /// Subscribes `connection` to every record of `users` as `query_id`
    /// through the query service.
    async fn subscribe_all_users(
        svc: &Arc<QueryService>,
        connection: ConnectionId,
        query_id: &str,
    ) {
        let op = Operation::QuerySubscribe {
            ctx: make_ctx(Some(connection)),
            payload: QuerySubMessage {
                payload: QuerySubPayload {
                    query_id: query_id.to_string(),
                    map_name: "users".to_string(),
                    query: Query::default(),
                    fields: None,
                    snapshot_only: false,
                },
            },
        };
        subscribe(svc, op).await.unwrap();
    }

    /// The `(query_id, key)` of every `QUERY_UPDATE` waiting on `rx`.
    fn received_updates(
        rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>,
    ) -> Vec<(String, String)> {
        let mut updates = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else { break };
            if let Message::QueryUpdate { payload } = rmp_serde::from_slice(bytes).unwrap() {
                updates.push((payload.query_id, payload.key));
            }
        }
        updates
    }

    type TestConnection = (ConnectionId, tokio::sync::mpsc::Receiver<OutboundMessage>);

    /// Delivers writes of `users` through the production delivery function,
    /// over the registries a test's query service uses.
    struct UsersWriter {
        registry: Arc<QueryRegistry>,
        connections: Arc<ConnectionRegistry>,
    }

    /// A query service over a fresh registry with two client connections, and
    /// a writer of `users` that delivers into that registry.
    fn two_connection_query_service() -> (
        Arc<QueryService>,
        UsersWriter,
        TestConnection,
        TestConnection,
    ) {
        let registry = Arc::new(QueryRegistry::new());
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let (a, rx_a) = conn_registry.register(ConnectionKind::Client, &test_config());
        let (b, rx_b) = conn_registry.register(ConnectionKind::Client, &test_config());
        let svc = Arc::new(QueryService::new(
            registry.clone(),
            make_factory(),
            Arc::clone(&conn_registry),
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));
        let writer = UsersWriter {
            registry,
            connections: conn_registry,
        };
        (svc, writer, (a.id, rx_a), (b.id, rx_b))
    }

    fn query_unsubscribe(connection: ConnectionId, query_id: &str) -> Operation {
        Operation::QueryUnsubscribe {
            ctx: make_ctx(Some(connection)),
            payload: QueryUnsubMessage {
                payload: QueryUnsubPayload {
                    query_id: query_id.to_string(),
                },
            },
        }
    }

    /// An LWW record holding `value`, as a write event carries it.
    fn lww_record(value: rmpv::Value) -> LWWRecord<rmpv::Value> {
        LWWRecord {
            value: Some(value),
            timestamp: make_timestamp(),
            ttl_ms: None,
        }
    }

    fn write_user(writer: &UsersWriter, key: &str) {
        let record = lww_record(rmpv::Value::Map(vec![(
            rmpv::Value::from("n"),
            rmpv::Value::from(1),
        )]));
        writer.registry.deliver_mutation(
            &writer.connections,
            "users",
            key,
            Some(&record),
            None,
            || 0,
        );
    }

    fn update(query_id: &str, key: &str) -> Vec<(String, String)> {
        vec![(query_id.to_string(), key.to_string())]
    }

    /// An unsubscribe of an id the caller does not hold leaves the holder's
    /// subscription delivering.
    #[tokio::test]
    async fn a_connection_cannot_remove_another_connections_query_subscription() {
        let (svc, writer, (a, mut rx_a), (b, mut rx_b)) = two_connection_query_service();
        subscribe_all_users(&svc, a, "q-a").await;

        svc.clone()
            .oneshot(query_unsubscribe(b, "q-a"))
            .await
            .unwrap();
        write_user(&writer, "k1");

        assert_eq!(received_updates(&mut rx_a), update("q-a", "k1"));
        assert!(received_updates(&mut rx_b).is_empty());
    }

    /// Two connections that choose the same query id each keep their own
    /// subscription: both are delivered a matching write, and one's
    /// unsubscribe stops only its own delivery.
    #[tokio::test]
    async fn connections_choosing_the_same_query_id_keep_separate_subscriptions() {
        let (svc, writer, (a, mut rx_a), (b, mut rx_b)) = two_connection_query_service();
        subscribe_all_users(&svc, a, "shared").await;
        subscribe_all_users(&svc, b, "shared").await;

        write_user(&writer, "k1");
        assert_eq!(received_updates(&mut rx_a), update("shared", "k1"));
        assert_eq!(received_updates(&mut rx_b), update("shared", "k1"));

        svc.clone()
            .oneshot(query_unsubscribe(a, "shared"))
            .await
            .unwrap();
        write_user(&writer, "k2");
        assert!(received_updates(&mut rx_a).is_empty());
        assert_eq!(received_updates(&mut rx_b), update("shared", "k2"));
    }

    // ---- Subscribed connection ids ----

    #[test]
    fn subscribed_connection_ids_empty_when_no_subscriptions() {
        let registry = QueryRegistry::new();
        let ids = &registry.subscribers("users").connection_ids;
        assert!(ids.is_empty(), "expected empty set for unsubscribed map");
    }

    #[test]
    fn subscribed_connection_ids_deduplicates_same_connection() {
        let registry = QueryRegistry::new();

        let conn1 = ConnectionId(1);

        // Same connection with two different queries on the same map
        registry.register(QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: conn1,
            map_name: "users".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query {
                predicate: None,
                r#where: None,
                sort: None,
                limit: None,
                cursor: None,
                group_by: None,
                aggregations: None,
            },
            fields: None,
            delta_buffer: inactive_buffer(),
        });
        registry.register(QuerySubscription {
            query_id: "q-2".to_string(),
            connection_id: conn1,
            map_name: "users".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query {
                predicate: None,
                r#where: None,
                sort: None,
                limit: None,
                cursor: None,
                group_by: None,
                aggregations: None,
            },
            fields: None,
            delta_buffer: inactive_buffer(),
        });

        let ids = &registry.subscribers("users").connection_ids;
        assert_eq!(ids.len(), 1, "same connection should appear only once");
        assert!(ids.contains(&conn1));
    }

    // ---- G4: Field projection, clamping, Merkle sync init tests ----

    /// AC1: QUERY_SUB with `fields: ["name"]` returns QUERY_RESP where every
    /// result value has only the `name` field.
    #[test]
    fn field_projection_on_query_resp() {
        // Simulate a record with multiple fields
        let value = rmpv::Value::Map(vec![
            (
                rmpv::Value::String("name".into()),
                rmpv::Value::String("Alice".into()),
            ),
            (
                rmpv::Value::String("age".into()),
                rmpv::Value::Integer(30.into()),
            ),
            (
                rmpv::Value::String("email".into()),
                rmpv::Value::String("alice@test.com".into()),
            ),
        ]);

        let fields = vec!["name".to_string()];
        let projected = project_fields(&fields, &value);

        // Projected value should only contain "name"
        let map = projected.as_map().expect("projected should be a map");
        assert_eq!(map.len(), 1);
        assert_eq!(map[0].0.as_str().unwrap(), "name");
        assert_eq!(map[0].1.as_str().unwrap(), "Alice");
    }

    /// AC7: QUERY_RESP with results exceeding `max_query_records` returns
    /// exactly `max_query_records` entries with `has_more: true`.
    ///
    /// Mirrors the exact clamping-then-projection order in `scan` and `snapshot_page`:
    /// 1. `execute_query` returns all matches
    /// 2. Truncate to `max_query_records` → `has_more: true`
    /// 3. Apply field projection on the clamped set
    /// This ensures a regression in ordering (e.g., projecting before clamping)
    /// would be caught.
    #[test]
    fn max_query_records_clamping() {
        use super::super::predicate::execute_query;
        // Create 15 entries with two fields each
        let entries: Vec<(String, rmpv::Value)> = (0..15)
            .map(|i| {
                (
                    format!("key-{i}"),
                    rmpv::Value::Map(vec![
                        (
                            rmpv::Value::String("id".into()),
                            rmpv::Value::Integer(i.into()),
                        ),
                        (
                            rmpv::Value::String("name".into()),
                            rmpv::Value::String(format!("item-{i}").into()),
                        ),
                    ]),
                )
            })
            .collect();

        let query = Query::default(); // no filter: match all
        let mut results = execute_query(entries, &query);
        assert_eq!(results.len(), 15);

        // Step 1: Clamp (same as scan)
        let max = 10_usize;
        let has_more = if results.len() > max {
            results.truncate(max);
            Some(true)
        } else {
            None
        };

        assert_eq!(results.len(), 10);
        assert_eq!(has_more, Some(true));

        // Step 2: Project fields on the clamped set (same order as service)
        let proj_fields = vec!["name".to_string()];
        for entry in &mut results {
            entry.value = project_fields(&proj_fields, &entry.value);
        }

        // Verify projection applied to clamped results
        assert_eq!(results.len(), 10);
        for entry in &results {
            let map = entry.value.as_map().expect("projected value should be Map");
            assert_eq!(map.len(), 1, "projected entry should have exactly 1 field");
            assert_eq!(map[0].0.as_str().unwrap(), "name");
        }
    }

    /// AC8: `ServerConfig::default().max_query_records` equals `10_000`.
    #[test]
    fn server_config_default_max_query_records() {
        use crate::service::config::ServerConfig;
        let config = ServerConfig::default();
        assert_eq!(config.max_query_records, 10_000);
    }

    /// Verify `QueryRegistry::get_subscription` lookup by map, connection and query_id.
    #[test]
    fn registry_get_subscription_by_query_id() {
        let registry = QueryRegistry::new();
        registry.register(QuerySubscription {
            query_id: "q-lookup".to_string(),
            connection_id: ConnectionId(1),
            map_name: "users".to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query::default(),
            fields: Some(vec!["name".to_string()]),
            delta_buffer: inactive_buffer(),
        });

        let sub = registry.get_subscription("users", ConnectionId(1), "q-lookup");
        assert!(sub.is_some());
        let sub = sub.unwrap();
        assert_eq!(sub.query_id, "q-lookup");
        assert_eq!(sub.map_name, "users");
        assert_eq!(sub.fields, Some(vec!["name".to_string()]));

        // Another connection's id, another map, or an unknown id returns None
        assert!(registry
            .get_subscription("users", ConnectionId(2), "q-lookup")
            .is_none());
        assert!(registry
            .get_subscription("orders", ConnectionId(1), "q-lookup")
            .is_none());
        assert!(registry
            .get_subscription("users", ConnectionId(1), "nonexistent")
            .is_none());
    }

    /// Verifies `map_dag_rows_to_entries`: the entry key prefers the real `_key`
    /// injected by `ScanProcessor`, falls back to the group `__key`, then to a
    /// synthetic `row-{i}`; internal `_key` is stripped from the value, and a
    /// `_value`-wrapped scalar is unwrapped back to its scalar value.
    #[test]
    fn map_dag_rows_to_entries_recovers_keys_and_strips_internal_fields() {
        // 1. Non-group-by Map row with real `_key` → key from `_key`, `_key` stripped.
        let row_with_key = rmpv::Value::Map(vec![
            (
                rmpv::Value::String("name".into()),
                rmpv::Value::String("Alice".into()),
            ),
            (
                rmpv::Value::String("_key".into()),
                rmpv::Value::String("rec-1".into()),
            ),
        ]);
        // 2. Group-by aggregate row with `__key` (no `_key`) → key from `__key`,
        //    `__key` retained in the value.
        let row_group = rmpv::Value::Map(vec![
            (
                rmpv::Value::String("__key".into()),
                rmpv::Value::String("active".into()),
            ),
            (
                rmpv::Value::String("__count".into()),
                rmpv::Value::Integer(42.into()),
            ),
        ]);
        // 3. Scalar record wrapped by ScanProcessor as {_key, _value} → key from
        //    `_key`, value unwrapped to the scalar.
        let row_scalar = rmpv::Value::Map(vec![
            (
                rmpv::Value::String("_key".into()),
                rmpv::Value::String("rec-3".into()),
            ),
            (
                rmpv::Value::String("_value".into()),
                rmpv::Value::Integer(99.into()),
            ),
        ]);
        // 4. Row with neither key → synthetic `row-{i}`.
        let row_no_key = rmpv::Value::Map(vec![(
            rmpv::Value::String("x".into()),
            rmpv::Value::Integer(1.into()),
        )]);

        let entries =
            map_dag_rows_to_entries(vec![row_with_key, row_group, row_scalar, row_no_key]);

        assert_eq!(entries.len(), 4);

        // (1) real key recovered; value has only `name` (no `_key`).
        assert_eq!(entries[0].key, "rec-1");
        assert_eq!(
            entries[0].value,
            rmpv::Value::Map(vec![(
                rmpv::Value::String("name".into()),
                rmpv::Value::String("Alice".into()),
            )])
        );

        // (2) group key recovered; `__key` retained for aggregate rows.
        assert_eq!(entries[1].key, "active");
        assert_eq!(entries[1].value, row_group_expected());

        // (3) scalar unwrapped.
        assert_eq!(entries[2].key, "rec-3");
        assert_eq!(entries[2].value, rmpv::Value::Integer(99.into()));

        // (4) synthetic fallback at index 3.
        assert_eq!(entries[3].key, "row-3");
    }

    fn row_group_expected() -> rmpv::Value {
        rmpv::Value::Map(vec![
            (
                rmpv::Value::String("__key".into()),
                rmpv::Value::String("active".into()),
            ),
            (
                rmpv::Value::String("__count".into()),
                rmpv::Value::Integer(42.into()),
            ),
        ])
    }

    // ---------------------------------------------------------------------------
    // Live aggregate refusal and snapshot-only subscriptions
    // ---------------------------------------------------------------------------

    /// Seeds `orders` with two `a` rows (price 10, 25) and one `b` row (price 50).
    async fn seed_orders(factory: &Arc<RecordStoreFactory>) {
        use crate::storage::record_store::CallerProvenance;
        for (key, category, price) in [("o1", "a", 10i64), ("o2", "a", 25), ("o3", "b", 50)] {
            let value = make_value_map(vec![
                ("category", Value::String(category.to_string())),
                ("price", Value::Int(price)),
            ]);
            factory
                .get_or_create("orders", topgun_core::hash_to_partition(key))
                .put(
                    &KeyWriteToken::for_test("orders", key),
                    key,
                    RecordValue::Lww {
                        value,
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    },
                    CallerProvenance::Client,
                )
                .await
                .expect("put should succeed");
        }
    }

    fn category_is(category: &str) -> Query {
        Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("category".to_string()),
                value: Some(rmpv::Value::String(category.into())),
                ..Default::default()
            }),
            ..Query::default()
        }
    }

    fn group_by_category() -> Query {
        Query {
            group_by: Some(vec!["category".to_string()]),
            ..Query::default()
        }
    }

    struct AggFixture {
        registry: Arc<QueryRegistry>,
        conn_registry: Arc<ConnectionRegistry>,
        svc: Arc<QueryService>,
        conn_id: ConnectionId,
        rx: tokio::sync::mpsc::Receiver<OutboundMessage>,
    }

    async fn agg_fixture() -> AggFixture {
        let registry = Arc::new(QueryRegistry::new());
        let factory = make_factory();
        seed_orders(&factory).await;
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let (handle, rx) = conn_registry.register(ConnectionKind::Client, &test_config());
        let svc = Arc::new(QueryService::new(
            registry.clone(),
            factory,
            conn_registry.clone(),
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));
        AggFixture {
            registry,
            conn_registry,
            svc,
            conn_id: handle.id,
            rx,
        }
    }

    /// Subscribes `fx`'s connection to `orders`. A live subscribe's snapshot is
    /// read from the connection; a one-shot's answer is the one frame its task
    /// sends, and a refused request is answered on the response path and
    /// enqueues no frame.
    async fn subscribe_orders(
        fx: &mut AggFixture,
        query_id: &str,
        query: Query,
        snapshot_only: bool,
    ) -> QueryRespPayload {
        let op = Operation::QuerySubscribe {
            ctx: make_ctx(Some(fx.conn_id)),
            payload: QuerySubMessage {
                payload: QuerySubPayload {
                    query_id: query_id.to_string(),
                    map_name: "orders".to_string(),
                    query,
                    fields: None,
                    snapshot_only,
                },
            },
        };
        match subscribe(&fx.svc, op).await.unwrap() {
            OperationResponse::Message(msg) => {
                let Message::QueryResp(resp) = *msg else {
                    panic!("expected QueryResp, got {msg:?}");
                };
                let refused =
                    resp.payload.code.as_deref() == Some(QUERY_LIVE_AGGREGATE_UNSUPPORTED);
                let mut frames = 0;
                while fx.rx.try_recv().is_ok() {
                    frames += 1;
                }
                assert_eq!(
                    frames,
                    usize::from(!refused),
                    "a one-shot's task sends its answer once; a refused request enqueues no frame"
                );
                resp.payload
            }
            live => live_snapshot(&live, &mut fx.rx).payload,
        }
    }

    fn assert_live_aggregate_refused(resp: &QueryRespPayload) {
        assert!(resp.results.is_empty(), "a refusal carries no rows");
        assert_eq!(resp.code.as_deref(), Some(QUERY_LIVE_AGGREGATE_UNSUPPORTED));
        assert!(resp.error.is_some(), "a refusal names its reason");
    }

    /// Delivers a matching `orders` write through the production delivery
    /// function and asserts that no frame reaches the connection.
    fn assert_write_sends_nothing(fx: &mut AggFixture) {
        let record = lww_record(rmpv::Value::Map(vec![
            (rmpv::Value::from("category"), rmpv::Value::from("a")),
            (rmpv::Value::from("price"), rmpv::Value::from(5)),
        ]));
        fx.registry
            .deliver_mutation(&fx.conn_registry, "orders", "o4", Some(&record), None, || 0);
        assert!(fx.rx.try_recv().is_err(), "no frame for a refused query");
    }

    /// `__count` of the group row whose `category` is `group`.
    fn group_count(resp: &QueryRespPayload, group: &str) -> i64 {
        let field = |pairs: &[(rmpv::Value, rmpv::Value)], name: &str| {
            pairs
                .iter()
                .find(|(k, _)| k.as_str() == Some(name))
                .map(|(_, v)| v.clone())
        };
        resp.results
            .iter()
            .find_map(|e| {
                let rmpv::Value::Map(pairs) = &e.value else {
                    return None;
                };
                (field(pairs, "category")?.as_str() == Some(group))
                    .then(|| field(pairs, "__count")?.as_i64())
                    .flatten()
            })
            .unwrap_or_else(|| panic!("group {group} missing: {:?}", resp.results))
    }

    #[tokio::test]
    async fn live_group_by_subscription_is_refused_and_registers_nothing() {
        let mut fx = agg_fixture().await;
        let resp = subscribe_orders(&mut fx, "g-1", group_by_category(), false).await;
        assert_live_aggregate_refused(&resp);
        assert_eq!(fx.registry.subscription_count(), 0);
        assert_write_sends_nothing(&mut fx);
    }

    #[tokio::test]
    async fn live_aggregations_only_subscription_is_refused() {
        use topgun_core::messages::base::{AggFunc, Aggregation};
        let mut fx = agg_fixture().await;
        let query = Query {
            aggregations: Some(vec![Aggregation {
                func: AggFunc::Sum,
                field: Some("price".to_string()),
            }]),
            ..Query::default()
        };
        let resp = subscribe_orders(&mut fx, "g-2", query, false).await;
        assert_live_aggregate_refused(&resp);
        assert_eq!(fx.registry.subscription_count(), 0);
        assert_write_sends_nothing(&mut fx);
    }

    #[tokio::test]
    async fn empty_group_by_and_aggregations_stay_live() {
        let mut fx = agg_fixture().await;
        let query = Query {
            group_by: Some(vec![]),
            aggregations: Some(vec![]),
            ..Query::default()
        };
        let resp = subscribe_orders(&mut fx, "g-3", query, false).await;
        assert_eq!(resp.code, None);
        assert_eq!(resp.results.len(), 3, "raw records");
        assert_eq!(fx.registry.subscription_count(), 1);
    }

    #[tokio::test]
    async fn snapshot_only_serves_grouped_rows_and_registers_nothing() {
        let mut fx = agg_fixture().await;
        let resp = subscribe_orders(&mut fx, "g-4", group_by_category(), true).await;
        assert_eq!(resp.code, None);
        assert_eq!(resp.results.len(), 2, "two groups: {:?}", resp.results);
        assert_eq!(group_count(&resp, "a"), 2);
        assert_eq!(group_count(&resp, "b"), 1);
        assert_eq!(fx.registry.subscription_count(), 0);

        let resp = subscribe_orders(&mut fx, "g-5", Query::default(), true).await;
        assert_eq!(resp.code, None);
        assert_eq!(resp.results.len(), 3);
        assert_eq!(fx.registry.subscription_count(), 0);
    }

    #[tokio::test]
    async fn refused_live_aggregate_keeps_an_existing_subscription_of_the_same_id() {
        let mut fx = agg_fixture().await;
        let resp = subscribe_orders(&mut fx, "q1", category_is("a"), false).await;
        assert_eq!(resp.code, None);
        assert_eq!(fx.registry.subscription_count(), 1);

        let resp = subscribe_orders(&mut fx, "q1", group_by_category(), false).await;
        assert_live_aggregate_refused(&resp);
        assert_eq!(fx.registry.subscription_count(), 1);
        let sub = fx
            .registry
            .get_subscription("orders", fx.conn_id, "q1")
            .expect("the live subscription stays registered");
        assert_eq!(sub.query, category_is("a"));
    }

    #[tokio::test]
    async fn snapshot_only_leaves_a_live_subscription_of_the_same_id_untouched() {
        let mut fx = agg_fixture().await;
        let live = subscribe_orders(&mut fx, "q1", category_is("a"), false).await;
        let mut live_keys: Vec<&str> = live.results.iter().map(|e| e.key.as_str()).collect();
        live_keys.sort_unstable();
        assert_eq!(live_keys, vec!["o1", "o2"]);
        let before = fx
            .registry
            .get_subscription("orders", fx.conn_id, "q1")
            .expect("registered");

        // Same map, and the snapshot holds `o3`, a key q1 does not hold. The
        // helper asserts that no frame follows the live snapshot for it.
        let resp = subscribe_orders(&mut fx, "q1", category_is("b"), true).await;
        let keys: Vec<&str> = resp.results.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, vec!["o3"], "the snapshot is the new query's");

        assert_eq!(fx.registry.subscription_count(), 1);
        let after = fx
            .registry
            .get_subscription("orders", fx.conn_id, "q1")
            .expect("still registered");
        assert!(Arc::ptr_eq(&before, &after), "the same registration");
        assert_eq!(after.query, category_is("a"));
    }

    // ---------------------------------------------------------------------------
    // handle_vector_search tests
    // ---------------------------------------------------------------------------

    use crate::service::domain::index::{Index, IndexObserverFactory};
    use topgun_core::messages::vector::VectorSearchPayload;
    use topgun_core::vector::{DistanceMetric, Vector};

    /// Builds an rmpv::Value record with the attribute field containing the encoded vector.
    fn make_vector_record(attr: &str, data: &[f32]) -> rmpv::Value {
        let v = Vector::F32(data.to_vec());
        let encoded = rmp_serde::to_vec_named(&v).unwrap();
        rmpv::Value::Map(vec![(
            rmpv::Value::String(rmpv::Utf8String::from(attr)),
            rmpv::Value::Binary(encoded),
        )])
    }

    fn make_query_vec(floats: &[f32]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(floats.len() * 4);
        for &f in floats {
            bytes.extend_from_slice(&f.to_le_bytes());
        }
        bytes
    }

    /// A stored record value: `name` = `key`, and `attr` = the encoded vector.
    fn vector_value(key: &str, attr: &str, data: &[f32]) -> Value {
        make_value_map(vec![
            ("name", Value::String(key.to_string())),
            (
                attr,
                Value::Bytes(rmp_serde::to_vec_named(&Vector::F32(data.to_vec())).unwrap()),
            ),
        ])
    }

    /// Writes `value` under `key` into the store of the key's partition, where
    /// the point read of a vector search looks for it.
    async fn put_lww(
        factory: &RecordStoreFactory,
        map: &str,
        key: &str,
        value: Value,
        timestamp: Timestamp,
        ttl_ms: Option<u64>,
    ) {
        use crate::storage::record_store::CallerProvenance;
        let store = factory.get_or_create(map, topgun_core::hash_to_partition(key));
        store
            .put(
                &KeyWriteToken::for_test(map, key),
                key,
                RecordValue::Lww {
                    value,
                    timestamp,
                    ttl_ms,
                },
                CallerProvenance::Client,
            )
            .await
            .unwrap();
    }

    /// Indexes `key` with `data` and stores its record.
    async fn index_and_store(
        svc: &QueryService,
        vi: &crate::service::domain::index::vector_index::VectorIndex,
        key: &str,
        data: &[f32],
    ) {
        vi.insert(key, &make_vector_record("embedding", data));
        put_lww(
            &svc.record_store_factory,
            "maps",
            key,
            vector_value(key, "embedding", data),
            make_timestamp(),
            None,
        )
        .await;
    }

    fn make_svc_with_vector_index(
        map_name: &str,
        attr: &str,
        dim: u16,
        metric: DistanceMetric,
    ) -> (
        Arc<QueryService>,
        Arc<crate::service::domain::index::registry::IndexRegistry>,
    ) {
        make_svc_with_vector_index_over(make_factory(), map_name, attr, dim, metric)
    }

    fn make_svc_with_vector_index_over(
        factory: Arc<RecordStoreFactory>,
        map_name: &str,
        attr: &str,
        dim: u16,
        metric: DistanceMetric,
    ) -> (
        Arc<QueryService>,
        Arc<crate::service::domain::index::registry::IndexRegistry>,
    ) {
        let registry = Arc::new(QueryRegistry::new());
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let observer_factory = Arc::new(IndexObserverFactory::new());
        let index_registry = observer_factory.register_map(map_name);
        index_registry.add_vector_index(attr, dim, metric);

        let svc = Arc::new(QueryService::new(
            registry,
            factory,
            conn_registry,
            10_000,
            Some(observer_factory),
            #[cfg(feature = "datafusion")]
            None,
        ));
        (svc, index_registry)
    }

    fn extract_vector_resp(
        result: OperationResponse,
    ) -> topgun_core::messages::vector::VectorSearchRespPayload {
        match result {
            OperationResponse::Message(msg) => match *msg {
                Message::VectorSearchResp { payload } => payload,
                other => panic!("expected VectorSearchResp, got {:?}", other),
            },
            other => panic!("expected Message response, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn handle_vector_search_returns_top_k() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();

        // Insert 10 vectors: [0.1*i, 0.2*i] for i in 1..=10
        for i in 1u8..=10 {
            let fi = f32::from(i);
            index_and_store(&svc, &vi, &format!("k{i}"), &[0.1 * fi, 0.2 * fi]).await;
        }
        vi.commit_pending();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-topk".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[0.9f32, 1.8f32]),
            k: 3,
            ef_search: None,
            options: None,
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        assert_eq!(resp.results.len(), 3);
        assert!(resp.error.is_none());
        // Verify monotonic descending order
        for i in 0..resp.results.len() - 1 {
            assert!(
                resp.results[i].score >= resp.results[i + 1].score,
                "results not sorted descending: {:?}",
                resp.results.iter().map(|r| r.score).collect::<Vec<_>>()
            );
        }
    }

    /// TG-SRCH-003 (d): what a vector search allocates follows the candidates it
    /// has, not the `k` it was sent.
    ///
    /// A local allocation proof, not a CI guard: CI never enables `count-alloc`,
    /// and the counters are process-global, so it is meaningful only when run
    /// alone and single-threaded:
    /// `cargo test --release -p topgun-server --lib --features count-alloc -- --ignored --test-threads=1 count_alloc_`
    #[cfg(feature = "count-alloc")]
    #[tokio::test]
    #[ignore = "local allocation proof: run single-threaded under count-alloc"]
    async fn count_alloc_vector_search_reserves_for_its_candidates() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        for i in 1u8..=10 {
            index_and_store(&svc, &vi, &format!("k{i}"), &[f32::from(i), 1.0]).await;
        }
        vi.commit_pending();
        let mut bytes = Vec::new();
        for k in [10, 10, u32::MAX] {
            let op = Operation::VectorSearch {
                ctx: make_ctx(None),
                payload: VectorSearchPayload {
                    id: "vs-alloc".to_string(),
                    map_name: "maps".to_string(),
                    index_name: Some("embedding".to_string()),
                    query_vector: make_query_vec(&[0.9f32, 1.8f32]),
                    k,
                    ef_search: None,
                    options: None,
                },
            };
            let before = stats_alloc::INSTRUMENTED_SYSTEM.stats().bytes_allocated;
            let resp = extract_vector_resp(Arc::clone(&svc).oneshot(op).await.unwrap());
            bytes.push(stats_alloc::INSTRUMENTED_SYSTEM.stats().bytes_allocated - before);
            assert_eq!((resp.error, resp.results.len()), (None, 10));
        }
        println!("count_alloc_vector_search k=10 and k=u32::MAX: {bytes:?} bytes");
        assert!(
            bytes[2] <= 2 * bytes[1],
            "k sizes an allocation: {bytes:?} bytes"
        );
    }

    #[tokio::test]
    async fn handle_vector_search_unknown_map_returns_error_resp() {
        let (svc, _) = make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-unknown".to_string(),
            map_name: "nonexistent_map".to_string(),
            index_name: None,
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 3,
            ef_search: None,
            options: None,
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        assert!(resp.error.is_some(), "expected error for unknown map");
        assert!(resp.results.is_empty());
    }

    #[tokio::test]
    async fn handle_vector_search_missing_index_returns_error_resp() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        // Remove the vector index so the map has none
        let _ = index_registry.remove_index("embedding");

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-no-idx".to_string(),
            map_name: "maps".to_string(),
            index_name: None,
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 3,
            ef_search: None,
            options: None,
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        assert!(resp.error.is_some(), "expected error for missing index");
        assert!(resp.results.is_empty());
    }

    #[tokio::test]
    async fn handle_vector_search_dimension_mismatch_returns_error_resp() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 4, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        let rec = make_vector_record("embedding", &[0.1, 0.2, 0.3, 0.4]);
        vi.insert("k1", &rec);
        vi.commit_pending();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-dim-mismatch".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            // 2 floats instead of 4 (dimension = 4)
            query_vector: make_query_vec(&[0.1f32, 0.2f32]),
            k: 1,
            ef_search: None,
            options: None,
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        assert!(
            resp.error.is_some(),
            "expected error for dimension mismatch"
        );
        assert!(resp.results.is_empty());
    }

    /// TG-SRCH-003 (b): with such a value every distance is meaningless.
    #[tokio::test]
    async fn a_vector_search_with_a_value_that_is_not_finite_is_an_error() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        vi.insert("k1", &make_vector_record("embedding", &[0.1, 0.2]));
        vi.commit_pending();
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let payload = VectorSearchPayload {
                id: "vs-not-finite".to_string(),
                map_name: "maps".to_string(),
                index_name: None,
                query_vector: make_query_vec(&[0.1, value]),
                k: 1,
                ef_search: None,
                options: None,
            };
            let ctx = make_ctx(None);
            let op = Operation::VectorSearch { ctx, payload };
            let resp = extract_vector_resp(Arc::clone(&svc).oneshot(op).await.unwrap());
            assert_eq!(
                resp.error.as_deref(),
                Some("the query vector holds a value that is not a finite number")
            );
            assert!(resp.results.is_empty());
        }
    }

    #[tokio::test]
    async fn handle_vector_search_honors_min_score() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Euclidean);
        let vi = index_registry.get_vector_index("embedding").unwrap();

        // Insert vectors at varying distances from query [1.0, 0.0]
        for i in 1u8..=5 {
            let x = f32::from(i);
            index_and_store(&svc, &vi, &format!("k{i}"), &[x, 0.0]).await;
        }
        vi.commit_pending();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-minscore".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 10,
            ef_search: None,
            options: Some(topgun_core::messages::vector::VectorSearchOptions {
                min_score: Some(0.5),
                ..Default::default()
            }),
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        // All returned results must have score >= 0.5
        for r in &resp.results {
            assert!(
                r.score >= 0.5,
                "result score {} below threshold 0.5",
                r.score
            );
        }
    }

    #[tokio::test]
    async fn handle_vector_search_include_value_default_true() {
        use crate::storage::record_store::CallerProvenance;

        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        let rec = make_vector_record("embedding", &[1.0, 0.0]);
        vi.insert("k1", &rec);
        vi.commit_pending();

        // Populate RecordStore so include_value (default true) can return a value.
        let store = svc
            .record_store_factory
            .get_or_create("maps", topgun_core::hash_to_partition("k1"));
        store
            .put(
                &KeyWriteToken::for_test(store.name(), "k1"),
                "k1",
                RecordValue::Lww {
                    value: make_value_map(vec![("name", Value::String("Alice".to_string()))]),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                },
                CallerProvenance::Client,
            )
            .await
            .unwrap();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-iv-default".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 1,
            ef_search: None,
            options: None, // defaults: include_value = true
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        assert_eq!(resp.results.len(), 1);
        assert!(resp.error.is_none());
        assert!(
            resp.results[0].value.is_some(),
            "expected value to be populated when include_value defaults to true"
        );
    }

    #[tokio::test]
    async fn handle_vector_search_include_value_false() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        index_and_store(&svc, &vi, "k1", &[1.0, 0.0]).await;
        vi.commit_pending();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-iv-false".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 1,
            ef_search: None,
            options: Some(topgun_core::messages::vector::VectorSearchOptions {
                include_value: Some(false),
                ..Default::default()
            }),
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        assert_eq!(resp.results.len(), 1);
        assert!(
            resp.results[0].value.is_none(),
            "value should be None when include_value = false"
        );
    }

    #[tokio::test]
    async fn handle_vector_search_ef_search_default() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        for i in 1u8..=5 {
            index_and_store(&svc, &vi, &format!("k{i}"), &[f32::from(i), 0.0]).await;
        }
        vi.commit_pending();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-ef-default".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 3,
            ef_search: None, // server uses k * 2 = 6
            options: None,
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        // Should return top 3 results without error (behavioural check)
        assert_eq!(resp.results.len(), 3, "expected 3 results");
        assert!(resp.error.is_none());
    }

    #[tokio::test]
    async fn handle_vector_search_dot_product_score_convention() {
        // DotProductDistance::compute returns -dot(a, b), so score = -distance = dot(a, b).
        // Insert [1.0, 0.0] with attribute "embedding" into a DotProduct index.
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::DotProduct);
        let vi = index_registry.get_vector_index("embedding").unwrap();

        let a = [1.0f32, 0.0f32];
        index_and_store(&svc, &vi, "k1", &a).await;
        vi.commit_pending();

        // Query with q = [1.0, 0.0]; expected dot = 1.0*1.0 + 0.0*0.0 = 1.0
        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-dot".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 1,
            ef_search: Some(2),
            options: None,
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
        assert_eq!(resp.results.len(), 1);
        // score = -distance = -(-dot) = dot = 1.0
        let score = resp.results[0].score;
        assert!(
            (score - 1.0).abs() < 1e-5,
            "expected dot product score ~1.0, got {score}"
        );
    }

    #[tokio::test]
    async fn handle_vector_search_include_vectors_populated() {
        use crate::storage::record_store::CallerProvenance;
        use std::collections::BTreeMap;
        use topgun_core::{vector::Vector, Value};

        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        // make_vector_record returns rmpv::Value for HNSW insertion
        let rec_rmpv = make_vector_record("embedding", &[1.0, 0.0]);
        vi.insert("k1", &rec_rmpv);
        vi.commit_pending();

        // RecordValue::Lww requires topgun_core::Value, not rmpv::Value.
        // Build a Value::Map containing the embedding as a MsgPack-encoded binary blob,
        // matching the wire contract.
        let embedding_bytes = rmp_serde::to_vec_named(&Vector::F32(vec![1.0, 0.0])).unwrap();
        let stored_value = Value::Map(BTreeMap::from([(
            "embedding".to_string(),
            Value::Bytes(embedding_bytes),
        )]));

        // Populate the record store so the handler can reach the attribute binary
        // for include_vectors via the value_map pass.
        let store = svc
            .record_store_factory
            .get_or_create("maps", topgun_core::hash_to_partition("k1"));
        store
            .put(
                &KeyWriteToken::for_test(store.name(), "k1"),
                "k1",
                RecordValue::Lww {
                    value: stored_value,
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                },
                CallerProvenance::Client,
            )
            .await
            .unwrap();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-incvec".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 1,
            ef_search: None,
            options: Some(topgun_core::messages::vector::VectorSearchOptions {
                include_vectors: Some(true),
                ..Default::default()
            }),
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());

        assert_eq!(resp.results.len(), 1);
        assert!(resp.error.is_none());
        assert!(
            resp.results[0].vector.is_some(),
            "expected vector to be populated when include_vectors = true"
        );
        let bytes = resp.results[0].vector.as_ref().unwrap();
        assert_eq!(bytes.len(), 2 * 4, "expected dimension * 4 bytes");
        // Round-trip check: bytes decode back to [1.0, 0.0] f32
        let mut floats = Vec::with_capacity(2);
        for chunk in bytes.chunks_exact(4) {
            floats.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        assert_eq!(floats, vec![1.0f32, 0.0f32]);
    }

    #[tokio::test]
    async fn handle_vector_search_include_vectors_default_none() {
        let (svc, index_registry) =
            make_svc_with_vector_index("maps", "embedding", 2, DistanceMetric::Cosine);
        let vi = index_registry.get_vector_index("embedding").unwrap();
        index_and_store(&svc, &vi, "k1", &[1.0, 0.0]).await;
        vi.commit_pending();

        let ctx = make_ctx(None);
        let payload = VectorSearchPayload {
            id: "vs-defnone".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(&[1.0f32, 0.0f32]),
            k: 1,
            ef_search: None,
            options: None,
        };
        let op = Operation::VectorSearch { ctx, payload };
        let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());

        assert_eq!(resp.results.len(), 1);
        assert!(
            resp.results[0].vector.is_none(),
            "expected vector to be None when options is None"
        );
    }

    /// TG-TTL-001: a resident key that has expired is dropped before the top-k
    /// cut, whether or not values are wanted, so the nearest key, expired,
    /// never takes a slot; with the clock before expiry it is served.
    #[tokio::test]
    async fn vector_search_hides_expired_resident() {
        use crate::storage::expiry::ManualClock;
        use crate::storage::factory::ttl_fixture::{
            expired_now, live_now, live_stamp, ts, wall_stamp, TTL_MS,
        };
        use crate::storage::record_store::CallerProvenance;

        async fn search(stamp: u64, now: u64, include_value: Option<bool>) -> Vec<(String, bool)> {
            let factory = Arc::new(
                RecordStoreFactory::new(
                    StorageConfig::default(),
                    Arc::new(NullDataStore),
                    Vec::new(),
                )
                .with_clock(Arc::new(ManualClock::new(now))),
            );
            let (svc, index_registry) = make_svc_with_vector_index_over(
                Arc::clone(&factory),
                "maps",
                "embedding",
                2,
                DistanceMetric::Cosine,
            );
            let vi = index_registry.get_vector_index("embedding").unwrap();
            for (key, vector, ttl_ms) in [
                ("k1", [1.0f32, 0.0], Some(TTL_MS)),
                ("k2", [0.9, 0.1], None),
                ("k3", [0.5, 0.5], None),
            ] {
                let rec = make_vector_record("embedding", &vector);
                vi.insert(key, &rec);
                let store = factory.get_or_create("maps", topgun_core::hash_to_partition(key));
                store
                    .put(
                        &KeyWriteToken::for_test("maps", key),
                        key,
                        RecordValue::Lww {
                            value: make_value_map(vec![("name", Value::String(key.to_string()))]),
                            timestamp: ts(stamp),
                            ttl_ms,
                        },
                        CallerProvenance::Client,
                    )
                    .await
                    .unwrap();
            }
            vi.commit_pending();
            let payload = VectorSearchPayload {
                id: "vs-ttl".to_string(),
                map_name: "maps".to_string(),
                index_name: Some("embedding".to_string()),
                query_vector: make_query_vec(&[1.0f32, 0.0f32]),
                k: 2,
                ef_search: None,
                options: Some(topgun_core::messages::vector::VectorSearchOptions {
                    include_value,
                    ..Default::default()
                }),
            };
            let op = Operation::VectorSearch {
                ctx: make_ctx(None),
                payload,
            };
            let resp = extract_vector_resp(svc.oneshot(op).await.unwrap());
            assert!(resp.error.is_none());
            resp.results
                .into_iter()
                .map(|r| (r.key, r.value.is_some()))
                .collect()
        }

        let w = wall_stamp();
        for include_value in [Some(false), Some(true)] {
            let wanted = include_value == Some(true);
            assert_eq!(
                search(w, expired_now(), include_value).await,
                vec![("k2".to_string(), wanted), ("k3".to_string(), wanted)],
                "expired, include_value {include_value:?}"
            );
            let stamp = live_stamp();
            assert_eq!(
                search(stamp, live_now(stamp), include_value).await,
                vec![("k1".to_string(), wanted), ("k2".to_string(), wanted)],
                "live, include_value {include_value:?}"
            );
        }
    }

    /// A query service over `store` (a `TestStore`) with an `embedding` index
    /// of dimension 2 on `maps`, and `clock_ms` as the factory clock.
    fn svc_over_test_store(
        store: Arc<crate::storage::factory::test_store::TestStore>,
        clock_ms: Option<u64>,
    ) -> (
        Arc<QueryService>,
        Arc<crate::service::domain::index::vector_index::VectorIndex>,
    ) {
        let mut factory = RecordStoreFactory::new(StorageConfig::default(), store, Vec::new());
        if let Some(now) = clock_ms {
            factory = factory.with_clock(Arc::new(crate::storage::expiry::ManualClock::new(now)));
        }
        let (svc, index_registry) = make_svc_with_vector_index_over(
            Arc::new(factory),
            "maps",
            "embedding",
            2,
            DistanceMetric::Cosine,
        );
        let vi = index_registry.get_vector_index("embedding").unwrap();
        (svc, vi)
    }

    fn stored_row(
        key: &str,
        data: &[f32],
        extra: Vec<(&str, Value)>,
        millis: u64,
        ttl_ms: Option<u64>,
    ) -> RecordValue {
        let Value::Map(mut map) = vector_value(key, "embedding", data) else {
            unreachable!()
        };
        for (k, v) in extra {
            map.insert(k.to_string(), v);
        }
        RecordValue::Lww {
            value: Value::Map(map),
            timestamp: crate::storage::factory::ttl_fixture::ts(millis),
            ttl_ms,
        }
    }

    async fn vector_search(
        svc: &Arc<QueryService>,
        query: &[f32],
        k: u32,
        options: Option<topgun_core::messages::vector::VectorSearchOptions>,
    ) -> topgun_core::messages::vector::VectorSearchRespPayload {
        let payload = VectorSearchPayload {
            id: "vs".to_string(),
            map_name: "maps".to_string(),
            index_name: Some("embedding".to_string()),
            query_vector: make_query_vec(query),
            k,
            ef_search: None,
            options,
        };
        let op = Operation::VectorSearch {
            ctx: make_ctx(None),
            payload,
        };
        extract_vector_resp(Arc::clone(svc).oneshot(op).await.unwrap())
    }

    fn result_keys(resp: &topgun_core::messages::vector::VectorSearchRespPayload) -> Vec<String> {
        resp.results.iter().map(|r| r.key.clone()).collect()
    }

    /// A candidate that is only in the data store is read and returned with
    /// its value; nothing was resident before the search.
    #[tokio::test]
    async fn vector_search_returns_a_non_resident_candidate_with_its_value() {
        use crate::storage::factory::test_store::TestStore;
        let store = Arc::new(TestStore::new(100));
        store.put_row(
            "maps",
            "k1",
            stored_row("k1", &[1.0, 0.0], vec![], 1_000, None),
        );
        let (svc, vi) = svc_over_test_store(Arc::clone(&store), None);
        vi.insert("k1", &make_vector_record("embedding", &[1.0, 0.0]));

        let resp = vector_search(&svc, &[1.0, 0.0], 1, None).await;
        assert!(resp.error.is_none());
        assert_eq!(result_keys(&resp), vec!["k1"]);
        let value = resp.results[0]
            .value
            .as_ref()
            .expect("value of a stored record");
        let name = value
            .as_map()
            .and_then(|m| m.iter().find(|(k, _)| k.as_str() == Some("name")))
            .map(|(_, v)| v.clone());
        assert_eq!(name, Some(rmpv::Value::from("k1")));
    }

    /// TG-TTL-001: a stored, non-resident candidate whose TTL has passed is not
    /// returned and takes no slot.
    #[tokio::test]
    async fn vector_search_hides_expired_non_resident() {
        use crate::storage::factory::test_store::TestStore;
        use crate::storage::factory::ttl_fixture::{expired_now, wall_stamp, TTL_MS};
        let store = Arc::new(TestStore::new(100));
        let stamp = wall_stamp();
        store.put_row(
            "maps",
            "k1",
            stored_row("k1", &[1.0, 0.0], vec![], stamp, Some(TTL_MS)),
        );
        store.put_row(
            "maps",
            "k2",
            stored_row("k2", &[0.9, 0.1], vec![], stamp, None),
        );
        let (svc, vi) = svc_over_test_store(Arc::clone(&store), Some(expired_now()));
        vi.insert("k1", &make_vector_record("embedding", &[1.0, 0.0]));
        vi.insert("k2", &make_vector_record("embedding", &[0.9, 0.1]));

        let resp = vector_search(&svc, &[1.0, 0.0], 1, None).await;
        assert!(resp.error.is_none());
        assert_eq!(result_keys(&resp), vec!["k2"]);
    }

    /// TG-PRED-001: the patterns of a filter are compiled once for all candidates; one
    /// that is refused is an error before anything is read.
    #[tokio::test]
    async fn a_vector_search_compiles_the_patterns_of_its_filter_once() {
        use crate::storage::factory::test_store::TestStore;
        let store = Arc::new(TestStore::new(100));
        let (svc, vi) = svc_over_test_store(Arc::clone(&store), None);
        for n in 0..50_u8 {
            let (key, data) = (format!("k{n}"), [1.0, f32::from(n) / 100.0]);
            store.put_row("maps", &key, stored_row(&key, &data, vec![], 1_000, None));
            vi.insert(&key, &make_vector_record("embedding", &data));
        }
        let by_name = |op, value: &str| PredicateNode {
            op,
            attribute: Some("name".to_string()),
            value: Some(value.into()),
            ..PredicateNode::default()
        };
        let search = async |filter: PredicateNode| {
            let options = topgun_core::messages::vector::VectorSearchOptions {
                filter: Some(filter),
                ..Default::default()
            };
            vector_search(&svc, &[1.0, 0.0], 50, Some(options)).await
        };
        for (op, pattern) in [
            (PredicateOp::Regex, "^k(filter|1)$"),
            (PredicateOp::Like, "K_(filter)?"),
        ] {
            let resp = search(by_name(op.clone(), pattern)).await;
            assert_eq!(resp.error, None);
            assert_eq!(compilations(pattern), 1);
            if op == PredicateOp::Regex {
                assert_eq!(result_keys(&resp), ["k1"]);
            }
        }

        let reads = store.calls();
        let referring = |op| PredicateNode {
            value_ref: Some("data.name".to_string()),
            ..by_name(op, "k")
        };
        for refused in [
            by_name(PredicateOp::Regex, "("),
            by_name(PredicateOp::Regex, r"\w{400}"),
            by_name(PredicateOp::Like, &"_".repeat(4_000)),
            referring(PredicateOp::Regex),
            referring(PredicateOp::Like),
        ] {
            let not = PredicateNode {
                op: PredicateOp::Not,
                children: Some(vec![refused.clone()]),
                ..PredicateNode::default()
            };
            for filter in [refused, not] {
                let resp = search(filter).await;
                assert_eq!(
                    resp.error.as_deref(),
                    Some("a regular expression of the predicate is invalid, or its patterns are too many or too large")
                );
                assert!(resp.results.is_empty());
            }
        }
        assert_eq!(store.calls(), reads, "nothing was read");
        assert_eq!(search(referring(PredicateOp::Eq)).await.results.len(), 50);
    }

    /// TG-SRCH-003: the walk over the candidates of a vector search ends its turn after
    /// a costly one, so the time limit of the operation can end it.
    #[tokio::test]
    async fn a_costly_filter_of_a_vector_search_gives_way() {
        use crate::storage::factory::test_store::TestStore;
        let (filter, text) = crate::service::domain::predicate::costly_match();
        let store = Arc::new(TestStore::new(100));
        let (svc, vi) = svc_over_test_store(Arc::clone(&store), None);
        for n in 0..40 {
            let key = format!("k{n}");
            let extra = vec![("t", Value::String(text.clone()))];
            let row = stored_row(&key, &[1.0, 0.0], extra, 1_000, None);
            store.put_row("maps", &key, row);
            vi.insert(&key, &make_vector_record("embedding", &[1.0, 0.0]));
        }
        let search = async |filter, limit| {
            let options = topgun_core::messages::vector::VectorSearchOptions {
                filter,
                ..Default::default()
            };
            let search = vector_search(&svc, &[1.0, 0.0], 40, Some(options));
            tokio::time::timeout(limit, search).await
        };
        let all = search(None, Duration::from_secs(20)).await;
        assert_eq!(all.expect("it is quick").results.len(), 40);
        // The 40 candidates take at least 0.4 s.
        let cut = search(Some(filter), Duration::from_millis(200)).await;
        assert!(cut.is_err(), "the limit did not end the walk");
    }

    /// The `filter` is evaluated on the value read for a non-resident
    /// candidate, not dropped for lack of a resident copy.
    #[tokio::test]
    async fn vector_search_filter_applies_to_non_resident_candidates() {
        use crate::storage::factory::test_store::TestStore;
        let store = Arc::new(TestStore::new(100));
        for (key, data, status) in [
            ("k1", [1.0f32, 0.0], "inactive"),
            ("k2", [0.9, 0.1], "active"),
            ("k3", [0.5, 0.5], "active"),
        ] {
            store.put_row(
                "maps",
                key,
                stored_row(
                    key,
                    &data,
                    vec![("status", Value::String(status.to_string()))],
                    1_000,
                    None,
                ),
            );
        }
        let (svc, vi) = svc_over_test_store(Arc::clone(&store), None);
        for (key, data) in [
            ("k1", [1.0f32, 0.0]),
            ("k2", [0.9, 0.1]),
            ("k3", [0.5, 0.5]),
        ] {
            vi.insert(key, &make_vector_record("embedding", &data));
        }
        let filter = PredicateNode {
            op: PredicateOp::Eq,
            attribute: Some("status".to_string()),
            value: Some(rmpv::Value::from("active")),
            ..PredicateNode::default()
        };
        let resp = vector_search(
            &svc,
            &[1.0, 0.0],
            2,
            Some(topgun_core::messages::vector::VectorSearchOptions {
                filter: Some(filter),
                ..Default::default()
            }),
        )
        .await;
        assert!(resp.error.is_none());
        assert_eq!(result_keys(&resp), vec!["k2", "k3"]);
    }

    /// Only candidate keys are read: no scan of the map, and at most `4k`
    /// point loads.
    #[tokio::test]
    async fn vector_search_reads_only_candidate_keys() {
        use crate::storage::factory::test_store::TestStore;
        let store = Arc::new(TestStore::new(100));
        let (svc, vi) = svc_over_test_store(Arc::clone(&store), None);
        for i in 0u8..50 {
            let key = format!("k{i}");
            let data = [1.0, f32::from(i) / 50.0];
            store.put_row("maps", &key, stored_row(&key, &data, vec![], 1_000, None));
            vi.insert(&key, &make_vector_record("embedding", &data));
        }
        let calls_before = store.calls();

        let resp = vector_search(&svc, &[1.0, 0.0], 2, None).await;
        assert!(resp.error.is_none());
        assert_eq!(resp.results.len(), 2);
        assert_eq!(store.scans("maps"), 0, "the map must not be scanned");
        let loads = store.calls() - calls_before;
        assert!(loads <= 8, "at most 4k point loads, got {loads}");
    }

    /// The top-scored candidate has expired: it is skipped before the cut, so
    /// `k` visible results are still returned.
    #[tokio::test]
    async fn vector_search_skips_invisible_candidates_before_the_k_cut() {
        use crate::storage::expiry::ManualClock;
        use crate::storage::factory::ttl_fixture::{expired_now, ts, wall_stamp, TTL_MS};
        let factory = Arc::new(
            RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            )
            .with_clock(Arc::new(ManualClock::new(expired_now()))),
        );
        let (svc, index_registry) = make_svc_with_vector_index_over(
            Arc::clone(&factory),
            "maps",
            "embedding",
            2,
            DistanceMetric::Cosine,
        );
        let vi = index_registry.get_vector_index("embedding").unwrap();
        let stamp = wall_stamp();
        for (key, data, ttl_ms) in [
            ("k1", [1.0f32, 0.0], Some(TTL_MS)),
            ("k2", [0.9, 0.1], None),
            ("k3", [0.5, 0.5], None),
            ("k4", [0.0, 1.0], None),
        ] {
            vi.insert(key, &make_vector_record("embedding", &data));
            put_lww(
                &factory,
                "maps",
                key,
                vector_value(key, "embedding", &data),
                ts(stamp),
                ttl_ms,
            )
            .await;
        }

        let resp = vector_search(&svc, &[1.0, 0.0], 2, None).await;
        assert!(resp.error.is_none());
        assert_eq!(result_keys(&resp), vec!["k2", "k3"]);
    }

    /// Without an index registry the search is answered with an error, not
    /// dropped as a failed dispatch that leaves the client to time out.
    #[tokio::test]
    async fn vector_search_without_factory_answers_with_an_error() {
        let svc = Arc::new(QueryService::new(
            Arc::new(QueryRegistry::new()),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));
        let resp = vector_search(&svc, &[1.0, 0.0], 1, None).await;
        assert_eq!(
            resp.error.as_deref(),
            Some("vector search is not available on this server: no index registry is configured")
        );
        assert!(resp.results.is_empty());
    }

    /// Sort by `age` desc, then `status` asc.
    fn by_age() -> Vec<topgun_core::messages::base::SortField> {
        use topgun_core::messages::base::{SortDirection, SortField};
        vec![
            SortField {
                field: "age".to_string(),
                direction: SortDirection::Desc,
            },
            SortField {
                field: "status".to_string(),
                direction: SortDirection::Asc,
            },
        ]
    }

    /// eq, neq, range, `and`/`or`/`not`, and sort + limit.
    fn scalar_equivalence_queries() -> Vec<Query> {
        let leaf = |op: PredicateOp, attribute: &str, value: rmpv::Value| PredicateNode {
            op,
            attribute: Some(attribute.to_string()),
            value: Some(value),
            ..PredicateNode::default()
        };
        let node = |op: PredicateOp, children: Vec<PredicateNode>| PredicateNode {
            op,
            children: Some(children),
            ..PredicateNode::default()
        };
        vec![
            Query {
                predicate: Some(leaf(PredicateOp::Eq, "status", rmpv::Value::from("active"))),
                ..Query::default()
            },
            Query {
                predicate: Some(leaf(
                    PredicateOp::Neq,
                    "status",
                    rmpv::Value::from("active"),
                )),
                ..Query::default()
            },
            Query {
                predicate: Some(leaf(PredicateOp::Gte, "age", rmpv::Value::from(35))),
                ..Query::default()
            },
            Query {
                predicate: Some(node(
                    PredicateOp::And,
                    vec![
                        leaf(PredicateOp::Eq, "status", rmpv::Value::from("idle")),
                        node(
                            PredicateOp::Or,
                            vec![
                                leaf(PredicateOp::Lt, "age", rmpv::Value::from(30)),
                                node(
                                    PredicateOp::Not,
                                    vec![leaf(PredicateOp::Lte, "age", rmpv::Value::from(45))],
                                ),
                            ],
                        ),
                    ],
                )),
                ..Query::default()
            },
            Query {
                sort: Some(by_age()),
                limit: Some(5),
                ..Query::default()
            },
        ]
    }

    async fn run_query_page(
        svc: &Arc<QueryService>,
        conn: ConnectionId,
        rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>,
        query: Query,
    ) -> (Vec<(String, rmpv::Value)>, Option<bool>, Option<String>) {
        let payload = QuerySubMessage {
            payload: QuerySubPayload {
                query_id: "q".to_string(),
                map_name: "users".to_string(),
                query,
                fields: None,
                snapshot_only: false,
            },
        };
        let op = Operation::QuerySubscribe {
            ctx: make_ctx(Some(conn)),
            payload,
        };
        let resp = live_snapshot(&subscribe(svc, op).await.unwrap(), rx);
        let mut results: Vec<(String, rmpv::Value)> = resp
            .payload
            .results
            .into_iter()
            .map(|e| (e.key, e.value))
            .collect();
        if resp.payload.next_cursor.is_none() && resp.payload.has_more != Some(true) {
            // An unsorted, unbounded result has no defined order.
            results.sort_by(|a, b| a.0.cmp(&b.0));
        }
        (results, resp.payload.has_more, resp.payload.next_cursor)
    }

    /// Regression guard: the production DAG path gives the same scalar query
    /// results with and without the index factory (it does not read it).
    #[tokio::test]
    async fn scalar_query_results_equal_with_and_without_index_factory() {
        use crate::storage::factory::ObserverFactory;

        let index_factory = Arc::new(IndexObserverFactory::new());
        let index_registry = index_factory.register_map("users");
        index_registry.add_hash_index("status");
        index_registry.add_navigable_index("age");
        index_registry.add_inverted_index("bio");
        let factory = Arc::new(
            RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            )
            .with_observer_factories(vec![Arc::clone(&index_factory) as Arc<dyn ObserverFactory>]),
        );
        for i in 0..20i64 {
            let key = format!("u{i:02}");
            let value = make_value_map(vec![
                (
                    "status",
                    Value::String(if i % 3 == 0 { "active" } else { "idle" }.to_string()),
                ),
                ("age", Value::Int(20 + (i * 7) % 30)),
                (
                    "bio",
                    Value::String(format!("likes rust and item{}", i % 4)),
                ),
            ]);
            put_lww(&factory, "users", &key, value, make_timestamp(), None).await;
        }
        assert!(
            index_registry.get_index("status").unwrap().entry_count() > 0,
            "the observer populates the indexes"
        );

        let conn_registry = Arc::new(ConnectionRegistry::new());
        let (handle, mut rx) = conn_registry.register(ConnectionKind::Client, &test_config());
        let make = |with: bool| {
            Arc::new(QueryService::new(
                Arc::new(QueryRegistry::new()),
                Arc::clone(&factory),
                Arc::clone(&conn_registry),
                10_000,
                with.then(|| Arc::clone(&index_factory)),
                #[cfg(feature = "datafusion")]
                None,
            ))
        };
        let (plain, indexed) = (make(false), make(true));

        for query in scalar_equivalence_queries() {
            let a = run_query_page(&plain, handle.id, &mut rx, query.clone()).await;
            let b = run_query_page(&indexed, handle.id, &mut rx, query.clone()).await;
            assert_eq!(a.0, b.0, "results differ for {query:?}");
            assert_eq!(a.1, b.1, "has_more differs for {query:?}");
            assert!(!a.0.is_empty() || query.predicate.is_some());
        }

        // Cursor page: the second page after a sorted, limited first page.
        let first = Query {
            sort: Some(by_age()),
            limit: Some(4),
            ..Query::default()
        };
        let (_, _, cursor) = run_query_page(&plain, handle.id, &mut rx, first.clone()).await;
        let cursor = cursor.expect("a limited first page carries a cursor");
        let second = Query {
            cursor: Some(cursor),
            ..first
        };
        let a = run_query_page(&plain, handle.id, &mut rx, second.clone()).await;
        let b = run_query_page(&indexed, handle.id, &mut rx, second).await;
        assert_eq!(a.0, b.0, "second page differs");
        assert_eq!(a.1, b.1);
        assert!(!a.0.is_empty());
    }

    // ---------------------------------------------------------------------------
    // Live subscribe snapshot (TG-LIVE-001): writes through `CrdtService` over the
    // registries the query service uses, frames read from the connections.
    // ---------------------------------------------------------------------------

    use crate::service::domain::crdt::CrdtService;
    use crate::service::domain::schema::SchemaService;
    use crate::service::security::{SecurityConfig, WriteAdmission};
    use crate::storage::expiry::ManualClock;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use topgun_core::messages::base::ClientOp;
    use topgun_core::messages::ClientOpMessage;
    use topgun_core::ORMapRecord;

    const LIVE_MAP: &str = "live";
    const LIVE_ID: &str = "q-live";

    type Rx = tokio::sync::mpsc::Receiver<OutboundMessage>;

    /// A query service and a CRDT service over one query registry and one
    /// connection registry, with a subscriber `s` and a writer `w`.
    struct Live {
        svc: Arc<QueryService>,
        crdt: Arc<CrdtService>,
        registry: Arc<QueryRegistry>,
        conns: Arc<ConnectionRegistry>,
        factory: Arc<RecordStoreFactory>,
        s: ConnectionId,
        s_rx: Rx,
        w: ConnectionId,
        _w_rx: Rx,
        /// The connection the fixture's own one-shot queries are sent from, so
        /// their answers reach no receiver a test reads.
        f: ConnectionId,
        f_rx: parking_lot::Mutex<Rx>,
    }

    fn live_over(factory: Arc<RecordStoreFactory>, s_capacity: usize) -> Live {
        live_built(factory, s_capacity, false)
    }

    /// The physical time of [`live_clocked`]'s node clock, fixed far ahead of
    /// the wall clock, so a watermark read from the wall clock instead orders
    /// below every op stamp.
    const NODE_CLOCK_MS: u64 = 4_000_000_000_000;

    struct AheadClock;

    impl topgun_core::ClockSource for AheadClock {
        fn now(&self) -> u64 {
            NODE_CLOCK_MS
        }
    }

    /// [`live`], with the query service given the clock the CRDT service's
    /// `WriteAdmission` mints op stamps with, as the production wiring does,
    /// fixed at [`NODE_CLOCK_MS`].
    fn live_clocked_over(s_capacity: usize) -> Live {
        live_built(make_factory(), s_capacity, true)
    }

    fn live_clocked() -> Live {
        live_clocked_over(test_config().outbound_channel_capacity)
    }

    fn live_built(factory: Arc<RecordStoreFactory>, s_capacity: usize, clocked: bool) -> Live {
        let registry = Arc::new(QueryRegistry::new());
        let conns = Arc::new(ConnectionRegistry::new());
        let s_config = ConnectionConfig {
            outbound_channel_capacity: s_capacity,
            ..test_config()
        };
        let (s, s_rx) = conns.register(ConnectionKind::Client, &s_config);
        let (w, w_rx) = conns.register(ConnectionKind::Client, &test_config());
        let (f, f_rx) = conns.register(ConnectionKind::Client, &test_config());
        let clock: Box<dyn topgun_core::ClockSource> = if clocked {
            Box::new(AheadClock)
        } else {
            Box::new(topgun_core::SystemClock)
        };
        let hlc = Arc::new(parking_lot::Mutex::new(topgun_core::HLC::new(
            "test-node".to_string(),
            clock,
        )));
        let svc = QueryService::new(
            Arc::clone(&registry),
            Arc::clone(&factory),
            Arc::clone(&conns),
            10_000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        );
        let svc = Arc::new(if clocked {
            svc.with_node_hlc(Arc::clone(&hlc))
        } else {
            svc
        });
        let crdt = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&conns),
            Arc::new(WriteAdmission::new(
                Arc::new(SecurityConfig::default()),
                hlc,
            )),
            Arc::clone(&registry),
            Arc::new(SchemaService::new()),
        ));
        Live {
            svc,
            crdt,
            registry,
            conns,
            factory,
            s: s.id,
            s_rx,
            w: w.id,
            _w_rx: w_rx,
            f: f.id,
            f_rx: parking_lot::Mutex::new(f_rx),
        }
    }

    fn live() -> Live {
        live_over(make_factory(), test_config().outbound_channel_capacity)
    }

    /// `{"v": n}`.
    fn v(n: i64) -> rmpv::Value {
        rmpv::Value::Map(vec![(rmpv::Value::from("v"), rmpv::Value::from(n))])
    }

    fn put(key: &str, value: rmpv::Value) -> ClientOp {
        ClientOp {
            map_name: LIVE_MAP.to_string(),
            key: key.to_string(),
            record: Some(Some(LWWRecord {
                value: Some(value),
                timestamp: make_timestamp(),
                ttl_ms: None,
            })),
            ..ClientOp::default()
        }
    }

    fn remove(key: &str) -> ClientOp {
        ClientOp {
            map_name: LIVE_MAP.to_string(),
            key: key.to_string(),
            record: Some(None),
            ..ClientOp::default()
        }
    }

    fn or_add(key: &str, value: rmpv::Value) -> ClientOp {
        ClientOp {
            map_name: LIVE_MAP.to_string(),
            key: key.to_string(),
            or_record: Some(Some(ORMapRecord {
                value,
                timestamp: make_timestamp(),
                tag: "client-tag".to_string(),
                ttl_ms: None,
            })),
            ..ClientOp::default()
        }
    }

    fn or_remove(key: &str, tag: String) -> ClientOp {
        ClientOp {
            map_name: LIVE_MAP.to_string(),
            key: key.to_string(),
            or_tag: Some(Some(tag)),
            ..ClientOp::default()
        }
    }

    impl Live {
        /// Applies `op` as a client op of `conn` (its stamp is minted by the
        /// server, and `conn` is left out of the `SERVER_EVENT` only), and waits until the
        /// fan-out lanes have delivered it, so a receiver read next holds what
        /// it was sent.
        async fn client(&self, conn: ConnectionId, op: ClientOp) {
            self.client_queued(conn, op).await;
            self.registry.fence_lanes().await;
        }

        /// Applies `op` as [`client`](Self::client) does, under op id `id`,
        /// and returns the stamp its `OP_ACK` carries.
        async fn client_acked(&self, conn: ConnectionId, mut op: ClientOp, id: &str) -> Timestamp {
            op.id = Some(id.to_string());
            let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
            ctx.connection_id = Some(conn);
            ctx.partition_id = Some(topgun_core::hash_to_partition(&op.key));
            let answered = Arc::clone(&self.crdt)
                .oneshot(Operation::ClientOp {
                    ctx,
                    payload: ClientOpMessage { payload: op },
                })
                .await
                .expect("client op applies");
            self.registry.fence_lanes().await;
            let OperationResponse::Message(msg) = answered else {
                panic!("a client op answers with its OP_ACK");
            };
            let Message::OpAck(ack) = *msg else {
                panic!("an OP_ACK");
            };
            let [stamp] = ack
                .payload
                .stamps
                .expect("a stamped ack")
                .try_into()
                .expect("one stamp");
            Timestamp {
                millis: stamp.millis,
                counter: stamp.counter,
                node_id: stamp.node_id,
            }
        }

        /// Applies `op` as [`client`](Self::client) does, without waiting for
        /// its delivery: with the lanes parked, it stays queued.
        async fn client_queued(&self, conn: ConnectionId, op: ClientOp) {
            let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
            ctx.connection_id = Some(conn);
            ctx.partition_id = Some(topgun_core::hash_to_partition(&op.key));
            Arc::clone(&self.crdt)
                .oneshot(Operation::ClientOp {
                    ctx,
                    payload: ClientOpMessage { payload: op },
                })
                .await
                .expect("client op applies");
        }

        /// Applies a trusted LWW put that keeps `stamp` (`StampPolicy::Verbatim`).
        async fn trusted_put(&self, key: &str, value: rmpv::Value, stamp: Timestamp) {
            self.trusted_record(key, value, stamp, None).await;
        }

        /// Applies a trusted LWW put that keeps `stamp` and `ttl_ms`.
        async fn trusted_record(
            &self,
            key: &str,
            value: rmpv::Value,
            stamp: Timestamp,
            ttl_ms: Option<u64>,
        ) {
            let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
            ctx.caller_origin = crate::service::operation::CallerOrigin::System;
            ctx.partition_id = Some(topgun_core::hash_to_partition(key));
            let mut op = put(key, value);
            op.record = Some(Some(LWWRecord {
                value: op.record.flatten().and_then(|r| r.value),
                timestamp: stamp,
                ttl_ms,
            }));
            Arc::clone(&self.crdt)
                .oneshot(Operation::ClientOp {
                    ctx,
                    payload: ClientOpMessage { payload: op },
                })
                .await
                .expect("trusted op applies");
            self.registry.fence_lanes().await;
        }

        /// The stored record of `key`.
        async fn stored(&self, key: &str) -> Option<RecordValue> {
            self.factory
                .get_or_create(LIVE_MAP, topgun_core::hash_to_partition(key))
                .get(key, false)
                .await
                .expect("read")
                .map(|r| r.value)
        }

        fn subscribe_op(
            &self,
            query_id: &str,
            map: &str,
            fields: Option<Vec<String>>,
        ) -> Operation {
            Operation::QuerySubscribe {
                ctx: make_ctx(Some(self.s)),
                payload: QuerySubMessage {
                    payload: QuerySubPayload {
                        query_id: query_id.to_string(),
                        map_name: map.to_string(),
                        query: Query::default(),
                        fields,
                        snapshot_only: false,
                    },
                },
            }
        }

        fn spawn_subscribe(&self, fields: Option<Vec<String>>) -> Subscribe {
            spawn_subscribe_op(&self.svc, self.subscribe_op(LIVE_ID, LIVE_MAP, fields))
        }

        /// Spawns a live subscribe of `query` on the live map.
        fn spawn_subscribe_query(&self, query: Query) -> Subscribe {
            let mut op = self.subscribe_op(LIVE_ID, LIVE_MAP, None);
            if let Operation::QuerySubscribe { payload, .. } = &mut op {
                payload.payload.query = query;
            }
            spawn_subscribe_op(&self.svc, op)
        }

        /// What a fresh one-shot query of `query` answers now, sent from the
        /// fixture's own connection.
        async fn fresh(&self, query: Query) -> QueryRespPayload {
            let mut op = self.subscribe_op("fresh", LIVE_MAP, None);
            if let Operation::QuerySubscribe { ctx, payload } = &mut op {
                ctx.connection_id = Some(self.f);
                payload.payload.query = query;
                payload.payload.snapshot_only = true;
            }
            let OperationResponse::Message(msg) = subscribe(&self.svc, op).await.expect("one-shot")
            else {
                panic!("a one-shot answers with its QUERY_RESP");
            };
            // Its task also sent it to the fixture's connection.
            while self.f_rx.lock().try_recv().is_ok() {}
            let Message::QueryResp(resp) = *msg else {
                panic!("a QUERY_RESP");
            };
            resp.payload
        }

        /// The rows a fresh one-shot query of `query` returns now.
        async fn fresh_rows(&self, query: Query) -> BTreeMap<String, rmpv::Value> {
            let results = self.fresh(query).await.results;
            results.into_iter().map(|e| (e.key, e.value)).collect()
        }

        fn buffer(&self) -> Arc<DeltaBuffer> {
            let sub = self
                .registry
                .get_subscription(LIVE_MAP, self.s, LIVE_ID)
                .expect("registered");
            Arc::clone(&sub.delta_buffer)
        }
    }

    /// A subscribe sent through [`spawn_subscribe_op`]: it finishes when the
    /// subscribe's task has ended, with what the task answered.
    type Subscribe = tokio::task::JoinHandle<Result<OperationResponse, OperationError>>;

    /// Spawns the `QuerySubscribe` `op` through the service and its task: the
    /// returned handle finishes with the prefix's answer when the prefix
    /// spawned no task, else once the task has ended — after its fence, its
    /// close and every frame it sends — with the tail's result.
    fn spawn_subscribe_op(svc: &Arc<QueryService>, op: Operation) -> Subscribe {
        let Operation::QuerySubscribe { ctx, payload } = &op else {
            panic!("a QuerySubscribe");
        };
        let tail_end = ctx
            .connection_id
            .map(|connection| svc.test_tail_end(connection, &payload.payload.query_id));
        let svc = Arc::clone(svc);
        tokio::spawn(async move {
            let answered = svc.oneshot(op).await;
            let (Ok(OperationResponse::Empty), Some(tail_end)) = (&answered, tail_end) else {
                return answered;
            };
            match tail_end.ended().await {
                TailEnd::Completed(result) => result,
                TailEnd::ReservationLost => Ok(OperationResponse::Empty),
                TailEnd::Panicked => Err(OperationError::Internal(anyhow::anyhow!(
                    "the subscribe task panicked"
                ))),
                TailEnd::Cancelled => panic!("the subscribe task was cancelled"),
            }
        })
    }

    /// Runs the `QuerySubscribe` `op` as [`spawn_subscribe_op`] does and
    /// returns what it answered.
    async fn subscribe(
        svc: &Arc<QueryService>,
        op: Operation,
    ) -> Result<OperationResponse, OperationError> {
        spawn_subscribe_op(svc, op)
            .await
            .expect("the subscribe joins")
    }

    /// Every `QUERY_RESP` and `QUERY_UPDATE` of `query_id` waiting on `rx`, in
    /// order (`SERVER_EVENT`s and other queries' frames are skipped).
    fn query_frames(rx: &mut Rx, query_id: &str) -> Vec<Message> {
        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else { break };
            let msg: Message = rmp_serde::from_slice(bytes).expect("decodes");
            let id = match &msg {
                Message::QueryResp(resp) => resp.payload.query_id.as_str(),
                Message::QueryUpdate { payload } => payload.query_id.as_str(),
                _ => continue,
            };
            if id == query_id {
                frames.push(msg);
            }
        }
        frames
    }

    /// The snapshot rows of the first frame, which must be the `QUERY_RESP`
    /// (no `QUERY_UPDATE` of the query precedes it), and the frames after it.
    fn snapshot_first(frames: Vec<Message>) -> (BTreeMap<String, rmpv::Value>, Vec<Message>) {
        let mut frames = frames.into_iter();
        match frames.next() {
            Some(Message::QueryResp(resp)) => {
                assert_eq!(resp.payload.code, None, "a delivered snapshot");
                let rows = resp
                    .payload
                    .results
                    .into_iter()
                    .map(|e| (e.key, e.value))
                    .collect();
                (rows, frames.collect())
            }
            other => panic!("the first frame of the query is not its snapshot: {other:?}"),
        }
    }

    /// Releases the held subscribe and returns its response.
    async fn release(
        mut hold: DrainHoldHandle,
        task: tokio::task::JoinHandle<Result<OperationResponse, OperationError>>,
    ) -> OperationResponse {
        hold.release();
        task.await.expect("join").expect("subscribe")
    }

    fn stored_value(record: Option<RecordValue>) -> rmpv::Value {
        match record {
            Some(RecordValue::Lww { value, .. }) => value_to_rmpv(&value),
            other => panic!("expected an LWW record, got {other:?}"),
        }
    }

    /// A write made during the scan is in the snapshot, whatever its stamp, and
    /// the last arrival of a key is folded; no update precedes the snapshot, and
    /// a later write arrives as an update after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_during_the_scan_is_in_the_snapshot_and_no_update_precedes_it() {
        let mut fx = live();
        fx.client(fx.w, put("k1", v(1))).await;
        fx.client(fx.w, put("k2", v(1))).await;
        let hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        let mut hold = hold;
        hold.wait_reached().await;

        fx.client(fx.w, put("k1", v(2))).await;
        fx.client(fx.w, put("k3", v(1))).await;
        let wall = make_timestamp().millis;
        let high = Timestamp {
            millis: wall + 10_000_000_000_000,
            counter: 0,
            node_id: "peer".to_string(),
        };
        let low = Timestamp {
            millis: 1,
            counter: 0,
            node_id: "peer".to_string(),
        };
        fx.trusted_put("k2", v(20), high).await;
        fx.trusted_put("k2", v(21), low).await;
        let k2_stored = stored_value(fx.stored("k2").await);

        let returned = release(hold, task).await;
        assert!(matches!(returned, OperationResponse::Empty));
        let (rows, after) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(after.is_empty(), "nothing follows yet: {after:?}");
        assert_eq!(rows.get("k1"), Some(&v(2)));
        assert_eq!(rows.get("k3"), Some(&v(1)));
        assert_eq!(rows.get("k2"), Some(&k2_stored), "k2 is the store's value");

        fx.client(fx.w, put("k1", v(3))).await;
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            matches!(&frames[..], [Message::QueryUpdate { payload }] if payload.key == "k1" && payload.value == v(3)),
            "a later write is a live update: {frames:?}"
        );
    }

    /// A folded ENTER carries only the projected fields.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_fold_projects_a_projected_subscription() {
        let mut fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(Some(vec!["v".to_string()]));
        hold.wait_reached().await;
        let full = rmpv::Value::Map(vec![
            (rmpv::Value::from("v"), rmpv::Value::from(7)),
            (rmpv::Value::from("secret"), rmpv::Value::from("x")),
        ]);
        fx.client(fx.w, put("kp", full)).await;
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.get("kp"), Some(&v(7)), "only the projected field");
    }

    // --- TG-LIVE-003: a live event lost on a full queue disconnects ---

    /// Fills `handle`'s queue with `Close` frames, which no test decodes.
    fn fill_queue(handle: &ConnectionHandle) {
        while handle.try_send(OutboundMessage::Close(None)) {}
    }

    /// The decoded binary frames on `rx`, fillers skipped.
    fn binary_frames(rx: &mut Rx) -> Vec<Message> {
        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            if let Some(bytes) = frame.payload() {
                frames.push(rmp_serde::from_slice(bytes).expect("decodes"));
            }
        }
        frames
    }

    /// `{"v": 999}`, which no write of these tests stores.
    fn matches_nothing() -> Query {
        Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("v".to_string()),
                value: Some(rmpv::Value::from(999)),
                ..Default::default()
            }),
            ..Query::default()
        }
    }

    /// S's live query over every value, its snapshot drained; then S's queue
    /// is filled and W adds one OR-Map entry: its `SERVER_EVENT`, which is
    /// not staged, is lost.
    async fn lose_a_server_event(fx: &mut Live) -> Arc<ConnectionHandle> {
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s registered");
        fill_queue(&s);
        fx.client(fx.w, or_add("k1", v(1))).await;
        s
    }

    /// Reads `rx` as S's writer would, pumping its stage and releasing a
    /// re-snapshot once taken off, until `query_id`'s next `QUERY_RESP`; returns
    /// `query_id`'s frames up to and including it.
    async fn read_until_snapshot(
        handle: &ConnectionHandle,
        rx: &mut Rx,
        query_id: &str,
    ) -> Vec<Message> {
        let mut frames = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let Some(frame) = handle.recv_pumped(rx) else {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    continue;
                };
                let Some(bytes) = frame.payload() else {
                    continue;
                };
                let msg: Message = rmp_serde::from_slice(bytes).expect("decodes");
                let (id, resp) = match &msg {
                    Message::QueryResp(resp) => (resp.payload.query_id.clone(), true),
                    Message::QueryUpdate { payload } => (payload.query_id.clone(), false),
                    _ => continue,
                };
                if id == query_id {
                    frames.push(msg);
                    if resp {
                        return;
                    }
                }
            }
        })
        .await
        .expect("a QUERY_RESP arrives");
        frames
    }

    /// Everything still on `rx` and in S's stage, read as S's writer would.
    fn read_rest(handle: &ConnectionHandle, rx: &mut Rx, query_id: &str) -> Vec<Message> {
        let mut frames = Vec::new();
        while let Some(frame) = handle.recv_pumped(rx) {
            let Some(bytes) = frame.payload() else {
                continue;
            };
            let msg: Message = rmp_serde::from_slice(bytes).expect("decodes");
            let id = match &msg {
                Message::QueryResp(resp) => resp.payload.query_id.as_str(),
                Message::QueryUpdate { payload } => payload.query_id.as_str(),
                _ => continue,
            };
            if id == query_id {
                frames.push(msg);
            }
        }
        frames
    }

    /// The rows a client holds after applying `frames` to `view`: a
    /// `QUERY_RESP` replaces them, ENTER and UPDATE upsert, LEAVE removes.
    fn apply_frames(view: &mut BTreeMap<String, rmpv::Value>, frames: &[Message]) {
        for frame in frames {
            match frame {
                Message::QueryResp(resp) => {
                    assert_eq!(resp.payload.code, None, "a re-snapshot carries no code");
                    *view = resp
                        .payload
                        .results
                        .iter()
                        .map(|e| (e.key.clone(), e.value.clone()))
                        .collect();
                }
                Message::QueryUpdate { payload } => {
                    if payload.change_type == ChangeEventType::LEAVE {
                        view.remove(&payload.key);
                    } else {
                        view.insert(payload.key.clone(), payload.value.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// Marks S's live query `query_id` for re-snapshot, as an overflow of its
    /// stage would.
    fn mark_for_resnapshot(fx: &Live, query_id: &str) {
        let sub = fx
            .registry
            .get_subscription(LIVE_MAP, fx.s, query_id)
            .expect("registered");
        fx.conns.get(fx.s).expect("s").stage.mark(&sub);
    }

    /// `{"v": n}` only.
    fn v_is(n: i64) -> Query {
        Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("v".to_string()),
                value: Some(rmpv::Value::from(n)),
                ..Default::default()
            }),
            ..Query::default()
        }
    }

    /// A stage that overflows re-snapshots the subscriber, which keeps its
    /// connection: its view is a fresh query's and later writes follow it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_update_on_a_full_queue_resnapshots_the_subscriber() {
        let mut fx = live_over(make_factory(), 8);
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s registered");
        // Each write stages S a SERVER_EVENT, then an update: the second
        // write's update overflows three entries.
        fx.conns.stage_budget().set_limits(
            3,
            crate::network::delta_stage::STAGE_MAX_BYTES,
            crate::network::delta_stage::NODE_STAGE_BUDGET,
        );
        // Three quarters of the queue: updates and LWW events are staged.
        for _ in 0..6 {
            assert!(s.try_send(OutboundMessage::Close(None)));
        }
        fx.client(fx.w, put("k1", v(1))).await;
        assert_eq!(
            s.stage.entries(),
            2,
            "the update and its SERVER_EVENT wait in the stage"
        );
        fx.client(fx.w, put("k2", v(2))).await;
        assert!(!s.is_cancelled(), "a full queue does not disconnect S");
        assert!(!s.owed_closed());

        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &frames);
        assert!(
            matches!(frames.last(), Some(Message::QueryResp(_))),
            "{frames:?}"
        );
        assert_eq!(view, fx.fresh_rows(Query::default()).await);

        fx.client(fx.w, put("k3", v(3))).await;
        let later = read_rest(&s, &mut fx.s_rx, LIVE_ID);
        assert!(
            matches!(&later[..], [Message::QueryUpdate { payload }] if payload.key == "k3"),
            "a later write is an update after the re-snapshot: {later:?}"
        );
        assert!(!s.is_cancelled());
    }

    /// A write made during the re-snapshot's scan is in its `QUERY_RESP`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_during_the_resnapshot_scan_is_in_it() {
        let mut fx = live();
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        fx.client(fx.w, put("k1", v(1))).await;
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        mark_for_resnapshot(&fx, LIVE_ID);
        hold.wait_reached().await;
        fx.client(fx.w, put("k2", v(2))).await;
        hold.release();
        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &frames);
        assert_eq!(view.get("k2"), Some(&v(2)), "{frames:?}");
        assert_eq!(view, fx.fresh_rows(Query::default()).await);
    }

    /// A placed subscription: a write that moves a row the re-snapshot's scan
    /// read out of the filter, delivered between the scan and the seed, is
    /// captured, so the row is not in the `QUERY_RESP`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_moved_out_between_the_resnapshot_scan_and_its_seed_leaves() {
        let mut fx = live();
        fx.spawn_subscribe_query(v_is(1))
            .await
            .expect("join")
            .expect("subscribe");
        fx.client(fx.w, put("k", v(1))).await;
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        mark_for_resnapshot(&fx, LIVE_ID);
        hold.wait_reached().await;
        fx.client(fx.w, put("k", v(2))).await;
        hold.release();
        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &frames);
        assert!(view.is_empty(), "k left the filter: {frames:?}");
        fx.client(fx.w, put("k", v(1))).await;
        apply_frames(&mut view, &read_rest(&s, &mut fx.s_rx, LIVE_ID));
        assert_eq!(view.get("k"), Some(&v(1)), "k enters again");
    }

    /// A delivery whose structure read came before the re-snapshot marked
    /// its subscription capturing, and whose reverse-index read comes after
    /// the reset, loses nothing: its write is older than the scan's read.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delivery_parked_at_its_structure_read_loses_nothing_to_the_reset() {
        let mut fx = live();
        fx.spawn_subscribe_query(v_is(1))
            .await
            .expect("join")
            .expect("subscribe");
        fx.client(fx.w, put("k", v(1))).await;
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");

        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(Some((reached_tx, release_rx)));
        let probe: crate::query::sub_index::Probe = Arc::new(move |step, key| {
            if step == Step::StructureRead && key == "k" {
                let taken = gate.lock().expect("gate").take();
                if let Some((reached, release)) = taken {
                    let _ = reached.send(());
                    let _ = release.recv();
                }
            }
        });
        *fx.registry.index(LIVE_MAP).expect("indexed").probe.write() = Some(probe);
        fx.client_queued(fx.w, put("k", v(2))).await;
        tokio::task::spawn_blocking(move || reached_rx.recv().expect("parked"))
            .await
            .expect("join");

        let fences = fx.registry.fanout_fences_begun();
        mark_for_resnapshot(&fx, LIVE_ID);
        fx.registry.wait_fanout_fences_begun(fences + 1).await;
        release_tx.send(()).expect("release");
        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &frames);
        assert!(view.is_empty(), "k left the filter: {frames:?}");
        assert_eq!(view, fx.fresh_rows(v_is(1)).await);
    }

    /// A delivery that routed before the re-snapshot's buffer opened, parked
    /// before its window apply, pushes after the seed: the push is dropped, so
    /// the client ends at the newer value the `QUERY_RESP` carries.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delivery_routed_before_the_resnapshot_cannot_follow_it() {
        let mut fx = live();
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        fx.client(fx.w, put("k", v(0))).await;
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");

        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(Some((reached_tx, release_rx)));
        fx.registry.set_route_hold(Some(Arc::new(move |key: &str| {
            if key == "k" {
                let taken = gate.lock().expect("gate").take();
                if let Some((reached, release)) = taken {
                    let _ = reached.send(());
                    let _ = release.recv();
                }
            }
        })));
        fx.client_queued(fx.w, put("k", v(1))).await;
        tokio::task::spawn_blocking(move || reached_rx.recv().expect("parked"))
            .await
            .expect("join");
        fx.client_queued(fx.w, put("k", v(2))).await;

        let fences = fx.registry.fanout_fences_begun();
        mark_for_resnapshot(&fx, LIVE_ID);
        fx.registry.wait_fanout_fences_begun(fences + 1).await;
        release_tx.send(()).expect("release");
        let mut view = BTreeMap::new();
        apply_frames(
            &mut view,
            &read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await,
        );
        fx.registry.fence_lanes().await;
        apply_frames(&mut view, &read_rest(&s, &mut fx.s_rx, LIVE_ID));
        assert_eq!(
            view.get("k"),
            Some(&v(2)),
            "the client ends at the newer value"
        );
        assert_eq!(view, fx.fresh_rows(Query::default()).await);
    }

    /// The entries a mark discards are never sent: no older value follows the
    /// re-snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn entries_discarded_at_the_mark_never_follow_the_resnapshot() {
        let mut fx = live_over(make_factory(), 16);
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        for _ in 0..12 {
            assert!(s.try_send(OutboundMessage::Close(None)));
        }
        fx.client(fx.w, put("k", v(1))).await;
        assert_eq!(
            s.stage.entries(),
            2,
            "the update and its SERVER_EVENT wait in the stage"
        );
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        mark_for_resnapshot(&fx, LIVE_ID);
        hold.wait_reached().await;
        fx.client(fx.w, put("k", v(3))).await;
        hold.release();
        let mut view = BTreeMap::new();
        apply_frames(
            &mut view,
            &read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await,
        );
        fx.registry.fence_lanes().await;
        apply_frames(&mut view, &read_rest(&s, &mut fx.s_rx, LIVE_ID));
        assert_eq!(
            view.get("k"),
            Some(&v(3)),
            "no older value follows the re-snapshot"
        );
        assert!(!s.is_cancelled());
    }

    /// A live subscribe whose snapshot cannot be encoded answers with the error
    /// and leaves no registration behind (TG-LIVE-001(d)).
    #[test]
    fn a_subscribe_whose_snapshot_cannot_be_encoded_leaves_no_registration() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let fx = live();
            fx.svc.fail_snapshot_encode_once(LIVE_ID);
            let answer = subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
            assert!(answer.is_err(), "the encode error is the answer");
            assert!(
                fx.registry
                    .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
                    .is_none(),
                "no registration with an open buffer is left"
            );
        });
    }

    /// An unsubscribe that removes the registration while its re-snapshot's
    /// close runs (it takes no buffer lock) leaves no stream and gets no
    /// `QUERY_RESP`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_resnapshot_close_whose_registration_is_removed_meanwhile_sends_nothing() {
        let mut fx = live();
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        fx.client(fx.w, put("k1", v(1))).await;
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let sub = fx
            .registry
            .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
            .expect("registered");
        let (ran_tx, ran_rx) = std::sync::mpsc::channel::<()>();
        let svc = Arc::downgrade(&fx.svc);
        let s_id = fx.s;
        *fx.svc.close_hold.write() = Some(Arc::new(move |query_id: &str| {
            let Some(svc) = svc.upgrade() else { return };
            let Operation::QueryUnsubscribe { ctx, payload } = query_unsubscribe(s_id, query_id)
            else {
                return;
            };
            let _ = svc.handle_query_unsubscribe(&ctx, &payload);
            let _ = ran_tx.send(());
        }));
        s.stage.mark(&sub);
        tokio::task::spawn_blocking(move || {
            ran_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the close ran");
        })
        .await
        .expect("join");
        fx.registry.fence_lanes().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !s.stage.has_stream(&sub),
            "no stream of the removed registration"
        );
        let frames = read_rest(&s, &mut fx.s_rx, LIVE_ID);
        assert!(frames.is_empty(), "nothing is sent for it: {frames:?}");
    }

    /// Three marked registrations of one connection are re-snapshotted one at
    /// a time.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_resnapshot_runs_per_connection_at_a_time() {
        let mut fx = live();
        let ids = ["q0", "q1", "q2"];
        for id in ids {
            subscribe(&fx.svc, fx.subscribe_op(id, LIVE_MAP, None))
                .await
                .expect("subscribes");
        }
        fx.client(fx.w, put("k", v(1))).await;
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let mut hold = fx.svc.test_hold_after_scan("q0");
        for id in ids {
            mark_for_resnapshot(&fx, id);
        }
        hold.wait_reached().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        hold.release();
        for id in ids {
            let frames = read_until_snapshot(&s, &mut fx.s_rx, id).await;
            assert!(matches!(frames.last(), Some(Message::QueryResp(_))));
        }
        assert_eq!(fx.svc.most_resnapshots_running(), 1);
    }

    /// On a full queue an LWW `SERVER_EVENT` waits in the stage
    /// (TG-LIVE-004), and an OR-Map one is lost and disconnects
    /// (TG-LIVE-003).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_or_server_event_lost_on_a_full_queue_disconnects_the_subscriber() {
        let mut fx = live_over(make_factory(), 8);
        fx.spawn_subscribe_query(matches_nothing())
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s registered");
        fill_queue(&s);
        fx.client(fx.w, put("k1", v(1))).await;
        assert!(!s.is_cancelled(), "the LWW SERVER_EVENT is staged");
        assert_eq!(s.stage.entries(), 1);
        fx.client(fx.w, or_add("k2", v(2))).await;
        assert!(s.is_cancelled(), "the lost OR SERVER_EVENT disconnects S");
        let frames = binary_frames(&mut fx.s_rx);
        assert!(
            frames
                .iter()
                .all(|m| !matches!(m, Message::QueryUpdate { .. })),
            "no QUERY_UPDATE was due: {frames:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_writer_is_not_disconnected_by_its_own_full_queue() {
        let mut fx = live_over(make_factory(), 8);
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let mut op = fx.subscribe_op(LIVE_ID, LIVE_MAP, None);
        if let Operation::QuerySubscribe { ctx, .. } = &mut op {
            ctx.connection_id = Some(fx.w);
        }
        subscribe(&fx.svc, op).await.expect("w subscribes");
        let w = fx.conns.get(fx.w).expect("w registered");
        fill_queue(&w);
        fx.client(fx.w, put("k1", v(1))).await;
        assert!(!w.is_cancelled(), "a full queue stages, it does not cut");
        assert!(!w.owed_closed());
        assert_eq!(
            (w.stage.entries(), w.stage.map_entries()),
            (1, 0),
            "the writer's own QUERY_UPDATE waits in its stage; it is excluded from the SERVER_EVENT"
        );
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            frames
                .iter()
                .any(|m| matches!(m, Message::QueryUpdate { payload } if payload.key == "k1")),
            "S still receives the update: {frames:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn after_a_loss_no_owed_event_is_encoded_or_sent_to_that_connection() {
        let mut fx = live_over(make_factory(), 8);
        let s = lose_a_server_event(&mut fx).await;
        assert!(s.is_cancelled());
        while fx.s_rx.try_recv().is_ok() {}
        for key in ["k2", "k3", "k4"] {
            fx.client(fx.w, put(key, v(1))).await;
        }
        let frames = binary_frames(&mut fx.s_rx);
        assert!(
            frames.is_empty(),
            "nothing owed is sent after the loss: {frames:?}"
        );
    }

    /// An overflow answers with the scan snapshot, then the overflow frame, on
    /// the response path; the subscription is removed, a subscription of the
    /// same id on another map stays, and a resubscribe holds every row of the
    /// map: 4101 rows, more than any 4096-row bound.
    #[test]
    fn an_overflow_sends_the_snapshot_then_the_overflow_and_drops_the_subscription() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                // Each write also sends S a SERVER_EVENT: 8192 slots keep the
                // slow-consumer threshold from cancelling it.
                let mut fx = live_over(make_factory(), 8192);
                for i in 0..3 {
                    fx.client(fx.w, put(&format!("seed-{i}"), v(i))).await;
                }
                subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, "other", None))
                    .await
                    .expect("other map");
                let _ = query_frames(&mut fx.s_rx, LIVE_ID);

                let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
                let task = fx.spawn_subscribe(None);
                hold.wait_reached().await;
                for i in 0..=4096 {
                    fx.client(fx.w, put(&format!("w-{i}"), v(i))).await;
                }
                let returned = release(hold, task).await;

                let OperationResponse::Messages(frames) = returned else {
                    panic!("expected [snapshot, overflow], got {returned:?}");
                };
                let [Message::QueryResp(snapshot), Message::QueryResp(overflow)] = &frames[..]
                else {
                    panic!("expected [snapshot, overflow], got {frames:?}");
                };
                assert_eq!(snapshot.payload.code, None);
                let mut keys: Vec<&str> = snapshot
                    .payload
                    .results
                    .iter()
                    .map(|e| e.key.as_str())
                    .collect();
                keys.sort_unstable();
                assert_eq!(keys, vec!["seed-0", "seed-1", "seed-2"], "the scan rows");
                assert_eq!(overflow.payload.query_id, LIVE_ID);
                assert_eq!(
                    overflow.payload.code.as_deref(),
                    Some(QUERY_SNAPSHOT_OVERFLOW)
                );
                assert!(overflow
                    .payload
                    .error
                    .as_ref()
                    .is_some_and(|e| e.starts_with("Too many")));
                assert!(overflow.payload.results.is_empty());

                let sent = query_frames(&mut fx.s_rx, LIVE_ID);
                assert!(
                    matches!(&sent[..], [Message::QueryResp(s), Message::QueryResp(o)]
                        if s.payload.code.is_none()
                            && o.payload.code.as_deref() == Some(QUERY_SNAPSHOT_OVERFLOW)),
                    "the task sends what it answered, nothing else of the query: {sent:?}"
                );
                assert!(fx
                    .registry
                    .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
                    .is_none());
                assert!(
                    fx.registry
                        .get_subscription("other", fx.s, LIVE_ID)
                        .is_some(),
                    "the same id on another map stays"
                );
                fx.client(fx.w, put("late", v(1))).await;
                assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());

                let again = subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None))
                    .await
                    .expect("resubscribe");
                assert!(matches!(again, OperationResponse::Empty));
                let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
                let mut map: BTreeMap<String, rmpv::Value> =
                    (0..3).map(|i| (format!("seed-{i}"), v(i))).collect();
                map.extend((0..=4096).map(|i| (format!("w-{i}"), v(i))));
                map.insert("late".to_string(), v(1));
                assert_eq!(map.len(), 4101);
                assert_eq!(
                    rows.len(),
                    map.len(),
                    "the resubscribe holds every row of the map"
                );
                assert!(
                    rows == map,
                    "the resubscribe holds every row of the map with its value"
                );
                assert_eq!(fx.registry.index(LIVE_MAP).expect("subscribed").len(), 1);
            });
        });
        assert_eq!(
            rendered_counter(
                &render.render(),
                "topgun_query_snapshot_overflow_total{reason=\"buffer\"}"
            ),
            1
        );
    }

    /// The value of the counter line `series` (name and labels) in a render.
    fn rendered_counter(rendered: &str, series: &str) -> u64 {
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("{series} is absent from the render:\n{rendered}"))
            .trim()
            .parse()
            .expect("an integer")
    }

    /// A live subscribe of `LIVE_ID` from S that holds one of the
    /// connection's subscribe slots, taken from `slots`.
    fn subscribe_holding_a_slot(fx: &Live, slots: &Arc<tokio::sync::Semaphore>) -> Operation {
        let mut op = fx.subscribe_op(LIVE_ID, LIVE_MAP, None);
        if let Operation::QuerySubscribe { ctx, .. } = &mut op {
            let permit = Arc::clone(slots).try_acquire_owned().expect("a free slot");
            ctx.subscribe_slot = Some(SubscribeSlot::new(permit));
        }
        op
    }

    /// TG-LIVE-001, TG-LIVE-006: a live subscribe whose connection's outbound
    /// queue is full waits for a slot, holding its connection slot and no scan
    /// permit, and sends nothing meanwhile; once the writer drains one frame
    /// its snapshot follows, with no `QUERY_SNAPSHOT_OVERFLOW`.
    #[test]
    fn a_live_subscribe_waits_for_a_full_outbound_queue() {
        with_recorder(|render| async move {
            let mut fx = live_over(make_factory(), 2);
            let handle = fx.conns.get(fx.s).expect("s");
            assert!(handle.try_send(OutboundMessage::Binary(vec![1])));
            assert!(handle.try_send(OutboundMessage::Binary(vec![2])));
            let slots = Arc::new(tokio::sync::Semaphore::new(1));
            let mut end = fx.svc.test_tail_end(fx.s, LIVE_ID);
            let answered = fx.prefix(subscribe_holding_a_slot(&fx, &slots)).await;
            assert!(matches!(answered, Ok(OperationResponse::Empty)));

            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let rendered = render.render();
            assert!(
                !rendered.contains("topgun_query_snapshot_overflow_total"),
                "a full queue answered an overflow:\n{rendered}"
            );
            assert!(!end.is_ended(), "the subscribe ended on a full queue");
            assert_eq!(slots.available_permits(), 0, "the connection slot is held");
            assert_eq!(
                fx.svc.scan_permits.available_permits(),
                default_scan_permits(),
                "a subscribe waiting for its queue holds no scan permit"
            );
            assert!(fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
            assert!(fx
                .registry
                .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
                .is_none());

            assert!(matches!(fx.s_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [1]));
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), end.ended())
                .await
                .expect("the subscribe ends within 2 s of the drained frame");
            assert!(
                matches!(ended, TailEnd::Completed(Ok(OperationResponse::Empty))),
                "the snapshot goes to the connection: {ended:?}"
            );
            assert_eq!(slots.available_permits(), 1, "the slot is given back");
            assert!(matches!(fx.s_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [2]));
            let frames = query_frames(&mut fx.s_rx, LIVE_ID);
            assert!(
                matches!(&frames[..], [Message::QueryResp(resp)] if resp.payload.code.is_none()),
                "exactly the snapshot follows: {frames:?}"
            );
            assert_eq!(fx.registry.subscription_count(), 1);
            assert!(!handle.cancel.is_cancelled());
            let rendered = render.render();
            assert!(
                !rendered.contains("topgun_query_snapshot_overflow_total"),
                "{rendered}"
            );
        });
    }

    /// TG-LIVE-006: a live subscribe waiting for a slot on its connection's
    /// full outbound queue ends when the connection's token is cancelled: it
    /// sends nothing, leaves nothing registered or reserved and gives back its
    /// connection slot.
    #[test]
    fn a_live_subscribe_waiting_for_its_queue_ends_with_its_connection() {
        with_recorder(|_render| async move {
            let mut fx = live_over(make_factory(), 2);
            let handle = fx.conns.get(fx.s).expect("s");
            assert!(handle.try_send(OutboundMessage::Binary(vec![1])));
            assert!(handle.try_send(OutboundMessage::Binary(vec![2])));
            let slots = Arc::new(tokio::sync::Semaphore::new(1));
            let mut end = fx.svc.test_tail_end(fx.s, LIVE_ID);
            let answered = fx.prefix(subscribe_holding_a_slot(&fx, &slots)).await;
            assert!(matches!(answered, Ok(OperationResponse::Empty)));
            eventually(
                "the subscribe waiting for its queue gives its node permit back",
                std::time::Duration::from_secs(2),
                || fx.svc.subscribe_tasks.available_permits() == SUBSCRIBE_TASKS_MAX,
            )
            .await;
            assert!(!end.is_ended(), "the subscribe ended on a full queue");
            assert_eq!(slots.available_permits(), 0);

            handle.cancel.cancel();
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), end.ended())
                .await
                .expect("the subscribe ends within 2 s of the cancel");
            assert!(matches!(ended, TailEnd::Cancelled), "{ended:?}");
            assert_eq!(slots.available_permits(), 1, "the slot is given back");
            assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
            assert!(fx
                .registry
                .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
                .is_none());
            assert!(matches!(fx.s_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [1]));
            assert!(matches!(fx.s_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [2]));
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());
            assert_eq!(
                fx.svc.subscribe_tasks.available_permits(),
                SUBSCRIBE_TASKS_MAX
            );
        });
    }

    /// A connection of `fx`'s with an outbound queue of 2 slots, both taken,
    /// and its receiver: a client that stopped reading.
    fn stalled_reader(fx: &Live) -> (ConnectionId, Rx) {
        let config = ConnectionConfig {
            outbound_channel_capacity: 2,
            ..test_config()
        };
        let (handle, rx) = fx.conns.register(ConnectionKind::Client, &config);
        assert!(handle.try_send(OutboundMessage::Binary(vec![1])));
        assert!(handle.try_send(OutboundMessage::Binary(vec![2])));
        (handle.id, rx)
    }

    /// TG-LIVE-006: a subscribe of a stalled reader, parked on its full
    /// outbound queue, holds no node permit, so another connection's live
    /// subscribe is admitted at a node bound of 1 and gets its snapshot; once
    /// the reader drains a frame, the parked subscribe waits for the node
    /// permit again as a metered waiter, takes it once it frees and answers.
    #[test]
    fn a_stalled_reader_holds_no_node_permit() {
        with_recorder(|render| async move {
            let mut fx = live_bounded(default_scan_permits(), 1);
            let (z, mut z_rx) = stalled_reader(&fx);
            let mut parked = fx.svc.test_tail_end(z, "parked");
            let answered = fx
                .prefix(fx.subscribe_from(z, "parked", LIVE_MAP, Query::default()))
                .await;
            assert!(matches!(answered, Ok(OperationResponse::Empty)));
            eventually(
                "the subscribe parked on its client's queue gives its node permit back",
                std::time::Duration::from_secs(2),
                || fx.svc.subscribe_tasks.available_permits() == 1,
            )
            .await;
            assert!(!parked.is_ended(), "the subscribe ended on a full queue");

            let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
            let answered = fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
            assert!(
                matches!(answered, Ok(OperationResponse::Empty)),
                "another connection's subscribe was refused: {answered:?}"
            );
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), end.ended())
                .await
                .expect("the other subscribe ends within 2 s");
            assert!(
                matches!(ended, TailEnd::Completed(Ok(OperationResponse::Empty))),
                "{ended:?}"
            );
            let frames = query_frames(&mut fx.s_rx, LIVE_ID);
            assert!(
                matches!(&frames[..], [Message::QueryResp(resp)] if resp.payload.code.is_none()),
                "the other connection gets its clean snapshot: {frames:?}"
            );
            assert_eq!(
                fx.svc.subscribe_tasks.available_permits(),
                1,
                "a node permit is still held after the other subscribe ended"
            );

            // With the node permit held elsewhere, the drained subscribe waits
            // for it again as a metered waiter, and answers once it is free.
            let held = Arc::clone(&fx.svc.subscribe_tasks)
                .try_acquire_owned()
                .expect("the node permit is free");
            assert!(matches!(z_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [1]));
            let waiters =
                || rendered_value(&render.render(), "topgun_query_subscribe_task_waiters");
            eventually(
                "the drained subscribe waits for the node permit as a metered waiter",
                std::time::Duration::from_secs(2),
                || waiters() == Some(1.0),
            )
            .await;
            assert!(
                !parked.is_ended(),
                "the subscribe ended without a node permit"
            );
            drop(held);
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), parked.ended())
                .await
                .expect("the parked subscribe ends within 2 s of the freed node permit");
            assert!(
                matches!(ended, TailEnd::Completed(Ok(OperationResponse::Empty))),
                "{ended:?}"
            );
            assert_eq!(waiters(), Some(0.0), "the ended wait is still metered");
            assert!(matches!(z_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [2]));
            let frames = query_frames(&mut z_rx, "parked");
            assert!(
                matches!(&frames[..], [Message::QueryResp(resp)] if resp.payload.code.is_none()),
                "the parked subscribe gets its clean snapshot: {frames:?}"
            );
            assert_eq!(fx.svc.subscribe_tasks.available_permits(), 1);
            assert_eq!(fx.registry.subscription_count(), 2);
        });
    }

    /// TG-LIVE-006: a one-shot answer parked on a stalled reader's full
    /// outbound queue holds no node permit, so another connection's live
    /// subscribe is admitted at a node bound of 1; the parked answer follows
    /// once the reader drains.
    #[test]
    fn a_one_shot_answer_parked_on_a_full_queue_holds_no_node_permit() {
        with_recorder(|_render| async move {
            let mut fx = live_bounded(default_scan_permits(), 1);
            let (z, mut z_rx) = stalled_reader(&fx);
            let mut once = fx.subscribe_from(z, "once", LIVE_MAP, Query::default());
            if let Operation::QuerySubscribe { payload, .. } = &mut once {
                payload.payload.snapshot_only = true;
            }
            let mut parked = fx.svc.test_tail_end(z, "once");
            let answered = fx.prefix(once).await;
            assert!(matches!(answered, Ok(OperationResponse::Empty)));
            eventually(
                "the one-shot gives its node permit back before its answer",
                std::time::Duration::from_secs(2),
                || fx.svc.subscribe_tasks.available_permits() == 1,
            )
            .await;
            assert!(!parked.is_ended(), "the answer was sent to a full queue");

            let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
            let answered = fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
            assert!(
                matches!(answered, Ok(OperationResponse::Empty)),
                "another connection's subscribe was refused: {answered:?}"
            );
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), end.ended())
                .await
                .expect("the other subscribe ends within 2 s");
            assert!(
                matches!(ended, TailEnd::Completed(Ok(OperationResponse::Empty))),
                "{ended:?}"
            );
            let frames = query_frames(&mut fx.s_rx, LIVE_ID);
            assert!(
                matches!(&frames[..], [Message::QueryResp(resp)] if resp.payload.code.is_none()),
                "the other connection gets its clean snapshot: {frames:?}"
            );
            assert_eq!(
                fx.svc.subscribe_tasks.available_permits(),
                1,
                "a node permit is still held after the other subscribe ended"
            );

            assert!(matches!(z_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [1]));
            assert!(matches!(z_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [2]));
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), parked.ended())
                .await
                .expect("the one-shot ends within 2 s of the drained queue");
            assert!(matches!(ended, TailEnd::Completed(Ok(_))), "{ended:?}");
            let frames = query_frames(&mut z_rx, "once");
            assert!(
                matches!(&frames[..], [Message::QueryResp(resp)] if resp.payload.code.is_none()),
                "the one-shot gets its answer: {frames:?}"
            );
        });
    }

    /// TG-LIVE-006: a live subscribe parked on its client's full queue whose
    /// node permits are closed meanwhile is answered `QUERY_FAILED` once a
    /// slot frees, not left unanswered, and leaves nothing reserved.
    #[test]
    fn a_parked_subscribe_whose_node_permits_close_is_answered_query_failed() {
        with_recorder(|_render| async move {
            let fx = live_bounded(default_scan_permits(), 1);
            let (z, mut z_rx) = stalled_reader(&fx);
            let parked = fx.svc.test_tail_end(z, "parked");
            let answered = fx
                .prefix(fx.subscribe_from(z, "parked", LIVE_MAP, Query::default()))
                .await;
            assert!(matches!(answered, Ok(OperationResponse::Empty)));
            eventually(
                "the subscribe parked on its client's queue gives its node permit back",
                std::time::Duration::from_secs(2),
                || fx.svc.subscribe_tasks.available_permits() == 1,
            )
            .await;
            fx.svc.subscribe_tasks.close();

            assert!(matches!(z_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [1]));
            let ended = tokio::time::timeout(std::time::Duration::from_secs(2), parked.ended())
                .await
                .expect("the parked subscribe ends within 2 s of the drained frame");
            assert!(
                matches!(ended, TailEnd::Completed(Err(OperationError::Internal(_)))),
                "the parked subscribe did not fail on closed node permits: {ended:?}"
            );
            assert!(matches!(z_rx.recv().await, Some(OutboundMessage::Binary(b)) if b == [2]));
            let frames = query_frames(&mut z_rx, "parked");
            assert!(
                matches!(&frames[..], [Message::QueryResp(resp)]
                    if resp.payload.code.as_deref() == Some(QUERY_FAILED)),
                "the parked subscribe was not answered QUERY_FAILED: {frames:?}"
            );
            assert!(
                !fx.registry.is_reserved(LIVE_MAP, z, "parked"),
                "the failed subscribe left its reservation"
            );
        });
    }

    /// A disconnect during the scan frees the buffer and leaves no registration.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_disconnect_during_the_scan_frees_the_buffer() {
        let fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        let weak = Arc::downgrade(&fx.buffer());
        let Live {
            svc: _svc,
            registry,
            conns,
            s,
            s_rx,
            ..
        } = fx;
        drop(s_rx);
        conns.remove(s);
        registry.unregister_by_connection(s);
        let returned = release(hold, task).await;
        assert!(matches!(returned, OperationResponse::Empty));
        assert!(weak.upgrade().is_none(), "the buffer is freed");
        assert_eq!(registry.subscription_count(), 0);
        assert!(!registry.subscriptions.contains_key(LIVE_MAP));
    }

    /// An unsubscribe during the scan, then a resubscribe of the same id that
    /// completes before the scan does: the held subscribe sends nothing, the
    /// resubscribe's registration stays, and the held buffer is freed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unsubscribe_during_the_scan_sends_nothing_and_frees_the_buffer() {
        let mut fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        let weak = Arc::downgrade(&fx.buffer());
        Arc::clone(&fx.svc)
            .oneshot(query_unsubscribe(fx.s, LIVE_ID))
            .await
            .expect("unsubscribe");
        let again = subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None))
            .await
            .expect("resubscribe");
        assert!(matches!(again, OperationResponse::Empty));
        assert_eq!(query_frames(&mut fx.s_rx, LIVE_ID).len(), 1);
        let returned = release(hold, task).await;
        assert!(matches!(returned, OperationResponse::Empty));
        assert!(
            query_frames(&mut fx.s_rx, LIVE_ID).is_empty(),
            "the held subscribe sends no QUERY_RESP"
        );
        assert!(
            fx.registry
                .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
                .is_some(),
            "the resubscribe's registration stays"
        );
        assert!(weak.upgrade().is_none(), "the buffer is freed");
    }

    /// A subscribe cancelled during its scan, by its connection's token,
    /// leaves no registration.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_subscribe_leaves_no_registration() {
        let mut fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
        let answered = fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
        assert!(matches!(answered, Ok(OperationResponse::Empty)));
        hold.wait_reached().await;
        let weak = Arc::downgrade(&fx.buffer());
        fx.conns.get(fx.s).expect("s").cancel.cancel();
        assert!(matches!(end.ended().await, TailEnd::Cancelled));
        drop(hold);
        assert_eq!(fx.registry.subscription_count(), 0);
        fx.client(fx.w, put("k", v(1))).await;
        assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());
        assert!(weak.upgrade().is_none(), "the buffer is freed");
    }

    /// An LWW remove during the scan leaves the snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_lww_remove_during_the_scan_leaves_the_snapshot() {
        let mut fx = live();
        fx.client(fx.w, put("ka", v(1))).await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.client(fx.w, remove("ka")).await;
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(!rows.contains_key("ka"), "{rows:?}");
    }

    /// An OR op that turns a scanned LWW key into an OR slot during the scan
    /// leaves the snapshot: an OR slot is never a row.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_or_op_on_a_scanned_lww_key_during_the_scan_leaves_the_snapshot() {
        let mut fx = live();
        fx.client(fx.w, put("kb", v(1))).await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.client(fx.w, or_add("kb", v(2))).await;
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(!rows.contains_key("kb"), "{rows:?}");
    }

    /// OR ops on new keys during the scan add no row and send no update.
    #[tokio::test(flavor = "multi_thread")]
    async fn or_ops_on_a_new_key_during_the_scan_add_no_row() {
        let mut fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.client(fx.w, or_add("o1", v(1))).await;
        let tag = match fx.stored("o1").await {
            Some(RecordValue::OrMap { records, .. }) => records[0].tag.clone(),
            other => panic!("expected an OR slot, got {other:?}"),
        };
        fx.client(fx.w, or_remove("o1", tag)).await;
        fx.client(fx.w, or_add("o2", v(2))).await;
        release(hold, task).await;
        let (rows, after) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(
            !rows.contains_key("o1") && !rows.contains_key("o2"),
            "{rows:?}"
        );
        assert!(after.is_empty(), "no QUERY_UPDATE: {after:?}");
    }

    /// The subscriber's own write during the scan is in the snapshot; its
    /// later own write is sent to it live, like any write (TG-LIVE-001).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_subscribers_own_write_during_the_scan_is_in_the_snapshot() {
        let mut fx = live();
        fx.client(fx.w, put("kc", v(1))).await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.client(fx.w, put("kc", v(2))).await;
        fx.client(fx.s, put("kc", v(3))).await;
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.get("kc"), Some(&v(3)));
        fx.client(fx.s, put("kc", v(4))).await;
        let echo = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            matches!(
                echo.as_slice(),
                [Message::QueryUpdate { payload }]
                    if payload.key == "kc"
                        && payload.value == v(4)
                        && payload.change_type == ChangeEventType::UPDATE
            ),
            "the own write is echoed live: {echo:?}"
        );
    }

    /// A subscribed connection that writes is sent the `QUERY_UPDATE` of its
    /// own write, under its projection (TG-LIVE-001).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_writer_gets_its_own_live_delta() {
        let mut fx = live();
        fx.spawn_subscribe(Some(vec!["v".to_string()]))
            .await
            .expect("join")
            .expect("subscribe");
        let _ = query_frames(&mut fx.s_rx, LIVE_ID);
        let written = rmpv::Value::Map(vec![
            (rmpv::Value::from("v"), rmpv::Value::from(1)),
            (rmpv::Value::from("w"), rmpv::Value::from(2)),
        ]);
        fx.client(fx.s, put("k", written)).await;
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            matches!(
                frames.as_slice(),
                [Message::QueryUpdate { payload }]
                    if payload.key == "k"
                        && payload.value == v(1)
                        && payload.change_type == ChangeEventType::ENTER
            ),
            "the writer is sent its own projected ENTER: {frames:?}"
        );
    }

    /// W (`fx.s`, `LIVE_ID`) and O (`"qo"`) subscribed to `v asc, limit 3` on
    /// six rows `k1..k6` = 10..60, written by `fx.w` before either subscribes.
    /// Both windows seed the first three rows; a row a later write pushes out
    /// is retained for promotion. The tests only update these keys, and never
    /// move a row out of a window that retains no row to promote in its place,
    /// so no window needs a refill from the store (TODO-1005) and a fresh
    /// one-shot query is the oracle of both views.
    struct OwnWindow {
        fx: Live,
        o_rx: Rx,
        w_view: BTreeMap<String, rmpv::Value>,
        o_view: BTreeMap<String, rmpv::Value>,
    }

    async fn own_window() -> OwnWindow {
        let mut fx = live();
        for i in 1..=6 {
            fx.client(fx.w, put(&format!("k{i}"), v(i * 10))).await;
        }
        let (o, mut o_rx) = fx.conns.register(ConnectionKind::Client, &test_config());
        for (conn, query_id) in [(fx.s, LIVE_ID), (o.id, "qo")] {
            let mut op = fx.subscribe_op(query_id, LIVE_MAP, None);
            if let Operation::QuerySubscribe { ctx, payload } = &mut op {
                ctx.connection_id = Some(conn);
                payload.payload.query = by_v(3);
            }
            subscribe(&fx.svc, op).await.expect("subscribes");
        }
        let mut w_view = BTreeMap::new();
        apply_frames(&mut w_view, &query_frames(&mut fx.s_rx, LIVE_ID));
        let mut o_view = BTreeMap::new();
        apply_frames(&mut o_view, &query_frames(&mut o_rx, "qo"));
        let seeded: BTreeMap<_, _> = [("k1", 10), ("k2", 20), ("k3", 30)]
            .into_iter()
            .map(|(k, n)| (k.to_string(), v(n)))
            .collect();
        assert_eq!((&w_view, &o_view), (&seeded, &seeded));
        OwnWindow {
            fx,
            o_rx,
            w_view,
            o_view,
        }
    }

    impl OwnWindow {
        /// Applies `key = v(n)` as a client op of `conn` and returns the
        /// `QUERY_UPDATE`s W and O were sent for it, applied to their views.
        async fn write(
            &mut self,
            conn: ConnectionId,
            key: &str,
            n: i64,
        ) -> (Vec<QueryUpdatePayload>, Vec<QueryUpdatePayload>) {
            self.fx.client(conn, put(key, v(n))).await;
            let w = query_frames(&mut self.fx.s_rx, LIVE_ID);
            let o = query_frames(&mut self.o_rx, "qo");
            apply_frames(&mut self.w_view, &w);
            apply_frames(&mut self.o_view, &o);
            let updates = |frames: Vec<Message>| -> Vec<QueryUpdatePayload> {
                frames
                    .into_iter()
                    .map(|frame| match frame {
                        Message::QueryUpdate { payload } => payload,
                        other => panic!("only QUERY_UPDATEs follow the snapshot: {other:?}"),
                    })
                    .collect()
            };
            (updates(w), updates(o))
        }
    }

    /// `(change, key, value)` of each update, the query id left out.
    fn deltas(updates: &[QueryUpdatePayload]) -> Vec<(ChangeEventType, String, rmpv::Value)> {
        updates
            .iter()
            .map(|u| (u.change_type.clone(), u.key.clone(), u.value.clone()))
            .collect()
    }

    /// W's own write that enters its full window sends W the LEAVE of the row
    /// it displaced: W's window follows its own writes (TG-LIVE-001).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_own_write_entering_a_full_window_sends_the_writer_the_displacement() {
        let mut ow = own_window().await;
        let w_conn = ow.fx.s;
        let (w, o) = ow.write(w_conn, "k5", 15).await;
        assert!(
            deltas(&w).contains(&(ChangeEventType::LEAVE, "k3".to_string(), rmpv::Value::Nil)),
            "W is sent the displacement of k3: {w:?}"
        );
        assert_eq!(deltas(&w), deltas(&o), "W is sent what O is sent");
        assert_eq!(ow.w_view, ow.fx.fresh_rows(by_v(3)).await);
    }

    /// W's own write that leaves its window sends W the ENTER of the row
    /// promoted in its place (TG-LIVE-001).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_own_write_leaving_the_window_sends_the_writer_the_promotion() {
        let mut ow = own_window().await;
        // A foreign write pushes k3 out of both windows, which retain it.
        let foreign = ow.fx.w;
        ow.write(foreign, "k5", 15).await;
        let w_conn = ow.fx.s;
        let (w, o) = ow.write(w_conn, "k1", 100).await;
        assert!(
            deltas(&w).contains(&(ChangeEventType::ENTER, "k3".to_string(), v(30))),
            "W is sent the promotion of k3: {w:?}"
        );
        assert_eq!(deltas(&w), deltas(&o), "W is sent what O is sent");
        assert_eq!(ow.w_view, ow.fx.fresh_rows(by_v(3)).await);
    }

    /// After W's own writes, a foreign write sends W the deltas a window
    /// seeded from the same rows sends (O's), and both views end on what a
    /// fresh one-shot query returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_foreign_write_after_own_writes_gives_the_writer_the_fresh_windows_deltas() {
        let mut ow = own_window().await;
        let w_conn = ow.fx.s;
        // k5 enters and pushes k3 out; k2 then leaves and k3 is promoted back.
        ow.write(w_conn, "k5", 15).await;
        ow.write(w_conn, "k2", 35).await;
        // k2 re-enters O's window and pushes k3 out; to a window that missed
        // W's writes it would be an UPDATE of a row still in place.
        let foreign = ow.fx.w;
        let (w, o) = ow.write(foreign, "k2", 12).await;
        assert!(!o.is_empty(), "the foreign write changes O's window");
        assert_eq!(deltas(&w), deltas(&o), "W is sent what O is sent");
        let fresh = ow.fx.fresh_rows(by_v(3)).await;
        assert_eq!(ow.o_view, fresh, "O's view");
        assert_eq!(ow.w_view, fresh, "W's view");
    }

    /// `(change, key, stamp)` of each `QUERY_UPDATE` among `frames`.
    fn stamped(frames: Vec<Message>) -> Vec<(ChangeEventType, String, Option<Timestamp>)> {
        frames
            .into_iter()
            .map(|frame| match frame {
                Message::QueryUpdate { payload } => {
                    (payload.change_type, payload.key, payload.stamp)
                }
                other => panic!("only QUERY_UPDATEs follow the snapshot: {other:?}"),
            })
            .collect()
    }

    /// The raw `QUERY_UPDATE` frames of `query_id` waiting on `rx`, as pumped
    /// (`SERVER_EVENT`s and fillers skipped).
    fn raw_query_updates(rx: &mut Rx, query_id: &str) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else {
                continue;
            };
            if let Ok(Message::QueryUpdate { payload }) = rmp_serde::from_slice(bytes) {
                if payload.query_id == query_id {
                    frames.push(bytes.to_vec());
                }
            }
        }
        frames
    }

    /// Every delta of the written key carries the stamp of the LWW put that
    /// produced it, the one its `OP_ACK` carries (TG-LIVE-001, TG-LWW-002) —
    /// a null-valued put's LEAVE included; a promotion, a displacement and an
    /// id-less LWW remove's LEAVE carry none. An LWW remove with an id stamps
    /// its LEAVE with its `OP_ACK` stamp on the writer's own subscription
    /// only: an observer's frame stays unstamped, byte for byte what it was
    /// sent before, so in the observer's lagging stage the remove's LEAVE
    /// still cancels the unstamped promotion it follows.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn the_written_keys_deltas_carry_the_write_stamp() {
        let mut fx = live();
        fx.client(fx.w, put("k1", v(10))).await;
        fx.client(fx.w, put("k2", v(20))).await;
        fx.spawn_subscribe_query(by_v(2))
            .await
            .expect("join")
            .expect("subscribe");
        let _ = query_frames(&mut fx.s_rx, LIVE_ID);
        let (observer, mut o_rx) = fx.connect();
        let op = fx.subscribe_from(observer, "qo", LIVE_MAP, by_v(2));
        subscribe(&fx.svc, op).await.expect("O subscribes");
        let _ = query_frames(&mut o_rx, "qo");
        let conn = fx.s;

        let a = fx.client_acked(conn, put("k3", v(5)), "a").await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(
            frames.contains(&(ChangeEventType::ENTER, "k3".to_string(), Some(a.clone())))
                && frames.contains(&(ChangeEventType::LEAVE, "k2".to_string(), None)),
            "the ENTER is stamped, the displacement is not: {frames:?}"
        );

        let b = fx.client_acked(conn, put("k3", v(15)), "b").await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(
            frames,
            [(ChangeEventType::UPDATE, "k3".to_string(), Some(b))]
        );

        let c = fx.client_acked(conn, put("k3", v(40)), "c").await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(
            frames.contains(&(ChangeEventType::LEAVE, "k3".to_string(), Some(c.clone())))
                && frames.contains(&(ChangeEventType::ENTER, "k2".to_string(), None)),
            "the LEAVE is stamped, the promotion is not: {frames:?}"
        );

        let null_put = ClientOp {
            record: Some(Some(LWWRecord {
                value: None,
                timestamp: make_timestamp(),
                ttl_ms: None,
            })),
            ..put("k1", v(0))
        };
        let d = fx.client_acked(conn, null_put, "d").await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(
            frames.contains(&(ChangeEventType::LEAVE, "k1".to_string(), Some(d)))
                && frames
                    .iter()
                    .all(|(_, key, stamp)| key == "k1" || stamp.is_none()),
            "a null-valued put's LEAVE is stamped, nothing else is: {frames:?}"
        );
        let _ = query_frames(&mut o_rx, "qo");

        // The window shows k2 and k3; the writer removes k2 under an id.
        let e_stamp = fx.client_acked(conn, remove("k2"), "e").await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(
            frames,
            [(ChangeEventType::LEAVE, "k2".to_string(), Some(e_stamp))],
            "the writer's own remove is stamped on its own subscription"
        );
        assert_eq!(
            raw_query_updates(&mut o_rx, "qo"),
            [crate::network::connection::encode_query_update(
                "qo",
                "k2",
                ENCODED_NIL,
                &ChangeEventType::LEAVE,
                None,
            )],
            "the observer is sent the unstamped LEAVE, byte for byte"
        );

        // kb and kc fill the window and push k3 out, retained for promotion.
        fx.client(fx.w, put("kb", v(30))).await;
        fx.client(fx.w, put("kc", v(35))).await;
        let _ = query_frames(&mut fx.s_rx, LIVE_ID);
        let _ = query_frames(&mut o_rx, "qo");
        let o_handle = fx.conns.get(observer).expect("O registered");
        fill_queue(&o_handle);

        // The writer's id-less remove of kb promotes k3, unstamped everywhere.
        fx.client(conn, remove("kb")).await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(
            frames.contains(&(ChangeEventType::LEAVE, "kb".to_string(), None))
                && frames.contains(&(ChangeEventType::ENTER, "k3".to_string(), None))
                && frames.iter().all(|(_, _, stamp)| stamp.is_none()),
            "an id-less remove and its promotion carry no stamp: {frames:?}"
        );

        // The writer's remove of k3 under an id: stamped for the writer; in
        // O's stage its unstamped LEAVE cancels the staged promotion.
        let f_stamp = fx.client_acked(conn, remove("k3"), "f").await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(
            frames,
            [(ChangeEventType::LEAVE, "k3".to_string(), Some(f_stamp))],
            "the writer is sent its stamped LEAVE"
        );
        while o_rx.try_recv().is_ok() {}
        o_handle.pump();
        let o_frames = stamped(query_frames(&mut o_rx, "qo"));
        assert_eq!(
            o_frames,
            [(ChangeEventType::LEAVE, "kb".to_string(), None)],
            "O is sent nothing of k3: its promotion and the remove cancel"
        );
    }

    /// An own OR op confirms nothing: its LEAVE of a key that held an LWW row
    /// carries no stamp, and an own OR op on a key the writer's query does not
    /// show sends it nothing (TG-LIVE-008 Not claimed; OR entries are not
    /// rows).
    #[tokio::test(flavor = "multi_thread")]
    async fn an_own_or_op_confirms_nothing() {
        let mut fx = live();
        fx.client(fx.w, put("k1", v(1))).await;
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = query_frames(&mut fx.s_rx, LIVE_ID);
        let conn = fx.s;

        fx.client_queued(
            conn,
            ClientOp {
                id: Some("a".to_string()),
                ..or_add("k1", v(2))
            },
        )
        .await;
        fx.registry.fence_lanes().await;
        let frames = stamped(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(
            frames,
            [(ChangeEventType::LEAVE, "k1".to_string(), None)],
            "the OR op's LEAVE of the LWW row carries no stamp"
        );

        fx.client_queued(
            conn,
            ClientOp {
                id: Some("b".to_string()),
                ..or_add("o1", v(3))
            },
        )
        .await;
        let tag = match fx.stored("o1").await {
            Some(RecordValue::OrMap { records, .. }) => records[0].tag.clone(),
            other => panic!("expected an OR slot, got {other:?}"),
        };
        fx.client_queued(
            conn,
            ClientOp {
                id: Some("c".to_string()),
                ..or_remove("o1", tag)
            },
        )
        .await;
        fx.registry.fence_lanes().await;
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            frames.is_empty(),
            "an own OR op on a key the query does not show sends nothing: {frames:?}"
        );
    }

    /// A write right after `register`, before the scan, is captured: no update
    /// precedes the snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_right_after_register_is_captured() {
        let mut fx = live();
        let mut hold = fx.svc.test_hold_after_register(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.client(fx.w, put("kd", v(1))).await;
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.get("kd"), Some(&v(1)));
    }

    /// A captured value that expires before the fold is not folded (TG-TTL-001).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_value_that_expires_before_the_fold_is_not_folded() {
        let wall = make_timestamp().millis;
        let clock = Arc::new(ManualClock::new(wall));
        let factory = Arc::new(
            RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            )
            .with_clock(Arc::clone(&clock) as _),
        );
        let mut fx = live_over(factory, test_config().outbound_channel_capacity);
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        let mut op = put("ke", v(1));
        if let Some(Some(record)) = op.record.as_mut() {
            record.ttl_ms = Some(1000);
        }
        fx.client(fx.w, op).await;
        let Some(RecordValue::Lww {
            timestamp, ttl_ms, ..
        }) = fx.stored("ke").await
        else {
            panic!("ke is stored");
        };
        assert_eq!(ttl_ms, Some(1000));
        clock.set(timestamp.millis + 1001);
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(!rows.contains_key("ke"), "{rows:?}");
    }

    /// The first `limit` rows by `v`.
    fn by_v(limit: u32) -> Query {
        use topgun_core::messages::base::{SortDirection, SortField};
        Query {
            sort: Some(vec![SortField {
                field: "v".to_string(),
                direction: SortDirection::Asc,
            }]),
            limit: Some(limit),
            ..Query::default()
        }
    }

    /// Applies the `QUERY_UPDATE`s among `frames` to `rows` as the client does.
    fn apply_updates(rows: &mut BTreeMap<String, rmpv::Value>, frames: Vec<Message>) {
        for frame in frames {
            if let Message::QueryUpdate { payload } = frame {
                match payload.change_type {
                    ChangeEventType::ENTER | ChangeEventType::UPDATE => {
                        rows.insert(payload.key, payload.value);
                    }
                    ChangeEventType::LEAVE => {
                        rows.remove(&payload.key);
                    }
                }
            }
        }
    }

    /// Writes `a`..`d` = 1..4 and returns [`by_v`]`(2)` from the cursor a
    /// one-shot of its first page hands out: the page `c`, `d`.
    async fn second_page(fx: &Live) -> Query {
        for (key, n) in [("a", 1), ("b", 2), ("c", 3), ("d", 4)] {
            fx.client(fx.w, put(key, v(n))).await;
        }
        let mut query = by_v(2);
        query.cursor = fx.fresh(by_v(2)).await.next_cursor;
        assert!(query.cursor.is_some(), "the first page hands out a cursor");
        query
    }

    /// A captured put that enters a full page pushes its last row out: the
    /// snapshot says more rows follow and hands out the cursor a fresh one-shot
    /// query hands out, so paging on skips no row.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_put_into_a_full_page_moves_its_cursor() {
        let mut fx = live();
        for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
            fx.client(fx.w, put(key, v(n))).await;
        }
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(by_v(3));
        hold.wait_reached().await;
        fx.client(fx.w, put("x", v(0))).await;
        release(hold, task).await;
        let Some(Message::QueryResp(snapshot)) =
            query_frames(&mut fx.s_rx, LIVE_ID).into_iter().next()
        else {
            panic!("a snapshot");
        };
        let fresh = fx.fresh(by_v(3)).await;
        let keys = |page: &QueryRespPayload| {
            page.results
                .iter()
                .map(|e| e.key.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&snapshot.payload), ["x", "a", "b"]);
        assert_eq!(keys(&snapshot.payload), keys(&fresh));
        assert_eq!(snapshot.payload.has_more, Some(true));
        assert_eq!(fresh.has_more, Some(true));
        let position = |cursor: Option<&String>| {
            let cursor = decode_cursor(cursor.expect("a next cursor")).expect("decodes");
            (
                cursor.last_key,
                format!("{:?}", cursor.sort_values),
                cursor.predicate_hash,
                cursor.sort_hash,
            )
        };
        assert_eq!(
            position(snapshot.payload.next_cursor.as_ref()),
            position(fresh.next_cursor.as_ref())
        );
    }

    /// A live write of a record already expired on the store clock
    /// (TG-TTL-001) is not sent, as a fresh one-shot query leaves it out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_write_of_an_expired_record_is_not_sent() {
        let mut fx = live();
        let subscribed = fx.spawn_subscribe(None).await;
        assert!(matches!(subscribed, Ok(Ok(OperationResponse::Empty))));
        let (mut rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        // Stamped in 2023 with a one-second TTL: expired on the system clock.
        fx.trusted_record("x", v(1), make_timestamp(), Some(1000))
            .await;
        apply_updates(&mut rows, query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(rows, fx.fresh_rows(Query::default()).await);
    }

    /// A captured put past a full page changes none of its rows, but more rows
    /// now follow it: the snapshot says so and hands out the cursor a fresh
    /// one-shot query hands out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_put_past_a_full_page_raises_has_more() {
        let mut fx = live();
        for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
            fx.client(fx.w, put(key, v(n))).await;
        }
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(by_v(3));
        hold.wait_reached().await;
        fx.client(fx.w, put("d", v(4))).await;
        release(hold, task).await;
        let Some(Message::QueryResp(snapshot)) =
            query_frames(&mut fx.s_rx, LIVE_ID).into_iter().next()
        else {
            panic!("a snapshot");
        };
        let fresh = fx.fresh(by_v(3)).await;
        assert_eq!(snapshot.payload.has_more, Some(true));
        assert_eq!(fresh.has_more, Some(true));
        let last_key = |cursor: Option<&String>| {
            decode_cursor(cursor.expect("a next cursor"))
                .expect("decodes")
                .last_key
        };
        assert_eq!(
            last_key(snapshot.payload.next_cursor.as_ref()),
            last_key(fresh.next_cursor.as_ref())
        );
    }

    // ---------------------------------------------------------------------------
    // TG-QRY-001: a query returns every matching row up to max_query_records
    // ---------------------------------------------------------------------------

    /// `k{i:05}`, the key of seeded row `i`.
    fn row_key(i: usize) -> String {
        format!("k{i:05}")
    }

    /// Stores `n` rows `k{i:05}` = `{"v": i}` straight into the live map.
    async fn seed_rows(fx: &Live, n: usize) {
        for i in 0..n {
            let value = make_value_map(vec![("v", Value::Int(i64::try_from(i).unwrap()))]);
            put_lww(
                &fx.factory,
                LIVE_MAP,
                &row_key(i),
                value,
                make_timestamp(),
                None,
            )
            .await;
        }
    }

    /// The `v` field of a result row.
    fn row_v(value: &rmpv::Value) -> Option<i64> {
        let rmpv::Value::Map(pairs) = value else {
            return None;
        };
        pairs
            .iter()
            .find(|(k, _)| k.as_str() == Some("v"))
            .and_then(|(_, v)| v.as_i64())
    }

    /// `sort: [v asc]`, with `limit`.
    fn sort_v(limit: Option<u32>) -> Query {
        Query { limit, ..by_v(0) }
    }

    /// The page `svc` answers to `query` under `query_id`: a one-shot answers
    /// on the response path, a live subscribe sends its snapshot to `s`.
    async fn ask(
        svc: &Arc<QueryService>,
        s: ConnectionId,
        s_rx: &mut Rx,
        query_id: &str,
        query: Query,
        snapshot_only: bool,
    ) -> QueryRespPayload {
        let op = Operation::QuerySubscribe {
            ctx: make_ctx(Some(s)),
            payload: QuerySubMessage {
                payload: QuerySubPayload {
                    query_id: query_id.to_string(),
                    map_name: LIVE_MAP.to_string(),
                    query,
                    fields: None,
                    snapshot_only,
                },
            },
        };
        let response = subscribe(svc, op).await.expect("subscribe");
        if snapshot_only {
            let OperationResponse::Message(msg) = response else {
                panic!("a one-shot answers with its QUERY_RESP: {response:?}");
            };
            assert_eq!(
                query_frames(s_rx, query_id).len(),
                1,
                "its task also sends it to the connection"
            );
            let Message::QueryResp(resp) = *msg else {
                panic!("a QUERY_RESP");
            };
            resp.payload
        } else {
            assert!(
                matches!(response, OperationResponse::Empty),
                "a live subscribe answers on its connection: {response:?}"
            );
            match query_frames(s_rx, query_id).into_iter().next() {
                Some(Message::QueryResp(resp)) => resp.payload,
                other => panic!("the first frame of {query_id} is not its snapshot: {other:?}"),
            }
        }
    }

    /// What is wrong with `page` as the whole of `0..n`, in ascending `v` when
    /// `sorted`: one line per defect, empty when the page is right.
    fn whole_result_defects(page: &QueryRespPayload, n: usize, sorted: bool) -> Vec<String> {
        let mut defects = Vec::new();
        if page.results.len() != n {
            defects.push(format!("{} rows, not {n}", page.results.len()));
        }
        let keys: std::collections::BTreeSet<&str> =
            page.results.iter().map(|e| e.key.as_str()).collect();
        let every: Vec<String> = (0..n).map(row_key).collect();
        if keys
            != every
                .iter()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>()
        {
            defects.push(format!(
                "the key set is not every key ({} distinct)",
                keys.len()
            ));
        }
        if page.has_more.is_some() {
            defects.push(format!("has_more is {:?}", page.has_more));
        }
        if page.next_cursor.is_some() {
            defects.push("a next_cursor".to_string());
        }
        if sorted {
            let vs: Vec<Option<i64>> = page.results.iter().map(|e| row_v(&e.value)).collect();
            if vs.windows(2).any(|w| w[0] >= w[1]) || vs.iter().any(Option::is_none) {
                defects.push("rows not in ascending v".to_string());
            }
        }
        defects
    }

    /// Every query shape and mode over `n` rows returns all `n` rows, and
    /// says no more follow; a sorted page of 4096 returns the first rows and
    /// says, with a cursor, whether more follow.
    async fn every_row_at(n: usize) {
        let mut fx = live();
        seed_rows(&fx, n).await;
        let mut failures = Vec::new();
        for sorted in [false, true] {
            for snapshot_only in [true, false] {
                let case = format!("n={n} sorted={sorted} one_shot={snapshot_only}");
                let query = if sorted {
                    sort_v(None)
                } else {
                    Query::default()
                };
                let svc = Arc::clone(&fx.svc);
                let page = ask(&svc, fx.s, &mut fx.s_rx, &case, query, snapshot_only).await;
                for defect in whole_result_defects(&page, n, sorted) {
                    failures.push(format!("{case}: {defect}"));
                }
            }
        }
        let page_len = n.min(4096);
        let more = n > 4096;
        for snapshot_only in [true, false] {
            let case = format!("n={n} sorted limit=4096 one_shot={snapshot_only}");
            let svc = Arc::clone(&fx.svc);
            let page = ask(
                &svc,
                fx.s,
                &mut fx.s_rx,
                &case,
                sort_v(Some(4096)),
                snapshot_only,
            )
            .await;
            let keys: Vec<String> = page.results.iter().map(|e| e.key.clone()).collect();
            if keys != (0..page_len).map(row_key).collect::<Vec<_>>() {
                failures.push(format!("{case}: not the first {page_len} rows in order"));
            }
            if page.has_more != more.then_some(true) {
                failures.push(format!("{case}: has_more {:?}", page.has_more));
            }
            if page.next_cursor.is_some() != more {
                failures.push(format!("{case}: next_cursor {:?}", page.next_cursor));
            }
        }
        assert!(failures.is_empty(), "failing cases: {failures:#?}");
    }

    #[tokio::test]
    async fn tg_qry_001_every_row_at_4096() {
        every_row_at(4096).await;
    }

    #[tokio::test]
    async fn tg_qry_001_every_row_at_4097() {
        every_row_at(4097).await;
    }

    #[tokio::test]
    async fn tg_qry_001_every_row_at_10000() {
        every_row_at(10_000).await;
    }

    /// A one-shot GROUP BY over 4097 groups returns every group with its full
    /// count.
    #[tokio::test]
    async fn tg_qry_001_a_group_by_returns_every_group() {
        let mut fx = live();
        for i in 0..8194_i64 {
            let value = make_value_map(vec![("v", Value::Int(i)), ("g", Value::Int(i / 2))]);
            put_lww(
                &fx.factory,
                LIVE_MAP,
                &format!("k{i:05}"),
                value,
                make_timestamp(),
                None,
            )
            .await;
        }
        let query = Query {
            group_by: Some(vec!["g".to_string()]),
            ..Query::default()
        };
        let svc = Arc::clone(&fx.svc);
        let page = ask(&svc, fx.s, &mut fx.s_rx, "group-by", query, true).await;
        assert_eq!(page.results.len(), 4097, "one row per group");
        let field = |value: &rmpv::Value, name: &str| {
            let rmpv::Value::Map(pairs) = value else {
                panic!("a group row is a map: {value:?}");
            };
            pairs
                .iter()
                .find(|(k, _)| k.as_str() == Some(name))
                .and_then(|(_, v)| v.as_i64())
                .unwrap_or_else(|| panic!("{name} missing in {value:?}"))
        };
        let groups: std::collections::BTreeSet<i64> =
            page.results.iter().map(|e| field(&e.value, "g")).collect();
        assert_eq!(groups, (0..4097).collect(), "every group, once");
        for e in &page.results {
            assert_eq!(field(&e.value, "__count"), 2, "{:?}", e.value);
        }
        assert_eq!(page.has_more, None);
    }

    /// A sorted page of 5000 over 10 000 rows says more follow and hands out a
    /// cursor, and the next page completes the result: every row once, in
    /// order. An unsorted page of 5000 says more follow and has no cursor.
    #[tokio::test]
    async fn tg_qry_001_a_cursor_pages_through_every_row() {
        let mut fx = live();
        seed_rows(&fx, 10_000).await;
        let every: Vec<String> = (0..10_000).map(row_key).collect();
        let svc = Arc::clone(&fx.svc);
        let mut failures = Vec::new();
        for predicate in [false, true] {
            for snapshot_only in [true, false] {
                let case = format!("predicate={predicate} one_shot={snapshot_only}");
                let mut query = sort_v(Some(5000));
                if predicate {
                    query.predicate = Some(PredicateNode {
                        op: PredicateOp::Gte,
                        attribute: Some("v".to_string()),
                        value: Some(rmpv::Value::from(0)),
                        ..Default::default()
                    });
                }
                let first = ask(
                    &svc,
                    fx.s,
                    &mut fx.s_rx,
                    &format!("{case} page 1"),
                    query.clone(),
                    snapshot_only,
                )
                .await;
                if first.results.len() != 5000 {
                    failures.push(format!("{case}: page 1 has {} rows", first.results.len()));
                }
                if first.has_more != Some(true) {
                    failures.push(format!("{case}: page 1 has_more {:?}", first.has_more));
                }
                let Some(cursor) = first.next_cursor.clone() else {
                    failures.push(format!("{case}: page 1 has no cursor"));
                    continue;
                };
                query.cursor = Some(cursor);
                let second = ask(
                    &svc,
                    fx.s,
                    &mut fx.s_rx,
                    &format!("{case} page 2"),
                    query,
                    snapshot_only,
                )
                .await;
                if second.results.len() != 5000 {
                    failures.push(format!("{case}: page 2 has {} rows", second.results.len()));
                }
                if second.has_more == Some(true) {
                    failures.push(format!("{case}: page 2 has_more"));
                }
                if second.next_cursor.is_some() {
                    failures.push(format!("{case}: page 2 has a cursor"));
                }
                let keys: Vec<String> = first
                    .results
                    .iter()
                    .chain(&second.results)
                    .map(|e| e.key.clone())
                    .collect();
                if keys != every {
                    failures.push(format!(
                        "{case}: the pages are not every row once, in order"
                    ));
                }
            }
        }

        let case = "unsorted one_shot";
        let query = Query {
            limit: Some(5000),
            ..Query::default()
        };
        let page = ask(&svc, fx.s, &mut fx.s_rx, case, query, true).await;
        let keys: std::collections::BTreeSet<&str> =
            page.results.iter().map(|e| e.key.as_str()).collect();
        if page.results.len() != 5000 || keys.len() != 5000 {
            failures.push(format!(
                "{case}: {} rows, {} distinct",
                page.results.len(),
                keys.len()
            ));
        }
        if !keys
            .iter()
            .all(|k| every.binary_search(&(*k).to_string()).is_ok())
        {
            failures.push(format!("{case}: a key not in the map"));
        }
        if page.has_more != Some(true) {
            failures.push(format!("{case}: has_more {:?}", page.has_more));
        }
        if page.next_cursor.is_some() {
            failures.push(format!("{case}: a cursor without a sort"));
        }
        assert!(failures.is_empty(), "failing cases: {failures:#?}");
    }

    /// Above `max_query_records` the answer is clamped to it and says more
    /// follow; a sorted, limited page clamped so pages on to the rest.
    #[tokio::test]
    async fn tg_qry_001_the_clamp_says_has_more() {
        let mut fx = live();
        seed_rows(&fx, 10_000).await;
        let clamped = Arc::new(QueryService::new(
            Arc::clone(&fx.registry),
            Arc::clone(&fx.factory),
            Arc::clone(&fx.conns),
            5000,
            None,
            #[cfg(feature = "datafusion")]
            None,
        ));
        let every: Vec<String> = (0..10_000).map(row_key).collect();

        let mut failures = Vec::new();

        // (a) unsorted, no limit.
        let page = ask(&clamped, fx.s, &mut fx.s_rx, "a", Query::default(), true).await;
        let keys: std::collections::BTreeSet<&str> =
            page.results.iter().map(|e| e.key.as_str()).collect();
        if page.results.len() != 5000 || keys.len() != 5000 {
            failures.push(format!(
                "(a): {} rows, {} distinct, not 5000",
                page.results.len(),
                keys.len()
            ));
        }
        if !keys
            .iter()
            .all(|k| every.binary_search(&(*k).to_string()).is_ok())
        {
            failures.push("(a): a key not in the map".to_string());
        }
        if page.has_more != Some(true) {
            failures.push(format!("(a): has_more {:?}", page.has_more));
        }

        // (b) sorted, limit 8000.
        let mut query = sort_v(Some(8000));
        let first = ask(&clamped, fx.s, &mut fx.s_rx, "b1", query.clone(), true).await;
        let first_keys: Vec<String> = first.results.iter().map(|e| e.key.clone()).collect();
        if first_keys != every[..5000] {
            failures.push(format!(
                "(b): page 1 is not k00000..k04999 ({} rows)",
                first_keys.len()
            ));
        }
        if first.has_more != Some(true) {
            failures.push(format!("(b): page 1 has_more {:?}", first.has_more));
        }
        if let Some(cursor) = first.next_cursor {
            query.cursor = Some(cursor);
            let second = ask(&clamped, fx.s, &mut fx.s_rx, "b2", query, true).await;
            let second_keys: Vec<String> = second.results.iter().map(|e| e.key.clone()).collect();
            if second_keys != every[5000..] {
                failures.push(format!(
                    "(b): page 2 is not k05000..k09999 ({} rows)",
                    second_keys.len()
                ));
            }
            if second.has_more == Some(true) {
                failures.push("(b): page 2 has_more".to_string());
            }
        } else {
            failures.push("(b): page 1 has no cursor".to_string());
        }
        assert!(failures.is_empty(), "failing cases: {failures:#?}");
    }

    /// The window of an unlimited live subscription over 10 000 rows holds all
    /// of them: a write to any 4097 of them is an UPDATE, never an ENTER.
    #[tokio::test]
    async fn tg_qry_001_the_live_window_holds_every_row() {
        // Each write sends S a SERVER_EVENT and a QUERY_UPDATE: four times the
        // 8194 frames keeps the slow-consumer threshold from cancelling it.
        let mut fx = live_over(make_factory(), 32_768);
        seed_rows(&fx, 10_000).await;
        let svc = Arc::clone(&fx.svc);
        let snapshot = ask(&svc, fx.s, &mut fx.s_rx, LIVE_ID, Query::default(), false).await;
        assert_eq!(snapshot.results.len(), 10_000, "the snapshot");
        for i in 0..=4096 {
            fx.client(
                fx.w,
                put(&row_key(i), v(i64::try_from(i).unwrap() + 10_000)),
            )
            .await;
        }
        let updates: Vec<ChangeEventType> = query_frames(&mut fx.s_rx, LIVE_ID)
            .into_iter()
            .filter_map(|frame| match frame {
                Message::QueryUpdate { payload } => Some(payload.change_type),
                _ => None,
            })
            .collect();
        assert_eq!(updates.len(), 4097, "one update per write");
        let enters = updates
            .iter()
            .filter(|t| !matches!(t, ChangeEventType::UPDATE))
            .count();
        assert_eq!(enters, 0, "every write updates a row of the window");
    }

    /// A write captured during the scan of a 5000-row page over 10 000 rows
    /// enters it at the front and pushes its last row out: the page keeps
    /// 5000 rows, says more follow, and its cursor is after its new last row.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_qry_001_a_captured_write_repaginates_a_large_page() {
        let mut fx = live();
        seed_rows(&fx, 10_000).await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(by_v(5000));
        hold.wait_reached().await;
        fx.client(fx.w, put("knew", v(-1))).await;
        release(hold, task).await;
        let Some(Message::QueryResp(snapshot)) =
            query_frames(&mut fx.s_rx, LIVE_ID).into_iter().next()
        else {
            panic!("a snapshot");
        };
        let keys: Vec<String> = snapshot
            .payload
            .results
            .iter()
            .map(|e| e.key.clone())
            .collect();
        let expected: Vec<String> = std::iter::once("knew".to_string())
            .chain((0..4999).map(row_key))
            .collect();
        assert_eq!(keys.len(), 5000, "the page keeps 5000 rows");
        assert!(keys == expected, "knew, then k00000..k04998");
        assert_eq!(snapshot.payload.has_more, Some(true));
        let cursor = decode_cursor(snapshot.payload.next_cursor.as_ref().expect("a cursor"))
            .expect("decodes");
        assert_eq!(cursor.last_key, "k04998");
    }

    /// A write that sorts before the page's cursor takes no slot of the page:
    /// the page keeps its rows, and a later write after the cursor enters it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_before_the_cursor_takes_no_slot_of_the_page() {
        let mut fx = live();
        let mut query = second_page(&fx).await;
        query.limit = Some(3);
        let subscribed = fx.spawn_subscribe_query(query.clone()).await;
        assert!(matches!(subscribed, Ok(Ok(OperationResponse::Empty))));
        let (mut rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["c", "d"]);
        fx.client(fx.w, put("x", v(0))).await;
        fx.client(fx.w, put("y", v(5))).await;
        apply_updates(&mut rows, query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["c", "d", "y"]);
        assert_eq!(rows, fx.fresh_rows(query).await);
    }

    /// On a full page, a write before the cursor pushes no row of the page
    /// out: the page keeps its rows, as a fresh one-shot query shows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_before_the_cursor_pushes_no_row_off_a_full_page() {
        let mut fx = live();
        let query = second_page(&fx).await;
        let subscribed = fx.spawn_subscribe_query(query.clone()).await;
        assert!(matches!(subscribed, Ok(Ok(OperationResponse::Empty))));
        let (mut rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["c", "d"]);
        fx.client(fx.w, put("x", v(0))).await;
        apply_updates(&mut rows, query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["c", "d"]);
        assert_eq!(rows, fx.fresh_rows(query).await);
    }

    /// A live LEAVE of a projected subscription carries no value, whether the
    /// row was removed or pushed out of the window.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_projected_live_leave_carries_no_value() {
        let mut fx = live();
        for (key, n) in [("a", 1), ("b", 2)] {
            fx.client(fx.w, put(key, v(n))).await;
        }
        let mut op = fx.subscribe_op(LIVE_ID, LIVE_MAP, Some(vec!["v".to_string()]));
        if let Operation::QuerySubscribe { payload, .. } = &mut op {
            payload.payload.query = by_v(2);
        }
        let subscribed = subscribe(&fx.svc, op).await;
        assert!(matches!(subscribed, Ok(OperationResponse::Empty)));
        let _ = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        fx.client(fx.w, put("x", v(0))).await;
        fx.client(fx.w, remove("a")).await;
        let leaves: Vec<(String, rmpv::Value)> = query_frames(&mut fx.s_rx, LIVE_ID)
            .into_iter()
            .filter_map(|frame| match frame {
                Message::QueryUpdate { payload }
                    if payload.change_type == ChangeEventType::LEAVE =>
                {
                    Some((payload.key, payload.value))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            leaves,
            [
                ("b".to_string(), rmpv::Value::Nil),
                ("a".to_string(), rmpv::Value::Nil)
            ]
        );
    }

    /// A live subscribe whose cursor does not decode is refused before
    /// anything is registered, as a one-shot query with it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cursor_that_does_not_decode_is_refused_at_subscribe() {
        let fx = live();
        let mut query = by_v(2);
        query.cursor = Some("not a cursor".to_string());
        let returned = fx.spawn_subscribe_query(query.clone()).await.expect("join");
        assert!(returned.is_err(), "{returned:?}");
        assert_eq!(fx.registry.subscription_count(), 0);
        let mut op = fx.subscribe_op("fresh", LIVE_MAP, None);
        if let Operation::QuerySubscribe { payload, .. } = &mut op {
            payload.payload.query = query;
            payload.payload.snapshot_only = true;
        }
        assert!(subscribe(&fx.svc, op).await.is_err());
    }

    /// A live update that moves a row of the page before its cursor takes the
    /// row off the subscriber.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_update_to_before_the_cursor_leaves_the_page() {
        let mut fx = live();
        let query = second_page(&fx).await;
        let subscribed = fx.spawn_subscribe_query(query.clone()).await;
        assert!(matches!(subscribed, Ok(Ok(OperationResponse::Empty))));
        let (mut rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["c", "d"]);
        fx.client(fx.w, put("c", v(0))).await;
        apply_updates(&mut rows, query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["d"]);
        assert_eq!(rows, fx.fresh_rows(query).await);
    }

    /// A captured update that moves a row of the page before its cursor takes
    /// the row out of the snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_update_to_before_the_cursor_leaves_the_snapshot() {
        let mut fx = live();
        let query = second_page(&fx).await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(query.clone());
        hold.wait_reached().await;
        fx.client(fx.w, put("c", v(0))).await;
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["d"]);
        assert_eq!(rows, fx.fresh_rows(query).await);
    }

    /// Subscribes to [`by_v`]`(3)` over `a`=1, `b`=2, `c`=3, makes the `captured`
    /// writes during the scan, and returns the snapshot rows and the rows of a
    /// fresh one-shot query made after it.
    async fn top3_fold(
        captured: Vec<ClientOp>,
    ) -> (BTreeMap<String, rmpv::Value>, BTreeMap<String, rmpv::Value>) {
        let mut fx = live();
        for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
            fx.client(fx.w, put(key, v(n))).await;
        }
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(by_v(3));
        hold.wait_reached().await;
        for op in captured {
            fx.client(fx.w, op).await;
        }
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        (rows, fx.fresh_rows(by_v(3)).await)
    }

    /// A captured remove of a row in the window takes it out of the snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_remove_of_a_windowed_row_leaves_the_snapshot() {
        let (rows, fresh) = top3_fold(vec![remove("b")]).await;
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["a", "c"]);
        assert_eq!(rows, fresh);
    }

    /// A captured put that enters the window pushes its last row out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_put_that_enters_the_window_pushes_the_last_row_out() {
        let (rows, fresh) = top3_fold(vec![put("x", v(0))]).await;
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["a", "b", "x"]);
        assert_eq!(rows, fresh);
    }

    /// A captured put that sorts a windowed row past the limit takes it out,
    /// and the row it had pushed out comes back.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_put_that_leaves_the_window_promotes_the_retained_row() {
        let (rows, fresh) = top3_fold(vec![put("x", v(0)), put("a", v(9))]).await;
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["b", "c", "x"]);
        assert_eq!(rows, fresh);
    }

    /// A captured put into the window that expires before the fold is left
    /// out, and the row it would have pushed out stays (TG-TTL-001).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_captured_put_into_the_window_that_expires_before_the_fold_is_left_out() {
        let clock = Arc::new(ManualClock::new(make_timestamp().millis));
        let factory = Arc::new(
            RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            )
            .with_clock(Arc::clone(&clock) as _),
        );
        let mut fx = live_over(factory, test_config().outbound_channel_capacity);
        for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
            fx.client(fx.w, put(key, v(n))).await;
        }
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(by_v(3));
        hold.wait_reached().await;
        let mut op = put("x", v(0));
        if let Some(Some(record)) = op.record.as_mut() {
            record.ttl_ms = Some(1000);
        }
        fx.client(fx.w, op).await;
        let Some(RecordValue::Lww { timestamp, .. }) = fx.stored("x").await else {
            panic!("x is stored");
        };
        clock.set(timestamp.millis + 1001);
        release(hold, task).await;
        let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(rows, fx.fresh_rows(by_v(3)).await);
    }

    // ---- The map's index, as its changes and its deliveries meet (TG-LIVE-005) ----

    /// A registry with two connections, whose live queries select every row.
    struct TwoConnections {
        registry: Arc<QueryRegistry>,
        conns: Arc<ConnectionRegistry>,
        a: ConnectionId,
        a_rx: tokio::sync::mpsc::Receiver<OutboundMessage>,
        b: ConnectionId,
        b_rx: tokio::sync::mpsc::Receiver<OutboundMessage>,
        writes: usize,
    }

    impl TwoConnections {
        fn new() -> Self {
            let conns = Arc::new(ConnectionRegistry::new());
            let config = crate::network::ConnectionConfig::default();
            let (a, a_rx) = conns.register(ConnectionKind::Client, &config);
            let (b, b_rx) = conns.register(ConnectionKind::Client, &config);
            Self {
                registry: Arc::new(QueryRegistry::new()),
                conns,
                a: a.id,
                a_rx,
                b: b.id,
                b_rx,
                writes: 0,
            }
        }

        /// Registers `id` on `map` and returns its buffer.
        fn register(&self, conn: ConnectionId, id: &str, map: &str) -> Arc<DeltaBuffer> {
            let buffer = inactive_buffer();
            self.registry.register(all_rows(conn, id, map, &buffer));
            buffer
        }

        fn index(&self, map: &str) -> Arc<MapIndex> {
            self.registry.index(map).expect("subscribed")
        }

        /// Caches the map's connection set.
        fn warm(&self, map: &str) -> Arc<Subscribers> {
            let set = self.registry.subscribers(map);
            assert!(self.index(map).conns_cached());
            set
        }

        /// Delivers a write of a fresh key of `map` and returns the query ids
        /// each connection received it for, sorted.
        fn deliver(&mut self, map: &str) -> (Vec<String>, Vec<String>) {
            self.writes += 1;
            let key = format!("k{}", self.writes);
            let record = LWWRecord {
                value: Some(rmpv::Value::from(1)),
                timestamp: topgun_core::Timestamp {
                    millis: 1,
                    counter: 0,
                    node_id: "n".to_string(),
                },
                ttl_ms: None,
            };
            self.registry
                .deliver_mutation(&self.conns, map, &key, Some(&record), None, || 0);
            let ids = |rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>| {
                let mut ids: Vec<String> = received_updates(rx)
                    .into_iter()
                    .inspect(|(_, k)| assert_eq!(*k, key))
                    .map(|(id, _)| id)
                    .collect();
                ids.sort();
                ids
            };
            (ids(&mut self.a_rx), ids(&mut self.b_rx))
        }
    }

    fn all_rows(
        conn: ConnectionId,
        id: &str,
        map: &str,
        buffer: &Arc<DeltaBuffer>,
    ) -> QuerySubscription {
        QuerySubscription {
            query_id: id.to_string(),
            connection_id: conn,
            map_name: map.to_string(),
            live_window: seeded_window(&Query::default(), &[]),
            query: Query::default(),
            fields: None,
            delta_buffer: Arc::clone(buffer),
        }
    }

    fn ids<const N: usize>(ids: [&str; N]) -> Vec<String> {
        ids.map(str::to_string).to_vec()
    }

    #[tokio::test]
    async fn a_register_after_the_set_was_cached_is_delivered_to() {
        let mut t = TwoConnections::new();
        t.register(t.a, "qa", "m");
        t.warm("m");
        t.register(t.b, "qb", "m");
        assert_eq!(t.deliver("m"), (ids(["qa"]), ids(["qb"])));
        assert_eq!(
            t.registry.subscribers("m").connection_ids,
            HashSet::from([t.a, t.b])
        );

        // A replacement under the same id: the new registration is delivered to.
        t.warm("m");
        let buffer = t.register(t.b, "qb", "m");
        let held = t.registry.get_subscription("m", t.b, "qb");
        assert!(held.is_some_and(|sub| Arc::ptr_eq(&sub.delta_buffer, &buffer)));
        assert_eq!(t.deliver("m"), (ids(["qa"]), ids(["qb"])));
    }

    #[tokio::test]
    async fn an_unregistered_subscription_is_delivered_nothing_more() {
        let mut t = TwoConnections::new();
        t.register(t.a, "qa", "m");
        t.register(t.b, "qb", "m");
        t.warm("m");
        assert!(t.registry.unregister(t.b, "qb"));
        assert_eq!(t.deliver("m"), (ids(["qa"]), ids([])));
        assert_eq!(
            t.registry.subscribers("m").connection_ids,
            HashSet::from([t.a])
        );
    }

    #[tokio::test]
    async fn a_subscription_removed_by_identity_is_delivered_nothing_more() {
        let mut t = TwoConnections::new();
        t.register(t.a, "qa", "m");
        let buffer = t.register(t.b, "qb", "m");
        t.warm("m");
        assert!(t.registry.remove_if_same("m", t.b, "qb", &buffer));
        assert_eq!(t.deliver("m"), (ids(["qa"]), ids([])));
        assert_eq!(
            t.registry.subscribers("m").connection_ids,
            HashSet::from([t.a])
        );
    }

    #[tokio::test]
    async fn a_disconnected_connections_subscriptions_are_delivered_nothing_more() {
        let mut t = TwoConnections::new();
        for map in ["m", "n"] {
            t.register(t.a, "qa", map);
            t.register(t.b, "qb", map);
            t.register(t.b, "qb2", map);
            t.warm(map);
        }
        t.registry.unregister_by_connection(t.b);
        for map in ["m", "n"] {
            assert_eq!(t.deliver(map), (ids(["qa"]), ids([])), "{map}");
            assert_eq!(
                t.registry.subscribers(map).connection_ids,
                HashSet::from([t.a]),
                "{map}"
            );
        }
    }

    // ---- The followers of a map (TG-SYNC-006) ----

    /// Whether an event entry of `map` would be enqueued, and whether a replay's
    /// own-only entry of it for `conn` would.
    fn enqueues(t: &TwoConnections, map: &str, conn: ConnectionId) -> (bool, bool) {
        let payload = |key: &str| {
            Arc::new(ServerEventPayload {
                map_name: map.to_string(),
                event_type: topgun_core::messages::ServerEventType::REMOVE,
                key: key.to_string(),
                record: None,
                or_record: None,
                or_tag: None,
            })
        };
        let clock = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ));
        let event = t.registry.enqueue_fanout(
            t.registry.admit_fanout(map, "event").expect("admitted"),
            payload("event"),
            None,
            None,
            Arc::clone(&t.conns),
            Arc::clone(&clock),
        );
        let own = t.registry.enqueue_own_confirm(
            t.registry.admit_fanout(map, "own").expect("admitted"),
            payload("own"),
            (conn, make_timestamp()),
            Arc::clone(&t.conns),
            clock,
        );
        (event, own)
    }

    /// The receivers of a map are the owners of its queries and its followers,
    /// each once; a map stays entered while it has either, and an unsubscribe
    /// leaves the followers.
    #[tokio::test]
    async fn a_maps_receivers_are_its_queries_owners_and_its_followers() {
        let mut t = TwoConnections::new();
        let receivers = |t: &TwoConnections| {
            let ids = t.warm("m").connection_ids.clone();
            t.index("m").assert_consistent();
            ids
        };
        t.registry.follow("m", t.a);
        assert_eq!(receivers(&t), HashSet::from([t.a]));
        t.registry.follow("m", t.a);
        assert_eq!(t.index("m").len(), 0, "a follower is no query");

        t.register(t.a, "qa", "m");
        t.register(t.b, "qb", "m");
        assert_eq!(receivers(&t), HashSet::from([t.a, t.b]));
        assert_eq!(t.deliver("m"), (ids(["qa"]), ids(["qb"])));

        assert!(t.registry.unregister(t.b, "qb"));
        assert_eq!(receivers(&t), HashSet::from([t.a]));
        assert!(t.registry.unregister(t.a, "qa"));
        assert_eq!(receivers(&t), HashSet::from([t.a]), "still a follower");
        assert!(!t.registry.holds_subscription("m"));
        assert_eq!(t.deliver("m"), (ids([]), ids([])), "no query work");

        t.registry.follow("m", t.b);
        assert_eq!(receivers(&t), HashSet::from([t.a, t.b]));
        t.register(t.b, "again", "m");
        t.registry.unregister_by_connection(t.b);
        assert_eq!(receivers(&t), HashSet::from([t.a]));
        t.registry.unregister_by_connection(t.a);
        assert!(t.registry.subscriptions.is_empty(), "no entry is left");
        assert!(t.registry.maps_of.is_empty(), "no list is left");
    }

    /// A write of a map with followers only is fanned out; a replay, which is
    /// owed to live queries alone, puts no entry on a lane for it.
    #[tokio::test]
    async fn a_map_with_followers_only_fans_out_writes_and_no_replay() {
        let t = TwoConnections::new();
        assert_eq!(enqueues(&t, "nobodys", t.a), (false, false));
        t.registry.follow("followed", t.a);
        assert_eq!(enqueues(&t, "followed", t.a), (true, false));
        t.register(t.a, "q", "queried");
        assert_eq!(enqueues(&t, "queried", t.a), (true, true));
        t.registry.fence_lanes().await;
    }

    /// An unsubscribe and a disconnect visit the maps their connection queries or
    /// follows, and none of the others the node holds.
    #[tokio::test]
    async fn the_removals_visit_no_map_of_other_connections() {
        let t = TwoConnections::new();
        let visits = |what: &str, most: usize, f: &dyn Fn()| {
            let before = t
                .registry
                .visited
                .load(std::sync::atomic::Ordering::Relaxed);
            f();
            let seen = t
                .registry
                .visited
                .load(std::sync::atomic::Ordering::Relaxed)
                - before;
            assert!(seen <= most, "{what} visited {seen} maps, not {most}");
        };
        for n in 0..10_000 {
            t.registry.follow(&format!("others-{n}"), t.a);
        }
        t.registry.follow("m", t.b);
        t.register(t.b, "q", "m");
        t.register(t.b, "q", "n");
        visits("an unsubscribe", 2, &|| {
            assert!(t.registry.unregister(t.b, "q"));
        });
        visits("a second unsubscribe", 1, &|| {
            assert!(!t.registry.unregister(t.b, "q"));
        });
        visits("a disconnect", 1, &|| {
            t.registry.unregister_by_connection(t.b);
        });
        assert_eq!(t.registry.subscriptions.len(), 10_000);
        assert_eq!(
            t.registry.maps_of.len(),
            1,
            "the ended connection has no list"
        );
    }

    /// A follower entered while another connection takes the last receiver out,
    /// and with it the map's entry, stays entered.
    #[test]
    fn a_follower_entered_during_a_removal_is_not_lost() {
        let t = TwoConnections::new();
        let bound = std::time::Instant::now() + std::time::Duration::from_secs(60);
        for round in 0..5_000 {
            assert!(
                std::time::Instant::now() < bound,
                "round {round} after 60 s"
            );
            t.registry.follow("m", t.a);
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    barrier.wait();
                    t.registry.unregister_by_connection(t.a);
                });
                barrier.wait();
                t.registry.follow("m", t.b);
            });
            assert_eq!(
                t.registry.subscribers("m").connection_ids,
                HashSet::from([t.b]),
                "round {round}"
            );
            t.registry.unregister_by_connection(t.b);
            assert!(t.registry.subscriptions.is_empty(), "round {round}");
            assert!(t.registry.maps_of.is_empty(), "round {round}");
        }
    }

    /// One query id on two maps and on two connections: an unregister removes
    /// the caller's on both maps and nobody else's, and leaves the connection set
    /// of a map it removed nothing from as it was.
    #[tokio::test]
    async fn an_unregister_forgets_the_sets_of_exactly_the_maps_it_changed() {
        let mut t = TwoConnections::new();
        for map in ["m", "n"] {
            t.register(t.a, "q", map);
            t.register(t.b, "q", map);
            t.warm(map);
        }
        t.register(t.b, "other", "o");
        let untouched = t.warm("o");
        assert!(t.registry.unregister(t.a, "q"));
        for map in ["m", "n"] {
            assert_eq!(t.deliver(map), (ids([]), ids(["q"])), "{map}");
        }
        assert!(Arc::ptr_eq(&untouched, &t.registry.subscribers("o")));
        t.registry.unregister_by_connection(t.a);
        assert!(Arc::ptr_eq(&untouched, &t.registry.subscribers("o")));
        assert!(!t
            .registry
            .remove_if_same("o", t.b, "other", &inactive_buffer()));
        assert!(Arc::ptr_eq(&untouched, &t.registry.subscribers("o")));
        assert_eq!(t.deliver("o"), (ids([]), ids(["other"])));
    }

    /// The index goes with its map's last subscription: one registered later on
    /// the map is the only one delivered to.
    #[tokio::test]
    async fn a_map_resubscribed_after_its_last_subscription_left_holds_nothing_stale() {
        let mut t = TwoConnections::new();
        t.register(t.a, "qa", "m");
        t.warm("m");
        assert!(t.registry.unregister(t.a, "qa"));
        assert!(!t.registry.subscriptions.contains_key("m"));
        assert!(!t.registry.holds_subscription("m"));
        assert_eq!(t.deliver("m"), (ids([]), ids([])));
        t.register(t.b, "qb", "m");
        assert!(t.registry.holds_subscription("m"));
        assert_eq!(t.deliver("m"), (ids([]), ids(["qb"])));
        assert_eq!(
            t.registry.subscribers("m").connection_ids,
            HashSet::from([t.b])
        );
    }

    /// The index keeps no removed subscription alive: once the remover returned,
    /// nothing holds it.
    #[tokio::test]
    async fn a_removed_subscription_is_freed_by_its_remover() {
        type Remove = fn(&QueryRegistry, ConnectionId, &Arc<DeltaBuffer>);
        let t = TwoConnections::new();
        let removers: [(&str, Remove); 3] = [
            ("unregister", |r, c, _| assert!(r.unregister(c, "q"))),
            ("remove_if_same", |r, c, buffer| {
                assert!(r.remove_if_same("m", c, "q", buffer));
            }),
            ("unregister_by_connection", |r, c, _| {
                r.unregister_by_connection(c);
            }),
        ];
        // Keeps the map's entry, and so its index, across the removal.
        t.register(t.a, "stays", "m");
        for (name, remove) in removers {
            let buffer = t.register(t.b, "q", "m");
            drop(t.warm("m"));
            let sub = t.registry.get_subscription("m", t.b, "q");
            let weak = Arc::downgrade(&sub.expect("registered"));
            assert!(weak.upgrade().is_some(), "{name}");
            remove(&t.registry, t.b, &buffer);
            assert!(weak.upgrade().is_none(), "{name}");
        }
    }

    /// Whether a map is subscribed, which admission asks under its lane's lock,
    /// is answered while the map's index is being changed, and correctly.
    #[tokio::test]
    async fn admission_does_not_wait_for_the_index() {
        let t = TwoConnections::new();
        t.register(t.a, "qa", "m");
        let (tx, answer) = std::sync::mpsc::channel();
        let registry = Arc::clone(&t.registry);
        let answer = t.index("m").while_changing(|| {
            std::thread::spawn(move || tx.send(registry.holds_subscription("m")));
            answer.recv_timeout(std::time::Duration::from_secs(2))
        });
        assert_eq!(answer, Ok(true), "answered during the change");
    }

    /// Threads that read the connection set without pause, against one thread that
    /// registers and removes a connection's only subscription: whatever the
    /// interleaving, once `register` returned the connection is in the set, and once
    /// the removal returned it is not. The readers stop at the deadline too, so a host that lets them starve
    /// the writer still ends the test.
    #[tokio::test]
    async fn every_set_read_after_a_register_returned_carries_it() {
        const ROUNDS: usize = 20_000;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let t = TwoConnections::new();
        t.register(t.a, "stays", "m");
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (registry, stop) = (Arc::clone(&t.registry), Arc::clone(&stop));
                std::thread::spawn(move || {
                    while !stop.load(std::sync::atomic::Ordering::Relaxed)
                        && std::time::Instant::now() < deadline
                    {
                        let _ = registry.subscribers("m");
                        std::thread::yield_now();
                    }
                })
            })
            .collect();
        let mut missed = None;
        for round in 0..ROUNDS {
            if std::time::Instant::now() >= deadline {
                break;
            }
            let buffer = t.register(t.b, "q", "m");
            let listed = t.registry.subscribers("m").connection_ids.contains(&t.b);
            assert!(t.registry.remove_if_same("m", t.b, "q", &buffer));
            let gone = !t.registry.subscribers("m").connection_ids.contains(&t.b);
            if !(listed && gone) {
                missed = Some((round, listed, gone));
                break;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        for reader in readers {
            reader.join().expect("a reader ended");
        }
        assert_eq!(missed, None, "(round, listed, gone)");
    }

    /// The rows whose `v` is `n`.
    fn eq_v(n: i64) -> Query {
        Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("v".to_string()),
                value: Some(rmpv::Value::from(n)),
                ..PredicateNode::default()
            }),
            ..Query::default()
        }
    }

    fn subscription(
        conn: ConnectionId,
        id: &str,
        query: Query,
        buffer: &Arc<DeltaBuffer>,
    ) -> QuerySubscription {
        QuerySubscription {
            live_window: seeded_window(&query, &[]),
            query,
            ..all_rows(conn, id, LIVE_MAP, buffer)
        }
    }

    fn lww(value: rmpv::Value) -> LWWRecord<rmpv::Value> {
        LWWRecord {
            value: Some(value),
            timestamp: make_timestamp(),
            ttl_ms: None,
        }
    }

    impl TwoConnections {
        /// Registers `query` on the live map, its buffer inactive.
        fn register_query(&self, conn: ConnectionId, id: &str, query: Query) {
            let sub = subscription(conn, id, query, &inactive_buffer());
            self.registry.register(sub);
        }

        /// Delivers a write of `key` on the live map (`None`: a remove) and checks
        /// the index. Returns the events `a` received.
        fn write(&mut self, key: &str, value: Option<rmpv::Value>) -> Vec<(String, String)> {
            let record = value.map(lww);
            let (conns, record) = (&self.conns, record.as_ref());
            self.registry
                .deliver_mutation(conns, LIVE_MAP, key, record, None, || 0);
            self.index(LIVE_MAP).assert_consistent();
            query_frames(&mut self.a_rx, "qa")
                .into_iter()
                .map(|frame| match frame {
                    Message::QueryUpdate { payload } => {
                        (payload.key, format!("{:?}", payload.change_type))
                    }
                    other => panic!("{other:?}"),
                })
                .collect()
        }
    }

    fn event(key: &str, event: &str) -> (String, String) {
        (key.to_string(), event.to_string())
    }

    /// The reverse index is the union of the placed windows' keys through an
    /// ENTER, a LEAVE, an update, a trim past twice the limit, a reset and a batch,
    /// so a write that takes a row out of the filter reaches its window; a
    /// subscription that is a candidate of every write has no entry.
    #[tokio::test]
    async fn the_reverse_index_follows_the_placed_windows() {
        let mut t = TwoConnections::new();
        t.register_query(t.a, "qa", eq_v(1));
        t.register_query(
            t.b,
            "limited",
            Query {
                limit: Some(1),
                ..eq_v(1)
            },
        );
        t.register_query(t.b, "all", Query::default());
        assert_eq!(t.write("k2", Some(v(1))), [event("k2", "ENTER")]);
        assert_eq!(t.write("k2", Some(v(1))), [event("k2", "UPDATE")]);
        assert_eq!(t.write("k1", Some(v(1))), [event("k1", "ENTER")]);
        // Trims k2 out of the limited window, which holds k0 and k1 from now on.
        assert_eq!(t.write("k0", Some(v(1))), [event("k0", "ENTER")]);
        assert_eq!(t.index(LIVE_MAP).tracked_keys(), 3);
        assert_eq!(t.write("k0", Some(v(2))), [event("k0", "LEAVE")]);
        assert_eq!(t.write("k1", None), [event("k1", "LEAVE")]);
        assert_eq!(t.write("k9", Some(v(2))), []);
        assert_eq!(t.index(LIVE_MAP).tracked_keys(), 1, "k2, of qa");

        let sub = t.registry.get_subscription(LIVE_MAP, t.a, "qa");
        let sub = sub.expect("registered");
        let (one, two) = (v(1), v(2));
        let _ = sub.apply_and_project([
            ("k2", Some(&two), false),
            ("k3", Some(&one), true),
            ("k4", Some(&one), true),
        ]);
        t.index(LIVE_MAP).assert_consistent();
        let limited = t.registry.get_subscription(LIVE_MAP, t.b, "limited");
        let _ = limited.expect("registered").apply_and_project([
            ("k5", Some(&one), true),
            ("k6", Some(&one), true),
            ("k7", Some(&one), true),
        ]);
        t.index(LIVE_MAP).assert_consistent();
        t.registry.reset_tracking(&sub);
        t.index(LIVE_MAP).assert_consistent();
        assert!(t.registry.unregister(t.a, "qa"));
        assert_eq!(t.write("k3", Some(v(1))), []);
    }

    /// A registration a later one replaced, and those of a disconnected connection,
    /// leave nothing behind in any structure, and neither does a reset of one.
    #[tokio::test]
    async fn a_removed_subscription_leaves_no_entry() {
        let mut t = TwoConnections::new();
        t.register(t.b, "stays", LIVE_MAP);
        t.register_query(t.a, "qa", eq_v(1));
        assert_eq!(t.write("k", Some(v(1))), [event("k", "ENTER")]);
        let replaced = t.registry.get_subscription(LIVE_MAP, t.a, "qa");
        let replaced = replaced.expect("registered");
        t.register_query(t.a, "qa", eq_v(2));
        t.index(LIVE_MAP).assert_consistent();
        assert_eq!(t.index(LIVE_MAP).tracked_keys(), 0);
        assert_eq!(t.write("k", Some(v(1))), []);
        assert_eq!(t.write("k", Some(v(2))), [event("k", "ENTER")]);
        t.registry.reset_tracking(&replaced);
        t.registry.mark_capturing(&replaced);
        t.index(LIVE_MAP).assert_consistent();

        t.register_query(t.a, "qa2", eq_v(2));
        t.register_query(t.a, "qa3", by_v(1));
        t.registry.unregister_by_connection(t.a);
        t.index(LIVE_MAP).assert_consistent();
        assert_eq!(t.index(LIVE_MAP).len(), 1);
        assert_eq!(t.index(LIVE_MAP).tracked_keys(), 0);
        assert_eq!(t.write("k", Some(v(2))), []);
    }

    /// A subscribe that gives up after its seed ends its registration by identity:
    /// the keys of its window leave the reverse index.
    #[tokio::test]
    async fn a_seeded_subscription_removed_by_identity_leaves_no_entry() {
        let t = TwoConnections::new();
        t.register(t.b, "stays", LIVE_MAP);
        t.register_query(t.a, "qa", eq_v(1));
        let sub = t.registry.get_subscription(LIVE_MAP, t.a, "qa");
        let sub = sub.expect("registered");
        let row = v(1);
        let _ = sub.live_window.apply_batch([("k", Some(&row), true)]);
        assert_eq!(t.index(LIVE_MAP).tracked_keys(), 1);
        assert!(t
            .registry
            .remove_if_same(LIVE_MAP, t.a, "qa", &sub.delta_buffer));
        t.index(LIVE_MAP).assert_consistent();
        assert_eq!(t.index(LIVE_MAP).tracked_keys(), 0);
    }

    /// A mark makes a subscription a candidate of a write its filter excludes, until
    /// it is cleared.
    #[tokio::test]
    async fn a_marked_subscription_captures_a_write_its_filter_excludes() {
        let mut t = TwoConnections::new();
        t.register_query(t.a, "qa", eq_v(1));
        let sub = t.registry.get_subscription(LIVE_MAP, t.a, "qa");
        let sub = sub.expect("registered");
        t.registry.mark_capturing(&sub);
        sub.delta_buffer.activate();
        assert_eq!(t.write("k", Some(v(2))), []);
        let mut captured = Vec::new();
        sub.delta_buffer.close(|entries| {
            if let Captured::Entries(entries) = entries {
                captured = entries.into_iter().map(|(key, _)| key).collect();
            }
            t.registry.clear_capturing(&sub);
            Closing::Live
        });
        assert_eq!(captured, ["k"]);
        t.index(LIVE_MAP).assert_consistent();
        assert!(!t.index(LIVE_MAP).is_capturing(&sub));
    }

    /// A delivery that collected its candidates applies to a subscription removed
    /// since: the reverse index gains nothing from it.
    #[tokio::test]
    async fn a_delivery_parked_across_a_removal_inserts_nothing() {
        let t = TwoConnections::new();
        t.register(t.b, "stays", LIVE_MAP);
        t.register_query(t.a, "qa", eq_v(1));
        let index = t.index(LIVE_MAP);
        let (collected, wait_collected) = std::sync::mpsc::channel();
        let (release, wait_release) = std::sync::mpsc::channel::<()>();
        let wait_release = std::sync::Mutex::new(wait_release);
        *index.probe.write() = Some(Arc::new(move |step, _| {
            if step == Step::Collected {
                let _ = collected.send(());
                let _ = wait_release.lock().map(|rx| rx.recv_timeout(HELD));
            }
        }));
        let (registry, conns) = (Arc::clone(&t.registry), Arc::clone(&t.conns));
        let lane = std::thread::spawn(move || {
            registry.deliver_mutation(&conns, LIVE_MAP, "k", Some(&lww(v(1))), None, || 0);
        });
        wait_collected.recv_timeout(HELD).expect("collected");
        assert!(t.registry.unregister(t.a, "qa"));
        release.send(()).expect("the lane waits");
        lane.join().expect("delivered");
        index.assert_consistent();
        assert_eq!(index.tracked_keys(), 0);
    }

    /// An unsubscribe during the scan: the seed that follows it inserts nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_seed_after_an_unsubscribe_inserts_nothing() {
        let fx = live();
        fx.client(fx.w, put("k", v(1))).await;
        let stays = all_rows(fx.w, "stays", LIVE_MAP, &inactive_buffer());
        fx.registry.register(stays);
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(eq_v(1));
        hold.wait_reached().await;
        assert!(fx.registry.unregister(fx.s, LIVE_ID));
        release(hold, task).await;
        let index = fx.registry.index(LIVE_MAP).expect("subscribed");
        index.assert_consistent();
        assert_eq!(index.tracked_keys(), 0);
    }

    /// A write that moves a row out of the filter reaches the window that holds it:
    /// the subscriber is sent the LEAVE.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_moved_out_of_the_filter_leaves() {
        let mut fx = live();
        let sub = subscription(fx.s, LIVE_ID, eq_v(1), &inactive_buffer());
        fx.registry.register(sub);
        fx.client(fx.w, put("k", v(1))).await;
        fx.client(fx.w, put("k", v(2))).await;
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        let events: Vec<_> = frames
            .into_iter()
            .map(|frame| match frame {
                Message::QueryUpdate { payload } => payload.change_type,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(events, [ChangeEventType::ENTER, ChangeEventType::LEAVE]);
    }

    /// How long a step of these tests waits for the other side before it goes on.
    const HELD: std::time::Duration = std::time::Duration::from_secs(5);

    /// A write during the scan to a value its filter excludes is captured, so the
    /// row the scan read is not in the snapshot (TG-LIVE-001(b)).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_during_the_scan_that_matches_nothing_leaves_the_snapshot() {
        let mut fx = live();
        fx.client(fx.w, put("k", v(1))).await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(eq_v(1));
        hold.wait_reached().await;
        fx.client(fx.w, put("k", v(2))).await;
        release(hold, task).await;
        let (rows, after) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(rows.is_empty(), "{rows:?}");
        assert!(after.is_empty(), "{after:?}");
    }

    /// The close takes its subscription out of the capturing list, also when it
    /// captured nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_close_ends_the_capturing() {
        let fx = live();
        for written in [false, true] {
            let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
            let task = fx.spawn_subscribe_query(eq_v(1));
            hold.wait_reached().await;
            let index = fx.registry.index(LIVE_MAP).expect("subscribed");
            let sub = fx.registry.get_subscription(LIVE_MAP, fx.s, LIVE_ID);
            let sub = sub.expect("registered");
            assert!(index.is_capturing(&sub));
            if written {
                fx.client(fx.w, put("k", v(1))).await;
            }
            release(hold, task).await;
            assert!(!index.is_capturing(&sub), "written: {written}");
            index.assert_consistent();
        }
    }

    /// A subscribe of `v = 1` held after its scan, with `k` captured at `v = 1`.
    async fn subscribe_with_a_captured_key() -> (
        Live,
        DrainHoldHandle,
        tokio::task::JoinHandle<Result<OperationResponse, OperationError>>,
    ) {
        let fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe_query(eq_v(1));
        hold.wait_reached().await;
        fx.client(fx.w, put("k", v(1))).await;
        (fx, hold, task)
    }

    /// The snapshot holds `k`, and its LEAVE follows.
    fn assert_the_row_left(fx: &mut Live) {
        let (rows, after) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(rows.keys().collect::<Vec<_>>(), ["k"]);
        assert!(
            matches!(&after[..], [Message::QueryUpdate { payload }]
                if payload.key == "k" && payload.change_type == ChangeEventType::LEAVE),
            "{after:?}"
        );
    }

    /// Inside the close, a later write that takes a folded key out of the filter
    /// collects its candidates: the subscription is one whichever step the close is
    /// at, because the fold's reverse-index entry precedes the end of the capturing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_write_collected_inside_the_close_is_delivered() {
        let (mut fx, hold, task) = subscribe_with_a_captured_key().await;
        let (at_fold, mut wait_fold) = tokio::sync::mpsc::unbounded_channel();
        let (collected, wait_collected) = std::sync::mpsc::channel();
        let wait_collected = std::sync::Mutex::new(wait_collected);
        let index = fx.registry.index(LIVE_MAP).expect("subscribed");
        *index.probe.write() = Some(Arc::new(move |step, _| match step {
            Step::Folded => {
                let _ = at_fold.send(());
                let _ = wait_collected.lock().map(|rx| rx.recv_timeout(HELD));
            }
            Step::Collected => {
                let _ = collected.send(());
            }
            _ => {}
        }));
        let task = tokio::spawn(release(hold, task));
        let folded = tokio::time::timeout(HELD, wait_fold.recv()).await;
        assert_eq!(folded, Ok(Some(())), "the close folded");
        fx.client_queued(fx.w, put("k", v(2))).await;
        task.await.expect("subscribed");
        fx.registry.fence_lanes().await;
        assert_the_row_left(&mut fx);
    }

    /// A delivery parked between its two reads while the close folds its key: it
    /// read the capturing list before, so its subscription is a candidate.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_delivery_parked_between_its_reads_across_the_close_is_delivered() {
        let (mut fx, hold, task) = subscribe_with_a_captured_key().await;
        let (step_tx, mut steps) = tokio::sync::mpsc::unbounded_channel();
        let (go_close, wait_close) = std::sync::mpsc::channel::<()>();
        let (go_read, wait_read) = std::sync::mpsc::channel::<()>();
        let (wait_close, wait_read) = (
            std::sync::Mutex::new(wait_close),
            std::sync::Mutex::new(wait_read),
        );
        let index = fx.registry.index(LIVE_MAP).expect("subscribed");
        *index.probe.write() = Some(Arc::new(move |step, _| {
            let wait = match step {
                Step::Fenced => &wait_close,
                Step::StructureRead => &wait_read,
                _ => return,
            };
            let _ = step_tx.send(step);
            let _ = wait.lock().map(|rx| rx.recv_timeout(HELD));
        }));
        let task = tokio::spawn(release(hold, task));
        let step = tokio::time::timeout(HELD, steps.recv()).await;
        assert_eq!(step, Ok(Some(Step::Fenced)));
        fx.client_queued(fx.w, put("k", v(2))).await;
        let step = tokio::time::timeout(HELD, steps.recv()).await;
        assert_eq!(step, Ok(Some(Step::StructureRead)));
        go_close.send(()).expect("the close waits");
        task.await.expect("subscribed");
        go_read.send(()).expect("the delivery waits");
        fx.registry.fence_lanes().await;
        assert_the_row_left(&mut fx);
    }

    /// How many `SERVER_EVENT`s wait on `rx`.
    fn server_events(rx: &mut Rx) -> usize {
        let frames = binary_frames(rx);
        frames
            .iter()
            .filter(|frame| matches!(frame, Message::ServerEvent { .. }))
            .count()
    }

    /// A connection is a `SERVER_EVENT` target of a map while it holds a query on
    /// it: from its first one, also when the targets were cached before, to its
    /// last, however many it held and whichever way they go (TG-AUTHZ-001(6)).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_is_a_target_while_it_holds_a_query() {
        let mut fx = live();
        let (other, mut other_rx) = fx.conns.register(ConnectionKind::Client, &test_config());
        let register = |conn, id: &str| {
            let buffer = inactive_buffer();
            let sub = subscription(conn, id, eq_v(99), &buffer);
            fx.registry.register(sub);
            buffer
        };
        register(other.id, "stays");
        fx.client(fx.w, put("k", v(1))).await;
        assert_eq!(
            (server_events(&mut fx.s_rx), server_events(&mut other_rx)),
            (0, 1)
        );
        for way in 0..3 {
            register(fx.s, "one");
            fx.client(fx.w, put("k", v(1))).await;
            assert_eq!(server_events(&mut fx.s_rx), 1, "{way}: its first query");
            register(fx.s, "two");
            register(fx.s, "two");
            assert!(fx.registry.unregister(fx.s, "one"));
            fx.client(fx.w, put("k", v(1))).await;
            assert_eq!(server_events(&mut fx.s_rx), 1, "{way}: one is left");
            let buffer = register(fx.s, "two");
            match way {
                0 => assert!(fx.registry.unregister(fx.s, "two")),
                1 => assert!(fx.registry.remove_if_same(LIVE_MAP, fx.s, "two", &buffer)),
                _ => fx.registry.unregister_by_connection(fx.s),
            }
            fx.client(fx.w, put("k", v(1))).await;
            assert_eq!(server_events(&mut fx.s_rx), 0, "{way}: its last one left");
            fx.registry
                .index(LIVE_MAP)
                .expect("subscribed")
                .assert_consistent();
        }
        assert!(server_events(&mut other_rx) > 0);
    }

    /// The first write after a map's first `register` returned is enqueued and
    /// delivered.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_write_after_a_register_is_delivered() {
        let mut fx = live();
        let sub = subscription(fx.s, LIVE_ID, eq_v(1), &inactive_buffer());
        fx.registry.register(sub);
        fx.client(fx.w, put("k", v(1))).await;
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            matches!(&frames[..], [Message::QueryUpdate { payload }] if payload.key == "k"),
            "{frames:?}"
        );
    }

    /// Report-only: what one write costs its lane with 10 000 live queries on
    /// its map, and what registering and disconnecting them costs. Uses only what
    /// the registry offers, so it runs on an earlier registry too.
    #[test]
    #[ignore = "measurement; run with --ignored --nocapture"]
    #[allow(clippy::too_many_lines)]
    fn a_write_among_10000_subscriptions() {
        use std::time::{Duration, Instant};
        const SUBS: u32 = 10_000;
        const READERS: u32 = 10;
        fn report(name: &str, mut runs: Vec<Duration>) {
            runs.sort();
            let median = runs[runs.len() / 2].as_secs_f64() * 1e6;
            println!("{name}: median {median:.2} us of {} runs", runs.len());
        }
        let query = |op: PredicateOp, n: u32| Query {
            predicate: Some(PredicateNode {
                op,
                attribute: Some("v".to_string()),
                value: Some(rmpv::Value::from(n)),
                ..PredicateNode::default()
            }),
            ..Query::default()
        };
        let sub = |conn: ConnectionId, n: u32, query: Query| QuerySubscription {
            query_id: format!("q{n}"),
            connection_id: conn,
            map_name: LIVE_MAP.to_string(),
            live_window: seeded_window(&query, &[]),
            query,
            fields: None,
            delta_buffer: inactive_buffer(),
        };
        let record = |n: i64| LWWRecord {
            value: Some(v(n)),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let conns = Arc::new(ConnectionRegistry::new());
        let config = ConnectionConfig {
            outbound_channel_capacity: 4096,
            ..test_config()
        };
        let mut readers: Vec<_> = (0..READERS)
            .map(|_| conns.register(ConnectionKind::Client, &config))
            .collect();
        let ids: Vec<ConnectionId> = readers.iter().map(|(handle, _)| handle.id).collect();
        let load = |query: &dyn Fn(u32) -> Query| {
            let registry = Arc::new(QueryRegistry::new());
            let start = Instant::now();
            for n in 0..SUBS {
                registry.register(sub(ids[(n % READERS) as usize], n, query(n)));
            }
            (registry, start.elapsed())
        };
        let mut deliver = |registry: &QueryRegistry, key: &str, n: i64| {
            let record = record(n);
            let start = Instant::now();
            registry.deliver_mutation(&conns, LIVE_MAP, key, Some(&record), None, || 0);
            let took = start.elapsed();
            for (_, rx) in &mut readers {
                while rx.try_recv().is_ok() {}
            }
            took
        };

        let (registry, took) = load(&|n| query(PredicateOp::Eq, n));
        println!(
            "register {SUBS} of distinct values: {:.2} ms",
            took.as_secs_f64() * 1e3
        );
        let runs = |f: &mut dyn FnMut(i64) -> Duration| (0..200).map(f).collect::<Vec<_>>();
        report(
            "selective, a miss",
            runs(&mut |n| deliver(&registry, &format!("m{n}"), -1)),
        );
        report(
            "selective, a hit (ENTER)",
            runs(&mut |n| deliver(&registry, &format!("h{n}"), n)),
        );
        report(
            "selective, a hit (UPDATE)",
            runs(&mut |n| deliver(&registry, &format!("h{n}"), n)),
        );
        report(
            "selective, a move (LEAVE)",
            runs(&mut |n| deliver(&registry, &format!("h{n}"), -1)),
        );

        let (registry, took) = load(&|_| query(PredicateOp::Eq, 1));
        println!(
            "register {SUBS} of one value: {:.2} ms",
            took.as_secs_f64() * 1e3
        );
        let mut runs: [Vec<Duration>; 3] = Default::default();
        for i in 0..20 {
            let key = format!("k{i}");
            runs[0].push(deliver(&registry, &key, 1));
            runs[1].push(deliver(&registry, &key, 1));
            runs[2].push(deliver(&registry, &key, 2));
        }
        for (name, runs) in ["ENTER", "UPDATE", "LEAVE"].into_iter().zip(runs) {
            report(&format!("hot bucket, {name}"), runs);
        }

        // One subscription per connection, each window holding 10 keys.
        for (name, distinct) in [("distinct values", true), ("one value", false)] {
            let registry = QueryRegistry::new();
            for n in 0..SUBS {
                let value = if distinct { n } else { 1 };
                let conn = ConnectionId(1_000_000 + u64::from(n));
                let sub = sub(conn, n, query(PredicateOp::Eq, value));
                let window = Arc::clone(&sub.live_window);
                registry.register(sub);
                for k in 0..10 {
                    let _ = window.apply_mutation(&format!("k{k}"), Some(&v(1)), true);
                }
            }
            let start = Instant::now();
            for n in 0..SUBS {
                registry.unregister_by_connection(ConnectionId(1_000_000 + u64::from(n)));
            }
            let took = start.elapsed().as_secs_f64() * 1e3;
            println!("disconnect {SUBS} of {name}, 10 keys each: {took:.2} ms");
        }

        let (registry, _) = load(&|n| query(PredicateOp::Neq, n + 1_000_000));
        let start = Instant::now();
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let (registry, conns) = (Arc::clone(&registry), Arc::clone(&conns));
                let record = record(1);
                std::thread::spawn(move || {
                    for i in 0..20 {
                        // No queue is drained: the sends of a full queue fail,
                        // and the filters and windows still run.
                        let key = format!("t{t}-{i}");
                        registry.deliver_mutation(
                            &conns,
                            LIVE_MAP,
                            &key,
                            Some(&record),
                            None,
                            || 0,
                        );
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("delivered");
        }
        let took = start.elapsed().as_secs_f64() * 1e6 / 20.0;
        println!("residual, 8 threads: {took:.2} us per write and thread");

        // An `In` of 128 elements under a 1 MiB attribute, registered and removed.
        let attribute = "a".repeat(1 << 20);
        let elements = (0..128u32).map(rmpv::Value::from).collect();
        let long = Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::In,
                attribute: Some(attribute),
                value: Some(rmpv::Value::Array(elements)),
                ..PredicateNode::default()
            }),
            ..Query::default()
        };
        let registry = QueryRegistry::new();
        let (mut register, mut remove) = (Vec::new(), Vec::new());
        for n in 0..20 {
            let start = Instant::now();
            registry.register(sub(ids[0], n, long.clone()));
            register.push(start.elapsed());
            let start = Instant::now();
            assert!(registry.unregister(ids[0], &format!("q{n}")));
            remove.push(start.elapsed());
        }
        report("long attribute, register", register);
        report("long attribute, unregister", remove);
    }

    /// `remove_if_same` releases the outer read guard before it drops an empty
    /// map entry (it would deadlock otherwise), drops that entry, and never
    /// removes a newer registration of the same id.
    #[test]
    fn remove_if_same_drops_the_outer_entry_and_returns() {
        let registry = Arc::new(QueryRegistry::new());
        let register = |buffer: &Arc<DeltaBuffer>| {
            registry.register(QuerySubscription {
                query_id: "q".to_string(),
                connection_id: ConnectionId(1),
                map_name: "m".to_string(),
                query: Query::default(),
                live_window: Arc::new(LiveWindow::new(vec![], None)),
                fields: None,
                delta_buffer: Arc::clone(buffer),
            });
        };
        let old = Arc::new(DeltaBuffer::new(1));
        register(&old);

        let (tx, rx) = std::sync::mpsc::channel();
        let (thread_registry, thread_buffer) = (Arc::clone(&registry), Arc::clone(&old));
        std::thread::spawn(move || {
            let removed = thread_registry.remove_if_same("m", ConnectionId(1), "q", &thread_buffer);
            let _ = tx.send(removed);
        });
        let removed = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("remove_if_same returned (no deadlock)");
        assert!(removed);
        assert!(
            !registry.subscriptions.contains_key("m"),
            "the empty entry is dropped"
        );

        let new = Arc::new(DeltaBuffer::new(1));
        register(&new);
        assert!(!registry.remove_if_same("m", ConnectionId(1), "q", &old));
        let kept = registry
            .get_subscription("m", ConnectionId(1), "q")
            .expect("the newer registration stays");
        assert!(Arc::ptr_eq(&kept.delta_buffer, &new));
    }

    /// Report-only: the whole time the snapshot buffer's lock is held to close
    /// it with 4096 captured writes (a third updates, a third new keys, a third
    /// removes) over a 10 000-row projected, sorted, limited snapshot: the fold,
    /// the page's cursor, the encoding and the send on a reserved slot, by the
    /// code the subscribe runs.
    #[test]
    #[ignore = "measurement; run with --ignored --nocapture"]
    fn fold_lock_hold_of_4096_entries_over_10000_rows() {
        use topgun_core::messages::base::{SortDirection, SortField};
        const ROWS: i64 = 10_000;
        let row = |n: i64| {
            rmpv::Value::Map(vec![
                (rmpv::Value::from("v"), rmpv::Value::from(n)),
                (
                    rmpv::Value::from("pad"),
                    rmpv::Value::from("0123456789abcdef"),
                ),
            ])
        };
        let mut runs = Vec::new();
        for _ in 0..5 {
            let query = Query {
                sort: Some(vec![SortField {
                    field: "v".to_string(),
                    direction: SortDirection::Asc,
                }]),
                limit: Some(10_000),
                ..Query::default()
            };
            let sub = QuerySubscription {
                query_id: "m".to_string(),
                connection_id: ConnectionId(1),
                map_name: "m".to_string(),
                live_window: Arc::new(LiveWindow::new(
                    query.sort.clone().unwrap_or_default(),
                    query.limit,
                )),
                query,
                fields: Some(vec!["v".to_string()]),
                delta_buffer: Arc::new(DeltaBuffer::new(SNAPSHOT_BUFFER_CAPACITY)),
            };
            let rows: Vec<(String, rmpv::Value)> =
                (0..ROWS).map(|n| (format!("r{n:05}"), row(n))).collect();
            let _ = sub
                .live_window
                .apply_batch(rows.iter().map(|(k, v)| (k.as_str(), Some(v), true)));
            let results = rows
                .iter()
                .map(|(key, value)| QueryResultEntry {
                    key: key.clone(),
                    value: project_fields(&["v".to_string()], value),
                })
                .collect();
            let snapshot = QueryRespPayload {
                query_id: "m".to_string(),
                results,
                ..Default::default()
            };
            sub.delta_buffer.activate();
            for i in 0..4096_i64 {
                let (key, record) = match i % 3 {
                    0 => (format!("r{:05}", i * 2), Some(lww_record(row(ROWS + i)))),
                    1 => (format!("n{i:05}"), Some(lww_record(row(-i)))),
                    _ => (format!("r{:05}", i * 2 + 1), None),
                };
                assert!(sub
                    .delta_buffer
                    .route(&key, record.as_ref(), record.is_some(), None));
            }
            let page_cursor = PageCursor {
                limit: Some(10_000),
                template: vec![SortValue {
                    field: "v".to_string(),
                    value: serde_json::Value::Null,
                    direction: SortDirection::Asc,
                }],
                predicate_hash: 0,
                sort_hash: 0,
                now_ms: 0,
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let start = std::time::Instant::now();
            sub.delta_buffer.close(|captured| {
                let Captured::Entries(entries) = captured else {
                    panic!("no overflow");
                };
                let permit = tx.try_reserve().expect("a free slot");
                let frame =
                    folded_snapshot_frame(snapshot, &page_cursor, &sub, &entries, u64::MAX / 2);
                permit.send(OutboundMessage::Binary(frame.expect("encodes")));
                Closing::Live
            });
            runs.push(start.elapsed());
            assert!(rx.try_recv().is_ok());
        }
        for (i, run) in runs.iter().enumerate() {
            println!("close_lock_hold run {i}: {:.3} ms", run.as_secs_f64() * 1e3);
        }
        runs.sort();
        println!(
            "close_lock_hold median: {:.3} ms",
            runs[runs.len() / 2].as_secs_f64() * 1e3
        );
    }

    // ---- one encode per value ----

    /// Registers a live query `query_id` of `conn` on map `m`.
    fn live_on_m(
        registry: &QueryRegistry,
        conn: ConnectionId,
        query_id: &str,
        query: Query,
        fields: Option<Vec<String>>,
    ) {
        registry.register(QuerySubscription {
            query_id: query_id.to_string(),
            connection_id: conn,
            map_name: "m".to_string(),
            live_window: Arc::new(LiveWindow::new(
                query.sort.clone().unwrap_or_default(),
                query.limit,
            )),
            query,
            fields,
            delta_buffer: inactive_buffer(),
        });
    }

    /// Delivers a write of `key` in `m` (`None` removes it) to every subscriber,
    /// the writing connection's included.
    fn write_m(
        registry: &QueryRegistry,
        connections: &ConnectionRegistry,
        key: &str,
        value: Option<rmpv::Value>,
    ) {
        let record = value.map(lww_record);
        registry.deliver_mutation(connections, "m", key, record.as_ref(), None, || 0);
    }

    /// The `QUERY_UPDATE` payloads waiting on `rx`.
    fn update_payloads(rx: &mut Rx) -> Vec<QueryUpdatePayload> {
        binary_frames(rx)
            .into_iter()
            .filter_map(|msg| match msg {
                Message::QueryUpdate { payload } => Some(payload),
                _ => None,
            })
            .collect()
    }

    fn value_encodes() -> usize {
        VALUE_ENCODES.with(std::cell::Cell::get)
    }

    fn ab() -> rmpv::Value {
        rmpv::Value::Map(vec![
            (rmpv::Value::from("a"), rmpv::Value::from(1)),
            (rmpv::Value::from("b"), rmpv::Value::from(2)),
        ])
    }

    #[test]
    fn a_written_value_is_encoded_once_per_projection_and_a_leave_never() {
        let registry = QueryRegistry::new();
        let connections = ConnectionRegistry::new();
        let mut rxs = Vec::new();
        for i in 0..3 {
            let (conn, rx) = connections.register(ConnectionKind::Client, &test_config());
            live_on_m(&registry, conn.id, &format!("q{i}"), Query::default(), None);
            rxs.push(rx);
        }

        let before = value_encodes();
        write_m(&registry, &connections, "k1", Some(ab()));
        assert_eq!(
            value_encodes() - before,
            1,
            "3 subscriptions, one projection"
        );
        for (i, rx) in rxs.iter_mut().enumerate() {
            let updates = update_payloads(rx);
            assert_eq!(updates.len(), 1, "{updates:?}");
            assert_eq!(updates[0].query_id, format!("q{i}"));
            assert_eq!(updates[0].key, "k1");
            assert_eq!(updates[0].value, ab());
            assert_eq!(updates[0].change_type, ChangeEventType::ENTER);
        }

        let (conn, mut projected_rx) = connections.register(ConnectionKind::Client, &test_config());
        live_on_m(
            &registry,
            conn.id,
            "qa",
            Query::default(),
            Some(vec!["a".to_string()]),
        );
        let before = value_encodes();
        write_m(&registry, &connections, "k2", Some(ab()));
        assert_eq!(value_encodes() - before, 2, "two projections");
        let projected = update_payloads(&mut projected_rx);
        assert_eq!(projected.len(), 1, "{projected:?}");
        assert_eq!(
            projected[0].value,
            rmpv::Value::Map(vec![(rmpv::Value::from("a"), rmpv::Value::from(1))])
        );

        let before = value_encodes();
        write_m(&registry, &connections, "k2", None);
        assert_eq!(value_encodes() - before, 0, "a LEAVE is encoded nil");
        let leaves = update_payloads(&mut projected_rx);
        assert_eq!(leaves.len(), 1, "{leaves:?}");
        assert_eq!(leaves[0].value, rmpv::Value::Nil);
        assert_eq!(leaves[0].change_type, ChangeEventType::LEAVE);
    }

    /// A promoted row carries the value its own window retained, under its own
    /// projection, so it is encoded per window: both windows hold the later
    /// write of `k2`, and each sends it projected its own way.
    #[test]
    fn a_promoted_row_carries_the_value_its_own_window_holds() {
        let vw = |n: i64| {
            rmpv::Value::Map(vec![
                (rmpv::Value::from("v"), rmpv::Value::from(n)),
                (rmpv::Value::from("w"), rmpv::Value::from(n)),
            ])
        };
        let registry = QueryRegistry::new();
        let connections = ConnectionRegistry::new();
        let (writer, mut writer_rx) = connections.register(ConnectionKind::Client, &test_config());
        let (other, mut other_rx) = connections.register(ConnectionKind::Client, &test_config());
        live_on_m(
            &registry,
            writer.id,
            "qw",
            by_v(1),
            Some(vec!["v".to_string()]),
        );
        live_on_m(&registry, other.id, "qo", by_v(1), None);
        write_m(&registry, &connections, "k1", Some(vw(1)));
        write_m(&registry, &connections, "k2", Some(vw(2)));
        write_m(&registry, &connections, "k2", Some(vw(5)));
        let _ = binary_frames(&mut writer_rx);
        let _ = binary_frames(&mut other_rx);

        write_m(&registry, &connections, "k1", None);
        let promoted = |rx: &mut Rx| -> Vec<rmpv::Value> {
            update_payloads(rx)
                .into_iter()
                .filter(|p| p.key == "k2" && p.change_type == ChangeEventType::ENTER)
                .map(|p| p.value)
                .collect()
        };
        assert_eq!(promoted(&mut writer_rx), [v(5)], "the projected window");
        assert_eq!(promoted(&mut other_rx), [vw(5)], "the unprojected window");
    }

    /// A value that fails to encode on the lane marks every subscription
    /// that shares it for re-snapshot; each is re-snapshotted and none is
    /// disconnected.
    #[test]
    fn a_failed_encode_resnapshots_every_subscription_that_shares_the_value() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let mut fx = live();
                let ids = ["q0", "q1", "q2"];
                for id in ids {
                    subscribe(&fx.svc, fx.subscribe_op(id, LIVE_MAP, None))
                        .await
                        .expect("subscribes");
                }
                let _ = binary_frames(&mut fx.s_rx);
                // The lane's thread only: the encode of "bad" fails there.
                fx.registry.set_route_hold(Some(Arc::new(|key: &str| {
                    VALUE_ENCODE_FAILS.with(|fails| fails.set(key == "bad"));
                })));
                fx.client(fx.w, put("bad", v(1))).await;
                let s = fx.conns.get(fx.s).expect("s");
                for id in ids {
                    let frames = read_until_snapshot(&s, &mut fx.s_rx, id).await;
                    let Some(Message::QueryResp(resp)) = frames.last() else {
                        panic!("a re-snapshot of {id}: {frames:?}");
                    };
                    assert_eq!(resp.payload.code, None);
                    assert!(resp.payload.results.iter().any(|e| e.key == "bad"));
                }
                assert!(!s.is_cancelled(), "no subscriber is disconnected");
                assert!(!s.owed_closed());
            });
        });
        let out = render.render();
        let series = |name: &str| {
            out.lines()
                .find_map(|l| l.strip_prefix(name))
                .map(|v| v.trim().parse::<u64>().expect("a counter"))
        };
        assert_eq!(
            series("topgun_live_resnapshots_total{outcome=\"sent\"} "),
            Some(3),
            "{out}"
        );
        assert_eq!(
            series("topgun_live_event_loss_disconnects_total{cause=\"encode_failed\"} "),
            Some(0),
            "{out}"
        );
    }

    #[test]
    fn query_frames_reads_past_a_shared_server_event() {
        use topgun_core::messages::client_events::{ServerEventPayload, ServerEventType};
        let registry = QueryRegistry::new();
        let connections = ConnectionRegistry::new();
        let (conn, mut rx) = connections.register(ConnectionKind::Client, &test_config());
        live_on_m(&registry, conn.id, "q", Query::default(), None);
        let event = rmp_serde::to_vec_named(&Message::ServerEvent {
            payload: ServerEventPayload {
                map_name: "m".to_string(),
                event_type: ServerEventType::PUT,
                key: "k1".to_string(),
                record: Some(lww_record(ab())),
                or_record: None,
                or_tag: None,
            },
        })
        .expect("encodes");
        connections.send_owed_to_connections([conn.id], &event);
        write_m(&registry, &connections, "k1", Some(ab()));

        let frames = query_frames(&mut rx, "q");
        assert!(
            matches!(&frames[..], [Message::QueryUpdate { payload }] if payload.key == "k1"),
            "the QUERY_UPDATE after the shared SERVER_EVENT: {frames:?}"
        );
    }

    // --- TG-FAN-001 / TG-LIVE-001: the snapshot under the fan-out lane ---

    impl Live {
        fn lanes(&self) -> &crate::service::domain::fanout_lane::FanoutLanes {
            self.registry.fanout_lanes()
        }

        fn lane(&self, key: &str) -> usize {
            self.lanes().lane_of(LIVE_MAP, key)
        }

        /// A live query of the map held by the writer `w`, so the map's writes
        /// are queued on the lanes before `s` subscribes.
        async fn watch_map(&self) {
            let mut op = self.subscribe_op("watch", LIVE_MAP, None);
            if let Operation::QuerySubscribe { ctx, .. } = &mut op {
                ctx.connection_id = Some(self.w);
            }
            let watched = subscribe(&self.svc, op).await.expect("watch");
            assert!(matches!(watched, OperationResponse::Empty), "{watched:?}");
        }

        /// Spawns the live subscribe, with the count of fences begun before it.
        fn spawn_counted(&self) -> (usize, Subscribe) {
            let begun = self.lanes().fences_begun();
            (begun, self.spawn_subscribe(None))
        }

        /// Waits until the subscribe begins its fence (`None`) or returns
        /// without one.
        async fn fence_or_return(
            &self,
            begun: usize,
            task: &mut Subscribe,
        ) -> Option<OperationResponse> {
            tokio::select! {
                () = self.lanes().wait_fences_begun(begun + 1) => None,
                returned = task => Some(returned.expect("join").expect("subscribe")),
            }
        }

        /// Releases the parked lanes once the subscribe fences (or has
        /// returned), then returns the snapshot rows and the subscriber's view
        /// once every frame it was sent is applied.
        async fn release_and_view(
            &mut self,
            begun: usize,
            mut task: Subscribe,
        ) -> (BTreeMap<String, rmpv::Value>, BTreeMap<String, rmpv::Value>) {
            let early = self.fence_or_return(begun, &mut task).await;
            // Every caller parks the lanes with entries queued before the
            // subscribe, so its fence begins before it can end.
            assert!(early.is_none(), "the subscribe fences before it ends");
            self.registry.release_fanout_lanes();
            let returned = match early {
                Some(returned) => returned,
                None => task.await.expect("join").expect("subscribe"),
            };
            assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");
            self.registry.fence_lanes().await;
            let (snapshot, after) = snapshot_first(query_frames(&mut self.s_rx, LIVE_ID));
            let mut view = snapshot.clone();
            apply_updates(&mut view, after);
            (snapshot, view)
        }

        /// Spawns a client put of `key` = `value` by `conn`.
        fn spawn_client(
            &self,
            conn: ConnectionId,
            key: &str,
            value: rmpv::Value,
        ) -> tokio::task::JoinHandle<()> {
            let crdt = Arc::clone(&self.crdt);
            let op = put(key, value);
            tokio::spawn(async move {
                let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
                ctx.connection_id = Some(conn);
                ctx.partition_id = Some(topgun_core::hash_to_partition(&op.key));
                crdt.oneshot(Operation::ClientOp {
                    ctx,
                    payload: ClientOpMessage { payload: op },
                })
                .await
                .expect("client op applies");
            })
        }
    }

    /// An older write of `k` is delivered, and captured, while the snapshot is
    /// built; a newer write of `k`, which the scan read, is still queued when
    /// the scan ends. The fence waits for it, so the fold ends on the newer
    /// value.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_applied_before_the_scan_ended_but_still_queued_is_in_the_snapshot() {
        let mut fx = live();
        fx.watch_map().await;
        fx.registry.park_fanout_lanes();
        fx.client_queued(fx.w, put("k", v(1))).await;
        fx.client_queued(fx.w, put("k", v(2))).await;
        let lane = fx.lane("k");
        assert_eq!(fx.lanes().entries(lane), 2, "both writes are queued");
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let (begun, task) = fx.spawn_counted();
        hold.wait_reached().await;
        fx.lanes().allow(lane, 1);
        fx.lanes().wait_entries_at_most(lane, 1).await;
        hold.release();

        let (snapshot, view) = fx.release_and_view(begun, task).await;
        assert_eq!(
            snapshot.get("k"),
            Some(&v(2)),
            "the snapshot holds the write the scan read"
        );
        assert_eq!(
            view,
            fx.fresh_rows(Query::default()).await,
            "the view is a fresh query's"
        );
    }

    /// Another connection's older write and the subscriber's own newer write
    /// of `k` are both queued while the subscribe scans: the fence lets both be
    /// captured, so the subscriber's own newer value, which the live path would
    /// not send it, is in the snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_subscribers_own_queued_write_is_in_the_snapshot() {
        let mut fx = live();
        fx.watch_map().await;
        fx.registry.park_fanout_lanes();
        fx.client_queued(fx.w, put("k", v(1))).await;
        fx.client_queued(fx.s, put("k", v(2))).await;
        assert_eq!(
            fx.lanes().entries(fx.lane("k")),
            2,
            "both writes are queued"
        );
        let (begun, task) = fx.spawn_counted();

        let (snapshot, view) = fx.release_and_view(begun, task).await;
        assert_eq!(
            snapshot.get("k"),
            Some(&v(2)),
            "the snapshot holds the own write"
        );
        assert_eq!(
            view.get("k"),
            Some(&v(2)),
            "the view ends on the own newer write"
        );
        assert_eq!(view, fx.fresh_rows(Query::default()).await);
    }

    /// A newer write of `k` is applied, and read by the scan, while its writer
    /// is parked before the enqueue; an older queued write of `k` is captured.
    /// The newer write's ticket was taken at its admission, so the fence waits
    /// for it and the snapshot ends on it.
    async fn a_write_parked_between_apply_and_enqueue(own: bool) {
        let mut fx = live();
        let writer = if own { fx.s } else { fx.w };
        fx.watch_map().await;
        fx.registry.park_fanout_lanes();
        fx.client_queued(fx.w, put("k", v(1))).await;
        let lane = fx.lane("k");
        assert_eq!(fx.lanes().entries(lane), 1, "the older write is queued");
        let mut park = fx.crdt.test_park_after_apply(LIVE_MAP, "k");
        let newer = fx.spawn_client(writer, "k", v(2));
        park.wait_parked().await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let (begun, mut task) = fx.spawn_counted();
        hold.wait_reached().await;
        fx.registry.release_fanout_lanes();
        fx.lanes().wait_entries_at_most(lane, 0).await;
        hold.release();

        let early = fx.fence_or_return(begun, &mut task).await;
        assert!(early.is_none(), "the subscribe fences: {early:?}");
        assert_eq!(
            fx.lanes().outstanding(lane),
            1,
            "the parked write holds its ticket"
        );
        assert!(!task.is_finished(), "the fence waits for the parked write");
        park.release();
        newer.await.expect("the newer write");
        let returned = task.await.expect("join").expect("subscribe");
        assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");
        fx.registry.fence_lanes().await;
        let (snapshot, after) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        let mut view = snapshot.clone();
        apply_updates(&mut view, after);
        assert_eq!(
            snapshot.get("k"),
            Some(&v(2)),
            "the snapshot holds the newer write"
        );
        assert_eq!(
            view.get("k"),
            Some(&v(2)),
            "the view ends on the newer write"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_parked_between_apply_and_enqueue_holds_the_fence() {
        a_write_parked_between_apply_and_enqueue(false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_parked_between_apply_and_enqueue_holds_the_fence_for_the_subscribers_own_write(
    ) {
        a_write_parked_between_apply_and_enqueue(true).await;
    }

    // --- TG-LIVE-008: the snapshot watermark ---

    impl Live {
        /// The stamp the store holds for `key`'s LWW record.
        async fn stamp_of(&self, key: &str) -> Timestamp {
            match self.stored(key).await {
                Some(RecordValue::Lww { timestamp, .. }) => timestamp,
                other => panic!("expected an LWW record of {key}, got {other:?}"),
            }
        }
    }

    /// The first frame, which must be a `QUERY_RESP`, and the frames after it.
    fn first_resp(frames: Vec<Message>) -> (QueryRespPayload, Vec<Message>) {
        let mut frames = frames.into_iter();
        match frames.next() {
            Some(Message::QueryResp(resp)) => (resp.payload, frames.collect()),
            other => panic!("the first frame of the query is not a QUERY_RESP: {other:?}"),
        }
    }

    /// Asserts that `snapshot` carries a watermark above the stamp of every
    /// write in `covered`, each of which is a row of it, and below the stamp of
    /// every write in `after`; and that every write stamped below it is a row.
    fn assert_watermark_covers(
        snapshot: &QueryRespPayload,
        covered: &[(&str, Timestamp)],
        after: &[(&str, Timestamp)],
    ) {
        assert_eq!(snapshot.code, None, "a delivered snapshot");
        let wm = snapshot
            .watermark
            .as_ref()
            .expect("a live snapshot carries a watermark");
        let rows: HashSet<&str> = snapshot.results.iter().map(|e| e.key.as_str()).collect();
        for (key, stamp) in covered {
            assert!(
                stamp < wm,
                "{key} stamped {stamp} is below the watermark {wm}"
            );
        }
        for (key, stamp) in after {
            assert!(
                stamp > wm,
                "{key}, admitted after the fence began, stamped {stamp}, is above the \
                 watermark {wm}"
            );
        }
        for (key, stamp) in covered.iter().chain(after) {
            if stamp < wm {
                assert!(
                    rows.contains(key),
                    "{key} is stamped below the watermark and is a row"
                );
            }
        }
    }

    /// A subscribe's watermark is above the stamps of the writes its scan read
    /// — a parked write between its apply and its enqueue, which holds the
    /// fence, and a queued one among them — and below the stamp of a write
    /// admitted after its fence began; every write stamped below it is in the
    /// snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_subscribe_watermark_is_minted_before_its_fence() {
        let mut fx = live_clocked();
        let c1 = fx.client_acked(fx.w, put("k1", v(1)), "1").await;
        let c2 = fx.client_acked(fx.w, put("k2", v(2)), "2").await;
        fx.watch_map().await;
        fx.registry.park_fanout_lanes();
        fx.client_queued(fx.w, put("k3", v(3))).await;
        let mut park = fx.crdt.test_park_after_apply(LIVE_MAP, "p");
        let parked = fx.spawn_client(fx.w, "p", v(4));
        park.wait_parked().await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let (begun, mut task) = fx.spawn_counted();
        hold.wait_reached().await;
        hold.release();
        let early = fx.fence_or_return(begun, &mut task).await;
        assert!(early.is_none(), "the subscribe fences: {early:?}");
        assert!(!task.is_finished(), "the fence waits for the parked write");
        fx.client_queued(fx.w, put("late", v(5))).await;
        park.release();
        parked.await.expect("the parked write");
        fx.registry.release_fanout_lanes();
        let returned = task.await.expect("join").expect("subscribe");
        assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");
        fx.registry.fence_lanes().await;

        let (snapshot, _) = first_resp(query_frames(&mut fx.s_rx, LIVE_ID));
        let covered = [
            ("k1", c1),
            ("k2", c2),
            ("k3", fx.stamp_of("k3").await),
            ("p", fx.stamp_of("p").await),
        ];
        let after = [("late", fx.stamp_of("late").await)];
        assert_watermark_covers(&snapshot, &covered, &after);
    }

    /// A re-snapshot's watermark has the subscribe's property: above the
    /// stamps of the writes before it, of one captured during its scan and of
    /// one queued when its fence began, below the stamp of a write admitted
    /// after that.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_resnapshot_watermark_is_minted_before_its_fence() {
        let mut fx = live_clocked();
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let c1 = fx.client_acked(fx.w, put("k1", v(1)), "1").await;
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        mark_for_resnapshot(&fx, LIVE_ID);
        hold.wait_reached().await;
        let c2 = fx.client_acked(fx.w, put("k2", v(2)), "2").await;
        fx.registry.park_fanout_lanes();
        fx.client_queued(fx.w, put("k3", v(3))).await;
        let begun = fx.lanes().fences_begun();
        hold.release();
        fx.lanes().wait_fences_begun(begun + 1).await;
        fx.client_queued(fx.w, put("late", v(5))).await;
        fx.registry.release_fanout_lanes();

        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        let Some(Message::QueryResp(snapshot)) = frames.last() else {
            panic!("the re-snapshot ends with its QUERY_RESP: {frames:?}");
        };
        let covered = [("k1", c1), ("k2", c2), ("k3", fx.stamp_of("k3").await)];
        let after = [("late", fx.stamp_of("late").await)];
        assert_watermark_covers(&snapshot.payload, &covered, &after);
    }

    /// The snapshot of a live subscribe of `query` on the clocked fixture.
    async fn clocked_snapshot(fx: &mut Live, query: Query) -> QueryRespPayload {
        let returned = fx
            .spawn_subscribe_query(query)
            .await
            .expect("join")
            .expect("subscribe");
        assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");
        first_resp(query_frames(&mut fx.s_rx, LIVE_ID)).0
    }

    /// An empty successful live snapshot carries a watermark like any other:
    /// over an empty map, and for a filter that matches nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_an_empty_live_snapshot_carries_a_watermark() {
        let mut fx = live_clocked();
        let empty_map = clocked_snapshot(&mut fx, Query::default()).await;
        assert!(empty_map.results.is_empty());
        assert_eq!(empty_map.code, None);
        assert!(empty_map.watermark.is_some(), "an empty map: {empty_map:?}");

        let mut fx = live_clocked();
        let c = fx.client_acked(fx.w, put("k", v(1)), "1").await;
        let nothing = clocked_snapshot(&mut fx, matches_nothing()).await;
        assert!(nothing.results.is_empty());
        assert_eq!(nothing.code, None);
        let wm = nothing.watermark.expect("a filter matching nothing");
        assert!(c < wm, "it covers the write it leaves out");
    }

    /// A cursored live snapshot carries a watermark.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_cursored_live_snapshot_carries_a_watermark() {
        let mut fx = live_clocked();
        let query = second_page(&fx).await;
        let page = clocked_snapshot(&mut fx, query).await;
        let keys: Vec<&str> = page.results.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["c", "d"], "the second page");
        assert!(page.watermark.is_some(), "{page:?}");
    }

    /// A one-shot query carries no watermark.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_one_shot_answer_carries_no_watermark() {
        let fx = live_clocked();
        fx.client(fx.w, put("k", v(1))).await;
        let answer = fx.fresh(Query::default()).await;
        assert_eq!(answer.results.len(), 1);
        assert_eq!(answer.watermark, None);
        assert_eq!(answer.own_stamps, None);
    }

    /// A live subscribe of `LIVE_ID` from S whose buffer overflows, with one
    /// row scanned and S's own write captured: the answered pair.
    async fn subscribe_overflow_pair(fx: &mut Live) -> (QueryRespPayload, QueryRespPayload) {
        fx.client(fx.w, put("seed", v(0))).await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.client_acked(fx.s, put("own", v(0)), "1").await;
        for i in 0..=4096 {
            fx.client(fx.w, put(&format!("w-{i}"), v(i))).await;
        }
        let returned = release(hold, task).await;
        let OperationResponse::Messages(frames) = returned else {
            panic!("expected [snapshot, overflow], got {returned:?}");
        };
        let [Message::QueryResp(lead), Message::QueryResp(overflow)] = &frames[..] else {
            panic!("expected [snapshot, overflow], got {frames:?}");
        };
        (lead.payload.clone(), overflow.payload.clone())
    }

    /// The coded frame of a re-snapshot of S's live query whose buffer
    /// overflows.
    async fn resnapshot_overflow_frame(fx: &mut Live) -> QueryRespPayload {
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        mark_for_resnapshot(fx, LIVE_ID);
        hold.wait_reached().await;
        for i in 0..=4096 {
            fx.client(fx.w, put(&format!("w-{i}"), v(i))).await;
        }
        hold.release();
        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        let Some(Message::QueryResp(resp)) = frames.last() else {
            panic!("the re-snapshot answers a QUERY_RESP: {frames:?}");
        };
        assert_eq!(
            resp.payload.code.as_deref(),
            Some(QUERY_SNAPSHOT_OVERFLOW),
            "the re-snapshot overflows"
        );
        resp.payload.clone()
    }

    /// Every answer built in this file for a non-success live answer sets
    /// `code` and carries no watermark and no own stamps, also from a service
    /// that has the node clock (TG-LIVE-008, TG-LIVE-001 (c), TG-LIVE-006).
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_every_non_success_live_answer_sets_code_and_no_watermark() {
        let mut table: Vec<(&str, QueryRespPayload)> = Vec::new();
        for (name, error) in [
            (
                "QUERY_FAILED (internal)",
                OperationError::Internal(anyhow::anyhow!("x")),
            ),
            ("QUERY_FAILED (overloaded)", OperationError::Overloaded),
            (
                "QUERY_FAILED (timeout)",
                OperationError::Timeout { timeout_ms: 1 },
            ),
        ] {
            let Message::QueryResp(resp) = query_sub_failed_frame(LIVE_ID, &error) else {
                panic!("a QUERY_RESP");
            };
            table.push((name, resp.payload));
        }

        let fx = live_clocked();
        let mut op = fx.subscribe_op(LIVE_ID, LIVE_MAP, None);
        if let Operation::QuerySubscribe { payload, .. } = &mut op {
            payload.payload.query = group_by_category();
        }
        let OperationResponse::Message(msg) = subscribe(&fx.svc, op).await.expect("answered")
        else {
            panic!("a live aggregate is refused with one QUERY_RESP");
        };
        let Message::QueryResp(resp) = *msg else {
            panic!("a QUERY_RESP");
        };
        assert_eq!(
            resp.payload.code.as_deref(),
            Some(QUERY_LIVE_AGGREGATE_UNSUPPORTED)
        );
        table.push(("QUERY_LIVE_AGGREGATE_UNSUPPORTED", resp.payload));

        let mut fx = live_clocked_over(8192);
        let (_, overflow) = subscribe_overflow_pair(&mut fx).await;
        table.push(("subscribe overflow", overflow));

        let mut fx = live_clocked_over(8192);
        table.push((
            "re-snapshot overflow",
            resnapshot_overflow_frame(&mut fx).await,
        ));

        for (name, resp) in &table {
            assert!(resp.code.is_some(), "{name} sets code");
            assert_eq!(resp.watermark, None, "{name} carries no watermark");
            assert_eq!(resp.own_stamps, None, "{name} carries no own stamps");
        }
    }

    /// A subscribe whose buffer overflows with S's own write captured leads
    /// with the scan snapshot without code, watermark or own stamps, then the
    /// coded overflow: the captured writes are dropped, so the leading frame
    /// covers none of them.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_subscribe_overflow_pair_leads_without_a_watermark() {
        let mut fx = live_clocked_over(8192);
        let (lead, overflow) = subscribe_overflow_pair(&mut fx).await;
        assert_eq!(lead.code, None, "the leading frame has no code");
        let keys: Vec<&str> = lead.results.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["seed"], "the scan rows");
        assert_eq!(lead.watermark, None, "the leading frame has no watermark");
        assert_eq!(lead.own_stamps, None, "the leading frame has no own stamps");
        assert_eq!(overflow.code.as_deref(), Some(QUERY_SNAPSHOT_OVERFLOW));
        assert_eq!(overflow.watermark, None);
    }

    // --- TG-LIVE-008: own writes the snapshot captured, and marked streams ---

    /// `op` under op id `id`: only an op with an id gets a confirm.
    fn with_id(op: ClientOp, id: &str) -> ClientOp {
        ClientOp {
            id: Some(id.to_string()),
            ..op
        }
    }

    impl Live {
        /// Applies `op` as a client op of `conn` and waits until its lane has
        /// delivered it, without a fence, so a write parked elsewhere does not
        /// hold it.
        async fn client_delivered(&self, conn: ConnectionId, op: ClientOp) {
            let lane = self.lane(&op.key);
            self.client_queued(conn, op).await;
            self.lanes().wait_entries_at_most(lane, 0).await;
        }

        /// Takes every scan permit, so the next scan waits for one.
        fn hold_scan_permits(&self) -> OwnedSemaphorePermit {
            let n = u32::try_from(self.svc.scan_permits.available_permits()).expect("fits u32");
            Arc::clone(&self.svc.scan_permits)
                .try_acquire_many_owned(n)
                .expect("every scan permit is free")
        }

        /// Waits until a re-snapshot of S's live query waits for a scan
        /// permit: it holds its frame slot and has not activated its buffer.
        async fn wait_resnapshot_at_scan_permit(&self) {
            eventually(
                "the re-snapshot waits for a scan permit",
                std::time::Duration::from_secs(5),
                || self.svc.scan_waiters.waiting.lock().1.len() == 1,
            )
            .await;
            assert!(
                !self.buffer().is_active(),
                "the re-snapshot has not activated its buffer"
            );
        }
    }

    /// An own write delivered after the snapshot's watermark was minted and
    /// before its close is captured with a stamp above the watermark, and the
    /// snapshot names it in `ownStamps` with that stamp; a later capture of the
    /// key by another writer keeps it; a foreign captured write is not named;
    /// an own write delivered after the close gets its stamped frame instead
    /// (TG-LIVE-008).
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_an_own_write_captured_above_the_watermark_is_in_own_stamps() {
        let mut fx = live_clocked();
        let own = fx.key_off_lane("p", "own-");
        let foreign = fx.key_off_lane("p", "foreign-");
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let (begun, mut task) = fx.spawn_counted();
        hold.wait_reached().await;
        // A write parked between its apply and its enqueue holds the fence,
        // so the buffer stays open after the watermark is minted.
        let mut park = fx.crdt.test_park_after_apply(LIVE_MAP, "p");
        let parked = fx.spawn_client(fx.w, "p", v(0));
        park.wait_parked().await;
        hold.release();
        let early = fx.fence_or_return(begun, &mut task).await;
        assert!(early.is_none(), "the subscribe fences: {early:?}");

        fx.client_delivered(fx.s, with_id(put(&own, v(1)), "1"))
            .await;
        let c = fx.stamp_of(&own).await;
        fx.client_delivered(fx.w, put(&own, v(2))).await;
        fx.client_delivered(fx.w, put(&foreign, v(3))).await;
        assert!(
            !task.is_finished(),
            "the fence still waits for the parked write"
        );
        park.release();
        parked.await.expect("the parked write");
        let returned = task.await.expect("join").expect("subscribe");
        assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");

        let (snapshot, after) = first_resp(query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(after.is_empty(), "every write is captured: {after:?}");
        let wm = snapshot.watermark.clone().expect("a watermark");
        assert!(
            c > wm,
            "the own write, stamped {c}, is above the watermark {wm}"
        );
        assert_eq!(
            snapshot.own_stamps,
            Some(vec![KeyStamp::new(own.clone(), c)]),
            "only the own write, at its own stamp"
        );
        let rows: BTreeMap<&str, &rmpv::Value> = snapshot
            .results
            .iter()
            .map(|e| (e.key.as_str(), &e.value))
            .collect();
        assert_eq!(rows.get(own.as_str()), Some(&&v(2)), "the last arrival");
        assert_eq!(rows.get(foreign.as_str()), Some(&&v(3)));

        let c2 = fx.client_acked(fx.s, put(&own, v(4)), "2").await;
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            matches!(&frames[..], [Message::QueryUpdate { payload }]
                if payload.key == own && payload.stamp.as_ref() == Some(&c2)),
            "an own write after the close is confirmed by its frame: {frames:?}"
        );
    }

    /// How a test marks the writer's own stream.
    #[derive(Clone, Copy, Debug)]
    enum WriterMark {
        /// A delta of the writer's subscription fails to encode.
        EncodeFailure,
        /// The writer's stage overflows (TG-LIVE-004).
        StageOverflow,
    }

    /// S's stream is marked; its re-snapshot waits for a scan permit, before
    /// its `activate`. S's own write delivered then has its push dropped, and
    /// the re-snapshot `QUERY_RESP` covers it by its watermark (TG-LIVE-008).
    async fn a_marked_writer_stream_is_covered_by_its_resnapshot(mark: WriterMark) {
        let mut fx = match mark {
            WriterMark::EncodeFailure => live_clocked(),
            WriterMark::StageOverflow => live_clocked_over(8),
        };
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let permits = fx.hold_scan_permits();
        match mark {
            WriterMark::EncodeFailure => {
                // The lane's thread only: the encode of "bad" fails there.
                fx.registry.set_route_hold(Some(Arc::new(|key: &str| {
                    VALUE_ENCODE_FAILS.with(|fails| fails.set(key == "bad"));
                })));
                fx.client(fx.w, put("bad", v(1))).await;
            }
            WriterMark::StageOverflow => {
                // Each write stages S a SERVER_EVENT, then an update: the
                // second write's update overflows three entries.
                fx.conns.stage_budget().set_limits(
                    3,
                    crate::network::delta_stage::STAGE_MAX_BYTES,
                    crate::network::delta_stage::NODE_STAGE_BUDGET,
                );
                for _ in 0..6 {
                    assert!(s.try_send(OutboundMessage::Close(None)));
                }
                fx.client(fx.w, put("k1", v(1))).await;
                fx.client(fx.w, put("k2", v(2))).await;
            }
        }
        fx.wait_resnapshot_at_scan_permit().await;
        let c = fx.client_acked(fx.s, put("own", v(7)), "1").await;
        drop(permits);

        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        assert!(
            !frames
                .iter()
                .any(|f| matches!(f, Message::QueryUpdate { payload } if payload.key == "own")),
            "{mark:?}: the own push is dropped on the marked stream: {frames:?}"
        );
        let Some(Message::QueryResp(resp)) = frames.last() else {
            panic!("{mark:?}: the re-snapshot ends with its QUERY_RESP: {frames:?}");
        };
        let resp = &resp.payload;
        assert_eq!(resp.code, None, "{mark:?}: a delivered re-snapshot");
        let wm = resp
            .watermark
            .as_ref()
            .expect("the re-snapshot carries a watermark");
        assert!(
            &c < wm,
            "{mark:?}: the own write, stamped {c}, is below the watermark {wm}"
        );
        assert!(
            resp.results.iter().any(|e| e.key == "own"),
            "{mark:?}: the re-snapshot's scan read the own write"
        );
        assert_eq!(resp.own_stamps, None, "{mark:?}: nothing was captured");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_writer_stream_marked_by_a_failed_encode_is_covered_by_its_resnapshot() {
        a_marked_writer_stream_is_covered_by_its_resnapshot(WriterMark::EncodeFailure).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_writer_stream_marked_by_a_stage_overflow_is_covered_by_its_resnapshot() {
        a_marked_writer_stream_is_covered_by_its_resnapshot(WriterMark::StageOverflow).await;
    }

    /// S's stream is marked and S's own write is dropped before the
    /// re-snapshot's `activate`; the re-snapshot overflows, answering one coded
    /// frame without a watermark, and the resubscribe's snapshot covers the own
    /// write by its watermark (TG-LIVE-008).
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_a_marked_writer_stream_whose_resnapshot_overflows_is_covered_by_the_resubscribe(
    ) {
        let mut fx = live_clocked_over(8192);
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let permits = fx.hold_scan_permits();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        mark_for_resnapshot(&fx, LIVE_ID);
        fx.wait_resnapshot_at_scan_permit().await;
        let c = fx.client_acked(fx.s, put("own", v(7)), "1").await;
        drop(permits);
        hold.wait_reached().await;
        for i in 0..=4096 {
            fx.client(fx.w, put(&format!("w-{i}"), v(i))).await;
        }
        hold.release();

        let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
        assert!(
            !frames
                .iter()
                .any(|f| matches!(f, Message::QueryUpdate { payload } if payload.key == "own")),
            "the own push is dropped on the marked stream: {frames:?}"
        );
        let Some(Message::QueryResp(resp)) = frames.last() else {
            panic!("the re-snapshot answers a QUERY_RESP: {frames:?}");
        };
        assert_eq!(
            resp.payload.code.as_deref(),
            Some(QUERY_SNAPSHOT_OVERFLOW),
            "the re-snapshot overflows"
        );
        assert_eq!(resp.payload.watermark, None);
        assert_eq!(resp.payload.own_stamps, None);

        let resubscribed = clocked_snapshot(&mut fx, Query::default()).await;
        assert_eq!(resubscribed.code, None);
        let wm = resubscribed
            .watermark
            .expect("the resubscribe's snapshot carries a watermark");
        assert!(
            c < wm,
            "the own write, stamped {c}, is below the watermark {wm}"
        );
        assert!(resubscribed.results.iter().any(|e| e.key == "own"));
    }

    /// The subscriber's own write lands while its buffer is open, after its
    /// scan: it is captured like any write during the scan, so the snapshot
    /// carries it, and it is not sent again live.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_subscribers_own_write_is_captured_while_its_buffer_is_open() {
        let mut fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.client(fx.s, put("k", v(1))).await;

        let returned = release(hold, task).await;
        assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");
        let (snapshot, after) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(snapshot.get("k"), Some(&v(1)), "the own write is captured");
        assert!(after.is_empty(), "and not sent again: {after:?}");
    }

    /// `W1(k)` is queued, the map's last subscription goes, and a newer `W2(k)`
    /// is applied: it is enqueued behind `W1` because `k` has a pending entry,
    /// so a new subscriber whose scan read `W2` ends on `W2`, not on `W1`.
    async fn a_newer_write_after_the_last_unsubscribe(own: bool) {
        let mut fx = live();
        let old = subscribe(&fx.svc, fx.subscribe_op("old", LIVE_MAP, None))
            .await
            .expect("the old subscribe");
        assert!(matches!(old, OperationResponse::Empty), "{old:?}");
        fx.registry.park_fanout_lanes();
        fx.client_queued(fx.w, put("k", v(1))).await;
        assert!(
            fx.registry.unregister(fx.s, "old"),
            "the last subscription goes"
        );
        let writer = if own { fx.s } else { fx.w };
        fx.client_queued(writer, put("k", v(2))).await;
        assert_eq!(
            fx.lanes().entries(fx.lane("k")),
            2,
            "W2 is queued behind W1"
        );
        let (begun, task) = fx.spawn_counted();

        let (snapshot, view) = fx.release_and_view(begun, task).await;
        assert_eq!(snapshot.get("k"), Some(&v(2)), "the snapshot holds W2");
        assert_eq!(view.get("k"), Some(&v(2)), "the view ends on W2");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_newer_write_is_not_folded_under_a_queued_older_one_after_the_last_unsubscribe() {
        a_newer_write_after_the_last_unsubscribe(false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_newer_own_write_is_not_folded_under_a_queued_older_one_after_the_last_unsubscribe() {
        a_newer_write_after_the_last_unsubscribe(true).await;
    }

    /// A SERVER_EVENT that cannot be encoded disconnects its target, and the
    /// same entry's live-query delivery still runs: `w` watches the map and is
    /// the event's one target; S, whose buffer is open, writes its own `k`, is
    /// excluded from the `SERVER_EVENT`, stays connected, and gets a snapshot
    /// carrying `k`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_event_that_cannot_be_encoded_still_runs_the_live_query_delivery() {
        let mut fx = live();
        fx.watch_map().await;
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        fx.lanes().fail_next_server_event_encode();
        fx.client(fx.s, put("k", v(1))).await;
        assert!(
            !fx.lanes().take_server_event_encode_failure(),
            "the armed failure was the write's"
        );
        let w = fx.conns.get(fx.w).expect("w registered");
        assert!(
            w.owed_closed(),
            "the SERVER_EVENT that failed to encode disconnects its target"
        );

        let returned = release(hold, task).await;
        assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");
        let s = fx.conns.get(fx.s).expect("s registered");
        assert!(
            !s.owed_closed(),
            "S, excluded from the SERVER_EVENT, stays connected"
        );
        assert!(!s.is_cancelled(), "S is not cancelled");
        let (snapshot, _) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(
            snapshot.get("k"),
            Some(&v(1)),
            "the live-query delivery captured S's own write"
        );
    }

    // ---- TG-LIVE-006: the subscribe task, its bounds and its answers ----

    /// A [`live`] fixture whose query service runs `scan_permits` scans and
    /// admits `tasks_max` subscribe tasks at once.
    fn live_bounded(scan_permits: usize, tasks_max: usize) -> Live {
        let mut fx = live();
        fx.svc = Arc::new(
            QueryService::new(
                Arc::clone(&fx.registry),
                Arc::clone(&fx.factory),
                Arc::clone(&fx.conns),
                10_000,
                None,
                #[cfg(feature = "datafusion")]
                None,
            )
            .with_scan_permits(scan_permits)
            .with_subscribe_tasks_max(tasks_max),
        );
        fx
    }

    impl Live {
        /// A live subscribe of `query` on `map` as `query_id` from `conn`.
        fn subscribe_from(
            &self,
            conn: ConnectionId,
            query_id: &str,
            map: &str,
            query: Query,
        ) -> Operation {
            let mut op = self.subscribe_op(query_id, map, None);
            if let Operation::QuerySubscribe { ctx, payload } = &mut op {
                ctx.connection_id = Some(conn);
                payload.payload.query = query;
            }
            op
        }

        /// Sends `op` and returns once its prefix answered, with that answer.
        async fn prefix(&self, op: Operation) -> Result<OperationResponse, OperationError> {
            Arc::clone(&self.svc).oneshot(op).await
        }

        /// A connection of its own, with its receiver.
        fn connect(&self) -> (ConnectionId, Rx) {
            let (handle, rx) = self.conns.register(ConnectionKind::Client, &test_config());
            (handle.id, rx)
        }
    }

    /// The value of the gauge or counter line `series` in a render, `None` when
    /// absent.
    fn rendered_value(rendered: &str, series: &str) -> Option<f64> {
        rendered
            .lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
            .map(|value| value.trim().parse().expect("a number"))
    }

    /// Polls `cond` every 10 ms until it holds; panics naming `what` after
    /// `within`.
    async fn eventually(what: &str, within: std::time::Duration, mut cond: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + within;
        while !cond() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "not within {within:?}: {what}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Runs `body` on a current-thread runtime under a fresh recorder, so the
    /// subscribe tasks report to it, and returns the recorder's handle.
    fn with_recorder<F: std::future::Future<Output = ()>>(
        body: impl FnOnce(metrics_exporter_prometheus::PrometheusHandle) -> F,
    ) {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(body(render));
        });
    }

    /// TG-LIVE-006: a subscribe whose connection's token is cancelled while it
    /// is task_a ends at once: its task is gone, nothing of it stays registered or
    /// reserved, and it sends nothing once the hold would have let it go on.
    #[test]
    fn a_cancelled_connection_ends_its_subscribe_task() {
        with_recorder(|render| async move {
            let tasks = || rendered_value(&render.render(), "topgun_query_subscribe_tasks");
            let mut fx = live();
            let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
            let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
            let answered = fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
            assert!(matches!(answered, Ok(OperationResponse::Empty)));
            hold.wait_reached().await;
            assert_eq!(tasks(), Some(1.0));
            fx.conns.get(fx.s).expect("s").cancel.cancel();
            let ended = tokio::time::timeout(std::time::Duration::from_secs(1), end.ended())
                .await
                .expect("the task ends within 1 s");
            assert!(matches!(ended, TailEnd::Cancelled), "{ended:?}");
            assert_eq!(tasks(), Some(0.0));
            assert!(fx
                .registry
                .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
                .is_none());
            assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
            hold.release();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());
        });
    }

    /// A one-shot of `query_id` on the live map whose answer goes to the
    /// returned receiver; it names no connection.
    fn one_shot_of_a_caller(
        fx: &Live,
        query_id: &str,
    ) -> (Operation, tokio::sync::oneshot::Receiver<QueryRespPayload>) {
        let (answer, answered) = tokio::sync::oneshot::channel();
        let mut op = fx.subscribe_op(query_id, LIVE_MAP, None);
        if let Operation::QuerySubscribe { ctx, payload } = &mut op {
            ctx.connection_id = None;
            ctx.subscribe_slot = Some(SubscribeSlot::for_answer(answer));
            payload.payload.snapshot_only = true;
        }
        (op, answered)
    }

    /// Neither a task nor a permit of the fixture's one task and one scan is
    /// left, and no connection saw or registered anything.
    fn nothing_is_left(fx: &mut Live, connections: usize) {
        assert_eq!(fx.svc.subscribe_tasks.available_permits(), 1, "task permit");
        assert_eq!(fx.svc.scan_permits.available_permits(), 1, "scan permit");
        assert_eq!(fx.registry.subscription_count(), 0);
        assert_eq!(fx.conns.count(), connections, "no connection was made");
        assert!(fx.s_rx.try_recv().is_err(), "no connection was sent to");
    }

    /// TG-LIVE-006 (f): a caller without a connection gets the one answer of its
    /// one-shot, or the counted failure of a scan that panicked, and the task has
    /// then given everything back.
    #[test]
    fn a_one_shot_without_a_connection_is_answered_to_its_caller() {
        with_recorder(|render| async move {
            let failures = || {
                rendered_value(
                    &render.render(),
                    "topgun_query_sub_failures_total{kind=\"internal\"}",
                )
            };
            let mut fx = live_bounded(1, 1);
            let connections = fx.conns.count();
            fx.client(fx.w, put("k", v(1))).await;
            while fx.s_rx.try_recv().is_ok() {}

            let end = fx.svc.test_tail_end(None, "good");
            let (op, answered) = one_shot_of_a_caller(&fx, "good");
            assert!(matches!(fx.prefix(op).await, Ok(OperationResponse::Empty)));
            let answer = answered.await.expect("an answer");
            assert_eq!(answer.query_id, "good");
            assert_eq!(answer.error, None);
            let rows: Vec<_> = answer
                .results
                .into_iter()
                .map(|r| (r.key, r.value))
                .collect();
            assert_eq!(rows, vec![("k".to_string(), v(1))]);
            assert!(matches!(end.ended().await, TailEnd::Completed(Ok(_))));
            nothing_is_left(&mut fx, connections);
            assert_eq!(failures(), Some(0.0));

            let end = fx.svc.test_tail_end(None, "bad");
            fx.svc.panic_tail_once("bad");
            let (op, answered) = one_shot_of_a_caller(&fx, "bad");
            assert!(matches!(fx.prefix(op).await, Ok(OperationResponse::Empty)));
            let answer = answered.await.expect("a panic is answered too");
            assert_eq!(
                answer,
                query_sub_failed("bad", &OperationError::Internal(anyhow::anyhow!("any")))
            );
            assert!(matches!(end.ended().await, TailEnd::Panicked));
            nothing_is_left(&mut fx, connections);
            assert_eq!(failures(), Some(1.0), "counted once");
        });
    }

    /// TG-LIVE-006 (f): a caller that leaves ends its query at once: while the
    /// scan is held, while it waits for a scan permit, and while the operation is
    /// still in the worker's inbox, where no task starts.
    #[test]
    fn a_one_shot_ends_when_its_caller_leaves() {
        with_recorder(|render| async move {
            let tasks = || rendered_value(&render.render(), "topgun_query_subscribe_tasks");
            let mut fx = live_bounded(1, 1);
            let connections = fx.conns.count();

            // In its scan. The hold is not released, so only the caller ends it.
            let mut hold = fx.svc.test_hold_after_scan("held");
            let end = fx.svc.test_tail_end(None, "held");
            let (op, answered) = one_shot_of_a_caller(&fx, "held");
            assert!(matches!(fx.prefix(op).await, Ok(OperationResponse::Empty)));
            hold.wait_reached().await;
            assert_eq!(fx.svc.scan_permits.available_permits(), 0);
            assert_eq!(tasks(), Some(1.0));
            drop(answered);
            let ended = tokio::time::timeout(Duration::from_secs(1), end.ended())
                .await
                .expect("the task ends within 1 s");
            assert!(matches!(ended, TailEnd::Cancelled), "{ended:?}");
            assert_eq!(tasks(), Some(0.0));
            nothing_is_left(&mut fx, connections);

            // Waiting for its scan permit.
            let busy = Arc::clone(&fx.svc.scan_permits)
                .try_acquire_owned()
                .expect("the one scan permit");
            let end = fx.svc.test_tail_end(None, "waiting");
            let (op, answered) = one_shot_of_a_caller(&fx, "waiting");
            assert!(matches!(fx.prefix(op).await, Ok(OperationResponse::Empty)));
            let waiters = || rendered_value(&render.render(), SCAN_WAITERS);
            eventually("a scan waiter", Duration::from_secs(2), || {
                waiters() == Some(1.0)
            })
            .await;
            drop(answered);
            let ended = tokio::time::timeout(Duration::from_secs(1), end.ended())
                .await
                .expect("the task ends within 1 s");
            assert!(matches!(ended, TailEnd::Cancelled), "{ended:?}");
            assert_eq!(waiters(), Some(0.0));
            drop(busy);
            nothing_is_left(&mut fx, connections);

            // In the inbox: the prefix finds the caller gone.
            let (op, answered) = one_shot_of_a_caller(&fx, "queued");
            drop(answered);
            assert!(matches!(fx.prefix(op).await, Ok(OperationResponse::Empty)));
            assert_eq!(tasks(), Some(0.0), "no task was started");
            nothing_is_left(&mut fx, connections);
        });
    }

    /// TG-LIVE-006 (f): the place for one answer does not stand for a
    /// connection: a live subscribe with it, and a one-shot with neither, are
    /// errors, and the caller learns that no answer comes.
    #[tokio::test]
    async fn a_subscribe_with_nobody_to_send_to_is_an_error() {
        let mut fx = live_bounded(1, 1);
        let connections = fx.conns.count();
        let (mut op, answered) = one_shot_of_a_caller(&fx, "live");
        if let Operation::QuerySubscribe { payload, .. } = &mut op {
            payload.payload.snapshot_only = false;
        }
        let refused = fx.prefix(op).await;
        assert!(matches!(refused, Err(OperationError::Internal(_))));
        assert!(answered.await.is_err());

        let (mut op, _) = one_shot_of_a_caller(&fx, "nobody");
        if let Operation::QuerySubscribe { ctx, .. } = &mut op {
            ctx.subscribe_slot = None;
        }
        let refused = fx.prefix(op).await;
        assert!(matches!(refused, Err(OperationError::Internal(_))));
        nothing_is_left(&mut fx, connections);
    }

    /// TG-LIVE-006: an unsubscribe that runs while the subscribe scans leaves
    /// no registration, and the subscribe sends nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unsubscribe_after_a_held_subscribe_leaves_no_registration() {
        let mut fx = live();
        let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
        let task = fx.spawn_subscribe(None);
        hold.wait_reached().await;
        Arc::clone(&fx.svc)
            .oneshot(query_unsubscribe(fx.s, LIVE_ID))
            .await
            .expect("unsubscribe");
        let returned = release(hold, task).await;
        assert!(matches!(returned, OperationResponse::Empty), "{returned:?}");
        assert_eq!(fx.registry.subscription_count(), 0);
        assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());
    }

    /// TG-LIVE-006: an unsubscribe that runs while the subscribe waits for its
    /// scan permit removes the reservation; the subscribe then registers and
    /// sends nothing, and passes the permit on.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unsubscribe_while_waiting_for_a_permit_leaves_nothing() {
        let mut fx = live_bounded(1, SUBSCRIBE_TASKS_MAX);
        let (a, mut a_rx) = fx.connect();
        let mut hold = fx.svc.test_hold_after_scan("a");
        let task_a = spawn_subscribe_op(
            &fx.svc,
            fx.subscribe_from(a, "a", "other", Query::default()),
        );
        hold.wait_reached().await;

        let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
        let answered = fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
        assert!(matches!(answered, Ok(OperationResponse::Empty)));
        assert!(fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
        assert!(fx
            .registry
            .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
            .is_none());
        Arc::clone(&fx.svc)
            .oneshot(query_unsubscribe(fx.s, LIVE_ID))
            .await
            .expect("unsubscribe");
        assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));

        hold.release();
        task_a.await.expect("join").expect("a");
        let ended = end.ended().await;
        assert!(matches!(ended, TailEnd::ReservationLost), "{ended:?}");
        assert!(fx
            .registry
            .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
            .is_none());
        assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
        assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());
        assert_eq!(query_frames(&mut a_rx, "a").len(), 1, "a's snapshot");
        assert_eq!(
            fx.svc.scan_permits.available_permits(),
            1,
            "the permit is back"
        );
    }

    /// A query with one good and then one bad regular expression.
    fn with_a_bad_pattern() -> Query {
        let regex = |pattern: &str| PredicateNode {
            op: PredicateOp::Regex,
            attribute: Some("a".to_string()),
            value: Some(pattern.into()),
            ..PredicateNode::default()
        };
        Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Or,
                // Compiled from the last to the first.
                children: Some(vec![regex("a(?=b)"), regex("^a")]),
                ..PredicateNode::default()
            }),
            ..Query::default()
        }
    }

    /// How often `pattern` was compiled. Tests run side by side, so each counts
    /// patterns no other one uses.
    fn compilations(pattern: &str) -> u64 {
        crate::service::domain::predicate::CLIENT_COMPILATIONS
            .get(pattern)
            .map_or(0, |count| *count)
    }

    fn on_t(op: PredicateOp, value: &str) -> PredicateNode {
        PredicateNode {
            op,
            attribute: Some("t".to_string()),
            value: Some(value.into()),
            ..PredicateNode::default()
        }
    }

    fn filtered_by(predicate: PredicateNode) -> Query {
        Query {
            predicate: Some(predicate),
            ..Query::default()
        }
    }

    /// `{t: text}`.
    fn worded(text: &str) -> rmpv::Value {
        rmpv::Value::Map(vec![("t".into(), text.into())])
    }

    /// TG-PRED-001: a query compiles each pattern for its check and for its scan,
    /// and the live queries once for all of them, whatever the number of records and
    /// writes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_compiles_its_patterns_a_fixed_number_of_times() {
        const QUERIES: usize = 33;
        let mut fx = live();
        for n in 0..2_000 {
            fx.client(fx.w, put(&format!("k{n}"), worded(&format!("row {n}"))))
                .await;
        }
        let pattern = |n: usize| format!("^(row|counted) {n}$");
        for n in 0..QUERIES {
            // Two operators and the same leaf twice.
            let regex = on_t(PredicateOp::Regex, &pattern(n));
            let like = on_t(PredicateOp::Like, &format!("%counted like {n}%"));
            let query = filtered_by(PredicateNode {
                op: PredicateOp::Or,
                children: Some(vec![regex.clone(), like, regex]),
                ..PredicateNode::default()
            });
            let id = format!("q{n}");
            let end = fx.svc.test_tail_end(fx.s, &id);
            fx.prefix(fx.subscribe_from(fx.s, &id, LIVE_MAP, query))
                .await
                .expect("admitted");
            end.ended().await;
            let (rows, _) = snapshot_first(query_frames(&mut fx.s_rx, &id));
            assert_eq!(rows.into_keys().collect::<Vec<_>>(), [format!("k{n}")]);
        }
        // One with as many patterns as a predicate may have: a store that is too small
        // for them drops each before it is asked for again.
        let widest = |n: usize| format!("^widest {n} of them$");
        let leaves = (0..32).map(|n| on_t(PredicateOp::Regex, &widest(n)));
        let query = filtered_by(PredicateNode {
            op: PredicateOp::Or,
            children: Some(leaves.collect()),
            ..PredicateNode::default()
        });
        let end = fx.svc.test_tail_end(fx.s, "widest");
        fx.prefix(fx.subscribe_from(fx.s, "widest", LIVE_MAP, query))
            .await
            .expect("admitted");
        end.ended().await;
        for write in 0..100 {
            fx.client(
                fx.w,
                put("k0", worded(&format!("counted {}", write % QUERIES))),
            )
            .await;
        }
        for n in 0..QUERIES {
            for text in [pattern(n), format!("%counted like {n}%"), widest(n % 32)] {
                let count = compilations(&text);
                assert!((1..=3).contains(&count), "{text}: {count} compilations");
            }
        }
    }

    /// TG-PRED-001: a pattern that does not compile, needs too much or is to be read
    /// from the record refuses the query, one-shot and live, also under `not`.
    #[tokio::test]
    async fn a_query_with_a_refused_pattern_is_answered_with_an_error() {
        let referring = |op| PredicateNode {
            value_ref: Some("data.p".to_string()),
            ..on_t(op, "a")
        };
        let mut fx = live();
        let same = rmpv::Value::Map(vec![("t".into(), "a".into()), ("p".into(), "a".into())]);
        fx.client(fx.w, put("k", same)).await;
        for (at, (predicate, refused)) in [
            (on_t(PredicateOp::Regex, "("), true),
            (on_t(PredicateOp::Regex, r"\w{400}"), true),
            (on_t(PredicateOp::Like, &"_".repeat(4_000)), true),
            (referring(PredicateOp::Regex), true),
            (referring(PredicateOp::Like), true),
            (referring(PredicateOp::Eq), false),
        ]
        .into_iter()
        .enumerate()
        {
            let not = PredicateNode {
                op: PredicateOp::Not,
                children: Some(vec![predicate.clone()]),
                ..PredicateNode::default()
            };
            for (under, predicate) in [("", predicate), ("not ", not)] {
                for snapshot_only in [true, false] {
                    let id = format!("{under}{at} {snapshot_only}");
                    let query = filtered_by(predicate.clone());
                    let mut op = fx.subscribe_from(fx.s, &id, LIVE_MAP, query);
                    if let Operation::QuerySubscribe { payload, .. } = &mut op {
                        payload.payload.snapshot_only = snapshot_only;
                    }
                    let end = fx.svc.test_tail_end(fx.s, &id);
                    fx.prefix(op).await.expect("admitted");
                    end.ended().await;
                    let frames = query_frames(&mut fx.s_rx, &id);
                    let [Message::QueryResp(resp)] = frames.as_slice() else {
                        panic!("{id}: {frames:?}");
                    };
                    let registered = fx.registry.get_subscription(LIVE_MAP, fx.s, &id);
                    if refused {
                        assert_eq!(resp.payload.code.as_deref(), Some(QUERY_FAILED), "{id}");
                        assert_eq!(
                            resp.payload.error.as_deref(),
                            Some(
                                "a regular expression of the query is invalid, or its patterns are too many or too large"
                            )
                        );
                        assert!(registered.is_none(), "{id}");
                    } else {
                        assert_eq!(resp.payload.error, None, "{id}");
                        let found = usize::from(under.is_empty());
                        assert_eq!(resp.payload.results.len(), found, "{id}");
                        assert_eq!(registered.is_some(), !snapshot_only, "{id}");
                    }
                }
            }
        }
    }

    /// TG-PRED-001: what the patterns of a query take together is judged when it
    /// subscribes, with the same answer whether the map has records or not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_whose_patterns_take_too_much_together_is_refused_on_an_empty_map() {
        let words = crate::service::domain::predicate::standing_for_words(75);
        let or = |n: usize| PredicateNode {
            op: PredicateOp::Or,
            children: Some(
                (0..n)
                    .map(|n| on_t(PredicateOp::Regex, &format!("{words}{n}")))
                    .collect(),
            ),
            ..PredicateNode::default()
        };
        let mut fx = live();
        for filled in [false, true] {
            if filled {
                fx.client(fx.w, put("k", worded("a"))).await;
            }
            // Two of some 2.8 MiB fit into the 8 of a predicate, three do not.
            for (n, refused) in [(2, false), (3, true)] {
                for snapshot_only in [true, false] {
                    let id = format!("{filled} {n} {snapshot_only}");
                    let mut op = fx.subscribe_from(fx.s, &id, LIVE_MAP, filtered_by(or(n)));
                    if let Operation::QuerySubscribe { payload, .. } = &mut op {
                        payload.payload.snapshot_only = snapshot_only;
                    }
                    let end = fx.svc.test_tail_end(fx.s, &id);
                    fx.prefix(op).await.expect("admitted");
                    end.ended().await;
                    let frames = query_frames(&mut fx.s_rx, &id);
                    let [Message::QueryResp(resp)] = frames.as_slice() else {
                        panic!("{id}: {frames:?}");
                    };
                    let text = "a regular expression of the query is invalid, or its patterns are too many or too large";
                    assert_eq!(
                        resp.payload.error.as_deref(),
                        refused.then_some(text),
                        "{id}"
                    );
                    assert_eq!(
                        resp.payload.code.as_deref(),
                        refused.then_some(QUERY_FAILED),
                        "{id}"
                    );
                    let registered = fx.registry.get_subscription(LIVE_MAP, fx.s, &id);
                    assert_eq!(registered.is_some(), !refused && !snapshot_only, "{id}");
                }
            }
        }
    }

    /// TG-READ-001: where the store cannot be scanned to its end, a query is answered
    /// with an error, not with the resident rows, bounded or not, one-shot and live;
    /// once it can, with every row.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_query_over_a_store_that_cannot_be_scanned_is_an_error() {
        use crate::storage::factory::test_store::TestStore;
        for first_batch in [true, false] {
            let store = Arc::new(TestStore::new(1));
            for key in ["stored-1", "stored-2"] {
                let row = RecordValue::Lww {
                    value: make_value_map(vec![("v", Value::Int(1))]),
                    timestamp: crate::storage::factory::ttl_fixture::ts(1_000),
                    ttl_ms: None,
                };
                store.put_row(LIVE_MAP, key, row);
            }
            let factory =
                RecordStoreFactory::new(StorageConfig::default(), Arc::clone(&store) as _, vec![]);
            let mut fx = live_over(Arc::new(factory), test_config().outbound_channel_capacity);
            fx.client(fx.w, put("resident", v(1))).await;
            for fails in [true, false] {
                if first_batch {
                    store.fail_scans(LIVE_MAP, fails);
                } else if fails {
                    store.fail_resumed_scans(LIVE_MAP);
                } else {
                    // A batch that failed once in the middle fails for good here.
                    break;
                }
                for limit in [None, Some(10)] {
                    for snapshot_only in [true, false] {
                        let id = format!("{fails} {limit:?} {snapshot_only}");
                        let query = Query {
                            limit,
                            ..Query::default()
                        };
                        let mut op = fx.subscribe_from(fx.s, &id, LIVE_MAP, query);
                        if let Operation::QuerySubscribe { payload, .. } = &mut op {
                            payload.payload.snapshot_only = snapshot_only;
                        }
                        let end = fx.svc.test_tail_end(fx.s, &id);
                        fx.prefix(op).await.expect("admitted");
                        end.ended().await;
                        let frames = query_frames(&mut fx.s_rx, &id);
                        let [Message::QueryResp(resp)] = frames.as_slice() else {
                            panic!("{id}: {frames:?}");
                        };
                        let payload = &resp.payload;
                        let code = payload.code.as_deref();
                        assert_eq!(code, fails.then_some(QUERY_FAILED), "{id}");
                        let rows = if fails { 0 } else { 3 };
                        assert_eq!(payload.results.len(), rows, "{id}");
                        let live = fx.registry.get_subscription(LIVE_MAP, fx.s, &id);
                        assert_eq!(live.is_some(), !fails && !snapshot_only, "{id}");
                    }
                }
            }
        }
    }

    /// TG-LIVE-006: while a live subscribe's regular expressions are compiled,
    /// an unsubscribe removes its reservation: the subscribe then sends nothing
    /// and counts nothing, though a pattern is bad. Left alone, it is answered
    /// once. Either way its reservation and its node permit are gone.
    #[test]
    #[allow(clippy::float_cmp)]
    fn a_refused_pattern_releases_what_the_subscribe_held() {
        with_recorder(|render| async move {
            let refused = || {
                rendered_value(
                    &render.render(),
                    "topgun_query_sub_failures_total{kind=\"unreadable_query\"}",
                )
            };
            let mut fx = live_bounded(1, 1);
            for unsubscribe in [true, false] {
                let mut hold = fx.svc.test_hold_in_pattern_check(LIVE_ID);
                let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
                let op = fx.subscribe_from(fx.s, LIVE_ID, LIVE_MAP, with_a_bad_pattern());
                let answered = fx.prefix(op).await;
                assert!(matches!(answered, Ok(OperationResponse::Empty)));
                hold.wait_reached().await;
                assert!(fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
                if unsubscribe {
                    Arc::clone(&fx.svc)
                        .oneshot(query_unsubscribe(fx.s, LIVE_ID))
                        .await
                        .expect("unsubscribe");
                    assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
                }
                hold.release();
                let ended = end.ended().await;
                assert_eq!(
                    matches!(ended, TailEnd::ReservationLost),
                    unsubscribe,
                    "{ended:?}"
                );
                let frames = query_frames(&mut fx.s_rx, LIVE_ID);
                assert_eq!(frames.len(), usize::from(!unsubscribe), "{frames:?}");
                assert_eq!(refused(), Some(f64::from(u8::from(!unsubscribe))));
                assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
                assert_eq!(fx.registry.subscription_count(), 0);
                assert_eq!(fx.svc.subscribe_tasks.available_permits(), 1);
                assert_eq!(fx.svc.scan_permits.available_permits(), 1);
            }
        });
    }

    /// TG-LIVE-006: a check of regular expressions that outlasts the limit of a
    /// scan is answered as such a scan is, live and one-shot, and gives back its
    /// reservation and its node permit; until then it holds them.
    #[test]
    #[allow(clippy::float_cmp)]
    fn a_pattern_check_past_the_limit_of_a_scan_is_answered_and_releases() {
        with_recorder(|render| async move {
            let mut fx = live_bounded(1, 1);
            tokio::time::pause();
            let limit = Duration::from_millis(QueryConfig::default().timeout_ms);
            for (count, snapshot_only) in [(1.0, false), (2.0, true)] {
                // Never released: only the limit ends this check.
                let mut hold = fx.svc.test_hold_in_pattern_check(LIVE_ID);
                let mut end = fx.svc.test_tail_end(fx.s, LIVE_ID);
                let mut op = fx.subscribe_from(fx.s, LIVE_ID, LIVE_MAP, with_a_bad_pattern());
                if let Operation::QuerySubscribe { payload, .. } = &mut op {
                    payload.payload.snapshot_only = snapshot_only;
                }
                let started = tokio::time::Instant::now();
                fx.prefix(op).await.expect("admitted");
                hold.wait_reached().await;
                tokio::time::sleep_until(started + limit - Duration::from_millis(100)).await;
                assert!(!end.is_ended(), "ended before the limit");
                assert_eq!(fx.svc.subscribe_tasks.available_permits(), 0);

                let ended = end.ended().await;
                assert!(
                    matches!(ended, TailEnd::Completed(Err(OperationError::Internal(_)))),
                    "{ended:?}"
                );
                let frames = query_frames(&mut fx.s_rx, LIVE_ID);
                assert!(
                    matches!(frames.as_slice(), [Message::QueryResp(resp)]
                        if resp.payload.code.as_deref() == Some(QUERY_FAILED)
                            && resp.payload.error.as_deref()
                                == Some("the query could not be served: internal")),
                    "{frames:?}"
                );
                assert_eq!(
                    rendered_value(
                        &render.render(),
                        "topgun_query_sub_failures_total{kind=\"internal\"}",
                    ),
                    Some(count)
                );
                assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
                assert_eq!(fx.registry.subscription_count(), 0);
                assert_eq!(fx.svc.subscribe_tasks.available_permits(), 1);
            }
        });
    }

    /// TG-LIVE-006: a live subscribe that fails after the client unsubscribed
    /// it, or after a newer subscribe of the same id replaced it, sends no
    /// `QUERY_FAILED` and leaves the newer registration in place; a panic is
    /// still counted.
    #[test]
    #[allow(clippy::too_many_lines, clippy::float_cmp)]
    fn a_failure_after_an_unsubscribe_or_a_replacement_sends_nothing() {
        with_recorder(|render| async move {
            let internal = || {
                rendered_value(
                    &render.render(),
                    "topgun_query_sub_failures_total{kind=\"internal\"}",
                )
            };
            let panics = || rendered_value(&render.render(), "topgun_operation_panics_total");
            let panics_before = panics().unwrap_or(0.0);

            // (b) A failure after an unsubscribe.
            let mut fx = live();
            let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
            let first = fx.spawn_subscribe(None);
            hold.wait_reached().await;
            Arc::clone(&fx.svc)
                .oneshot(query_unsubscribe(fx.s, LIVE_ID))
                .await
                .expect("unsubscribe");
            fx.svc.fail_snapshot_encode_once(LIVE_ID);
            hold.release();
            assert!(first.await.expect("join").is_err(), "the encode failure");
            assert_eq!(fx.registry.subscription_count(), 0);
            assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());
            assert_eq!(internal(), Some(0.0));

            // (c) An encode failure of a replaced subscribe; (d) a panic.
            for panic in [false, true] {
                let mut fx = live();
                let mut hold = fx.svc.test_hold_after_scan(LIVE_ID);
                let first = fx.spawn_subscribe(None);
                hold.wait_reached().await;
                Arc::clone(&fx.svc)
                    .oneshot(query_unsubscribe(fx.s, LIVE_ID))
                    .await
                    .expect("unsubscribe");
                let second = subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None))
                    .await
                    .expect("the second subscribe");
                assert!(matches!(second, OperationResponse::Empty));
                assert_eq!(
                    query_frames(&mut fx.s_rx, LIVE_ID).len(),
                    1,
                    "#2's snapshot"
                );
                let second_buffer = fx.buffer();
                if panic {
                    fx.svc.panic_tail_once(LIVE_ID);
                } else {
                    fx.svc.fail_snapshot_encode_once(LIVE_ID);
                }
                hold.release();
                assert!(first.await.expect("join").is_err(), "panic={panic}");
                assert!(
                    query_frames(&mut fx.s_rx, LIVE_ID).is_empty(),
                    "panic={panic}: no QUERY_FAILED of the replaced subscribe"
                );
                assert!(
                    Arc::ptr_eq(&fx.buffer(), &second_buffer),
                    "panic={panic}: the registration is #2's"
                );
            }
            assert_eq!(internal(), Some(0.0));
            assert_eq!(panics(), Some(panics_before + 1.0));
        });
    }

    /// TG-LIVE-006: past the bound of admitted subscribe tasks a subscribe,
    /// live or one-shot, is refused `Overloaded` before anything is reserved or
    /// registered; once a task ends, the next one is served.
    #[tokio::test(flavor = "multi_thread")]
    async fn subscribe_tasks_past_the_bound_are_refused_before_registering() {
        let mut fx = live_bounded(2, 1);
        let (a, _a_rx) = fx.connect();
        let mut hold = fx.svc.test_hold_after_scan("a");
        let task_a = spawn_subscribe_op(
            &fx.svc,
            fx.subscribe_from(a, "a", "other", Query::default()),
        );
        hold.wait_reached().await;

        let live = fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
        assert!(matches!(live, Err(OperationError::Overloaded)), "{live:?}");
        assert!(!fx.registry.is_reserved(LIVE_MAP, fx.s, LIVE_ID));
        assert!(fx
            .registry
            .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
            .is_none());
        let mut once = fx.subscribe_op("once", LIVE_MAP, None);
        if let Operation::QuerySubscribe { payload, .. } = &mut once {
            payload.payload.snapshot_only = true;
        }
        let once = fx.prefix(once).await;
        assert!(matches!(once, Err(OperationError::Overloaded)), "{once:?}");
        assert!(query_frames(&mut fx.s_rx, LIVE_ID).is_empty());

        hold.release();
        task_a.await.expect("join").expect("a");
        let third = subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None))
            .await
            .expect("the third subscribe");
        assert!(matches!(third, OperationResponse::Empty));
        assert_eq!(query_frames(&mut fx.s_rx, LIVE_ID).len(), 1, "its snapshot");
    }

    /// TG-LIVE-006: a live subscribe whose snapshot cannot be encoded is
    /// answered `QUERY_FAILED` by its task and leaves no registration; the
    /// operation itself answered `Empty`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tail_that_cannot_encode_is_answered_query_failed() {
        let mut fx = live();
        fx.svc.fail_snapshot_encode_once(LIVE_ID);
        let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
        let answered = fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
        assert!(
            matches!(answered, Ok(OperationResponse::Empty)),
            "{answered:?}"
        );
        let ended = end.ended().await;
        assert!(
            matches!(ended, TailEnd::Completed(Err(OperationError::Internal(_)))),
            "{ended:?}"
        );
        let frames = query_frames(&mut fx.s_rx, LIVE_ID);
        assert!(
            matches!(&frames[..], [Message::QueryResp(r)]
                if r.payload.code.as_deref() == Some(QUERY_FAILED)
                    && r.payload.error.as_deref()
                        == Some("the query could not be served: internal")),
            "{frames:?}"
        );
        assert_eq!(fx.registry.subscription_count(), 0);
    }

    /// TG-LIVE-006, TG-DISP-002: a subscribe task that panics is answered
    /// `QUERY_FAILED`, counted once, logged once at `ERROR` without its query
    /// id, leaves no registration, and the connection's next subscribe is
    /// served.
    #[test]
    fn a_panicking_subscribe_task_is_answered_and_counted() {
        #[derive(Clone, Default)]
        struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().expect("log").extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        const SECRET_ID: &str = "q-panics-a-secret-id";
        let captured = CapturedLog::default();
        let writer = captured.clone();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        );
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        tracing::dispatcher::with_default(&dispatch, || {
            with_recorder(|render| async move {
                let panics = || rendered_value(&render.render(), "topgun_operation_panics_total");
                let before = panics().unwrap_or(0.0);
                let mut fx = live();
                fx.svc.panic_tail_once(SECRET_ID);
                let answered = subscribe(&fx.svc, fx.subscribe_op(SECRET_ID, LIVE_MAP, None)).await;
                assert!(matches!(answered, Err(OperationError::Internal(_))));
                let frames = query_frames(&mut fx.s_rx, SECRET_ID);
                assert!(
                    matches!(&frames[..], [Message::QueryResp(r)]
                        if r.payload.code.as_deref() == Some(QUERY_FAILED)),
                    "{frames:?}"
                );
                assert_eq!(panics(), Some(before + 1.0));
                assert_eq!(fx.registry.subscription_count(), 0);
                let next = subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None))
                    .await
                    .expect("the next subscribe");
                assert!(matches!(next, OperationResponse::Empty));
                assert_eq!(query_frames(&mut fx.s_rx, LIVE_ID).len(), 1);
            });
        });
        let log = String::from_utf8(captured.0.lock().expect("log").clone()).expect("utf-8");
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("a query subscribe task panicked"))
            .collect();
        assert_eq!(lines.len(), 1, "{log}");
        assert!(lines[0].contains("ERROR"), "{}", lines[0]);
        assert!(
            lines[0].contains("task=\"query-subscribe\""),
            "{}",
            lines[0]
        );
        assert!(!log.contains(SECRET_ID), "the query id is logged: {log}");
    }

    /// TG-LIVE-006: the subscribe-task, scan-permit and subscribe-slot series
    /// are on the first render at zero, the failure counter with every error
    /// kind, and an error answer moves its kind's series.
    #[test]
    fn subscribe_metrics_render_from_zero() {
        with_recorder(|render| async move {
            let fx = live();
            let rendered = render.render();
            for series in [
                "topgun_query_subscribe_tasks",
                "topgun_query_scan_waiters",
                "topgun_query_scan_oldest_wait_seconds",
                "topgun_query_subscribe_slot_waiters",
                "topgun_query_subscribe_slot_oldest_wait_seconds",
                "topgun_query_subscribe_task_waiters",
                "topgun_query_subscribe_task_oldest_wait_seconds",
            ] {
                assert_eq!(rendered_value(&rendered, series), Some(0.0), "{series}");
            }
            for kind in ALL_ERROR_KINDS {
                let series = format!("topgun_query_sub_failures_total{{kind=\"{kind}\"}}");
                assert_eq!(rendered_value(&rendered, &series), Some(0.0), "{series}");
            }
            fx.svc.fail_snapshot_encode_once(LIVE_ID);
            let failed = subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await;
            assert!(failed.is_err());
            assert_eq!(
                rendered_value(
                    &render.render(),
                    "topgun_query_sub_failures_total{kind=\"internal\"}"
                ),
                Some(1.0)
            );
        });
    }

    /// TG-LIVE-006: with one scan permit task_a, a subscribe waits for it
    /// reserved and unregistered, a re-snapshot waits for it too, the wait is
    /// metered by depth and oldest age, a cancelled connection leaves the queue,
    /// and the release lets the next one scan; a waiting re-snapshot whose
    /// connection is cancelled is abandoned and never scans.
    #[test]
    #[allow(clippy::too_many_lines, clippy::float_cmp)]
    fn scans_wait_for_a_scan_permit_and_the_wait_is_metered() {
        with_recorder(|render| async move {
            let gauge = |series: &str| rendered_value(&render.render(), series);
            let second = std::time::Duration::from_secs(1);

            // C: a live subscribe on s, its snapshot received before A holds.
            let mut fx = live_bounded(1, SUBSCRIBE_TASKS_MAX);
            subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None))
                .await
                .expect("C");
            assert_eq!(query_frames(&mut fx.s_rx, LIVE_ID).len(), 1);
            let (a, _a_rx) = fx.connect();
            let (b, mut b_rx) = fx.connect();
            let mut hold = fx.svc.test_hold_after_scan("a");
            let task_a = spawn_subscribe_op(
                &fx.svc,
                fx.subscribe_from(a, "a", "other", Query::default()),
            );
            hold.wait_reached().await;

            let b_end = fx.svc.test_tail_end(b, "b");
            assert!(matches!(
                fx.prefix(fx.subscribe_from(b, "b", LIVE_MAP, Query::default()))
                    .await,
                Ok(OperationResponse::Empty)
            ));
            eventually("tasks 2 and waiters 1", second, || {
                gauge("topgun_query_subscribe_tasks") == Some(2.0)
                    && gauge("topgun_query_scan_waiters") == Some(1.0)
            })
            .await;
            eventually(
                "the oldest wait reaches 1 s",
                std::time::Duration::from_millis(2500),
                || gauge("topgun_query_scan_oldest_wait_seconds").is_some_and(|age| age >= 1.0),
            )
            .await;
            assert!(query_frames(&mut b_rx, "b").is_empty(), "no snapshot of B");
            assert!(fx.registry.get_subscription(LIVE_MAP, b, "b").is_none());
            assert!(fx.registry.is_reserved(LIVE_MAP, b, "b"));

            mark_for_resnapshot(&fx, LIVE_ID);
            eventually("the re-snapshot of C waits", second, || {
                gauge("topgun_query_scan_waiters") == Some(2.0)
            })
            .await;
            fx.conns.get(b).expect("b").cancel.cancel();
            eventually("B leaves the queue", second, || {
                gauge("topgun_query_scan_waiters") == Some(1.0)
            })
            .await;
            assert!(matches!(b_end.ended().await, TailEnd::Cancelled));
            assert!(!fx.registry.is_reserved(LIVE_MAP, b, "b"));

            hold.release();
            task_a.await.expect("join").expect("a");
            let s = fx.conns.get(fx.s).expect("s");
            let frames = read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await;
            assert!(
                matches!(frames.last(), Some(Message::QueryResp(r)) if r.payload.code.is_none()),
                "C's re-snapshot: {frames:?}"
            );
            eventually("the queue is empty", second, || {
                gauge("topgun_query_scan_waiters") == Some(0.0)
                    && gauge("topgun_query_scan_oldest_wait_seconds") == Some(0.0)
            })
            .await;

            // A waiting re-snapshot whose connection is cancelled.
            let abandoned = || {
                rendered_value(
                    &render.render(),
                    "topgun_live_resnapshots_total{outcome=\"abandoned\"}",
                )
                .unwrap_or(0.0)
            };
            let mut fx = live_bounded(1, SUBSCRIBE_TASKS_MAX);
            subscribe(&fx.svc, fx.subscribe_op(LIVE_ID, LIVE_MAP, None))
                .await
                .expect("C");
            assert_eq!(query_frames(&mut fx.s_rx, LIVE_ID).len(), 1);
            let (a, _a_rx) = fx.connect();
            let mut hold = fx.svc.test_hold_after_scan("a");
            let task_a = spawn_subscribe_op(
                &fx.svc,
                fx.subscribe_from(a, "a", "other", Query::default()),
            );
            hold.wait_reached().await;
            // Armed once A holds: the slot is free again, and a scan of C
            // would reach it.
            let mut c_scan = fx.svc.test_hold_after_scan(LIVE_ID);
            let before = abandoned();
            mark_for_resnapshot(&fx, LIVE_ID);
            eventually("the re-snapshot of C waits", second, || {
                gauge("topgun_query_scan_waiters") == Some(1.0)
            })
            .await;
            fx.conns.get(fx.s).expect("s").cancel.cancel();
            eventually("C's re-snapshot leaves the queue", second, || {
                gauge("topgun_query_scan_waiters") == Some(0.0)
            })
            .await;
            eventually("it is abandoned", second, || abandoned() == before + 1.0).await;
            hold.release();
            task_a.await.expect("join").expect("a");
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            assert!(!c_scan.is_reached(), "a scan of C ran");
        });
    }

    /// TG-LIVE-006: a live subscribe waiting for its scan permit captures
    /// nothing: more distinct keys of its map than its buffer holds are
    /// written meanwhile, and its snapshot holds them all, with no overflow and
    /// no update before it.
    #[test]
    #[allow(clippy::float_cmp)]
    fn a_subscribe_waiting_for_a_permit_on_a_hot_map_does_not_overflow() {
        const KEYS: usize = 5_000;
        const { assert!(KEYS > SNAPSHOT_BUFFER_CAPACITY) };
        with_recorder(|render| async move {
            let overflows = || {
                rendered_value(
                    &render.render(),
                    "topgun_query_snapshot_overflow_total{reason=\"buffer\"}",
                )
                .unwrap_or(0.0)
            };
            let before = overflows();
            let mut fx = live_bounded(1, SUBSCRIBE_TASKS_MAX);
            let (a, _a_rx) = fx.connect();
            let mut hold = fx.svc.test_hold_after_scan("a");
            let task_a = spawn_subscribe_op(
                &fx.svc,
                fx.subscribe_from(a, "a", "other", Query::default()),
            );
            hold.wait_reached().await;
            let end = fx.svc.test_tail_end(fx.s, LIVE_ID);
            assert!(matches!(
                fx.prefix(fx.subscribe_op(LIVE_ID, LIVE_MAP, None)).await,
                Ok(OperationResponse::Empty)
            ));
            eventually("B waits", std::time::Duration::from_secs(1), || {
                rendered_value(&render.render(), "topgun_query_scan_waiters") == Some(1.0)
            })
            .await;
            for i in 0..KEYS {
                let n = i64::try_from(i).expect("small");
                fx.client_queued(fx.w, put(&format!("hot-{i}"), v(n))).await;
            }
            fx.registry.fence_lanes().await;
            assert!(fx
                .registry
                .get_subscription(LIVE_MAP, fx.s, LIVE_ID)
                .is_none());
            assert!(
                query_frames(&mut fx.s_rx, LIVE_ID).is_empty(),
                "nothing of B yet"
            );

            hold.release();
            task_a.await.expect("join").expect("a");
            let ended = end.ended().await;
            assert!(
                matches!(ended, TailEnd::Completed(Ok(OperationResponse::Empty))),
                "{ended:?}"
            );
            let (rows, after) = snapshot_first(query_frames(&mut fx.s_rx, LIVE_ID));
            assert!(after.is_empty(), "{after:?}");
            assert_eq!(rows.len(), KEYS);
            assert_eq!(overflows(), before);
            assert_eq!(rows, fx.fresh_rows(Query::default()).await);
        });
    }

    // --- TG-LIVE-001(b): one window's pushes reach its stage in apply order ---

    impl Live {
        /// The live subscription of `s`.
        fn sub(&self) -> Arc<QuerySubscription> {
            self.registry
                .get_subscription(LIVE_MAP, self.s, LIVE_ID)
                .expect("registered")
        }

        /// The first key `{prefix}{n}` on another lane than `of`.
        fn key_off_lane(&self, of: &str, prefix: &str) -> String {
            assert!(self.lanes().lane_count() >= 2, "two lanes can interleave");
            (0..u32::MAX)
                .map(|n| format!("{prefix}{n}"))
                .find(|key| self.lane(key) != self.lane(of))
                .expect("a key on another lane")
        }

        /// The keys inside the first `limit` places of the subscription's
        /// window. No delivery may be parked in it: this takes its lock.
        fn in_window(&self, limit: usize) -> std::collections::BTreeSet<String> {
            self.sub()
                .live_window
                .ranks()
                .into_iter()
                .filter(|(_, rank)| *rank < limit)
                .map(|(key, _)| key)
                .collect()
        }

        /// Sends `op` from `conn` with an apply hold that parks the first
        /// delivery of `key` between its window apply and its push, and returns
        /// once it is parked, with the sender that releases it.
        async fn park_at_apply(
            &self,
            conn: ConnectionId,
            key: &str,
            op: ClientOp,
        ) -> std::sync::mpsc::Sender<()> {
            let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let gate = std::sync::Mutex::new(Some((reached_tx, release_rx)));
            let parked = key.to_string();
            self.registry
                .set_apply_hold(Some(Arc::new(move |key: &str, _: &[WindowDelta]| {
                    if key == parked {
                        let taken = gate.lock().expect("gate").take();
                        if let Some((reached, release)) = taken {
                            let _ = reached.send(());
                            let _ = release.recv_timeout(std::time::Duration::from_secs(10));
                        }
                    }
                })));
            self.client_queued(conn, op).await;
            tokio::task::spawn_blocking(move || {
                reached_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("parked");
            })
            .await
            .expect("join");
            release_tx
        }
    }

    /// `query_id`'s frames that reach `rx` within `within`, read until the
    /// first `QUERY_UPDATE` among them. The bound only limits how long a test
    /// waits for a frame that a parked delivery keeps from being sent.
    async fn query_update_within(
        rx: &mut Rx,
        query_id: &str,
        within: std::time::Duration,
    ) -> Vec<Message> {
        let deadline = tokio::time::Instant::now() + within;
        let mut frames = Vec::new();
        while tokio::time::Instant::now() < deadline {
            frames.extend(query_frames(rx, query_id));
            if frames
                .iter()
                .any(|frame| matches!(frame, Message::QueryUpdate { .. }))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        frames
    }

    /// `query_id`'s frames read as S's writer would within `within`, until
    /// its next `QUERY_RESP`.
    async fn snapshot_within(
        handle: &ConnectionHandle,
        rx: &mut Rx,
        query_id: &str,
        within: std::time::Duration,
    ) -> Vec<Message> {
        let deadline = tokio::time::Instant::now() + within;
        let mut frames = Vec::new();
        while tokio::time::Instant::now() < deadline {
            frames.extend(read_rest(handle, rx, query_id));
            if frames
                .iter()
                .any(|frame| matches!(frame, Message::QueryResp(_)))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        frames
    }

    /// Limit 2 by `v`, window `[a, k]`: a delivery of `k` parked after its
    /// apply (`UPDATE(k)`) and a delivery of `j` on another lane that displaces
    /// `k` (`ENTER(j)`, `LEAVE(k)`) reach the stage in the order of their
    /// applies, so the client does not end holding `k`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_displacement_cannot_be_pushed_before_the_update_it_followed() {
        let mut fx = live();
        let j = fx.key_off_lane("k", "j");
        fx.client(fx.w, put("a", v(1))).await;
        fx.client(fx.w, put("k", v(2))).await;
        fx.spawn_subscribe_query(by_v(2))
            .await
            .expect("join")
            .expect("subscribe");
        let s = fx.conns.get(fx.s).expect("s");
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(view.keys().collect::<Vec<_>>(), ["a", "k"]);

        let release = fx.park_at_apply(fx.w, "k", put("k", v(3))).await;
        fx.client_queued(fx.w, put(&j, v(0))).await;
        let early =
            query_update_within(&mut fx.s_rx, LIVE_ID, std::time::Duration::from_secs(1)).await;
        release.send(()).expect("release");
        fx.registry.fence_lanes().await;
        fx.registry.set_apply_hold(None);
        let mut frames = early;
        frames.extend(read_rest(&s, &mut fx.s_rx, LIVE_ID));
        apply_frames(&mut view, &frames);

        assert_eq!(
            view,
            fx.fresh_rows(by_v(2)).await,
            "the client ends at a fresh query's rows: {frames:?}"
        );
        assert_eq!(
            view.keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            fx.in_window(2)
        );
    }

    /// Limit 1 by `v`, window `[a]` with `k` retained: a delivery of a remove
    /// of `a` parked after its apply (`LEAVE(a)`, `ENTER(k)`) and a delivery of
    /// a remove of `k` on another lane (`LEAVE(k)`) reach the stage in the
    /// order of their applies, so the client does not end holding `k`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_promotion_cannot_be_pushed_after_the_leave_that_followed_it() {
        let mut fx = live();
        let a = fx.key_off_lane("k", "a");
        fx.client(fx.w, put("k", v(2))).await;
        fx.spawn_subscribe_query(by_v(1))
            .await
            .expect("join")
            .expect("subscribe");
        fx.client(fx.w, put(&a, v(1))).await;
        assert!(fx.sub().live_window.holds_past_limit(), "k is retained");
        let s = fx.conns.get(fx.s).expect("s");
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(view.keys().collect::<Vec<_>>(), [&a]);

        let release = fx.park_at_apply(fx.w, &a, remove(&a)).await;
        fx.client_queued(fx.w, remove("k")).await;
        let early =
            query_update_within(&mut fx.s_rx, LIVE_ID, std::time::Duration::from_secs(1)).await;
        release.send(()).expect("release");
        fx.registry.fence_lanes().await;
        fx.registry.set_apply_hold(None);
        let mut frames = early;
        frames.extend(read_rest(&s, &mut fx.s_rx, LIVE_ID));
        apply_frames(&mut view, &frames);

        assert_eq!(
            view,
            fx.fresh_rows(by_v(1)).await,
            "the client ends at a fresh query's rows: {frames:?}"
        );
        assert_eq!(
            view.keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            fx.in_window(1)
        );
    }

    /// The node shed a delivery's push calls for runs once the window lock is
    /// released, and still sheds. S's channel is three quarters full, so its
    /// entry stays staged; only the node budget is lowered, so the stage's own
    /// bounds do not mark the stream inside the push.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_shed_runs_with_no_window_lock_held() {
        let mut fx = live_over(make_factory(), 8);
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let sub = fx.sub();
        for _ in 0..6 {
            assert!(s.try_send(OutboundMessage::Close(None)));
        }
        fx.conns.stage_budget().set_limits(
            crate::network::delta_stage::STAGE_MAX_ENTRIES,
            crate::network::delta_stage::STAGE_MAX_BYTES,
            1,
        );
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let (probe_sub, probe_seen) = (Arc::clone(&sub), Arc::clone(&seen));
        fx.conns.set_shed_probe(Some(Arc::new(move || {
            probe_seen.lock().push(probe_sub.live_window.is_locked());
        })));
        fx.registry.deliver_mutation(
            &fx.conns,
            LIVE_MAP,
            "k",
            Some(&lww_record(v(1))),
            None,
            || 0,
        );
        fx.conns.set_shed_probe(None);

        let seen = seen.lock().clone();
        assert!(!seen.is_empty(), "the delivery ran a node shed");
        assert!(
            seen.iter().all(|locked| !locked),
            "the node shed ran under the window lock: {seen:?}"
        );
        assert!(s.stage.is_marked(&sub), "the shed marked S's stream");
    }

    /// A write delivered to a limited subscription whose connection is gone
    /// from the connection registry still moves its window.
    #[tokio::test]
    async fn a_delivery_with_no_handle_still_moves_the_window() {
        let mut t = TwoConnections::new();
        t.register_query(t.a, "qa", by_v(2));
        let sub = t
            .registry
            .get_subscription(LIVE_MAP, t.a, "qa")
            .expect("registered");
        let twin = LiveWindow::new(by_v(2).sort.unwrap_or_default(), Some(2));
        for (key, n) in [("k1", 1), ("k2", 2)] {
            t.write(key, Some(v(n)));
            let _ = twin.apply_mutation(key, Some(&v(n)), true);
        }
        let before = sub.live_window.ranks();
        assert_eq!(before, twin.ranks());

        assert!(t.conns.remove(t.a).is_some());
        t.write("k3", Some(v(0)));
        let _ = twin.apply_mutation("k3", Some(&v(0)), true);
        assert_ne!(
            sub.live_window.ranks(),
            before,
            "the write moved the window"
        );
        assert_eq!(sub.live_window.ranks(), twin.ranks());
    }

    /// The apply hold runs after the window apply, under the window lock, and
    /// before the delivery's push. S's channel is three quarters full, so the
    /// pushed entry stays staged and its absence in the hold is the push's.
    /// The delivery runs on the test thread: a failed check inside the hold
    /// would be a lane panic, so the hold records and the test asserts.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_apply_hold_runs_between_the_apply_and_the_push() {
        let mut fx = live_over(make_factory(), 8);
        fx.spawn_subscribe(None)
            .await
            .expect("join")
            .expect("subscribe");
        let _ = binary_frames(&mut fx.s_rx);
        let s = fx.conns.get(fx.s).expect("s");
        let sub = fx.sub();
        for _ in 0..6 {
            assert!(s.try_send(OutboundMessage::Close(None)));
        }
        assert_eq!(s.stage.query_bytes(), 0, "nothing of S's query is staged");
        let lane_panics = || {
            (0..fx.lanes().lane_count())
                .map(|lane| fx.lanes().panics(lane))
                .sum::<u64>()
        };
        let panics = lane_panics();

        // (window locked, the written key's delta passed, S's entry staged)
        let seen = Arc::new(parking_lot::Mutex::new(None::<(bool, bool, bool)>));
        let (hold_sub, hold_s, hold_seen) = (Arc::clone(&sub), Arc::clone(&s), Arc::clone(&seen));
        fx.registry
            .set_apply_hold(Some(Arc::new(move |key: &str, deltas: &[WindowDelta]| {
                if key != "k" {
                    return;
                }
                let written = deltas.iter().any(|delta| {
                    delta.key == "k"
                        && matches!(
                            delta.event,
                            ChangeEventType::ENTER | ChangeEventType::UPDATE
                        )
                        && delta.value == v(1)
                });
                *hold_seen.lock() = Some((
                    hold_sub.live_window.is_locked(),
                    written,
                    hold_s.stage.query_bytes() > 0,
                ));
            })));
        fx.registry.deliver_mutation(
            &fx.conns,
            LIVE_MAP,
            "k",
            Some(&lww_record(v(1))),
            None,
            || 0,
        );
        fx.registry.set_apply_hold(None);

        let (locked, written, staged) = seen.lock().take().expect("the hold ran");
        assert!(locked, "(1) the hold runs under the window lock");
        assert!(written, "(2) the hold is given the written key's ENTER");
        assert!(!staged, "(3) the hold runs before the push");
        assert!(
            s.stage.query_bytes() > 0,
            "the delivery's entry is staged after it returns"
        );
        assert_eq!(lane_panics(), panics, "no lane panicked");
        assert!(!s.owed_closed());
    }

    /// A continuation of an empty batch runs under the window lock, so a
    /// push it makes is ordered with a re-snapshot of the window: one made
    /// while the re-snapshot waits for the lock lands in the marked stream and
    /// is dropped, and the client ends at the reseeded rows.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_batch_continuation_is_ordered_with_a_reseed() {
        let mut fx = live();
        fx.client(fx.w, put("k", v(1))).await;
        fx.spawn_subscribe_query(by_v(2))
            .await
            .expect("join")
            .expect("subscribe");
        let s = fx.conns.get(fx.s).expect("s");
        let sub = fx.sub();
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(view.contains_key("k"), "{view:?}");

        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let continuation = std::thread::spawn({
            let (sub, handle) = (Arc::clone(&sub), Arc::clone(&s));
            let (ran, locked) = (Arc::clone(&ran), Arc::clone(&locked));
            move || {
                sub.live_window.apply_batch_then(
                    std::iter::empty::<(&str, Option<&rmpv::Value>, bool)>(),
                    |deltas| {
                        ran.store(true, std::sync::atomic::Ordering::SeqCst);
                        locked.store(
                            sub.live_window.is_locked(),
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        assert!(deltas.is_empty(), "{deltas:?}");
                        let _ = reached_tx.send(());
                        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(1));
                        // A stand-in for a confirm: a stamped LEAVE of `k`.
                        handle.stage.push(
                            &handle.tx,
                            &sub,
                            [(
                                "k",
                                ChangeEventType::LEAVE,
                                Bytes::from_static(ENCODED_NIL),
                                Some(Arc::new(make_timestamp())),
                            )],
                        );
                    },
                );
            }
        });
        tokio::task::spawn_blocking(move || {
            reached_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("parked");
        })
        .await
        .expect("join");

        mark_for_resnapshot(&fx, LIVE_ID);
        let mut frames =
            snapshot_within(&s, &mut fx.s_rx, LIVE_ID, std::time::Duration::from_secs(1)).await;
        // The gate is only a bound: the continuation may already have timed
        // out of it and dropped its end, which leaves the push's order to the
        // window lock alone, as this test means.
        let _ = release_tx.send(());
        continuation.join().expect("the continuation's thread");
        if !frames
            .iter()
            .any(|frame| matches!(frame, Message::QueryResp(_)))
        {
            frames.extend(read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await);
        }
        fx.registry.fence_lanes().await;
        frames.extend(read_rest(&s, &mut fx.s_rx, LIVE_ID));
        apply_frames(&mut view, &frames);

        assert!(
            ran.load(std::sync::atomic::Ordering::SeqCst),
            "the continuation ran"
        );
        assert!(
            view.contains_key("k"),
            "the client holds the reseeded k: {frames:?}"
        );
        assert_eq!(view, fx.fresh_rows(by_v(2)).await, "{frames:?}");
        assert_eq!(
            view.keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            fx.in_window(2)
        );
        assert!(
            locked.load(std::sync::atomic::Ordering::SeqCst),
            "the empty batch's continuation runs under the window lock"
        );
    }

    // --- TG-LIVE-008: a writer's own write reaches each of its live queries ---

    /// `{"t": t, "v": n}`, its fields in the order a stored value reads back.
    fn vt(n: i64, t: &str) -> rmpv::Value {
        rmpv::Value::Map(vec![
            (rmpv::Value::from("t"), rmpv::Value::from(t)),
            (rmpv::Value::from("v"), rmpv::Value::from(n)),
        ])
    }

    /// The rows whose `t` is `t`: one equality conjunct, so the query is
    /// placed in a field index, not in `always`.
    fn t_is(t: &str) -> Query {
        Query {
            predicate: Some(PredicateNode {
                op: PredicateOp::Eq,
                attribute: Some("t".to_string()),
                value: Some(rmpv::Value::from(t)),
                ..Default::default()
            }),
            ..Query::default()
        }
    }

    /// `(change, key, stamp)` of each `QUERY_UPDATE` among `frames`.
    fn updates(frames: &[Message]) -> Vec<(ChangeEventType, String, Option<Timestamp>)> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                Message::QueryUpdate { payload } => Some((
                    payload.change_type.clone(),
                    payload.key.clone(),
                    payload.stamp.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Every `QUERY_RESP` and `QUERY_UPDATE` waiting on `rx`, by query id, in
    /// order.
    fn frames_by_query(rx: &mut Rx) -> HashMap<String, Vec<Message>> {
        let mut by_query: HashMap<String, Vec<Message>> = HashMap::new();
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else {
                continue;
            };
            let msg: Message = rmp_serde::from_slice(bytes).expect("decodes");
            let id = match &msg {
                Message::QueryResp(resp) => resp.payload.query_id.clone(),
                Message::QueryUpdate { payload } => payload.query_id.clone(),
                _ => continue,
            };
            by_query.entry(id).or_default().push(msg);
        }
        by_query
    }

    impl Live {
        /// The timestamp of `key`'s stored LWW record.
        async fn stored_stamp(&self, key: &str) -> Timestamp {
            match self.stored(key).await {
                Some(RecordValue::Lww { timestamp, .. }) => timestamp,
                other => panic!("expected an LWW record of {key}, got {other:?}"),
            }
        }
    }

    /// The writer `s` and an observer each hold three live queries of the
    /// map: one that shows `k`, one in a field index whose filter rejects
    /// `k`'s old and new value (no candidate of the write), and one whose
    /// window keeps `k` past its limit. An own put of `k` sends the first an
    /// `UPDATE(k)` stamped with the ack stamp and nothing more, the other two
    /// one confirm `LEAVE(k)` each with that stamp; the observer is sent what
    /// it was sent before: the `UPDATE` on its first query, nothing on the
    /// others.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_live_query_of_the_writer_gets_one_frame_of_its_write() {
        let mut fx = live();
        fx.client(fx.w, put("a", vt(1, "a"))).await;
        fx.client(fx.w, put("k", vt(9, "b"))).await;
        let (o, mut o_rx) = fx.connect();
        let queries = [("1", Query::default()), ("2", t_is("a")), ("3", by_v(1))];
        for (conn, prefix) in [(fx.s, "w"), (o, "o")] {
            for (n, query) in &queries {
                let op = fx.subscribe_from(conn, &format!("{prefix}{n}"), LIVE_MAP, query.clone());
                subscribe(&fx.svc, op).await.expect("subscribes");
            }
        }
        let written = vt(10, "b");
        let index = fx.registry.index(LIVE_MAP).expect("indexed");
        let candidates: Vec<String> = index
            .candidates("k", Some(&written), None)
            .iter()
            .filter(|sub| sub.connection_id == fx.s)
            .map(|sub| sub.query_id.clone())
            .collect();
        assert!(
            candidates.contains(&"w1".to_string()) && candidates.contains(&"w3".to_string()),
            "{candidates:?}"
        );
        assert!(
            !candidates.contains(&"w2".to_string()),
            "the field-index query is no candidate: {candidates:?}"
        );

        let c = fx
            .client_acked(fx.s, put("k", written.clone()), "own")
            .await;
        let w = frames_by_query(&mut fx.s_rx);
        let o = frames_by_query(&mut o_rx);
        let of = |frames: &HashMap<String, Vec<Message>>, id: &str| {
            updates(frames.get(id).map_or(&[][..], Vec::as_slice))
        };
        assert_eq!(
            of(&w, "w1"),
            [(ChangeEventType::UPDATE, "k".to_string(), Some(c.clone()))],
            "the query that shows k gets its stamped UPDATE and no confirm"
        );
        let mut w1 = BTreeMap::new();
        apply_frames(&mut w1, w.get("w1").expect("w1's frames"));
        assert_eq!(w1.get("k"), Some(&written), "w1 still shows k: {w1:?}");
        for id in ["w2", "w3"] {
            assert_eq!(
                of(&w, id),
                [(ChangeEventType::LEAVE, "k".to_string(), Some(c.clone()))],
                "{id} gets one confirm"
            );
        }
        assert_eq!(
            of(&o, "o1"),
            [(ChangeEventType::UPDATE, "k".to_string(), Some(c.clone()))],
            "the observer's query that shows k"
        );
        assert!(of(&o, "o2").is_empty(), "{o:?}");
        assert!(of(&o, "o3").is_empty(), "{o:?}");
    }

    /// A replay's own-only entry (TG-LIVE-008 (c)) is delivered to the
    /// replaying connection's live query alone, stamped with the cover stamp
    /// `r` and not the record's: an observer whose identical query shows the
    /// key, as the replayer's does, is sent nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn tg_live_008_an_own_confirm_entry_visits_only_its_connection() {
        let mut fx = live();
        fx.client(fx.w, put("k", v(1))).await;
        let (o, mut o_rx) = fx.connect();
        for (conn, id) in [(fx.s, "s1"), (o, "o1")] {
            let op = fx.subscribe_from(conn, id, LIVE_MAP, Query::default());
            subscribe(&fx.svc, op).await.expect("subscribes");
        }
        let s = fx.conns.get(fx.s).expect("s");
        let observer = fx.conns.get(o).expect("o");
        let _ = read_rest(&s, &mut fx.s_rx, "s1");
        let _ = read_rest(&observer, &mut o_rx, "o1");
        let c = fx.stored_stamp("k").await;
        let r = Timestamp {
            millis: c.millis + 1,
            counter: 0,
            node_id: c.node_id.clone(),
        };
        let record = LWWRecord {
            value: Some(v(1)),
            timestamp: c,
            ttl_ms: None,
        };

        fx.registry.deliver_own_confirm(
            &fx.conns,
            LIVE_MAP,
            "k",
            Some(&record),
            (fx.s, &r),
            || fx.factory.now_ms(),
        );

        assert_eq!(
            updates(&read_rest(&s, &mut fx.s_rx, "s1")),
            [(ChangeEventType::UPDATE, "k".to_string(), Some(r))],
            "the replaying connection's query gets one UPDATE of k stamped r"
        );
        assert!(
            updates(&read_rest(&observer, &mut o_rx, "o1")).is_empty(),
            "the observer's query is not visited"
        );
    }

    /// An own remove of a key the writer's query does not show is confirmed
    /// with a `LEAVE` stamped with its ack stamp. In a lagging stage an own
    /// put and then an own remove of one key — the put matching or not —
    /// fold to one `LEAVE` carrying the remove's stamp.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_own_remove_of_a_key_the_query_does_not_show_is_confirmed() {
        let mut fx = live_over(make_factory(), 8);
        fx.client(fx.w, put("k", vt(1, "b"))).await;
        let op = fx.subscribe_from(fx.s, LIVE_ID, LIVE_MAP, t_is("a"));
        subscribe(&fx.svc, op).await.expect("subscribes");
        let s = fx.conns.get(fx.s).expect("s");
        let _ = read_rest(&s, &mut fx.s_rx, LIVE_ID);

        let c = fx.client_acked(fx.s, remove("k"), "r").await;
        assert_eq!(
            updates(&read_rest(&s, &mut fx.s_rx, LIVE_ID)),
            [(ChangeEventType::LEAVE, "k".to_string(), Some(c))],
            "the lone own remove is confirmed"
        );

        fill_queue(&s);
        let _ = fx.client_acked(fx.s, put("m", vt(2, "a")), "m1").await;
        let m = fx.client_acked(fx.s, remove("m"), "m2").await;
        let _ = fx.client_acked(fx.s, put("n", vt(3, "b")), "n1").await;
        let n = fx.client_acked(fx.s, remove("n"), "n2").await;
        let mut folded = updates(&read_rest(&s, &mut fx.s_rx, LIVE_ID));
        folded.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(
            folded,
            [
                (ChangeEventType::LEAVE, "m".to_string(), Some(m)),
                (ChangeEventType::LEAVE, "n".to_string(), Some(n)),
            ],
            "each key's put and remove fold to one LEAVE with the remove's stamp"
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(1024))]

        /// A write of a key a window shows before or after it yields a delta
        /// of that key, an equal-value rewrite of a shown key included: so a
        /// window apply that yields no delta of the written key leaves a
        /// window that shows it neither before nor after, which a confirm
        /// `LEAVE` relies on (TG-LIVE-008).
        #[test]
        fn a_write_of_a_shown_key_yields_a_delta_of_it(
            limit in proptest::option::of(1u32..4),
            writes in proptest::collection::vec(
                (0u8..6, proptest::option::of(0i64..5), proptest::bool::ANY),
                0..24,
            ),
            last in (0u8..6, proptest::option::of(0i64..5), proptest::bool::ANY),
            rewrite in proptest::bool::ANY,
        ) {
            let window = LiveWindow::new(by_v(1).sort.unwrap_or_default(), limit);
            let mut current: HashMap<String, rmpv::Value> = HashMap::new();
            for (key, n, matches) in writes {
                let key = format!("k{key}");
                let value = n.map(v);
                let _ = window.apply_mutation(&key, value.as_ref(), matches);
                match value.filter(|_| matches) {
                    Some(value) => current.insert(key, value),
                    None => current.remove(&key),
                };
            }
            let shown = |window: &LiveWindow| -> std::collections::BTreeSet<String> {
                window
                    .ranks()
                    .into_iter()
                    .filter(|(_, rank)| limit.is_none_or(|limit| *rank < limit as usize))
                    .map(|(key, _)| key)
                    .collect()
            };
            let before = shown(&window);
            let (key, value, matches) = match before.iter().next().filter(|_| rewrite) {
                Some(key) => (key.clone(), current.get(key).cloned(), true),
                None => (format!("k{}", last.0), last.1.map(v), last.2),
            };
            let deltas = window.apply_mutation(&key, value.as_ref(), matches);
            let after = shown(&window);
            if before.contains(&key) || after.contains(&key) {
                proptest::prop_assert!(
                    deltas.iter().any(|delta| delta.key == key),
                    "{key} = {value:?} gave {deltas:?}; shown {before:?} -> {after:?}"
                );
            }
        }
    }

    /// Limit 1 by `v`, window `[j]` with `k` retained: the writer's own put
    /// of `k`, which keeps `k` past the limit, is parked in its continuation
    /// with its confirm not yet pushed; a remove of `j` on another lane, which
    /// promotes `k`, cannot be applied until the confirm is pushed, so the
    /// confirm comes before the promotion and the client ends holding `k`.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_confirm_cannot_be_pushed_after_a_promotion_that_followed_it() {
        let mut fx = live();
        let j = fx.key_off_lane("k", "j");
        fx.client(fx.w, put("k", v(2))).await;
        fx.spawn_subscribe_query(by_v(1))
            .await
            .expect("join")
            .expect("subscribe");
        fx.client(fx.w, put(&j, v(1))).await;
        assert!(fx.sub().live_window.holds_past_limit(), "k is retained");
        let s = fx.conns.get(fx.s).expect("s");
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &query_frames(&mut fx.s_rx, LIVE_ID));
        assert_eq!(view.keys().collect::<Vec<_>>(), [&j]);

        let own = ClientOp {
            id: Some("own".to_string()),
            ..put("k", v(3))
        };
        let release = fx.park_at_apply(fx.s, "k", own).await;
        fx.client_queued(fx.w, remove(&j)).await;
        let early =
            query_update_within(&mut fx.s_rx, LIVE_ID, std::time::Duration::from_secs(1)).await;
        release.send(()).expect("release");
        fx.registry.fence_lanes().await;
        fx.registry.set_apply_hold(None);
        let c = fx.stored_stamp("k").await;
        let mut frames = early.clone();
        frames.extend(read_rest(&s, &mut fx.s_rx, LIVE_ID));
        apply_frames(&mut view, &frames);

        assert!(
            !early
                .iter()
                .any(|frame| matches!(frame, Message::QueryUpdate { .. })),
            "the remove of j was pushed while the confirm was parked: {early:?}"
        );
        let of_k: Vec<_> = updates(&frames)
            .into_iter()
            .filter(|(_, key, _)| key == "k")
            .collect();
        assert!(
            matches!(
                of_k.last(),
                Some((ChangeEventType::ENTER | ChangeEventType::UPDATE, _, _))
            ),
            "the last frame of k shows it: {frames:?}"
        );
        let confirm = of_k
            .iter()
            .position(|frame| *frame == (ChangeEventType::LEAVE, "k".to_string(), Some(c.clone())));
        assert!(
            confirm.is_some_and(|at| at + 1 < of_k.len()),
            "the confirm comes before the promotion: {frames:?}"
        );
        assert_eq!(
            view,
            fx.fresh_rows(by_v(1)).await,
            "the client ends at a fresh query's rows: {frames:?}"
        );
        assert_eq!(
            view.keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            fx.in_window(1)
        );
    }

    /// The writer's query rejects `k = x` and accepts `k = y`. A delivery of
    /// `k = x` with a confirm for the writer, run with no lane ticket, parks
    /// in the non-candidate confirm's continuation under the window lock; the
    /// writer then writes `k = y` and the query is marked for re-snapshot. The
    /// re-snapshot cannot reseed the window until the confirm is pushed, so the
    /// confirm lands in the marked stream and is dropped, and the client ends
    /// holding `k = y`. Only the window lock orders the two here; on a lane the
    /// re-snapshot's fence also would.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_non_candidate_confirm_is_ordered_with_a_reseed() {
        let mut fx = live();
        fx.client(fx.w, put("k", vt(1, "x"))).await;
        fx.spawn_subscribe_query(t_is("y"))
            .await
            .expect("join")
            .expect("subscribe");
        let s = fx.conns.get(fx.s).expect("s");
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &query_frames(&mut fx.s_rx, LIVE_ID));
        assert!(view.is_empty(), "{view:?}");
        let c = fx.stored_stamp("k").await;

        let (reached_tx, reached_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(Some((reached_tx, release_rx)));
        fx.registry
            .set_apply_hold(Some(Arc::new(move |key: &str, _: &[WindowDelta]| {
                if key == "k" {
                    let taken = gate.lock().expect("gate").take();
                    if let Some((reached, release)) = taken {
                        let _ = reached.send(());
                        let _ = release.recv_timeout(std::time::Duration::from_secs(10));
                    }
                }
            })));
        let delivery = std::thread::spawn({
            let (registry, conns, writer) = (Arc::clone(&fx.registry), Arc::clone(&fx.conns), fx.s);
            let record = LWWRecord {
                value: Some(vt(1, "x")),
                timestamp: c.clone(),
                ttl_ms: None,
            };
            let c = c.clone();
            move || {
                registry.deliver_mutation(
                    &conns,
                    LIVE_MAP,
                    "k",
                    Some(&record),
                    Some((writer, &c)),
                    || 0,
                );
            }
        });
        tokio::task::spawn_blocking(move || {
            reached_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("parked");
        })
        .await
        .expect("join");

        fx.client_queued(fx.s, put("k", vt(2, "y"))).await;
        mark_for_resnapshot(&fx, LIVE_ID);
        let mut frames =
            snapshot_within(&s, &mut fx.s_rx, LIVE_ID, std::time::Duration::from_secs(1)).await;
        let early = frames
            .iter()
            .any(|frame| matches!(frame, Message::QueryResp(_)));
        let _ = release_tx.send(());
        delivery.join().expect("the delivery's thread");
        if !early {
            frames.extend(read_until_snapshot(&s, &mut fx.s_rx, LIVE_ID).await);
        }
        fx.registry.fence_lanes().await;
        fx.registry.set_apply_hold(None);
        frames.extend(read_rest(&s, &mut fx.s_rx, LIVE_ID));
        apply_frames(&mut view, &frames);

        assert!(
            !early,
            "the re-snapshot was sent while the confirm was parked: {frames:?}"
        );
        assert_eq!(
            view.get("k"),
            Some(&vt(2, "y")),
            "the client holds the reseeded k: {frames:?}"
        );
        assert_eq!(view, fx.fresh_rows(t_is("y")).await, "{frames:?}");
        assert_eq!(
            view.keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>(),
            fx.in_window(usize::MAX)
        );
    }

    /// Confirms from own writes of keys the writer's query does not show,
    /// folded in a lagging stage: a lone confirm pumps as a `LEAVE` stamped
    /// with its ack stamp and is charged what an unstamped `LEAVE` is (stamps
    /// are not charged); a confirm then an `ENTER` pumps as an `UPDATE` with
    /// the higher stamp; a confirm after a stamped `ENTER` and `LEAVE` keeps
    /// the highest stamp; a confirm after an unstamped `ENTER` staged at the
    /// stage is not cancelled by it (TG-LIVE-004).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_confirm_entry_folds_as_a_stamped_leave() {
        use crate::network::delta_stage::ENTRY_OVERHEAD;

        let mut fx = live_over(make_factory(), 8);
        let op = fx.subscribe_from(fx.s, LIVE_ID, LIVE_MAP, t_is("a"));
        subscribe(&fx.svc, op).await.expect("subscribes");
        let s = fx.conns.get(fx.s).expect("s");
        let sub = fx.sub();
        let _ = read_rest(&s, &mut fx.s_rx, LIVE_ID);
        fill_queue(&s);
        let budget = Arc::clone(fx.conns.stage_budget());

        let before = (budget.bytes(), s.stage.query_bytes());
        let c1 = fx.client_acked(fx.s, put("k1", vt(1, "b")), "1").await;
        let charge = ENCODED_NIL.len() as u64 + ENTRY_OVERHEAD;
        assert_eq!(charge, 129);
        assert_eq!(budget.bytes() - before.0, charge, "node stage bytes");
        assert_eq!(
            s.stage.query_bytes() - before.1,
            charge,
            "staged query bytes"
        );

        let _ = fx.client_acked(fx.s, put("k2", vt(2, "b")), "2a").await;
        let c2 = fx.client_acked(fx.s, put("k2", vt(2, "a")), "2b").await;

        let _ = fx.client_acked(fx.s, put("k3", vt(3, "a")), "3a").await;
        let _ = fx.client_acked(fx.s, remove("k3"), "3b").await;
        let c3 = fx.client_acked(fx.s, put("k3", vt(3, "b")), "3c").await;

        let enter = encode_value(LIVE_MAP, "k4", &vt(4, "a")).expect("encodes");
        fx.conns
            .push_query_updates(&s, &sub, [("k4", ChangeEventType::ENTER, enter, None)]);
        let c4 = fx.client_acked(fx.s, put("k4", vt(4, "b")), "4").await;

        let frames = read_rest(&s, &mut fx.s_rx, LIVE_ID);
        let mut folded = updates(&frames);
        folded.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(
            folded,
            [
                (ChangeEventType::LEAVE, "k1".to_string(), Some(c1)),
                (ChangeEventType::UPDATE, "k2".to_string(), Some(c2)),
                (ChangeEventType::LEAVE, "k3".to_string(), Some(c3)),
                (ChangeEventType::LEAVE, "k4".to_string(), Some(c4)),
            ],
            "{frames:?}"
        );
        let mut view = BTreeMap::new();
        apply_frames(&mut view, &frames);
        assert_eq!(view.get("k2"), Some(&vt(2, "a")), "{view:?}");
    }
}
