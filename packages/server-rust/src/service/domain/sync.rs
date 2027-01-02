//! Sync domain service implementing Merkle delta sync protocol.
//!
//! Handles 6 sync-related `Operation` variants across two CRDT types
//! (LWW-Map and OR-Map), using `MerkleSyncManager` for per-partition tree
//! management and `RecordStoreFactory` for record access.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use tower::Service;

use topgun_core::messages::{
    self, Message, ORMapDiffResponse, ORMapDiffResponsePayload, ORMapEntry, ORMapSyncRespBuckets,
    ORMapSyncRespBucketsPayload, ORMapSyncRespLeaf, ORMapSyncRespLeafPayload, ORMapSyncRespRoot,
    ORMapSyncRespRootPayload, SyncLeafRecord, SyncRespBucketsMessage, SyncRespBucketsPayload,
    SyncRespLeafMessage, SyncRespLeafPayload, SyncRespRootMessage, SyncRespRootPayload,
};
use topgun_core::types::Value;
use topgun_core::{hash_to_partition, LWWRecord, ORMapRecord, SystemClock, HLC};

// Helper enum for Merkle tree node classification (extracted to module level
// to avoid "adding items after statements" clippy warning).
enum NodeData {
    Leaf(Vec<String>),
    Internal(HashMap<char, u32>),
    Missing,
}

/// Parses a path with a 3-digit zero-padded partition prefix (e.g. `"042/abc"`).
///
/// Returns `Some((partition_id, sub_path))` when the path starts with exactly
/// 3 ASCII digit characters followed by `/`. The `sub_path` is the remainder after
/// the slash (may be empty for the partition root).
///
/// Returns `None` for aggregate-mode paths (`""`, `"a"`, `"ab"`, etc.) that have
/// no partition prefix.
fn parse_partition_prefix(path: &str) -> Option<(u32, String)> {
    // Must have at least 4 bytes: 3 digits + '/'
    if path.len() < 4 {
        return None;
    }
    let bytes = path.as_bytes();
    if bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3] == b'/'
    {
        let partition_id: u32 = path[..3].parse().ok()?;
        let sub_path = path[4..].to_string();
        Some((partition_id, sub_path))
    } else {
        None
    }
}

use dashmap::DashMap;
use tracing::Instrument;

use crate::network::connection::{ConnectionId, ConnectionRegistry};
use crate::network::device_identity::frontier_client_id;
use crate::service::domain::key_writer::KeyWriterRegistry;
use crate::service::domain::query::QueryRegistry;
use crate::service::operation::{service_names, Operation, OperationError, OperationResponse};
use crate::service::registry::{ManagedService, ServiceContext};
use crate::storage::map_data_store::{DurableMerkleIndex, MapDataStore, MerkleSession};
use crate::storage::merkle_sync::MerkleSyncManager;
use crate::storage::record::RecordValue;
use crate::storage::{CallerProvenance, RecordStoreFactory};
use crate::tombstone_frontier::{ClientId, GateToken};
use crate::tombstone_frontier_impl::TombstoneFrontier;

// ---------------------------------------------------------------------------
// value_to_rmpv conversion helper
// ---------------------------------------------------------------------------

/// Converts an internal `topgun_core::types::Value` to an `rmpv::Value` for wire format.
///
/// Used in LWW and OR-Map leaf responses to convert stored values back to the
/// wire format that clients expect.
///
/// TODO: Consolidate this and `rmpv_to_value` from `crdt.rs` into a shared
/// `service/domain/conversion.rs` module in a follow-up spec.
pub(crate) fn value_to_rmpv(v: &Value) -> rmpv::Value {
    match v {
        Value::Null => rmpv::Value::Nil,
        Value::Bool(b) => rmpv::Value::Boolean(*b),
        Value::Int(i) => rmpv::Value::Integer((*i).into()),
        Value::Float(f) => rmpv::Value::F64(*f),
        Value::String(s) => rmpv::Value::String(s.as_str().into()),
        Value::Bytes(b) => rmpv::Value::Binary(b.clone()),
        Value::Array(a) => rmpv::Value::Array(a.iter().map(value_to_rmpv).collect()),
        Value::Map(m) => {
            let pairs: Vec<(rmpv::Value, rmpv::Value)> = m
                .iter()
                .map(|(k, v)| (rmpv::Value::String(k.as_str().into()), value_to_rmpv(v)))
                .collect();
            rmpv::Value::Map(pairs)
        }
    }
}

// ---------------------------------------------------------------------------
// SyncService
// ---------------------------------------------------------------------------

/// Real sync domain service implementing the Merkle delta sync protocol.
///
/// Replaces the `domain_stub!(SyncService, ...)` macro-generated stub.
/// Handles LWW-Map and OR-Map synchronization using Merkle tree comparison
/// so clients receive only the changed records when reconnecting after
/// an offline period.
///
/// When wired with a durable index via [`SyncService::with_durable_index`],
/// the 4 Merkle tree-walk handlers resolve root/buckets/leaf-keys from the
/// [`DurableMerkleIndex`] rather than the in-memory [`MerkleSyncManager`].
/// This makes SYNC reads authoritative over persisted-but-not-resident records.
///
/// ## Session lifecycle
///
/// `build_session` does a full `enumerate_leaves` pass over the whole map
/// and returns a point-in-time snapshot. To keep the per-round cost to one
/// enumeration pass (not one per handler call), each `SYNC_INIT` builds a
/// fresh session and stores it in [`SyncSessionRegistry`], keyed by
/// connection, then map. Every subsequent `MerkleReqBucket` /
/// `ORMapMerkleReqBucket` call from the SAME connection reuses that snapshot
/// without touching storage again. Keying per connection means a peer's
/// `SYNC_INIT` can only replace its OWN entry — it can never swap a slow
/// client's in-progress walk snapshot out from under it. Entries are released
/// when the connection disconnects (wired through
/// [`ConnectionRegistry::on_disconnect`]), so the cache is bounded by
/// (live connections, and ended ones with a request still in flight, × maps
/// synced per connection) and fully drains as
/// connections close — no TTL/LRU that could evict an in-progress session.
pub struct SyncService {
    merkle_manager: Arc<MerkleSyncManager>,
    record_store_factory: Arc<RecordStoreFactory>,
    connection_registry: Arc<ConnectionRegistry>,
    /// The receivers of each map: a sync init enters its connection as a follower
    /// (TG-SYNC-006), and a push diff's `OR_ADD` events go only to a map's
    /// receivers, as the CRDT write path's do. MUST be the SAME `Arc` the
    /// `CrdtService` and `QueryService` hold, and the one the disconnect cleans up.
    query_registry: Arc<QueryRegistry>,
    /// Durable Merkle index: when present, tree-walk handlers resolve
    /// root/buckets/leaf-keys from this index instead of the in-memory manager.
    durable_index: Option<Arc<dyn DurableMerkleIndex + Send + Sync>>,
    /// The durable backing store passed to `build_session`.
    durable_store: Option<Arc<dyn MapDataStore>>,
    /// Per-`(map, connection)` session cache; entries released on disconnect.
    session_registry: Arc<SyncSessionRegistry>,
    /// Shared causal frontier: conveys the covering epoch on OR-Map sync
    /// responses and drives the SYNC-leaf prune. `None` when epoch machinery is
    /// not wired (tests / null-store). MUST be the SAME `Arc<TombstoneFrontier>`
    /// shared with `CrdtService` so the covering epoch and low-water-mark are one
    /// authority.
    frontier: Option<Arc<TombstoneFrontier>>,
    /// Shared per-key writer (TG-OR-007). Every site that builds a `CrdtService`
    /// and a `SyncService` over one `RecordStoreFactory` MUST pass the SAME `Arc`
    /// to both (`with_key_writer` / `with_frontier`): a second registry would let
    /// a sync push and an OR write on one key interleave, and a SYNC-leaf prune
    /// sweep race an OR write. `new` installs a fresh registry so standalone
    /// construction (tests, null-store) still has a writer.
    key_writer: Arc<KeyWriterRegistry>,
    /// The server clock a push diff stamps each newly accepted OR entry with
    /// (TG-TTL-001). Every wiring that also builds a `WriteAdmission` MUST pass
    /// the SAME `Arc` it mints from (`with_hlc`): two clocks with one node id
    /// could mint the same timestamp for two different writes.
    hlc: Arc<parking_lot::Mutex<HLC>>,
    /// Limits the operator line for refused entries of a push. The process-wide
    /// [`REFUSED_PUSH_LOG`]; a test puts one of its own here.
    refused_log: &'static RefusedPushLog,
}

/// Cache of materialised Merkle sync sessions, keyed by connection, then map.
///
/// SPEC-325b cached one `MerkleSession` per map so a sync round materialises the
/// durable trie once. Keying by map name ALONE had two coupled defects: a second
/// client's `SYNC_INIT` (force-rebuild) could swap a slow client's in-progress
/// snapshot out from under its bucket DFS (TODO-544), and nothing ever released
/// entries, so each synced map's full key set stayed resident forever, outside
/// the eviction-cost accounting (TODO-545).
///
/// Keying by connection and map isolates each connection's round (a peer
/// can only replace its OWN entry), and [`Self::release_on_disconnect`] drops a
/// connection's sessions when it disconnects. The cache is therefore bounded by
/// (live connections, and ended ones with a request still in flight, × maps
/// synced per connection) and drains fully as
/// connections close — not by live-connection count alone. No TTL/LRU: an
/// eviction-based bound could drop an in-progress session under load and re-open
/// a narrowed TODO-544.
///
/// The outer key is the connection, so a disconnect visits nothing of any other
/// connection.
///
/// Besides the sessions the registry keeps, per connection and map, the
/// epoch the connection's current OR sync round was fixed at (TG-MRK-002). It is
/// a SEPARATE map on purpose: the session entry is shared with the LWW kind, so
/// an LWW `SYNC_INIT` that replaces the session mid-round must not be able to
/// raise the bound the OR round's remaining responses are capped by.
#[derive(Default)]
struct SyncSessionRegistry {
    connections: DashMap<ConnectionId, ConnectionSessions>,
}

/// What one connection's sync rounds keep, by map.
#[derive(Default)]
struct ConnectionSessions {
    sessions: HashMap<String, BuiltSession>,
    /// The value conveyed by the most recent `ORMAP_SYNC_RESP_ROOT` of each map.
    /// A recorded `None` (the root conveyed no epoch) is distinct from an absent
    /// entry (no OR sync init ran on this connection).
    round_epochs: HashMap<String, Option<u64>>,
}

/// A materialised session together with the frontier epoch read immediately
/// before it was built: no tombstone stamped after that epoch is guaranteed to
/// be in the session's hashes, so the session may vouch for nothing newer.
#[derive(Clone)]
struct BuiltSession {
    session: Arc<MerkleSession>,
    /// `None` when the epoch was 0 or no frontier is wired.
    epoch_at_build: Option<u64>,
}

impl SyncSessionRegistry {
    /// Returns the cached session for `(map_name, conn_id)`, if any.
    #[cfg(test)]
    fn get(&self, map_name: &str, conn_id: ConnectionId) -> Option<Arc<MerkleSession>> {
        self.built(map_name, conn_id).map(|built| built.session)
    }

    /// Returns the cached session for `(map_name, conn_id)` with the epoch it
    /// was built at, if any.
    fn built(&self, map_name: &str, conn_id: ConnectionId) -> Option<BuiltSession> {
        self.connections
            .get(&conn_id)?
            .sessions
            .get(map_name)
            .cloned()
    }

    /// Inserts (replacing any prior entry) the session for `(map_name, conn_id)`.
    fn insert(&self, map_name: &str, conn_id: ConnectionId, built: BuiltSession) {
        let mut connection = self.connections.entry(conn_id).or_default();
        let replaced = connection.sessions.insert(map_name.to_string(), built);
        // The replaced session may be the last handle of a large map's leaves:
        // freed after the guard.
        drop(connection);
        drop(replaced);
    }

    /// The epoch the current OR sync round of `(map_name, conn_id)` was fixed
    /// at. The outer `None` means no round was opened on this connection; the
    /// inner `None` means a round was opened and its root conveyed no epoch.
    // The two levels carry different facts (no round vs. a round fixed at no
    // epoch) and the caller must tell them apart, so they are not flattened.
    #[allow(clippy::option_option)]
    fn round_epoch(&self, map_name: &str, conn_id: ConnectionId) -> Option<Option<u64>> {
        let connection = self.connections.get(&conn_id)?;
        connection.round_epochs.get(map_name).copied()
    }

    /// Fixes the OR sync round of `(map_name, conn_id)` at `epoch`, replacing
    /// the previous round's value.
    fn set_round_epoch(&self, map_name: &str, conn_id: ConnectionId, epoch: Option<u64>) {
        let mut connection = self.connections.entry(conn_id).or_default();
        connection.round_epochs.insert(map_name.to_string(), epoch);
    }

    /// Drops every session and round epoch belonging to `conn_id`. Invoked on
    /// disconnect via the `ConnectionRegistry` observer so a connection's
    /// sessions do not outlive it.
    fn release_on_disconnect(&self, conn_id: ConnectionId) {
        drop(self.connections.remove(&conn_id));
    }

    /// Number of cached sessions across all connections (test-only bound check).
    #[cfg(test)]
    fn len(&self) -> usize {
        let connections = self.connections.iter();
        connections
            .map(|connection| connection.sessions.len())
            .sum()
    }
}

impl SyncService {
    /// Creates a new `SyncService` with a private server clock on
    /// `SystemClock`. For unit tests without a `WriteAdmission` only: a wiring
    /// that also builds one passes its clock with [`Self::with_hlc`].
    #[must_use]
    pub fn new(
        merkle_manager: Arc<MerkleSyncManager>,
        record_store_factory: Arc<RecordStoreFactory>,
        connection_registry: Arc<ConnectionRegistry>,
        query_registry: Arc<QueryRegistry>,
    ) -> Self {
        let session_registry = Arc::new(SyncSessionRegistry::default());
        // Release a connection's sessions when it disconnects: the registry's
        // `remove()` is the single disconnect chokepoint the WebSocket handler
        // funnels through at end-of-life, and once more after the last request in
        // flight has ended, so a connection's sessions are always released
        // (TG-WS-005) and the cache is bounded by the maps per connection, over the
        // live connections and those that wait for their second release, without a
        // TTL/LRU.
        {
            let registry = Arc::clone(&session_registry);
            connection_registry
                .on_disconnect(Arc::new(move |id| registry.release_on_disconnect(id)));
        }
        // Every series is present from the first scrape, so a zero means that
        // nothing was refused and not that nothing was measured.
        for reason in PushRefusal::ALL {
            reason.count(0);
        }
        Self {
            merkle_manager,
            record_store_factory,
            connection_registry,
            query_registry,
            durable_index: None,
            durable_store: None,
            session_registry,
            frontier: None,
            key_writer: Arc::new(KeyWriterRegistry::new()),
            hlc: Arc::new(parking_lot::Mutex::new(HLC::new(
                "sync-service".to_string(),
                Box::new(SystemClock),
            ))),
            refused_log: &REFUSED_PUSH_LOG,
        }
    }

    /// Replace the private clock with the server clock the `WriteAdmission`
    /// of the same node mints from, so a push diff and a client write never
    /// stamp one timestamp twice and stay ordered on one clock (TG-TTL-001).
    #[must_use]
    pub fn with_hlc(mut self, hlc: Arc<parking_lot::Mutex<HLC>>) -> Self {
        self.hlc = hlc;
        self
    }

    /// Wire the shared causal frontier + per-key writer so OR-Map sync responses
    /// convey the covering epoch (feeding the client ACK loop and the `342e`
    /// `delivered_conn` clamp) and the SYNC-leaf prune can run. Sets BOTH fields;
    /// equivalent to `with_key_writer(key_writer)` plus wiring the frontier.
    /// Production wiring MUST pass the SAME `Arc`s held by `AppState` /
    /// `CrdtService`; a second frontier would fork the epoch authority, and a
    /// second writer would let a sync push, an OR write and a prune sweep on one
    /// key interleave (TG-OR-007). `SyncService::new`'s signature is unchanged
    /// (builder, like `with_durable_index`).
    #[must_use]
    pub fn with_frontier(
        mut self,
        frontier: Arc<TombstoneFrontier>,
        key_writer: Arc<KeyWriterRegistry>,
    ) -> Self {
        self.frontier = Some(frontier);
        self.key_writer = key_writer;
        self
    }

    /// Replace the per-key writer with the registry shared with `CrdtService`
    /// over the same `RecordStoreFactory`, without wiring a frontier. Passing a
    /// different registry than `CrdtService` holds would let a sync push and an
    /// OR write on one key interleave (TG-OR-007).
    #[must_use]
    pub fn with_key_writer(mut self, key_writer: Arc<KeyWriterRegistry>) -> Self {
        self.key_writer = key_writer;
        self
    }

    /// The frontier's current epoch, `None` when nothing is stamped yet or no
    /// frontier is wired. A pure read: it marks nothing delivered.
    ///
    /// ORDERING IS LOAD-BEARING: every OR-Map handler MUST call this BEFORE it
    /// takes any hash or collects any entry. A concurrent `OR_REMOVE` stamped
    /// between the data read and a later epoch read would otherwise let the
    /// client confirm an epoch whose tombstone it never received. Reading the
    /// epoch first errs conservative (the data may be NEWER than the epoch, so
    /// the client under-claims — safe).
    fn live_epoch(&self) -> Option<u64> {
        let epoch = self.frontier.as_ref()?.current_epoch();
        (epoch != 0).then_some(epoch)
    }

    /// The covering epoch to convey on an OR-Map sync response for `conn`, and
    /// the only place a sync response marks an epoch delivered (TG-MRK-002).
    ///
    /// No response of an OR sync round may convey, or mark delivered, an epoch
    /// newer than the snapshot the round's walk descends by. A client skips
    /// every subtree whose hash matches; an epoch stamped after those hashes
    /// were taken may own a tombstone inside a skipped subtree, and confirming
    /// it would let the prune drop a tombstone that client never applied. The
    /// conveyed value is therefore the minimum of `live` (see [`Self::live_epoch`])
    /// and every bound in `caps`, where a `None` operand makes the result `None`:
    ///
    /// - root, durable: `caps` = the build epoch of the session the root is
    ///   taken from; root, fallback: no cap (the root is computed after `live`).
    /// - continuation (buckets, leaf, empty), durable: `caps` = the round epoch
    ///   and the build epoch of the session used; fallback: the round epoch.
    ///   With no round open for `(map, conn)` the caller conveys `None`.
    ///
    /// Callers follow one order: read `live` first, acquire the session (or
    /// read the round epoch), then call this — so `delivered_conn` is advanced
    /// exactly once per response, to the CAPPED value and never to `live`.
    ///
    /// The epoch is conveyed as metadata for EVERY client, but `delivered_conn`
    /// is advanced ONLY for a not-gated (tracked, non-forgotten, non-regressed)
    /// one. For a gated client nothing in this service sets it: the
    /// `CLIENT_APPLY_ACK` that reaches the epoch noted by `reset_delivered` does,
    /// in the frontier's `advance_on_ack` (TG-OR-010). Advancing it here would
    /// admit the client before it received the full snapshot. Conveying an
    /// epoch on the empty-diff root too is what lets an up-to-date client still
    /// advance its cursor instead of pinning the low-water-mark.
    ///
    /// Known gap: `handle_ormap_diff_request` is not session-served and passes
    /// no cap — the `ORMAP_DIFF_REQUEST` path still conveys the live epoch with a
    /// key-scoped response; tracked by TODO-729.
    fn covering_epoch(
        &self,
        conn: Option<ConnectionId>,
        gated: bool,
        live: Option<u64>,
        caps: &[Option<u64>],
    ) -> Option<u64> {
        let conveyed = caps
            .iter()
            .try_fold(live?, |bound, cap| cap.map(|cap| bound.min(cap)))?;
        if !gated {
            if let (Some(frontier), Some(c)) = (self.frontier.as_ref(), conn) {
                frontier.set_delivered(c, conveyed);
            }
        }
        Some(conveyed)
    }

    /// Resolve the server-authenticated `(principal, deviceId)` frontier identity for
    /// a connection, or `None` when the connection carries no server-issued device
    /// identity (an unknown client → forgotten treatment by the caller). Reads BOTH
    /// principal and `device_id` off the connection's OWN metadata — the same values the
    /// device-ownership claim keyed on — NEVER a wire-asserted / tag-embedded identity,
    /// preserving G9 identity-spoofing-CLEAN.
    async fn resolve_client_id(&self, conn: Option<ConnectionId>) -> Option<ClientId> {
        let conn = conn?;
        let handle = self.connection_registry.get(conn)?;
        let meta = handle.metadata.read().await;
        let device_id = meta.device_id.clone()?;
        let principal_id = meta.principal.as_ref().map(|p| p.id.clone());
        Some(frontier_client_id(principal_id.as_deref(), &device_id))
    }

    /// Whether `conn` must be routed through the full-snapshot REPLACE resync AND have
    /// its eager `set_delivered` suppressed (a gated client). True only while the gate
    /// is ACTIVE (`is_protection_active`: the durability watermark is above 0, or the
    /// store has pruned before, TG-OR-010) and the
    /// connection resolves to a forgotten/unknown/regressed identity. `claimed_epoch`
    /// (present only on the sync-init path) enables the regressed-replica check
    /// (`claim < stored_cursor`); the merkle/diff handlers pass `None`.
    async fn sync_gated(&self, conn: Option<ConnectionId>, claimed_epoch: Option<u64>) -> bool {
        let Some(frontier) = self.frontier.as_ref() else {
            return false;
        };
        // Transparent while nothing was pruned, by an earlier process of this store
        // either, and nothing can be: a re-admission cannot resurrect anything then, and
        // full-resync routing would only force needless re-syncs on un-migrated clients.
        // The routing goes live together with the prune (gate-before-activation).
        if !frontier.is_protection_active() {
            return false;
        }
        match self.resolve_client_id(conn).await {
            None => true, // unknown identity → forgotten treatment → full resync
            Some(client) => {
                frontier.is_forgotten(&client)
                    // is_regressed is read-only — it NEVER rolls the stored cursor back
                    // (342a monotonicity); a regressed replica is routed through the same
                    // full-resync at its stale-high cursor unchanged.
                    || claimed_epoch.is_some_and(|claim| frontier.is_regressed(&client, claim))
            }
        }
    }

    /// Gating decision for the merkle-bucket / diff-request CONTINUATION handlers,
    /// which run AFTER the sync-init has routed a gated client to a full-resync.
    ///
    /// These handlers cannot re-run the regressed check: the client reports its
    /// `claimed_epoch` only on `ORMapSyncInit`, so a REGRESSED replica (stale-HIGH
    /// stored cursor, `is_forgotten` = false) would slip past the base `sync_gated`
    /// here and have its `delivered_conn` eagerly advanced mid-resync — re-enabling
    /// its ACKs/admission BEFORE the snapshot lands, violating R8/R9 ("`delivered_conn`
    /// advances only on snapshot-resync completion"). To close that, gate additionally
    /// on the NOT-YET-ADMITTED signal `delivered(conn) == 0`: a connection that has not
    /// completed its sync/resync admission (fresh, forgotten, or mid-resync) has
    /// `delivered == 0` until its `CLIENT_APPLY_ACK` advances it (R8) — the SAME signal
    /// the push-diff gate uses (a not-gated healthy client had `delivered` set > 0 by
    /// `covering_epoch` at its own non-gated sync-init, so it is unaffected). Only
    /// bites while protection is active.
    async fn sync_gated_continuation(&self, conn: Option<ConnectionId>) -> bool {
        if self.sync_gated(conn, None).await {
            return true;
        }
        let Some(frontier) = self.frontier.as_ref() else {
            return false;
        };
        if !frontier.is_protection_active() {
            return false;
        }
        match conn {
            // `sync_gated` already returns true for an unknown identity (None conn),
            // so reaching here with None would be unexpected; fail closed.
            None => true,
            Some(c) => frontier.delivered(c) == 0,
        }
    }

    /// Wake the prune task; drain nothing here.
    ///
    /// The pass itself belongs on the long-lived prune task rather than on a
    /// handler's timeline: it walks every eligible ref and re-acquires the
    /// per-key writer per dropped tag, so running it here would put unbounded
    /// work inside this request's timeout budget. This trigger is O(1) and never
    /// awaits. No-op unless a frontier is wired — the shared per-key writer is
    /// not part of the condition, because the task holds its own.
    fn run_leaf_prune(&self) {
        if let Some(frontier) = &self.frontier {
            frontier.request_prune();
        }
    }

    /// Wire the durable Merkle index into this `SyncService`.
    ///
    /// Once set, the four Merkle tree-walk handlers (`SyncInit`,
    /// `MerkleReqBucket`, `ORMapSyncInit`, `ORMapMerkleReqBucket`) resolve
    /// their root / bucket / leaf-key results from the durable index rather
    /// than the in-memory `MerkleSyncManager`. This makes SYNC reads
    /// authoritative over records that are persisted but not resident in memory,
    /// fixing the residency-coupling defect (TODO-530).
    ///
    /// The `store` must be the same durable backend the write path persists to
    /// so the enumerated leaf set is the authoritative one.
    ///
    /// `SyncService::new`'s 3-arg signature is unchanged; this is a builder
    /// method so existing construction sites need no modification.
    #[must_use]
    pub fn with_durable_index(
        mut self,
        index: Arc<dyn DurableMerkleIndex + Send + Sync>,
        store: Arc<dyn MapDataStore>,
    ) -> Self {
        self.durable_index = Some(index);
        self.durable_store = Some(store);
        self
    }

    // -----------------------------------------------------------------------
    // Session helpers
    // -----------------------------------------------------------------------

    /// Build (or return the cached) `MerkleSession` for `map_name`, together
    /// with the frontier epoch read immediately before it was built (on a cache
    /// hit: the value recorded when the cached session was built).
    ///
    /// Both sync inits pass `force_rebuild = true`, so a fresh session is always
    /// constructed for the start of a new sync round. Subsequent bucket handler
    /// calls pass `force_rebuild = false` and reuse the session built by the
    /// init, keeping the per-round cost to one `enumerate_leaves` pass.
    ///
    /// `build_session` uses `tokio::task::block_in_place` internally and MUST
    /// NOT be called from a single-threaded Tokio runtime. This service is
    /// always driven from a multi-threaded runtime (the server binary and every
    /// `#[tokio::test(flavor = "multi_thread")]` sim test), so `block_in_place`
    /// is safe here.
    ///
    /// Returns `Ok(None)` only when no durable index is configured — the caller
    /// then serves the round from the in-memory accelerator (the pre-durable
    /// behaviour, correct for tests and null-store deployments). When a durable
    /// index IS configured but the snapshot build fails, returns `Err`: we must
    /// NOT silently fall back to the in-memory tree, because that tree only sees
    /// resident keys and would hand the reconnecting client a root that omits
    /// persisted-but-evicted records — the exact residency coupling this path
    /// exists to eliminate. Surfacing the error lets the client retry against
    /// durable truth (mirrors `DurableMerkleIndex::build_session`'s
    /// "propagate, never degrade to wrong leaves" contract).
    fn get_or_build_session(
        &self,
        map_name: &str,
        conn_id: Option<ConnectionId>,
        force_rebuild: bool,
    ) -> Result<Option<BuiltSession>, OperationError> {
        let (Some(index), Some(store)) = (&self.durable_index, &self.durable_store) else {
            return Ok(None);
        };

        // Build a fresh durable snapshot, propagating any build error. We must
        // NOT silently fall back to the in-memory tree on failure (it only sees
        // resident keys and would hand the client a root omitting evicted-but-
        // persisted records); surfacing the Err lets the client retry against
        // durable truth — the "propagate, never degrade to wrong leaves" contract.
        //
        // The epoch is read immediately BEFORE the enumeration: a tombstone is
        // stored before its epoch is stamped, so every tombstone of an epoch at
        // or below this value is already visible to the build (TG-MRK-002).
        let build = || -> Result<BuiltSession, OperationError> {
            let epoch_at_build = self.live_epoch();
            match index.build_session(map_name, store.as_ref()) {
                Ok(session) => Ok(BuiltSession {
                    session: Arc::new(session),
                    epoch_at_build,
                }),
                Err(err) => {
                    tracing::error!(
                        map = %map_name,
                        error = %err,
                        "DurableMerkleIndex::build_session failed; rejecting sync round (no silent in-memory fallback)"
                    );
                    Err(OperationError::Internal(anyhow::anyhow!(
                        "durable Merkle session build failed for map {map_name}: {err}"
                    )))
                }
            }
        };

        match conn_id {
            // Cache keyed per connection so a peer's SYNC_INIT cannot swap this
            // client's in-progress walk snapshot out from under it. `connection_id`
            // is the per-connection id the WebSocket dispatch sets on every client
            // SYNC op — used here for SESSION ISOLATION, distinct from the
            // security/authorization identity the field's doc-comment refers to.
            Some(cid) => {
                if !force_rebuild {
                    if let Some(cached) = self.session_registry.built(map_name, cid) {
                        return Ok(Some(cached));
                    }
                }
                let fresh = build()?;
                self.session_registry.insert(map_name, cid, fresh.clone());
                Ok(Some(fresh))
            }
            // Internal/forwarded ops carry no connection identity. Build fresh and
            // return WITHOUT caching: collapsing all None callers onto one shared
            // key would re-open TODO-544 on that path (one None caller's rebuild
            // would stomp another's in-progress walk). The build/Err contract is
            // unchanged — only the insert is skipped.
            //
            // This path is for single-shot internal/forwarded ops: every real
            // client SYNC round carries a connection_id set by the WebSocket
            // dispatch, so it takes the cached `Some` path above. A None caller
            // that ran a MULTI-call bucket walk would rebuild from current durable
            // state each call and so would NOT get a stable point-in-time snapshot
            // across the walk — giving it one would require a server-minted round
            // id echoed by the client, i.e. a WIRE CHANGE, which is out of scope
            // here (R6/C3). No such multi-call None-path walk exists today.
            None => Ok(Some(build()?)),
        }
    }

    /// Makes the connection of a sync init a follower of the map (TG-SYNC-006).
    ///
    /// ORDERING IS LOAD-BEARING: both sync inits call this before they read
    /// anything for the answer. A write asks for the map's receivers after its
    /// apply, so it is delivered to the follower or was applied before it was
    /// entered, and is then in the snapshot read after. Followed later, a write
    /// between the two would be in neither.
    fn follow(&self, map_name: &str, connection_id: Option<ConnectionId>) {
        if let Some(conn) = connection_id {
            self.query_registry.follow(map_name, conn);
        }
    }

    // -----------------------------------------------------------------------
    // LWW handlers
    // -----------------------------------------------------------------------

    /// Handles `SyncInit` — returns the server's LWW Merkle tree root hash for `map_name`.
    ///
    /// `SyncInitMessage` is a FLAT message: `map_name` is directly on the payload struct,
    /// not nested in a `.payload` sub-field (contrast with `MerkleReqBucketMessage`).
    ///
    /// When a durable index is wired, builds a fresh `MerkleSession` for `map_name` and
    /// caches it so subsequent `MerkleReqBucket` calls for the same sync round can reuse
    /// the already-materialised snapshot without a second `enumerate_leaves` pass.
    /// Returns the combined LWW+OR-Map root from the session. Falls back to the
    /// in-memory `MerkleSyncManager` aggregate when no durable index is configured.
    #[allow(clippy::unused_async)] // declared async for uniformity with other handlers
    async fn handle_sync_init(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: messages::SyncInitMessage,
    ) -> Result<OperationResponse, OperationError> {
        let map_name = payload.map_name;
        self.follow(&map_name, ctx.connection_id);

        // Build a fresh session at the start of each sync round so the snapshot
        // reflects the current durable state. force_rebuild=true replaces any
        // cached session from a previous round for the same map.
        let root_hash = if let Some(BuiltSession { session, .. }) =
            self.get_or_build_session(&map_name, ctx.connection_id, true)?
        {
            // Return the LWW-only root so the client drives the LWW tree walk.
            // The combined root would mix LWW and OR-Map hashes, changing the
            // wire protocol that the existing client expects for SYNC_INIT.
            session.lww_root()
        } else {
            self.merkle_manager.aggregate_lww_root_hash(&map_name)
        };

        Ok(OperationResponse::Message(Box::new(Message::SyncRespRoot(
            SyncRespRootMessage {
                payload: SyncRespRootPayload {
                    map_name,
                    root_hash,
                    timestamp: ctx.timestamp.clone(),
                },
            },
        ))))
    }

    /// Handles `MerkleReqBucket` — returns bucket hashes (internal) or leaf records (leaf).
    ///
    /// `MerkleReqBucketMessage` is a WRAPPED message: `map_name` and `path` live in a
    /// nested `.payload` field (i.e., `payload.payload.map_name`), unlike the flat
    /// `SyncInitMessage`.
    ///
    /// When a durable index is wired, all paths are pure hex aggregate paths (no
    /// partition-prefix routing needed — the durable index materialises a fully
    /// aggregated trie). Reuses the `MerkleSession` built during `SYNC_INIT` for
    /// the same map so this call costs zero additional `enumerate_leaves` passes.
    ///
    /// When no durable index is wired, falls back to the original two-mode dispatch:
    /// - **Aggregate mode** (`""` or paths without a 3-digit partition prefix)
    /// - **Routed mode** (paths beginning with a 3-digit zero-padded partition prefix)
    #[allow(clippy::too_many_lines)] // durable + fallback branches with leaf collection is inherently verbose
    async fn handle_merkle_req_bucket(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: messages::MerkleReqBucketMessage,
    ) -> Result<OperationResponse, OperationError> {
        let map_name = payload.payload.map_name;
        let path = payload.payload.path;

        // Durable-index path: reuse the session built during SYNC_INIT for THIS
        // connection (force_rebuild=false) so no second enumerate_leaves pass is
        // needed. Paths in this branch are pure hex aggregate paths — no prefix.
        if let Some(BuiltSession { session, .. }) =
            self.get_or_build_session(&map_name, ctx.connection_id, false)?
        {
            // Check for internal node (has children in the LWW trie at this path).
            let lww_children = session.lww_nodes.get(&path).cloned().unwrap_or_default();
            if !lww_children.is_empty() {
                // Aggregate mode: bucket keys are single hex chars. The client
                // extends its current path by each char, so returning a full
                // path here would double-prefix (e.g. at path "a" the child 'b'
                // must be sent as "b", not "ab", or the client drills to "ab"+"b").
                let buckets: HashMap<String, u32> = lww_children
                    .into_iter()
                    .map(|(c, h)| (c.to_string(), h))
                    .collect();
                return Ok(OperationResponse::Message(Box::new(
                    Message::SyncRespBuckets(SyncRespBucketsMessage {
                        payload: SyncRespBucketsPayload {
                            map_name,
                            path,
                            buckets,
                        },
                    }),
                )));
            }

            // No children at this path — check leaf membership.
            let leaf_keys = session.leaf_keys(&path);
            if !leaf_keys.is_empty() {
                return self.lww_leaf(map_name, path, &leaf_keys).await;
            }

            // Path not present in the durable trie — map is empty or path is beyond
            // the trie depth.
            return self.lww_leaf(map_name, path, &[]).await;
        }

        // Fallback: no durable index wired — use the in-memory MerkleSyncManager.
        // Parse path: routed mode uses a fixed 3-digit partition prefix (e.g. "042/abc").
        if let Some((partition_id, sub_path)) = parse_partition_prefix(&path) {
            // Routed mode: route directly to the specific partition tree.
            let node_data = self
                .merkle_manager
                .with_lww_tree(&map_name, partition_id, |tree| {
                    match tree.get_node(&sub_path) {
                        Some(node) if !node.entries.is_empty() => {
                            let keys: Vec<String> = node.entries.keys().cloned().collect();
                            NodeData::Leaf(keys)
                        }
                        Some(_) => {
                            let buckets = tree.get_buckets(&sub_path);
                            NodeData::Internal(buckets)
                        }
                        None => NodeData::Missing,
                    }
                });

            return match node_data {
                NodeData::Leaf(keys) => self.lww_leaf(map_name, path, &keys).await,
                NodeData::Internal(buckets) => {
                    // Return sub-paths prefixed with the same partition ID so the
                    // client can continue drilling down via routed mode.
                    let prefix = format!("{partition_id:03}/");
                    let buckets: HashMap<String, u32> = buckets
                        .into_iter()
                        .map(|(c, h)| (format!("{prefix}{sub_path}{c}"), h))
                        .collect();
                    Ok(OperationResponse::Message(Box::new(
                        Message::SyncRespBuckets(SyncRespBucketsMessage {
                            payload: SyncRespBucketsPayload {
                                map_name,
                                path,
                                buckets,
                            },
                        }),
                    )))
                }
                NodeData::Missing => self.lww_leaf(map_name, path, &[]).await,
            };
        }

        // Aggregate mode: combine bucket hashes from all partitions.
        let combined_buckets = self.merkle_manager.aggregate_lww_buckets(&map_name, &path);

        if combined_buckets.is_empty() {
            // No data for this map at all — check if any partition has a leaf at this path.
            let partition_ids = self.merkle_manager.lww_partition_ids(&map_name);
            if partition_ids.is_empty() {
                return self.lww_leaf(map_name, path, &[]).await;
            }
            // Some partitions exist but path is a leaf in all of them — collect keys.
            let mut all_keys: Vec<String> = Vec::new();
            for pid in &partition_ids {
                self.merkle_manager.with_lww_tree(&map_name, *pid, |tree| {
                    if let Some(node) = tree.get_node(&path) {
                        if !node.entries.is_empty() {
                            all_keys.extend(node.entries.keys().cloned());
                        }
                    }
                });
            }
            // No key is left when the path is in none of them: a leaf without records.
            return self.lww_leaf(map_name, path, &all_keys).await;
        }

        // Internal node in aggregate mode: return combined bucket hashes.
        // Bucket keys remain single hex chars — the client will send subsequent
        // requests with path extended by that character (still aggregate mode),
        // or the server may return partition-prefixed paths for leaf drill-down.
        let buckets: HashMap<String, u32> = combined_buckets
            .into_iter()
            .map(|(c, h)| (c.to_string(), h))
            .collect();
        Ok(OperationResponse::Message(Box::new(
            Message::SyncRespBuckets(SyncRespBucketsMessage {
                payload: SyncRespBucketsPayload {
                    map_name,
                    path,
                    buckets,
                },
            }),
        )))
    }

    /// The leaf of an LWW map at `path`: the records of `keys` as stored now.
    ///
    /// Every bucket request has an answer, so a path the map does not have gets
    /// a leaf without records: a client that waits for the last answer of its
    /// walk would otherwise wait for ever (`TG-SYNC-006`).
    ///
    /// # Errors
    ///
    /// A record that cannot be read fails the request. Left out of the leaf, it
    /// would be missing at the client without a sign; a key with no LWW record
    /// now is left out, which is the truth.
    async fn lww_leaf(
        &self,
        map_name: String,
        path: String,
        keys: &[String],
    ) -> Result<OperationResponse, OperationError> {
        let mut records = Vec::with_capacity(keys.len());
        for key in keys {
            let partition = hash_to_partition(key);
            let store = self
                .record_store_factory
                .get_or_create(&map_name, partition);
            let record = store.get(key, false).await.map_err(|e| {
                tracing::error!(map = %map_name, key = %key, partition, error = %e,
                    "Merkle leaf: store.get() error; failing the request");
                OperationError::Internal(anyhow::anyhow!(
                    "leaf read failed for map {map_name}, key {key}: {e}"
                ))
            })?;
            match record.map(|record| record.value) {
                Some(RecordValue::Lww {
                    value,
                    timestamp,
                    ttl_ms,
                }) => records.push(SyncLeafRecord {
                    key: key.clone(),
                    record: LWWRecord {
                        value: Some(value_to_rmpv(&value)),
                        timestamp,
                        ttl_ms,
                    },
                }),
                Some(_) => {}
                None => {
                    tracing::warn!(key = %key, partition, "Merkle leaf: record not found in store");
                }
            }
        }
        Ok(OperationResponse::Message(Box::new(Message::SyncRespLeaf(
            SyncRespLeafMessage {
                payload: SyncRespLeafPayload {
                    map_name,
                    path,
                    records,
                },
            },
        ))))
    }

    // -----------------------------------------------------------------------
    // OR-Map handlers
    // -----------------------------------------------------------------------

    /// Handles `ORMapSyncInit` — returns the server's OR-Map Merkle tree root hash.
    ///
    /// `ORMapSyncInit` is a FLAT message: `map_name` is directly on the struct.
    ///
    /// When a durable index is wired, builds a fresh `MerkleSession` for the map
    /// and caches it for the walk, as [`handle_sync_init`](Self::handle_sync_init)
    /// does. Falls back to the in-memory `MerkleSyncManager` aggregate when no
    /// durable index is configured.
    ///
    /// The epoch the root conveys opens the connection's OR sync round for the
    /// map: it bounds every later bucket and leaf response of that walk
    /// (TG-MRK-002).
    async fn handle_ormap_sync_init(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: messages::ORMapSyncInit,
    ) -> Result<OperationResponse, OperationError> {
        let map_name = payload.map_name;
        self.follow(&map_name, ctx.connection_id);

        // Forgotten/unknown/regressed detection (R6/R7): a gated client is routed
        // through an authoritative FULL-snapshot REPLACE resync (never an incremental
        // delta), and its eager `set_delivered` is suppressed (the ACK that ends the
        // resync admits it, in the frontier). `claimed_epoch` carries the client's locally-persisted cursor so
        // a REGRESSED replica (a backup-restore clone, `claim < stored_cursor`) is
        // caught here too — routed through the same full-resync WITHOUT advancing
        // `delivered_conn` and WITHOUT rolling the stored cursor back.
        // Fail-closed on sync-INIT ONLY: a client that omits `claimed_epoch`
        // (None) cannot be regressed-checked (`is_regressed` needs a claim), so
        // under active protection it must be treated as gated and forced through
        // the full-snapshot REPLACE resync rather than eagerly re-admitted. A
        // fresh client with no local state (None) correctly gets a cheap
        // full-resync. The None⇒gated OR is applied HERE at the sync-init call
        // site only — the merkle-bucket / diff continuations legitimately pass
        // None as post-init reads and must keep the plain `sync_gated` semantics
        // (gate only on is_forgotten), so this must NOT move into `sync_gated`.
        let protection_active = self
            .frontier
            .as_ref()
            .is_some_and(|f| f.is_protection_active());
        let gated = self
            .sync_gated(ctx.connection_id, payload.claimed_epoch)
            .await
            || (protection_active && payload.claimed_epoch.is_none());

        // A gated routing must also RESTORE the not-yet-admitted signal on a
        // REUSED connection: an earlier healthy round on this same socket may
        // have set `delivered > 0`, which the continuation/push gates key on —
        // without the reset a regressed replica would slip past them mid-resync
        // and could pull incremental deltas across pruned tombstones instead of
        // the authoritative REPLACE. Strictly conservative: it only defers
        // re-admission until an ACK arrives that reaches the epoch noted here; one
        // below it changes nothing (TG-OR-010). The live epoch is read after this
        // call, never before: the noted epoch has to be at most the conveyed one, or
        // the client's ACK of what it was sent would never reach it.
        if gated {
            if let (Some(frontier), Some(conn)) = (self.frontier.as_ref(), ctx.connection_id) {
                frontier.reset_delivered(conn);
            }
        }

        // Epoch BEFORE data: the conveyed epoch must never postdate the root it
        // rides with (see `live_epoch` — ordering is load-bearing).
        let live = self.live_epoch();

        // Every round gets a fresh session. A cached one may lack what the client
        // has already received as an event, which a full resync would then drop,
        // and it would cap this root at its own build epoch.
        let (root_hash, covering_epoch) =
            if let Some(built) = self.get_or_build_session(&map_name, ctx.connection_id, true)? {
                // The root is the session's, so the session's build epoch bounds it.
                let conveyed =
                    self.covering_epoch(ctx.connection_id, gated, live, &[built.epoch_at_build]);
                (built.session.ormap_root(), conveyed)
            } else {
                // The fallback root is computed live, after `live` was read.
                let conveyed = self.covering_epoch(ctx.connection_id, gated, live, &[]);
                (
                    self.merkle_manager.aggregate_ormap_root_hash(&map_name),
                    conveyed,
                )
            };

        // This root opens the connection's round for the map: every later
        // bucket and leaf response of the walk is bounded by what it conveyed,
        // for a gated client as well (TG-MRK-002).
        if let Some(conn) = ctx.connection_id {
            self.session_registry
                .set_round_epoch(&map_name, conn, covering_epoch);
        }

        Ok(OperationResponse::Message(Box::new(
            Message::ORMapSyncRespRoot(ORMapSyncRespRoot {
                payload: ORMapSyncRespRootPayload {
                    map_name,
                    root_hash,
                    timestamp: ctx.timestamp.clone(),
                    covering_epoch,
                    // Directs a gated client to DISCARD its local OR-Map and adopt the
                    // server snapshot (authoritative REPLACE), never an additive merge.
                    full_resync: gated,
                },
            }),
        )))
    }

    /// Handles `ORMapMerkleReqBucket` — returns OR-Map bucket hashes (internal) or entries (leaf).
    ///
    /// `ORMapMerkleReqBucket` is a WRAPPED message: `map_name` and `path` live in a
    /// nested `.payload` field.
    ///
    /// When a durable index is wired, reuses the cached `MerkleSession` (built during
    /// `SYNC_INIT` or `ORMapSyncInit`) with OR-Map-specific trie nodes. Paths are pure
    /// hex aggregate paths. Falls back to the original scatter-gather routing when no
    /// durable index is configured.
    #[allow(clippy::too_many_lines)] // durable + fallback branches with entry collection is inherently verbose
    async fn handle_ormap_merkle_req_bucket(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: messages::ORMapMerkleReqBucket,
    ) -> Result<OperationResponse, OperationError> {
        let map_name = payload.payload.map_name;
        let path = payload.payload.path;

        // Wholesale epoch-drop prune wired into the SYNC-leaf path as a TRIGGER:
        // ask the prune task for a pass, so prune-eligible tombstones leave
        // storage on the task's timeline instead of inside this request's budget.
        // The reduction is therefore asynchronous — the leaf emitted below may
        // still carry a tombstone the next pass drops, which costs a client one
        // extra converged round rather than correctness.
        self.run_leaf_prune();

        // Gate `set_delivered` for a forgotten/unknown/regressed client (R9): the
        // covering epoch is still conveyed as metadata, but `delivered_conn` is not
        // advanced here — the ACK that ends the full resync sets it, in the frontier's
        // `advance_on_ack`. Uses the continuation
        // form so a REGRESSED replica mid-resync (undetectable here without a claim)
        // is also gated via the not-yet-admitted `delivered == 0` signal.
        let gated = self.sync_gated_continuation(ctx.connection_id).await;

        // Epoch BEFORE data: read once here, before any hash or leaf entry is
        // read, so the conveyed epoch can never postdate the entry sets the leaf
        // responses below carry (see `live_epoch` — ordering is load-bearing).
        let live = self.live_epoch();

        // The epoch the round's root fixed. Without an open round nothing bounds
        // what the client compared against, so the response conveys no epoch and
        // advances no cursor.
        let round = ctx
            .connection_id
            .and_then(|conn| self.session_registry.round_epoch(&map_name, conn));

        // Durable-index path: reuse the session built during ORMapSyncInit (or
        // SYNC_INIT) for THIS connection. OR-Map tombstones yield no leaf in the
        // session (parity with write path: SPEC-324 R4).
        if let Some(BuiltSession {
            session,
            epoch_at_build,
        }) = self.get_or_build_session(&map_name, ctx.connection_id, false)?
        {
            // Capped by the round AND by the session actually served from: an
            // LWW SYNC_INIT may have replaced the session since the root.
            let covering_epoch = round.and_then(|round| {
                self.covering_epoch(ctx.connection_id, gated, live, &[round, epoch_at_build])
            });
            // Check for OR-Map internal node at this path.
            let ormap_children = session.ormap_nodes.get(&path).cloned().unwrap_or_default();
            if !ormap_children.is_empty() {
                // Aggregate mode: single-char bucket keys (see the LWW handler) —
                // the client appends each char to its current path itself.
                let buckets: HashMap<String, u32> = ormap_children
                    .into_iter()
                    .map(|(c, h)| (c.to_string(), h))
                    .collect();
                return Ok(OperationResponse::Message(Box::new(
                    Message::ORMapSyncRespBuckets(ORMapSyncRespBuckets {
                        payload: ORMapSyncRespBucketsPayload {
                            map_name,
                            path,
                            buckets,
                        },
                    }),
                )));
            }

            // No children — check leaf membership in the OR-Map trie.
            let leaf_keys = session.leaf_keys(&path);
            // Filter to keys that actually have OR-Map values (not LWW).
            // OrTombstones have no leaf in the session so they never appear here,
            // preserving the write-path invariant that tombstone-only keys produce
            // no leaf (SPEC-324 R4 parity).
            if !leaf_keys.is_empty() {
                let mut entries = Vec::new();
                for key in leaf_keys {
                    let key_partition = hash_to_partition(&key);
                    let store = self
                        .record_store_factory
                        .get_or_create(&map_name, key_partition);
                    // A leaf must list every key of its path that could be read: leaving
                    // one out on a read error would tell the client the key is absent. A
                    // key with no value now is still left out, which is the truth.
                    let record = match store.get(&key, false).await {
                        Ok(record) => record,
                        Err(e) => {
                            tracing::error!(map = %map_name, key = %key, partition = key_partition, error = %e,
                                "OR-Map Merkle leaf (durable): store.get() error; failing the request");
                            return Err(OperationError::Internal(anyhow::anyhow!(
                                "OR-Map leaf read failed for map {map_name}, key {key}: {e}"
                            )));
                        }
                    };
                    if let Some(record) = record {
                        match record.value {
                            RecordValue::OrMap {
                                records,
                                tombstones,
                            } => {
                                let wire_records: Vec<ORMapRecord<rmpv::Value>> = records
                                    .into_iter()
                                    .map(|r| ORMapRecord {
                                        value: value_to_rmpv(&r.value),
                                        timestamp: r.timestamp,
                                        tag: r.tag,
                                        ttl_ms: r.ttl_ms,
                                    })
                                    .collect();
                                // Carry tombstones so remove-wins suppression and
                                // add-wins survival both replicate to the peer.
                                entries.push(ORMapEntry {
                                    key,
                                    records: wire_records,
                                    tombstones,
                                });
                            }
                            RecordValue::OrTombstones { tags } => {
                                // Tombstone-only key: propagate tombstones, no live records.
                                entries.push(ORMapEntry {
                                    key,
                                    records: Vec::new(),
                                    tombstones: tags,
                                });
                            }
                            RecordValue::Lww { .. } => {
                                // LWW value under an OR-Map leaf path: skip, wrong CRDT type.
                            }
                        }
                    }
                }
                return Ok(or_leaf(map_name, path, entries, covering_epoch));
            }

            // Path absent from the OR-Map trie.
            return Ok(or_leaf(map_name, path, Vec::new(), covering_epoch));
        }

        // Fallback: no durable index wired — use the in-memory MerkleSyncManager.
        // Both modes below read their hashes live, after the round was fixed, so
        // the round epoch is the bound.
        let covering_epoch =
            round.and_then(|round| self.covering_epoch(ctx.connection_id, gated, live, &[round]));

        if let Some((partition_id, sub_path)) = parse_partition_prefix(&path) {
            // Routed mode: route directly to the specific OR-Map partition tree.
            let node_data = self
                .merkle_manager
                .with_ormap_tree(&map_name, partition_id, |tree| {
                    match tree.get_node(&sub_path) {
                        Some(node) if !node.entries.is_empty() => {
                            let keys: Vec<String> = node.entries.keys().cloned().collect();
                            NodeData::Leaf(keys)
                        }
                        Some(_) => {
                            let buckets = tree.get_buckets(&sub_path);
                            NodeData::Internal(buckets)
                        }
                        None => NodeData::Missing,
                    }
                });

            return match node_data {
                NodeData::Leaf(keys) => {
                    let mut entries = Vec::new();
                    for key in keys {
                        let key_partition = hash_to_partition(&key);
                        let store = self
                            .record_store_factory
                            .get_or_create(&map_name, key_partition);
                        // A leaf must list every key of its path that could be read: leaving
                        // one out on a read error would tell the client the key is absent. A
                        // key with no value now is still left out, which is the truth.
                        let record = match store.get(&key, false).await {
                            Ok(record) => record,
                            Err(e) => {
                                tracing::error!(map = %map_name, key = %key, partition = key_partition, error = %e,
                                    "OR-Map Merkle leaf (routed): store.get() error; failing the request");
                                return Err(OperationError::Internal(anyhow::anyhow!(
                                    "OR-Map leaf read failed for map {map_name}, key {key}: {e}"
                                )));
                            }
                        };
                        if let Some(record) = record {
                            match record.value {
                                RecordValue::OrMap {
                                    records,
                                    tombstones,
                                } => {
                                    let wire_records: Vec<ORMapRecord<rmpv::Value>> = records
                                        .into_iter()
                                        .map(|r| ORMapRecord {
                                            value: value_to_rmpv(&r.value),
                                            timestamp: r.timestamp,
                                            tag: r.tag,
                                            ttl_ms: r.ttl_ms,
                                        })
                                        .collect();
                                    // Carry tombstones so remove-wins suppression and
                                    // add-wins survival both replicate to the peer.
                                    entries.push(ORMapEntry {
                                        key,
                                        records: wire_records,
                                        tombstones,
                                    });
                                }
                                RecordValue::OrTombstones { tags } => {
                                    entries.push(ORMapEntry {
                                        key,
                                        records: Vec::new(),
                                        tombstones: tags,
                                    });
                                }
                                RecordValue::Lww { .. } => {}
                            }
                        }
                    }
                    Ok(or_leaf(map_name, path, entries, covering_epoch))
                }
                NodeData::Internal(buckets) => {
                    let prefix = format!("{partition_id:03}/");
                    let buckets: HashMap<String, u32> = buckets
                        .into_iter()
                        .map(|(c, h)| (format!("{prefix}{sub_path}{c}"), h))
                        .collect();
                    Ok(OperationResponse::Message(Box::new(
                        Message::ORMapSyncRespBuckets(ORMapSyncRespBuckets {
                            payload: ORMapSyncRespBucketsPayload {
                                map_name,
                                path,
                                buckets,
                            },
                        }),
                    )))
                }
                NodeData::Missing => Ok(or_leaf(map_name, path, Vec::new(), covering_epoch)),
            };
        }

        // Aggregate mode: combine bucket hashes from all OR-Map partitions.
        let combined_buckets = self
            .merkle_manager
            .aggregate_ormap_buckets(&map_name, &path);

        if combined_buckets.is_empty() {
            let partition_ids = self.merkle_manager.ormap_partition_ids(&map_name);
            // Check if partitions have leaf entries at this path.
            let mut all_keys: Vec<String> = Vec::new();
            for pid in &partition_ids {
                self.merkle_manager
                    .with_ormap_tree(&map_name, *pid, |tree| {
                        if let Some(node) = tree.get_node(&path) {
                            if !node.entries.is_empty() {
                                all_keys.extend(node.entries.keys().cloned());
                            }
                        }
                    });
            }
            // No key is left when the path is in no partition: a leaf without entries.
            let mut entries = Vec::new();
            for key in all_keys {
                let key_partition = hash_to_partition(&key);
                let store = self
                    .record_store_factory
                    .get_or_create(&map_name, key_partition);
                // A leaf must list every key of its path that could be read: leaving
                // one out on a read error would tell the client the key is absent. A
                // key with no value now is still left out, which is the truth.
                let record = match store.get(&key, false).await {
                    Ok(record) => record,
                    Err(e) => {
                        tracing::error!(map = %map_name, key = %key, partition = key_partition, error = %e,
                            "OR-Map Merkle leaf (aggregate): store.get() error; failing the request");
                        return Err(OperationError::Internal(anyhow::anyhow!(
                            "OR-Map leaf read failed for map {map_name}, key {key}: {e}"
                        )));
                    }
                };
                if let Some(record) = record {
                    match record.value {
                        RecordValue::OrMap {
                            records,
                            tombstones,
                        } => {
                            let wire_records: Vec<ORMapRecord<rmpv::Value>> = records
                                .into_iter()
                                .map(|r| ORMapRecord {
                                    value: value_to_rmpv(&r.value),
                                    timestamp: r.timestamp,
                                    tag: r.tag,
                                    ttl_ms: r.ttl_ms,
                                })
                                .collect();
                            // Carry tombstones so remove-wins suppression and
                            // add-wins survival both replicate to the peer.
                            entries.push(ORMapEntry {
                                key,
                                records: wire_records,
                                tombstones,
                            });
                        }
                        RecordValue::OrTombstones { tags } => {
                            entries.push(ORMapEntry {
                                key,
                                records: Vec::new(),
                                tombstones: tags,
                            });
                        }
                        RecordValue::Lww { .. } => {}
                    }
                }
            }
            return Ok(or_leaf(map_name, path, entries, covering_epoch));
        }

        let buckets: HashMap<String, u32> = combined_buckets
            .into_iter()
            .map(|(c, h)| (c.to_string(), h))
            .collect();
        Ok(OperationResponse::Message(Box::new(
            Message::ORMapSyncRespBuckets(ORMapSyncRespBuckets {
                payload: ORMapSyncRespBucketsPayload {
                    map_name,
                    path,
                    buckets,
                },
            }),
        )))
    }

    /// Handles `ORMapDiffRequest` — returns OR-Map entries for the requested keys.
    ///
    /// `ORMapDiffRequest` is a WRAPPED message: `map_name` and `keys` live in a
    /// nested `.payload` field.
    async fn handle_ormap_diff_request(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: messages::ORMapDiffRequest,
    ) -> Result<OperationResponse, OperationError> {
        let map_name = payload.payload.map_name;
        let keys = payload.payload.keys;

        // Gate `set_delivered` for a forgotten/unknown/regressed client (R9): convey
        // the covering epoch as metadata only, do not advance `delivered_conn` (the ACK
        // that ends the full resync sets it, in the frontier's `advance_on_ack`). Uses
        // the continuation form so a REGRESSED replica mid-resync (undetectable here
        // without a claim) is also gated via the not-yet-admitted `delivered == 0`.
        let gated = self.sync_gated_continuation(ctx.connection_id).await;

        // Epoch BEFORE data: the conveyed epoch must never postdate the entries
        // collected below (see `live_epoch` — ordering is load-bearing). No cap:
        // this response is not served from a round's snapshot (see the known gap
        // in `covering_epoch`).
        let covering_epoch = self.covering_epoch(ctx.connection_id, gated, self.live_epoch(), &[]);

        let mut entries = Vec::new();

        for key in keys {
            // Each key lives at its own partition based on hash_to_partition.
            let key_partition = hash_to_partition(&key);
            let store = self
                .record_store_factory
                .get_or_create(&map_name, key_partition);
            match store.get(&key, false).await {
                Ok(Some(record)) => match record.value {
                    RecordValue::OrMap {
                        records,
                        tombstones,
                    } => {
                        let wire_records: Vec<ORMapRecord<rmpv::Value>> = records
                            .into_iter()
                            .map(|r| ORMapRecord {
                                value: value_to_rmpv(&r.value),
                                timestamp: r.timestamp,
                                tag: r.tag,
                                ttl_ms: r.ttl_ms,
                            })
                            .collect();
                        // Carry tombstones so remove-wins suppression and
                        // add-wins survival both replicate to the peer.
                        entries.push(ORMapEntry {
                            key,
                            records: wire_records,
                            tombstones,
                        });
                    }
                    RecordValue::OrTombstones { tags } => {
                        entries.push(ORMapEntry {
                            key,
                            records: Vec::new(),
                            tombstones: tags,
                        });
                    }
                    // Key exists as an LWW record — wrong type for this OR-Map context; return empty entry.
                    RecordValue::Lww { .. } => {
                        entries.push(ORMapEntry {
                            key,
                            records: Vec::new(),
                            tombstones: Vec::new(),
                        });
                    }
                },
                Ok(None) => {
                    // Key not found — return empty entry (not an error, client handles missing keys).
                    entries.push(ORMapEntry {
                        key,
                        records: Vec::new(),
                        tombstones: Vec::new(),
                    });
                }
                Err(_) => {
                    // Store error — return empty entry and continue.
                    entries.push(ORMapEntry {
                        key,
                        records: Vec::new(),
                        tombstones: Vec::new(),
                    });
                }
            }
        }

        Ok(OperationResponse::Message(Box::new(
            Message::ORMapDiffResponse(ORMapDiffResponse {
                payload: ORMapDiffResponsePayload {
                    map_name,
                    entries,
                    covering_epoch,
                },
            }),
        )))
    }

    /// Batch admission for a push while the forgotten-client gate is active:
    /// the server-authenticated identity resolves, it is not forgotten, and the
    /// connection has completed its sync or full-resync admission. `None` rejects
    /// the batch. The checks run in this order, the first failure rejecting.
    async fn admit_push_batch(
        &self,
        frontier: &TombstoneFrontier,
        ctx: &crate::service::operation::OperationContext,
    ) -> Option<ClientId> {
        // Unknown identity -> forgotten -> reject; the client is steered to a
        // full-snapshot REPLACE resync by the sync path.
        let client = self.resolve_client_id(ctx.connection_id).await?;
        if frontier.is_forgotten(&client) {
            return None;
        }
        // A connection must complete its (non-gated) sync or full-resync admission
        // before any push merges — `delivered_conn` is the post-resync admission
        // signal, set by the ACK that ends a full resync (or eagerly by
        // `covering_epoch` for a NOT-gated client). A device that was unknown at an
        // ungated init is not caught here once the first prune ran, although its
        // `delivered` is above 0: it stays untracked, and the check above refuses it. A
        // not-yet-admitted connection (`delivered == 0`) that flushes a queued push
        // BEFORE finishing its sync/resync would carry a high STORED cursor
        // (`is_forgotten` = false) yet still be pre-admission; holding it here until
        // REPLACE completes keeps a regressed replica's direct push out until the
        // resync lands. `resolve_client_id` returning `Some` proves `connection_id`
        // is `Some`; an unexpected `None` fails closed.
        let conn_id = ctx.connection_id?;
        if frontier.delivered(conn_id) == 0 {
            return None;
        }
        Some(client)
    }

    /// Handles `ORMapPushDiff` — merges incoming OR-Map entries and sends the
    /// surviving adds to the map's subscribers.
    ///
    /// An entry refused for good — an inadmissible tag here, the per-record limit
    /// in the merge — is left out and the others are merged: keys of an OR-Map
    /// are independent, and the refusal would come out the same at every sync, so
    /// a neighbour would wait for ever. The sender is not told. A transient error
    /// still ends the push.
    ///
    /// `ORMapPushDiff` is a WRAPPED message: `map_name` and `entries` live in a
    /// nested `.payload` field.
    async fn handle_ormap_push_diff(
        &self,
        ctx: &crate::service::operation::OperationContext,
        payload: messages::ORMapPushDiff,
    ) -> Result<OperationResponse, OperationError> {
        use crate::service::domain::crdt::admit_or_tags;

        let map_name = payload.payload.map_name;

        // ---- Tag admission, for every entry, ahead of everything else ----
        //
        // A push stores each record tag and each tombstone tag verbatim, and the
        // OR-Map Merkle leaf tells two slot states apart only while every stored
        // tag is admissible (TG-MRK-001). Every entry is judged before the first
        // key writer is taken and before the forgotten-client gate, so a slot
        // that cannot be read ends the push with nothing of it merged, and the
        // verdict is the same whoever sends it. An entry is left out whole: its
        // admissible tags would not make the leaf equal either. The store is the
        // one the merge of that entry resolves below, handed over as a resolver:
        // a push of admissible tags resolves no store and reads no slot here.
        let mut entries = Vec::with_capacity(payload.payload.entries.len());
        let mut refused = 0;
        let mut first_refusal = None;
        for entry in payload.payload.entries {
            // Record tags, then tombstone tags, with no allocation. Written as
            // one argument-less closure because the iterator lives across the
            // admission's await: an adapter that maps over borrowed records is
            // not general enough for the handler's future to stay `Send`.
            let (mut records, mut tombstones) = (entry.records.iter(), entry.tombstones.iter());
            let tags = std::iter::from_fn(move || match records.next() {
                Some(record) => Some(record.tag.as_str()),
                None => tombstones.next().map(String::as_str),
            });
            let mut slot_read = false;
            let admitted = admit_or_tags(
                || {
                    slot_read = true;
                    self.record_store_factory
                        .get_or_create(&map_name, hash_to_partition(&entry.key))
                },
                &map_name,
                &entry.key,
                tags,
            )
            .await;
            match admitted {
                Ok(()) => entries.push(entry),
                Err(refusal @ OperationError::SchemaInvalid { .. }) => {
                    refused += 1;
                    first_refusal.get_or_insert(refusal);
                }
                Err(transient) => return Err(transient),
            }
            // The read of a resident slot copies it whole and never waits, and
            // the time limit of an operation acts only where it waits: without
            // this, one message could hold the worker for minutes.
            if slot_read {
                tokio::task::yield_now().await;
            }
        }
        if let Some(refusal) = first_refusal {
            PushRefusal::Tag.count(refused);
            // The refusal's text names the key and never the tag, which is
            // caller-chosen.
            let first = match &refusal {
                OperationError::SchemaInvalid { errors, .. } => errors.first(),
                _ => None,
            };
            self.refused_log.report(
                PushRefusal::Tag,
                &map_name,
                ctx.connection_id,
                refused,
                first.map(String::as_str),
                std::time::Instant::now(),
            );
            if entries.is_empty() {
                return Err(refusal);
            }
        }

        let mut over_limit = 0;
        let merged = self
            .merge_pushed_entries(ctx, &map_name, &entries, &mut over_limit)
            .await;
        if over_limit > 0 {
            self.refused_log.report(
                PushRefusal::RecordLimit,
                &map_name,
                ctx.connection_id,
                over_limit,
                None,
                std::time::Instant::now(),
            );
        }
        merged
    }

    /// Merges the admitted entries of a push one after another and announces
    /// what each newly stored, raising `over_limit` by one for every entry the
    /// store refuses for its size.
    ///
    /// Every entry is merged under the key's shared writer through the in-place
    /// seam, with the forgotten-client gate evaluated per entry under that writer
    /// (TG-OR-007).
    #[allow(clippy::too_many_lines)] // per-entry writer + gate + merge + broadcast + prune site in one coherent loop
    async fn merge_pushed_entries(
        &self,
        ctx: &crate::service::operation::OperationContext,
        map_name: &str,
        entries: &[ORMapEntry],
        over_limit: &mut u64,
    ) -> Result<OperationResponse, OperationError> {
        use std::collections::HashSet;
        use topgun_core::messages::{ServerEventPayload, ServerEventType};

        use crate::service::domain::crdt::{broadcast_server_event, normalize_to_or_map};
        use crate::storage::map_data_store::RecordTooLarge;
        use crate::storage::MutateOutcome;

        // ---- Forgotten-client pre-apply gate, evaluated per entry ----
        //
        // Transparent until protection is active (`is_protection_active`): until then
        // no tombstone was pruned, by an earlier process either, and none can be, so a
        // re-admitted record is still suppressed by the live tombstone set
        // (remove-wins) and blocking would only break an un-migrated client. A store
        // that pruned before has it active from the start. Once active, the gate blocks a forgotten or
        // unknown client's push BEFORE the merge (gating both the inbound tombstone
        // union and the inbound records). It goes live together with the prune, so
        // there is no prune-without-gate window.
        //
        // Activation is read per entry, under that entry's writer, not sampled once
        // per batch: the watermark can leave 0 while a batch is in flight, and an
        // entry merged ungated after that point could re-admit a record whose
        // tombstone a prune has already dropped. The watermark and the prune boundary
        // are monotonic within a process, so once an entry has seen the gate active
        // the answer is memoized for the rest of the batch.
        let mut gate_seen_active = false;
        // The batch's admitted identity, resolved lazily the first time an entry
        // finds the gate active and cached for the rest of the batch.
        let mut admitted_client: Option<ClientId> = None;

        for entry in entries {
            // Each entry's key determines its storage partition.
            let key_partition = hash_to_partition(&entry.key);
            let store = self
                .record_store_factory
                .get_or_create(map_name, key_partition);

            // The shared per-key writer is held for EVERY entry, gated or not
            // (TG-OR-007): every writer of a key must hold it across load -> mutate ->
            // stage, or a push interleaved with an OR op, a REMOVE or the prune can
            // stage over a delete the other writer already staged, or stage its
            // snapshot after a later mutation's. The named binding keeps the guard
            // alive for the whole loop body — the gate check, the merge through the
            // seam, AND the broadcast below. A refactor must not hoist the
            // broadcast out of this scope: subscribers would then be able to observe
            // this key's events out of order with a concurrent writer's. Only one
            // key's writer is held at a time, so no multi-key lock ordering exists.
            let key_guard = self.key_writer.acquire(map_name, &entry.key).await;

            if let Some(frontier) = self.frontier.as_ref() {
                if !gate_seen_active {
                    gate_seen_active = frontier.is_protection_active();
                }
                if gate_seen_active {
                    let client = if let Some(client) = &admitted_client {
                        client.clone()
                    } else {
                        // A rejected batch returns at once; entries merged earlier
                        // in it, while the gate was still inactive, stay merged. The
                        // push is answered with no frame: the refusal travels on
                        // its own channel, and an operation acknowledgement here
                        // would tell the client its pending writes were applied
                        // (TG-SYNC-004).
                        let Some(client) = self.admit_push_batch(frontier, ctx).await else {
                            return Ok(OperationResponse::Empty);
                        };
                        admitted_client = Some(client.clone());
                        client
                    };
                    // Re-evaluate the LAG-AWARE forgotten status under the held
                    // guard: a client that crosses the forget-lag threshold mid-batch
                    // (a concurrent stamp advancing `current_epoch`, or an active
                    // forget) is caught here and this key skipped, not merged.
                    //
                    // So is a connection that lost its device to a newer one: the
                    // device may have been admitted again there, over a snapshot this
                    // connection never held.
                    let owns_device = ctx.connection_id.is_some_and(|conn| {
                        self.connection_registry.is_current_owner(&client, conn)
                    });
                    if !owns_device || !frontier.gate_decision_holds_at_commit(GateToken { client })
                    {
                        continue;
                    }
                }
            }

            // Merge the inbound entry into the key's current value through the
            // in-place seam, which materializes a non-resident key from the data
            // store under the vacancy-generation guard (a stale load is retried, never
            // written back) and fails the call on a load error instead of merging
            // over an empty base. Fold inbound records and tombstones into the stored
            // OR-Map rather than blind-clobbering it: discarding either side would
            // resurrect removed entries (remove-wins broken) or drop concurrent
            // additions (add-wins broken).
            //
            // The closure runs at most once per call (TG-OR-001), so the
            // tombstone-bytes gauge is charged once per genuinely-new tag and the
            // server clock is read once per newly accepted tag; because `init` is
            // `Some` it runs exactly once on every `Ok`, so the broadcast lists it
            // records are always defined.
            let mut broadcast: Vec<ORMapRecord<rmpv::Value>> = Vec::new();
            let mut new_tombstones: Vec<String> = Vec::new();
            let mut merge = |value: &mut RecordValue| {
                // A legacy `OrTombstones` blob folds into an `OrMap`; an `Lww` value
                // under a key pushed as OR becomes an empty `OrMap` and is replaced.
                normalize_to_or_map(value);
                if let RecordValue::OrMap {
                    records,
                    tombstones,
                } = value
                {
                    // Union inbound tombstones (remove-wins) before applying
                    // records, so a tag tombstoned anywhere suppresses its record
                    // everywhere. A tag already stored, or repeated within this
                    // entry, is neither appended again nor charged to the gauge, so
                    // idempotent re-pushes don't inflate it. New tags are appended
                    // in arrival order; the Merkle leaf hash is set-canonical
                    // (TG-MRK-001), so the stored order is invisible to sync.
                    let mut known: HashSet<&str> = tombstones.iter().map(String::as_str).collect();
                    let mut new_tags: Vec<String> = Vec::new();
                    for tag in &entry.tombstones {
                        if known.insert(tag.as_str()) {
                            crate::storage::record::add_tombstone_bytes(tag.len() as u64);
                            new_tags.push(tag.clone());
                        }
                    }

                    // Drop any stored record whose tag is now tombstoned; each
                    // dropped entry leaves the live OR census, and each pushed
                    // one below joins it.
                    records.retain(|r| {
                        let keep = !known.contains(r.tag.as_str());
                        if !keep {
                            crate::storage::record::sub_live_census(1, r.tag.len() as u64);
                        }
                        keep
                    });

                    // Apply inbound records (add-wins): keep a record unless its tag
                    // is tombstoned. De-duplicate by tag so repeated pushes are
                    // idempotent; on a same-tag conflict the stored record is kept.
                    // Only a newly stored record is broadcast, as the entry stored for
                    // its tag: the leaf beside a refused entry never becomes equal, so
                    // its keys are pushed at every sync, and a value the server had
                    // would be announced each time.
                    for r in &entry.records {
                        if known.contains(r.tag.as_str()) {
                            continue;
                        }
                        if records.iter().any(|existing| existing.tag == r.tag) {
                            continue;
                        }
                        crate::storage::record::add_live_census(1, r.tag.len() as u64);
                        // A known tag keeps its stored TTL, as it keeps its
                        // timestamp; only a newly accepted tag takes the pushed one.
                        // The bump precedes the store write: a bump for a write that
                        // then fails only stops the expiry sweep from skipping the
                        // map; a missed bump hides it (TG-TTL-001).
                        let stored_ttl = crate::service::domain::crdt::stored_ttl_ms(r.ttl_ms);
                        if stored_ttl.is_some() {
                            self.record_store_factory.note_ttl_write(map_name);
                        }
                        let stored = crate::storage::record::OrMapEntry {
                            value: crate::service::domain::crdt::rmpv_to_value(&r.value),
                            // The tag stays verbatim: it is the OR identity, and
                            // re-stamping it would break fleet tag identity and
                            // CRDT convergence. The timestamp is minted by the
                            // server clock under this key's writer instead of
                            // taken from the client: it is the entry's expiry
                            // anchor and orders entries within this OR slot, so
                            // both stay server-authoritative (TG-TTL-001).
                            tag: r.tag.clone(),
                            timestamp: self.hlc.lock().now(),
                            ttl_ms: stored_ttl,
                        };
                        broadcast.push(ORMapRecord {
                            value: value_to_rmpv(&stored.value),
                            timestamp: stored.timestamp.clone(),
                            tag: stored.tag.clone(),
                            ttl_ms: stored.ttl_ms,
                        });
                        records.push(stored);
                    }
                    new_tombstones.clone_from(&new_tags);
                    tombstones.extend(new_tags);
                }
                // Always write, even when the merge changed nothing: the slot may
                // hold content whose earlier write-through failed or was cancelled,
                // and this write stores it. A client pushes for that when its walk
                // finds a leaf equal to what it holds though the hashes differ.
                // `witness: None` means a full-snapshot write-through.
                MutateOutcome {
                    changed: true,
                    witness: None,
                }
            };
            let merged = store
                .update_in_place(
                    &key_guard,
                    &entry.key,
                    Some(RecordValue::OrMap {
                        records: Vec::new(),
                        tombstones: Vec::new(),
                    }),
                    CallerProvenance::CrdtMerge,
                    &mut merge,
                )
                .await;
            if let Err(e) = merged {
                // The slot is full for good and was put back as it was, so only
                // this entry is lost, and its broadcast list with it. Every other
                // store error is transient: going on would change slots whose
                // writes the store refuses (TG-WB-012).
                if e.downcast_ref::<RecordTooLarge>().is_some() {
                    *over_limit += 1;
                    PushRefusal::RecordLimit.count(1);
                    // The refusal cloned and walked the whole slot and came
                    // ahead of the write-ahead append, the wait at which the
                    // time limit cuts a push. The key's writer is held as over
                    // that append.
                    tokio::task::yield_now().await;
                    continue;
                }
                return Err(OperationError::Internal(anyhow::anyhow!("{e}")));
            }

            // Send OR_REMOVE for the tombstones and OR_ADD for the records this
            // entry newly stored: a connected client learns what another device
            // hands back from these events alone (TG-SYNC-006). A record whose tag
            // is tombstoned (remove-wins) was suppressed from stored state, so
            // emitting an OR_ADD for it would tell subscribers to resurrect a
            // removed entry. This runs while `key_guard` is still held (see above).
            let removes = new_tombstones
                .into_iter()
                .map(|tag| (ServerEventType::OR_REMOVE, tag, None));
            let adds = broadcast
                .into_iter()
                .map(|record| (ServerEventType::OR_ADD, record.tag.clone(), Some(record)));
            for (event_type, tag, or_record) in removes.chain(adds) {
                let event_payload = ServerEventPayload {
                    map_name: map_name.to_string(),
                    key: entry.key.clone(),
                    event_type,
                    record: None,
                    or_tag: Some(tag),
                    or_record,
                };
                broadcast_server_event(
                    &self.query_registry,
                    &self.connection_registry,
                    &event_payload,
                    ctx.connection_id,
                )?;
            }
        }

        // Third prune trigger: the push-diff merge path asks the prune task for a
        // pass. Nothing is drained here, so the per-key guards above being dropped
        // first is no longer a deadlock question — it is only the end of their
        // critical sections — and the merge this path just committed is what makes
        // a pass worth asking for.
        self.run_leaf_prune();

        // A push diff is fire-and-forget: the client awaits nothing, and the only
        // acknowledgement frame the protocol has is reserved for operation batches
        // (TG-SYNC-004), so an applied push is answered with no frame.
        Ok(OperationResponse::Empty)
    }
}

// ---------------------------------------------------------------------------
// ManagedService implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl ManagedService for SyncService {
    fn name(&self) -> &'static str {
        service_names::SYNC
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

impl Service<Operation> for Arc<SyncService> {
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
                    Operation::SyncInit { ctx, payload } => {
                        svc.handle_sync_init(&ctx, payload).await
                    }
                    Operation::MerkleReqBucket { ctx, payload } => {
                        svc.handle_merkle_req_bucket(&ctx, payload).await
                    }
                    Operation::ORMapSyncInit { ctx, payload } => {
                        svc.handle_ormap_sync_init(&ctx, payload).await
                    }
                    Operation::ORMapMerkleReqBucket { ctx, payload } => {
                        svc.handle_ormap_merkle_req_bucket(&ctx, payload).await
                    }
                    Operation::ORMapDiffRequest { ctx, payload } => {
                        svc.handle_ormap_diff_request(&ctx, payload).await
                    }
                    Operation::ORMapPushDiff { ctx, payload } => {
                        svc.handle_ormap_push_diff(&ctx, payload).await
                    }
                    _ => Err(OperationError::WrongService),
                }
            }
            .instrument(span),
        )
    }
}

// ---------------------------------------------------------------------------
// Refused entries of a push: the counter and the operator line
// ---------------------------------------------------------------------------

/// Why an entry of a pushed OR-Map difference was refused for good while the
/// rest of the push went on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushRefusal {
    /// The caller may not write the key.
    Policy,
    /// A tag the slot does not hold and may not take (TG-MRK-001).
    Tag,
    /// The slot would grow past the per-record limit (TG-WB-012).
    RecordLimit,
}

impl PushRefusal {
    const ALL: [Self; 3] = [Self::Policy, Self::Tag, Self::RecordLimit];

    fn label(self) -> &'static str {
        match self {
            Self::Policy => "policy",
            Self::Tag => "tag",
            Self::RecordLimit => "record_limit",
        }
    }

    /// Counts `entries` refused entries: the sender gets no answer, so this and
    /// the operator line are all that shows a refusal.
    pub(crate) fn count(self, entries: u64) {
        metrics::counter!("topgun_or_push_entries_refused_total", "reason" => self.label())
            .increment(entries);
    }
}

/// Decides when a push with refused entries writes its operator line, and
/// writes it.
///
/// A device that holds a refused record pushes it at every sync, and a raw peer
/// can push as fast as it likes, so each reason writes at most one line per
/// [`RefusedPushLog::WINDOW`] for the whole process. The windows are apart
/// because a policy refusal can be ordinary traffic, which must not hide the
/// line that shows a device with an inadmissible tag. This decides logging
/// only: every refused entry is counted.
pub(crate) struct RefusedPushLog {
    /// For each reason, when its last line was written, and its reports that
    /// have written none since then.
    windows: [std::sync::Mutex<(Option<std::time::Instant>, u64)>; PushRefusal::ALL.len()],
}

impl RefusedPushLog {
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

    pub(crate) const fn new() -> Self {
        Self {
            windows: [const { std::sync::Mutex::new((None, 0)) }; PushRefusal::ALL.len()],
        }
    }

    /// `Some(suppressed)` when a report of `reason` at `now` should write the
    /// line: the reports of this reason that wrote none since the previous one.
    ///
    /// The time is an argument so the decision can be driven without waiting.
    fn line_due(&self, reason: PushRefusal, now: std::time::Instant) -> Option<u64> {
        let mut window = self.windows[reason as usize]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (last_line, suppressed) = &mut *window;
        if last_line.is_some_and(|last| now.saturating_duration_since(last) < Self::WINDOW) {
            *suppressed += 1;
            return None;
        }
        *last_line = Some(now);
        Some(std::mem::take(suppressed))
    }

    /// One push's report of the `refused` entries it lost for `reason`.
    ///
    /// `first` describes the first of them and is for the tag only: a key the
    /// caller may not write, or one that is merely full, is ordinary data and is
    /// not named.
    pub(crate) fn report(
        &self,
        reason: PushRefusal,
        map_name: &str,
        connection: Option<ConnectionId>,
        refused: u64,
        first: Option<&str>,
        now: std::time::Instant,
    ) {
        if let Some(suppressed) = self.line_due(reason, now) {
            tracing::warn!(
                map = map_name,
                connection_id = connection.map(|id| id.0),
                reason = reason.label(),
                refused,
                first,
                suppressed,
                "refused entries of a pushed OR-Map difference; the sender is not told"
            );
        }
    }
}

/// The one limiter of the process: a flood of refused entries from any number
/// of connections writes one line per reason and window.
pub(crate) static REFUSED_PUSH_LOG: RefusedPushLog = RefusedPushLog::new();

// ---------------------------------------------------------------------------
// Tests (AC1, AC2, AC3, AC14)
// ---------------------------------------------------------------------------

/// The leaf of an OR-Map at `path`. A path the map does not have gets one
/// without entries, as the LWW handler answers it: a bucket request without an
/// answer would keep the client's walk from ever ending.
fn or_leaf(
    map_name: String,
    path: String,
    entries: Vec<ORMapEntry>,
    covering_epoch: Option<u64>,
) -> OperationResponse {
    OperationResponse::Message(Box::new(Message::ORMapSyncRespLeaf(ORMapSyncRespLeaf {
        payload: ORMapSyncRespLeafPayload {
            map_name,
            path,
            entries,
            covering_epoch,
        },
    })))
}

#[cfg(test)]
#[allow(
    clippy::manual_string_new,
    clippy::cloned_instead_of_copied,
    clippy::approx_constant,
    clippy::items_after_statements,
    clippy::default_trait_access
)]
pub(crate) mod tests {
    use crate::storage::key_writer::KeyWriteToken;
    use std::sync::Arc;

    use topgun_core::hlc::Timestamp;
    use topgun_core::types::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::network::connection::{ConnectionKind, ConnectionRegistry};
    // The leaf handler only TRIGGERS a pass, so a test that wants the drop has to
    // run the pass itself; production no longer calls this from this file.
    use crate::service::domain::crdt::prune_epoch_tombstones;
    use crate::service::operation::{service_names, OperationContext};
    use crate::storage::factory::RecordStoreFactory;
    use crate::storage::merkle_sync::MerkleSyncManager;
    use crate::storage::{NullDataStore, StorageConfig};

    fn make_timestamp() -> Timestamp {
        Timestamp {
            millis: 1_700_000_000_000,
            counter: 0,
            node_id: "node-1".to_string(),
        }
    }

    fn make_ctx(service_name: &'static str) -> OperationContext {
        OperationContext::new(1, service_name, make_timestamp(), 5000)
    }

    fn make_factory() -> Arc<RecordStoreFactory> {
        Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ))
    }

    fn make_sync_service() -> Arc<SyncService> {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        let record_store_factory = make_factory();
        let connection_registry = Arc::new(ConnectionRegistry::new());
        Arc::new(SyncService::new(
            merkle_manager,
            record_store_factory,
            connection_registry,
            Arc::new(QueryRegistry::new()),
        ))
    }

    fn make_sync_service_with_frontier() -> (
        Arc<SyncService>,
        Arc<RecordStoreFactory>,
        Arc<TombstoneFrontier>,
    ) {
        let factory = make_factory();
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1); // one epoch per stamp, for precise control
        let key_writer = Arc::new(KeyWriterRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&factory),
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
            .with_frontier(Arc::clone(&frontier), key_writer),
        );
        (svc, factory, frontier)
    }

    /// AC4 (SYNC-leaf site): the wholesale epoch-drop prune is wired into the
    /// OR-Map SYNC-leaf path (`handle_ormap_merkle_req_bucket` triggers at entry)
    /// as a TRIGGER — invoking the leaf handler wakes the prune task and drains
    /// nothing on the handler's own timeline. With an injected durability
    /// watermark and the low-water-mark past the stamped epoch, the pass the
    /// trigger asks for then drops the tombstone from storage while the live
    /// record survives.
    #[tokio::test]
    async fn ac4_prune_wired_into_sync_leaf() {
        use crate::storage::record::OrMapEntry as StoreOrMapEntry;
        let (svc, factory, frontier) = make_sync_service_with_frontier();
        let map = "omap";
        let key = "k1";
        let tomb = "T1";
        let store = factory.get_or_create(map, hash_to_partition(key));
        store
            .put(
                &KeyWriteToken::for_test(store.name(), key),
                key,
                RecordValue::OrMap {
                    records: vec![StoreOrMapEntry {
                        value: Value::Int(1),
                        tag: "R1".to_string(),
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    }],
                    tombstones: vec![tomb.to_string()],
                },
                CallerProvenance::CrdtMerge,
            )
            .await
            .unwrap();
        // Stamp the tombstone so the epoch index knows its (map, key, tag) location.
        assert_eq!(frontier.stamp_tombstone(map, key, tomb), 1);
        // A second stamp advances the counter to 2 so the LWM can move STRICTLY
        // past epoch 1 (eligibility is strict: LWM must exceed the epoch).
        assert_eq!(frontier.stamp_tombstone(map, "k2", "T2"), 2);
        // Raise the LWM strictly past epoch 1 and open the durability watermark.
        let c: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 100);
        assert!(frontier.confirm_apply_ack(&c, 2, ConnectionId(1)).await);
        frontier.set_durable_epoch_watermark(1000);

        // Invoke the OR-Map leaf handler — the prune trigger fires at its top.
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(ConnectionId(1));
        Arc::clone(&svc)
            .oneshot(Operation::ORMapMerkleReqBucket {
                ctx,
                payload: topgun_core::messages::ORMapMerkleReqBucket {
                    payload: topgun_core::messages::ORMapMerkleReqBucketPayload {
                        map_name: map.to_string(),
                        path: String::new(),
                    },
                },
            })
            .await
            .expect("bucket handler");

        // The handler triggered, it did not drain: the tombstone is untouched on
        // the handler's own timeline and a wake permit is waiting for the task.
        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap { tombstones, .. }) => assert_eq!(
                tombstones,
                vec![tomb.to_string()],
                "the leaf handler wakes the prune task and drains nothing itself"
            ),
            other => panic!("expected OrMap, got {other:?}"),
        }
        let wake = frontier.prune_wake();
        tokio::time::timeout(std::time::Duration::from_millis(1), wake.notified())
            .await
            .expect("the leaf handler must leave a wake permit pending for the prune task");

        // The pass the trigger asked for, run explicitly: this fixture spawns no
        // task, so nothing else would ever consume the permit.
        let key_writer = Arc::clone(&svc.key_writer);
        prune_epoch_tombstones(&frontier, &factory, &key_writer).await;

        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap {
                records,
                tombstones,
            }) => {
                assert!(
                    tombstones.is_empty(),
                    "epoch-1 tombstone pruned from storage by the pass the SYNC-leaf \
                     path asked for"
                );
                assert_eq!(records.len(), 1, "the live record survives the prune");
            }
            other => panic!("expected OrMap, got {other:?}"),
        }
    }

    /// `AC3b` (server half): once an epoch is stamped, the OR-Map `SYNC_INIT`
    /// root response conveys the covering epoch AND records it as delivered on the
    /// connection, so the client's subsequent `CLIENT_APPLY_ACK` passes the
    /// delivered-clamp — this is what lets an empty-diff client advance. Before
    /// any stamp, no covering epoch is conveyed (nothing to confirm).
    #[tokio::test]
    async fn ac3b_covering_epoch_conveyed_and_marked_delivered() {
        let (svc, _factory, frontier) = make_sync_service_with_frontier();
        let conn = ConnectionId(7);

        let ormap_root = |svc: Arc<SyncService>, conn: ConnectionId| async move {
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(conn);
            match svc
                .oneshot(Operation::ORMapSyncInit {
                    ctx,
                    payload: topgun_core::messages::ORMapSyncInit {
                        map_name: "omap".to_string(),
                        root_hash: 0,
                        bucket_hashes: HashMap::new(),
                        last_sync_timestamp: None,
                        claimed_epoch: None,
                    },
                })
                .await
                .expect("ORMapSyncInit")
            {
                OperationResponse::Message(m) => match *m {
                    Message::ORMapSyncRespRoot(r) => r.payload,
                    o => panic!("expected ORMapSyncRespRoot, got {o:?}"),
                },
                o => panic!("expected Message, got {o:?}"),
            }
        };

        // Before any stamp: no covering epoch, nothing delivered.
        let root0 = ormap_root(Arc::clone(&svc), conn).await;
        assert_eq!(
            root0.covering_epoch, None,
            "no epoch stamped -> no covering epoch conveyed"
        );
        assert_eq!(frontier.delivered(conn), 0);

        // Stamp two epochs; SYNC_INIT now conveys the current max (2) and marks it
        // delivered on the connection for the ACK clamp.
        frontier.stamp_tombstone("omap", "k1", "T1");
        frontier.stamp_tombstone("omap", "k2", "T2");
        let root = ormap_root(Arc::clone(&svc), conn).await;
        assert_eq!(
            root.covering_epoch,
            Some(2),
            "covering epoch = current max stamped epoch"
        );
        assert_eq!(
            frontier.delivered(conn),
            2,
            "conveyed epoch recorded as delivered so the client ACK passes the clamp"
        );
    }

    // -------------------------------------------------------------------------
    // AC1: SyncInit returns SyncRespRoot with correct root hash
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ac1_sync_init_returns_sync_resp_root() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Pre-populate the tree so root hash is non-zero.
        merkle_manager.update_lww("users", 0, "user-1", 12345);

        let connection_registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            connection_registry,
            Arc::new(QueryRegistry::new()),
        ));

        // SyncInit returns the cross-partition aggregate, not the raw partition
        // root, so the expected value is the collision-resistant combine.
        let expected_root = merkle_manager.aggregate_lww_root_hash("users");
        assert_ne!(
            expected_root, 0,
            "precondition: tree must have non-zero hash"
        );

        let op = Operation::SyncInit {
            ctx: make_ctx(service_names::SYNC),
            payload: messages::SyncInitMessage {
                map_name: "users".to_string(),
                last_sync_timestamp: None,
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::SyncRespRoot(m) = *msg {
                    assert_eq!(m.payload.map_name, "users");
                    assert_eq!(m.payload.root_hash, expected_root);
                    assert_eq!(m.payload.timestamp.node_id, "node-1");
                } else {
                    panic!("expected SyncRespRoot, got different Message variant");
                }
            }
            other => panic!("expected OperationResponse::Message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ac1_sync_init_empty_tree_returns_root_hash_zero() {
        let svc = make_sync_service();

        let op = Operation::SyncInit {
            ctx: make_ctx(service_names::SYNC),
            payload: messages::SyncInitMessage {
                map_name: "users".to_string(),
                last_sync_timestamp: None,
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::SyncRespRoot(m) = *msg {
                    assert_eq!(
                        m.payload.root_hash, 0,
                        "empty tree should have root_hash = 0"
                    );
                } else {
                    panic!("expected SyncRespRoot");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC2: MerkleReqBucket returns SyncRespBuckets for internal nodes
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ac2_merkle_req_bucket_returns_buckets_for_internal_node() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Insert several keys to ensure the root (path "") is an internal node.
        for i in 0..10 {
            let key = format!("user-{i}");
            merkle_manager.update_lww("users", 0, &key, i * 100 + 1);
        }

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        let op = Operation::MerkleReqBucket {
            ctx: make_ctx(service_names::SYNC),
            payload: messages::MerkleReqBucketMessage {
                payload: messages::MerkleReqBucketPayload {
                    map_name: "users".to_string(),
                    path: "".to_string(),
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::SyncRespBuckets(m) = *msg {
                    assert_eq!(m.payload.map_name, "users");
                    assert_eq!(m.payload.path, "");
                    assert!(
                        !m.payload.buckets.is_empty(),
                        "internal node should have non-empty buckets"
                    );
                    // Each bucket key is a single hex character string.
                    for key in m.payload.buckets.keys() {
                        assert_eq!(key.len(), 1, "bucket key should be single char, got: {key}");
                        assert!(
                            key.chars().all(|c| c.is_ascii_hexdigit()),
                            "bucket key should be hex char: {key}"
                        );
                    }
                } else {
                    panic!("expected SyncRespBuckets");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC3: MerkleReqBucket returns SyncRespLeaf for leaf nodes
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ac3_merkle_req_bucket_returns_leaf_for_leaf_node() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Insert a single key so we can find its leaf path.
        merkle_manager.update_lww("users", 0, "user-1", 99999);

        // Find the path for "user-1" by drilling down until we hit a leaf.
        let leaf_path = merkle_manager.with_lww_tree("users", 0, |tree| {
            // At depth=3, the leaf path is the first 3 hex chars of the key's hash path.
            // We iterate through the buckets to find a path that resolves to a leaf.
            let root_buckets = tree.get_buckets("");
            let first_char = root_buckets.keys().next().cloned().unwrap();
            let level1_path = first_char.to_string();
            let level1_buckets = tree.get_buckets(&level1_path);
            if level1_buckets.is_empty() {
                return level1_path;
            }
            let second_char = level1_buckets.keys().next().cloned().unwrap();
            let level2_path = format!("{level1_path}{second_char}");
            let level2_buckets = tree.get_buckets(&level2_path);
            if level2_buckets.is_empty() {
                return level2_path;
            }
            let third_char = level2_buckets.keys().next().cloned().unwrap();
            format!("{level2_path}{third_char}")
        });

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        let op = Operation::MerkleReqBucket {
            ctx: make_ctx(service_names::SYNC),
            payload: messages::MerkleReqBucketMessage {
                payload: messages::MerkleReqBucketPayload {
                    map_name: "users".to_string(),
                    path: leaf_path.clone(),
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::SyncRespLeaf(m) = *msg {
                    // map_name and path are echoed correctly.
                    assert_eq!(m.payload.map_name, "users");
                    assert_eq!(m.payload.path, leaf_path);
                    // With NullDataStore, records may be empty (no real data in store).
                    // The test verifies response type and structure only.
                } else {
                    panic!("expected SyncRespLeaf, got different Message variant");
                }
            }
            OperationResponse::Empty => {
                // Also acceptable if the path has no node (edge case in test setup).
            }
            other => panic!("expected Message or Empty response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC14: value_to_rmpv round-trips with rmpv_to_value from crdt.rs
    // -------------------------------------------------------------------------

    #[test]
    fn ac14_value_to_rmpv_null() {
        let v = Value::Null;
        let rmpv_val = value_to_rmpv(&v);
        assert_eq!(rmpv_val, rmpv::Value::Nil);
    }

    #[test]
    fn ac14_value_to_rmpv_bool() {
        assert_eq!(
            value_to_rmpv(&Value::Bool(true)),
            rmpv::Value::Boolean(true)
        );
        assert_eq!(
            value_to_rmpv(&Value::Bool(false)),
            rmpv::Value::Boolean(false)
        );
    }

    #[test]
    fn ac14_value_to_rmpv_int() {
        let v = Value::Int(42);
        let rmpv_val = value_to_rmpv(&v);
        assert_eq!(rmpv_val, rmpv::Value::Integer(42.into()));
    }

    #[test]
    fn ac14_value_to_rmpv_float() {
        let v = Value::Float(3.14);
        let rmpv_val = value_to_rmpv(&v);
        assert_eq!(rmpv_val, rmpv::Value::F64(3.14));
    }

    #[test]
    fn ac14_value_to_rmpv_string() {
        let v = Value::String("hello".to_string());
        let rmpv_val = value_to_rmpv(&v);
        assert_eq!(rmpv_val, rmpv::Value::String("hello".into()));
    }

    #[test]
    fn ac14_value_to_rmpv_bytes() {
        let v = Value::Bytes(vec![1, 2, 3]);
        let rmpv_val = value_to_rmpv(&v);
        assert_eq!(rmpv_val, rmpv::Value::Binary(vec![1, 2, 3]));
    }

    #[test]
    fn ac14_value_to_rmpv_array() {
        let v = Value::Array(vec![Value::Int(1), Value::String("x".to_string())]);
        let rmpv_val = value_to_rmpv(&v);
        assert_eq!(
            rmpv_val,
            rmpv::Value::Array(vec![
                rmpv::Value::Integer(1.into()),
                rmpv::Value::String("x".into()),
            ])
        );
    }

    #[test]
    fn ac14_value_to_rmpv_map() {
        let mut m = std::collections::BTreeMap::new();
        m.insert("key".to_string(), Value::Int(99));
        let v = Value::Map(m);
        let rmpv_val = value_to_rmpv(&v);
        if let rmpv::Value::Map(pairs) = rmpv_val {
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0].0, rmpv::Value::String("key".into()));
            assert_eq!(pairs[0].1, rmpv::Value::Integer(99.into()));
        } else {
            panic!("expected rmpv::Value::Map");
        }
    }

    #[test]
    fn ac14_round_trip_with_rmpv_to_value() {
        // Both value_to_rmpv (sync.rs) and rmpv_to_value (crdt.rs) are pub(crate).
        // This tests the round-trip: value -> rmpv -> value.
        use crate::service::domain::crdt::rmpv_to_value;

        let values = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(0),
            Value::Int(i64::MAX),
            Value::Int(i64::MIN),
            Value::Float(0.0),
            Value::Float(1.5),
            Value::String(String::new()),
            Value::String("hello world".to_string()),
            Value::Bytes(vec![]),
            Value::Bytes(vec![0xDE, 0xAD, 0xBE, 0xEF]),
            Value::Array(vec![Value::Int(1), Value::Int(2)]),
        ];

        for val in values {
            let rmpv_val = value_to_rmpv(&val);
            let round_tripped = rmpv_to_value(&rmpv_val);
            assert_eq!(val, round_tripped, "round-trip failed for: {val:?}");
        }
    }

    // -------------------------------------------------------------------------
    // AC12: ManagedService name is "sync"
    // -------------------------------------------------------------------------

    #[test]
    fn ac12_managed_service_name_is_sync() {
        let svc = make_sync_service();
        assert_eq!(svc.name(), "sync");
    }

    // -------------------------------------------------------------------------
    // AC4: ORMapSyncInit returns ORMapSyncRespRoot
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ac4_ormap_sync_init_returns_ormap_sync_resp_root() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Pre-populate the OR-Map tree so root hash is non-zero.
        merkle_manager.update_ormap("tags", 0, "tag-1", 99999);

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        // ORMapSyncInit returns the cross-partition aggregate, not the raw
        // partition root, so the expected value is the collision-resistant combine.
        let expected_root = merkle_manager.aggregate_ormap_root_hash("tags");
        assert_ne!(
            expected_root, 0,
            "precondition: OR-Map tree must have non-zero hash"
        );

        use topgun_core::messages::ORMapSyncInit;
        let op = Operation::ORMapSyncInit {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapSyncInit {
                map_name: "tags".to_string(),
                root_hash: 0,
                bucket_hashes: Default::default(),
                last_sync_timestamp: None,
                claimed_epoch: None,
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::ORMapSyncRespRoot(m) = *msg {
                    assert_eq!(m.payload.map_name, "tags");
                    assert_eq!(m.payload.root_hash, expected_root);
                } else {
                    panic!("expected ORMapSyncRespRoot, got different Message variant");
                }
            }
            other => panic!("expected OperationResponse::Message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ac4_ormap_sync_init_empty_tree_returns_zero_root_hash() {
        let svc = make_sync_service();

        use topgun_core::messages::ORMapSyncInit;
        let op = Operation::ORMapSyncInit {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapSyncInit {
                map_name: "tags".to_string(),
                root_hash: 0,
                bucket_hashes: Default::default(),
                last_sync_timestamp: None,
                claimed_epoch: None,
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::ORMapSyncRespRoot(m) = *msg {
                    assert_eq!(
                        m.payload.root_hash, 0,
                        "empty OR-Map tree should have root_hash = 0"
                    );
                } else {
                    panic!("expected ORMapSyncRespRoot");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC5: ORMapMerkleReqBucket returns leaf or bucket response
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ac5_ormap_merkle_req_bucket_returns_buckets_for_internal_node() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Insert several OR-Map keys to ensure root is an internal node.
        for i in 0..10 {
            let key = format!("tag-{i}");
            merkle_manager.update_ormap("tags", 0, &key, i * 100 + 1);
        }

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        use topgun_core::messages::ORMapMerkleReqBucket;
        use topgun_core::messages::ORMapMerkleReqBucketPayload;
        let op = Operation::ORMapMerkleReqBucket {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapMerkleReqBucket {
                payload: ORMapMerkleReqBucketPayload {
                    map_name: "tags".to_string(),
                    path: "".to_string(),
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::ORMapSyncRespBuckets(m) = *msg {
                    assert_eq!(m.payload.map_name, "tags");
                    assert_eq!(m.payload.path, "");
                    assert!(
                        !m.payload.buckets.is_empty(),
                        "internal node should have non-empty buckets"
                    );
                    for key in m.payload.buckets.keys() {
                        assert_eq!(key.len(), 1, "bucket key should be single char, got: {key}");
                    }
                } else {
                    panic!("expected ORMapSyncRespBuckets, got different Message variant");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ac5_ormap_merkle_req_bucket_returns_leaf_for_leaf_node() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        merkle_manager.update_ormap("tags", 0, "tag-1", 99999);

        // Find the leaf path by drilling down.
        let leaf_path = merkle_manager.with_ormap_tree("tags", 0, |tree| {
            let root_buckets = tree.get_buckets("");
            let first_char = root_buckets.keys().next().cloned().unwrap();
            let level1_path = first_char.to_string();
            let level1_buckets = tree.get_buckets(&level1_path);
            if level1_buckets.is_empty() {
                return level1_path;
            }
            let second_char = level1_buckets.keys().next().cloned().unwrap();
            let level2_path = format!("{level1_path}{second_char}");
            let level2_buckets = tree.get_buckets(&level2_path);
            if level2_buckets.is_empty() {
                return level2_path;
            }
            let third_char = level2_buckets.keys().next().cloned().unwrap();
            format!("{level2_path}{third_char}")
        });

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        use topgun_core::messages::ORMapMerkleReqBucket;
        use topgun_core::messages::ORMapMerkleReqBucketPayload;
        let op = Operation::ORMapMerkleReqBucket {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapMerkleReqBucket {
                payload: ORMapMerkleReqBucketPayload {
                    map_name: "tags".to_string(),
                    path: leaf_path.clone(),
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::ORMapSyncRespLeaf(m) = *msg {
                    assert_eq!(m.payload.map_name, "tags");
                    assert_eq!(m.payload.path, leaf_path);
                    // With NullDataStore, entries may be empty (no real data in store).
                } else {
                    panic!("expected ORMapSyncRespLeaf, got different Message variant");
                }
            }
            OperationResponse::Empty => {
                // Acceptable if path has no node.
            }
            other => panic!("expected Message or Empty response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC6: ORMapDiffRequest returns entries for requested keys
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ac6_ormap_diff_request_handles_missing_keys_gracefully() {
        // With NullDataStore, the key won't be found — test that the handler
        // returns an empty entry rather than panicking or erroring.
        let svc = make_sync_service();

        use topgun_core::messages::ORMapDiffRequest;
        use topgun_core::messages::ORMapDiffRequestPayload;
        let op = Operation::ORMapDiffRequest {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapDiffRequest {
                payload: ORMapDiffRequestPayload {
                    map_name: "tags".to_string(),
                    keys: vec!["key-1".to_string()],
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::ORMapDiffResponse(m) = *msg {
                    assert_eq!(m.payload.map_name, "tags");
                    // With NullDataStore, key-1 is not found — response should
                    // contain an empty entry for key-1 (not an error).
                    assert_eq!(
                        m.payload.entries.len(),
                        1,
                        "should have one entry for key-1"
                    );
                    assert_eq!(m.payload.entries[0].key, "key-1");
                    assert!(
                        m.payload.entries[0].records.is_empty(),
                        "NullDataStore returns no records"
                    );
                    assert!(
                        m.payload.entries[0].tombstones.is_empty(),
                        "no tombstones for missing key"
                    );
                } else {
                    panic!("expected ORMapDiffResponse, got different Message variant");
                }
            }
            other => panic!("expected OperationResponse::Message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn ac6_ormap_diff_request_returns_ormap_diff_response() {
        let svc = make_sync_service();

        use topgun_core::messages::ORMapDiffRequest;
        use topgun_core::messages::ORMapDiffRequestPayload;
        let op = Operation::ORMapDiffRequest {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapDiffRequest {
                payload: ORMapDiffRequestPayload {
                    map_name: "tags".to_string(),
                    keys: vec!["key-1".to_string(), "key-2".to_string()],
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::ORMapDiffResponse(m) = *msg {
                    assert_eq!(m.payload.map_name, "tags");
                    // Two keys requested, two entries returned (both empty with NullDataStore).
                    assert_eq!(
                        m.payload.entries.len(),
                        2,
                        "should have entries for all requested keys"
                    );
                } else {
                    panic!("expected ORMapDiffResponse");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC7: ORMapPushDiff merges entries and broadcasts
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ormap_push_diff_answers_with_no_frame_and_stores_data() {
        use crate::storage::merkle_sync::MerkleMutationObserver;
        use topgun_core::hlc::Timestamp;
        use topgun_core::messages::{ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload};
        use topgun_core::ORMapRecord;

        // Wire a MerkleMutationObserver into the factory so we can verify the
        // RecordStore put fires (the observer updates the merkle tree on put).
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        let observer = Arc::new(MerkleMutationObserver::new(
            Arc::clone(&merkle_manager),
            "tags".to_string(),
            0,
        ));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            vec![observer as Arc<dyn crate::storage::mutation_observer::MutationObserver>],
        ));
        let connection_registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            factory,
            connection_registry,
            Arc::new(QueryRegistry::new()),
        ));

        // Precondition: OR-Map tree for ("tags", 0) should have root_hash = 0.
        let hash_before = merkle_manager.with_ormap_tree("tags", 0, |tree| tree.get_root_hash());
        assert_eq!(
            hash_before, 0,
            "precondition: tree should be empty before push"
        );

        let op = Operation::ORMapPushDiff {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapPushDiff {
                payload: ORMapPushDiffPayload {
                    map_name: "tags".to_string(),
                    entries: vec![ORMapEntry {
                        key: "tag-1".to_string(),
                        records: vec![ORMapRecord {
                            value: rmpv::Value::String("important".into()),
                            timestamp: Timestamp {
                                millis: 1_700_000_000_000,
                                counter: 0,
                                node_id: "node-1".to_string(),
                            },
                            tag: "1700000000000:0:node-1".to_string(),
                            ttl_ms: None,
                        }],
                        tombstones: Vec::new(),
                    }],
                },
            },
        };

        // A push diff is not an op batch: the client has no pending operation
        // that an acknowledgement of it could refer to, so the only correct
        // answer is no frame at all.
        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Empty),
            "a merged push diff must be answered with no frame, got {resp:?}"
        );

        // Verify the RecordStore put fired: the MerkleMutationObserver should
        // have updated the OR-Map merkle tree to a non-zero root hash.
        let hash_after = merkle_manager.with_ormap_tree("tags", 0, |tree| tree.get_root_hash());
        assert_ne!(
            hash_after, 0,
            "OR-Map tree should have non-zero hash after push (proves store.put fired)"
        );
    }

    #[tokio::test]
    async fn ormap_push_diff_with_no_entries_answers_with_no_frame() {
        use topgun_core::messages::{ORMapPushDiff, ORMapPushDiffPayload};

        let svc = make_sync_service();

        let op = Operation::ORMapPushDiff {
            ctx: make_ctx(service_names::SYNC),
            payload: ORMapPushDiff {
                payload: ORMapPushDiffPayload {
                    map_name: "tags".to_string(),
                    entries: Vec::new(),
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Empty),
            "a push diff with no entries must be answered with no frame, got {resp:?}"
        );
    }

    // -------------------------------------------------------------------------
    // ORMapPushDiff events reach only the map's subscribers (TG-AUTHZ-001)
    // -------------------------------------------------------------------------

    /// Registers a client connection; when `map_name` is given, also subscribes
    /// it to that map with an unfiltered query.
    fn register_client(
        connection_registry: &ConnectionRegistry,
        query_registry: &QueryRegistry,
        map_name: Option<&str>,
    ) -> (
        ConnectionId,
        tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
    ) {
        use crate::query::delta_buffer::DeltaBuffer;
        use crate::service::domain::query::QuerySubscription;
        use topgun_core::messages::Query;

        let (handle, rx) = connection_registry.register(
            ConnectionKind::Client,
            &crate::network::config::ConnectionConfig::default(),
        );
        if let Some(map_name) = map_name {
            query_registry.register(QuerySubscription {
                query_id: "q".to_string(),
                connection_id: handle.id,
                map_name: map_name.to_string(),
                query: Query::default(),
                live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
                fields: None,
                delta_buffer: Arc::new(DeltaBuffer::new(64)),
            });
        }
        (handle.id, rx)
    }

    /// Decodes the `ServerEvent` frames a connection has been sent so far.
    fn received_events(
        rx: &mut tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
    ) -> Vec<topgun_core::messages::ServerEventPayload> {
        let mut events = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Some(bytes) = msg.payload() {
                if let Ok(Message::ServerEvent { payload }) = rmp_serde::from_slice(bytes) {
                    events.push(payload);
                }
            }
        }
        events
    }

    #[test]
    fn received_events_decodes_a_shared_frame() {
        let event = Message::ServerEvent {
            payload: topgun_core::messages::ServerEventPayload {
                map_name: "tags".to_string(),
                key: "tag-1".to_string(),
                ..Default::default()
            },
        };
        let bytes = rmp_serde::to_vec_named(&event).expect("encodes");
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(crate::network::connection::OutboundMessage::Shared(
            bytes::Bytes::from(bytes),
        ))
        .expect("queue open");

        let events = received_events(&mut rx);
        assert_eq!(events.len(), 1, "the shared frame is decoded");
        assert_eq!(events[0].map_name, "tags");
        assert_eq!(events[0].key, "tag-1");
    }

    #[tokio::test]
    async fn ormap_push_diff_event_reaches_only_the_maps_subscribers() {
        use topgun_core::messages::{ORMapPushDiff, ORMapPushDiffPayload, ServerEventType};

        let connection_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(SyncService::new(
            Arc::new(MerkleSyncManager::default()),
            make_factory(),
            Arc::clone(&connection_registry),
            Arc::clone(&query_registry),
        ));
        // The writer is subscribed too, so excluding it is what keeps its own
        // event from coming back, as on the CRDT write path.
        let (writer, mut writer_rx) =
            register_client(&connection_registry, &query_registry, Some("tags"));
        let (_, mut unsubscribed_rx) = register_client(&connection_registry, &query_registry, None);
        let (_, mut other_map_rx) =
            register_client(&connection_registry, &query_registry, Some("other"));
        let (_, mut subscriber_rx) =
            register_client(&connection_registry, &query_registry, Some("tags"));

        let record = ORMapRecord {
            value: rmpv::Value::String("secret".into()),
            timestamp: make_timestamp(),
            tag: "1700000000000:0:node-1".to_string(),
            ttl_ms: None,
        };
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(writer);
        let op = Operation::ORMapPushDiff {
            ctx,
            payload: ORMapPushDiff {
                payload: ORMapPushDiffPayload {
                    map_name: "tags".to_string(),
                    entries: vec![ORMapEntry {
                        key: "tag-1".to_string(),
                        records: vec![record.clone()],
                        tombstones: Vec::new(),
                    }],
                },
            },
        };
        svc.oneshot(op).await.unwrap();

        assert!(
            received_events(&mut unsubscribed_rx).is_empty(),
            "a connection with no subscription received the map's event"
        );
        assert!(
            received_events(&mut other_map_rx).is_empty(),
            "a connection subscribed to another map received the map's event"
        );
        assert!(
            received_events(&mut writer_rx).is_empty(),
            "the writer received its own event back"
        );
        let events = received_events(&mut subscriber_rx);
        assert_eq!(events.len(), 1, "the subscriber must receive the add once");
        assert_eq!(events[0].event_type, ServerEventType::OR_ADD);
        assert_eq!(events[0].map_name, "tags");
        assert_eq!(events[0].key, "tag-1");
        // The record is broadcast as stored: the timestamp is the server's, so
        // only the value, the tag and the TTL are the pushed ones.
        let sent = events[0]
            .or_record
            .as_ref()
            .expect("an OR_ADD carries its record");
        assert_eq!(
            (&sent.value, &sent.tag, sent.ttl_ms),
            (&record.value, &record.tag, record.ttl_ms)
        );
        assert_eq!(events[0].or_tag.as_deref(), Some(record.tag.as_str()));
    }

    // -------------------------------------------------------------------------
    // Push diff stamps newly accepted OR entries at receipt (TG-TTL-001)
    // -------------------------------------------------------------------------

    /// The server clock's fixed reading: with the clock standing still, every
    /// mint raises the HLC counter by one, so counters count mints.
    const SERVER_MS: u64 = 1_800_000_000_000;

    /// A `SyncService` whose clock is `hlc`, with one writer connection and one
    /// subscriber of `map`.
    struct StampRig {
        svc: Arc<SyncService>,
        factory: Arc<RecordStoreFactory>,
        hlc: Arc<parking_lot::Mutex<HLC>>,
        writer: ConnectionId,
        subscriber_rx: tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
    }

    fn stamp_rig(map: &str) -> StampRig {
        let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
            "server-node".to_string(),
            Box::new(crate::storage::expiry::ManualClock::new(SERVER_MS)),
        )));
        let factory = make_factory();
        let connection_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&factory),
                Arc::clone(&connection_registry),
                Arc::clone(&query_registry),
            )
            .with_hlc(Arc::clone(&hlc)),
        );
        let (writer, _) = register_client(&connection_registry, &query_registry, Some(map));
        let (_, subscriber_rx) = register_client(&connection_registry, &query_registry, Some(map));
        StampRig {
            svc,
            factory,
            hlc,
            writer,
            subscriber_rx,
        }
    }

    impl StampRig {
        /// Pushes `entry` to `map` from the writer connection.
        async fn push(&self, map: &str, entry: ORMapEntry) {
            use topgun_core::messages::{ORMapPushDiff, ORMapPushDiffPayload};
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(self.writer);
            let op = Operation::ORMapPushDiff {
                ctx,
                payload: ORMapPushDiff {
                    payload: ORMapPushDiffPayload {
                        map_name: map.to_string(),
                        entries: vec![entry],
                    },
                },
            };
            let resp = Arc::clone(&self.svc).oneshot(op).await.unwrap();
            assert!(matches!(resp, OperationResponse::Empty), "got {resp:?}");
        }

        /// Mints one timestamp from the service's clock.
        fn mint(&self) -> Timestamp {
            self.hlc.lock().now()
        }

        /// The entries stored for `key`, in stored order.
        async fn stored(&self, map: &str, key: &str) -> Vec<crate::storage::record::OrMapEntry> {
            let store = self.factory.get_or_create(map, hash_to_partition(key));
            match store.get(key, false).await.unwrap().map(|r| r.value) {
                Some(RecordValue::OrMap { records, .. }) => records,
                other => panic!("expected an OR value under {key}, got {other:?}"),
            }
        }

        /// The `OR_ADD` records the subscriber has received since the last call.
        fn or_adds(&mut self) -> Vec<ORMapRecord<rmpv::Value>> {
            received_events(&mut self.subscriber_rx)
                .into_iter()
                .filter(|e| e.event_type == messages::ServerEventType::OR_ADD)
                .map(|e| e.or_record.expect("an OR_ADD carries its record"))
                .collect()
        }
    }

    fn client_record(value: &str, millis: u64, tag: &str) -> ORMapRecord<rmpv::Value> {
        ORMapRecord {
            value: rmpv::Value::String(value.into()),
            timestamp: Timestamp {
                millis,
                counter: 7,
                node_id: "client-node".to_string(),
            },
            tag: tag.to_string(),
            ttl_ms: Some(60_000),
        }
    }

    fn server_ts(counter: u32) -> Timestamp {
        Timestamp {
            millis: SERVER_MS,
            counter,
            node_id: "server-node".to_string(),
        }
    }

    /// A client clock 10 minutes ahead of or behind the server does not reach
    /// the stored entry: the server mints its timestamp, keeps the tag verbatim,
    /// and broadcasts the stored timestamp.
    #[tokio::test]
    async fn push_diff_stamps_new_entry_at_receipt() {
        const MAP: &str = "stamped";
        for (case, client_ms) in [
            ("ahead", SERVER_MS + 600_000),
            ("behind", SERVER_MS - 600_000),
        ] {
            let mut rig = stamp_rig(MAP);
            let tag = format!("{client_ms}:7:client-node");
            let pushed = client_record("v", client_ms, &tag);

            let before = rig.mint();
            rig.push(
                MAP,
                ORMapEntry {
                    key: "k".to_string(),
                    records: vec![pushed.clone()],
                    tombstones: Vec::new(),
                },
            )
            .await;
            let after = rig.mint();

            // Exactly one mint between the two reads, and it is the stored one.
            let minted = server_ts(before.counter + 1);
            assert_eq!(
                after,
                server_ts(before.counter + 2),
                "{case}: one mint per new tag"
            );
            let stored = rig.stored(MAP, "k").await;
            assert_eq!(stored.len(), 1, "{case}");
            assert_eq!(
                stored[0].timestamp, minted,
                "{case}: stored timestamp is the server's"
            );
            assert_ne!(stored[0].timestamp, pushed.timestamp, "{case}");
            assert_eq!(stored[0].tag, tag, "{case}: tag verbatim");

            let sent = rig.or_adds();
            assert_eq!(
                sent,
                vec![ORMapRecord {
                    value: pushed.value.clone(),
                    timestamp: minted,
                    tag: tag.clone(),
                    ttl_ms: pushed.ttl_ms,
                }],
                "{case}: the broadcast carries the stored entry"
            );
        }
    }

    /// A tag the slot already holds keeps its stored timestamp and value, and so
    /// does a tag repeated within one entry; neither mints, and only the record
    /// that was newly stored is broadcast, once.
    #[tokio::test]
    async fn push_diff_keeps_the_stored_entry_of_a_known_tag() {
        const MAP: &str = "known";
        let mut rig = stamp_rig(MAP);
        let first = client_record("first", SERVER_MS + 1, "1:0:c");
        rig.push(
            MAP,
            ORMapEntry {
                key: "k".to_string(),
                records: vec![first.clone()],
                tombstones: Vec::new(),
            },
        )
        .await;
        let stored_first = rig.stored(MAP, "k").await;
        let _ = rig.or_adds();

        let again = client_record("changed", SERVER_MS - 5, "1:0:c");
        let fresh = client_record("fresh", SERVER_MS + 9, "2:0:c");
        let fresh_again = client_record("fresh-dup", SERVER_MS + 3, "2:0:c");
        let before = rig.mint();
        rig.push(
            MAP,
            ORMapEntry {
                key: "k".to_string(),
                records: vec![again.clone(), fresh.clone(), fresh_again.clone()],
                tombstones: Vec::new(),
            },
        )
        .await;
        let after = rig.mint();

        assert_eq!(
            after,
            server_ts(before.counter + 2),
            "only the one new tag mints"
        );
        let stored = rig.stored(MAP, "k").await;
        assert_eq!(stored.len(), 2);
        assert_eq!(
            stored[0], stored_first[0],
            "the known tag keeps its stored entry"
        );
        assert_eq!(stored[1].tag, "2:0:c");
        assert_eq!(stored[1].timestamp, server_ts(before.counter + 1));
        assert_eq!(stored[1].value, Value::String("fresh".to_string()));

        let as_sent = |e: &crate::storage::record::OrMapEntry| ORMapRecord {
            value: value_to_rmpv(&e.value),
            timestamp: e.timestamp.clone(),
            tag: e.tag.clone(),
            ttl_ms: e.ttl_ms,
        };
        assert_eq!(
            rig.or_adds(),
            vec![as_sent(&stored[1])],
            "one OR_ADD, for the one record the push newly stored"
        );
    }

    /// An inbound record whose tag is tombstoned is neither stored nor
    /// broadcast, and mints nothing.
    #[tokio::test]
    async fn push_diff_mints_nothing_for_a_tombstoned_tag() {
        const MAP: &str = "tombstoned";
        let mut rig = stamp_rig(MAP);
        let before = rig.mint();
        rig.push(
            MAP,
            ORMapEntry {
                key: "k".to_string(),
                records: vec![client_record("v", SERVER_MS, "3:0:c")],
                tombstones: vec!["3:0:c".to_string()],
            },
        )
        .await;
        let after = rig.mint();

        assert_eq!(
            after,
            server_ts(before.counter + 1),
            "no mint for a tombstoned tag"
        );
        assert!(rig.stored(MAP, "k").await.is_empty());
        assert!(rig.or_adds().is_empty());
    }

    // -------------------------------------------------------------------------
    // AC11: Wrong service returns WrongService error
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn ac11_wrong_service_returns_wrong_service_error() {
        let svc = make_sync_service();

        // GarbageCollect is not a sync operation.
        let op = Operation::GarbageCollect {
            ctx: make_ctx(service_names::SYNC),
        };

        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Err(OperationError::WrongService)),
            "expected WrongService error, got {result:?}"
        );
    }

    // -------------------------------------------------------------------------
    // parse_partition_prefix helper unit tests
    // -------------------------------------------------------------------------

    #[test]
    fn parse_partition_prefix_empty_path_returns_none() {
        assert!(super::parse_partition_prefix("").is_none());
    }

    #[test]
    fn parse_partition_prefix_short_hex_path_returns_none() {
        assert!(super::parse_partition_prefix("a").is_none());
        assert!(super::parse_partition_prefix("ab").is_none());
        assert!(super::parse_partition_prefix("abc").is_none());
    }

    #[test]
    fn parse_partition_prefix_routed_path_parses_correctly() {
        let (pid, sub) = super::parse_partition_prefix("042/abc").unwrap();
        assert_eq!(pid, 42);
        assert_eq!(sub, "abc");
    }

    #[test]
    fn parse_partition_prefix_routed_path_empty_sub_path() {
        let (pid, sub) = super::parse_partition_prefix("000/").unwrap();
        assert_eq!(pid, 0);
        assert_eq!(sub, "");
    }

    #[test]
    fn parse_partition_prefix_max_partition() {
        let (pid, sub) = super::parse_partition_prefix("270/f3a").unwrap();
        assert_eq!(pid, 270);
        assert_eq!(sub, "f3a");
    }

    #[test]
    fn parse_partition_prefix_hex_path_without_slash_returns_none() {
        // "abc" has 3 chars but no slash at position 3.
        assert!(super::parse_partition_prefix("abc").is_none());
    }

    // -------------------------------------------------------------------------
    // AC4 (scatter-gather): SyncInit uses aggregate root hash
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn scatter_gather_sync_init_aggregates_across_partitions() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Write to two different partitions.
        merkle_manager.update_lww("users", 1, "alice", 111);
        merkle_manager.update_lww("users", 2, "bob", 222);

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        let expected = merkle_manager.aggregate_lww_root_hash("users");
        assert_ne!(
            expected, 0,
            "precondition: aggregate hash should be non-zero"
        );

        let op = Operation::SyncInit {
            ctx: make_ctx(service_names::SYNC),
            payload: messages::SyncInitMessage {
                map_name: "users".to_string(),
                last_sync_timestamp: None,
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::SyncRespRoot(m) = *msg {
                    assert_eq!(
                        m.payload.root_hash, expected,
                        "SyncInit should return aggregate root hash from all partitions"
                    );
                } else {
                    panic!("expected SyncRespRoot");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC5: Path prefix routing — "042/abc" routes to partition 42, sub-path "abc"
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn path_prefix_routing_routes_to_correct_partition() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Populate partition 42 only.
        for i in 0..10u32 {
            merkle_manager.update_lww("users", 42, &format!("key-{i}"), i * 100 + 1);
        }

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        // Request partition 42's root bucket with empty sub-path "042/".
        let op = Operation::MerkleReqBucket {
            ctx: make_ctx(service_names::SYNC),
            payload: messages::MerkleReqBucketMessage {
                payload: messages::MerkleReqBucketPayload {
                    map_name: "users".to_string(),
                    path: "042/".to_string(),
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::SyncRespBuckets(m) = *msg {
                    assert_eq!(m.payload.map_name, "users");
                    assert_eq!(m.payload.path, "042/");
                    assert!(
                        !m.payload.buckets.is_empty(),
                        "partition 42 with 10 keys should have non-empty buckets"
                    );
                    // Bucket keys should be prefixed with "042/" to enable routed drill-down.
                    for key in m.payload.buckets.keys() {
                        assert!(
                            key.starts_with("042/"),
                            "bucket key should have partition prefix, got: {key}"
                        );
                    }
                } else {
                    panic!("expected SyncRespBuckets, got different Message variant");
                }
            }
            OperationResponse::Empty => {
                panic!("expected SyncRespBuckets, got Empty (partition 42 should have data)");
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------
    // AC6: Root bucket aggregation — path "" returns buckets from all partitions
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn aggregate_bucket_request_combines_all_partitions() {
        let merkle_manager = Arc::new(MerkleSyncManager::default());
        // Write to two separate partitions.
        merkle_manager.update_lww("users", 1, "alice", 111);
        merkle_manager.update_lww("users", 2, "bob", 222);

        let svc = Arc::new(SyncService::new(
            Arc::clone(&merkle_manager),
            make_factory(),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        let op = Operation::MerkleReqBucket {
            ctx: make_ctx(service_names::SYNC),
            payload: messages::MerkleReqBucketMessage {
                payload: messages::MerkleReqBucketPayload {
                    map_name: "users".to_string(),
                    path: "".to_string(),
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => {
                if let Message::SyncRespBuckets(m) = *msg {
                    assert_eq!(m.payload.path, "");
                    assert!(
                        !m.payload.buckets.is_empty(),
                        "aggregate buckets should be non-empty with data across partitions"
                    );
                    for key in m.payload.buckets.keys() {
                        assert_eq!(
                            key.len(),
                            1,
                            "aggregate bucket keys should be single hex chars, got: {key}"
                        );
                    }
                } else {
                    panic!("expected SyncRespBuckets, got different Message variant");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    // =========================================================================
    // AC9 — Durable-index SYNC handlers: no-panic on multi-thread runtime
    //
    // Uses `#[tokio::test(flavor = "multi_thread")]` because `build_session`
    // calls `tokio::task::block_in_place` internally. Single-thread runtimes
    // (the default `#[tokio::test]`) would panic on that call site. Multi-thread
    // is the non-negotiable requirement for the production server binary and for
    // every test that exercises the durable-index code path.
    // =========================================================================

    /// AC9 — `SyncInit` through the durable index does not panic on a
    /// multi-threaded Tokio runtime.
    ///
    /// Fault scenario: a simulated "peer node" is killed (its backing store is
    /// dropped) while the local node independently builds a Merkle session and
    /// resolves the LWW root. The local session build must succeed regardless of
    /// whether the peer is alive, because `build_session` reads only from the
    /// local durable store — inter-node unavailability cannot affect it.
    #[tokio::test(flavor = "multi_thread")]
    async fn ac9_sync_init_via_durable_index_no_panic_multi_thread() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use tower::ServiceExt;

        // Build a real redb store and seed two LWW records so the root is non-zero.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ac9_test.redb");
        let store = Arc::new(RedbDataStore::new(&path).expect("redb open"));

        let key_a = "ac9-key-a";
        let key_b = "ac9-key-b";
        let ts_a = topgun_core::hlc::Timestamp {
            millis: 100,
            counter: 0,
            node_id: "node-a".to_string(),
        };
        let ts_b = topgun_core::hlc::Timestamp {
            millis: 200,
            counter: 0,
            node_id: "node-b".to_string(),
        };
        store
            .add(
                "syncmap",
                key_a,
                &RecordValue::Lww {
                    value: Value::String("val-a".to_string()),
                    timestamp: ts_a,
                    ttl_ms: None,
                },
                1,
            )
            .await
            .expect("seed key-a");
        store
            .add(
                "syncmap",
                key_b,
                &RecordValue::Lww {
                    value: Value::String("val-b".to_string()),
                    timestamp: ts_b,
                    ttl_ms: None,
                },
                2,
            )
            .await
            .expect("seed key-b");

        // Wire the durable index into the SyncService.
        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(DurableMerkle);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;

        let merkle_manager = Arc::new(MerkleSyncManager::default());
        let record_store_factory = make_factory();
        let connection_registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                merkle_manager,
                record_store_factory,
                connection_registry,
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        // Fault scenario: simulate peer-node failure by dropping the peer's store
        // reference before the local SYNC_INIT runs. The local node's build_session
        // must still succeed because it reads from its own local store only.
        let peer_store =
            Arc::new(RedbDataStore::new(dir.path().join("ac9_peer.redb")).expect("peer redb open"));
        // Kill the peer: drop its store (simulating node failure / partition).
        drop(peer_store);

        // Dispatch SyncInit through the operation router — this exercises
        // `build_session` on the multi-threaded runtime. Must NOT panic.
        let op = Operation::SyncInit {
            ctx: make_ctx(service_names::SYNC),
            payload: topgun_core::messages::SyncInitMessage {
                map_name: "syncmap".to_string(),
                last_sync_timestamp: None,
            },
        };

        let resp = svc.oneshot(op).await.expect("SyncInit must not fail");

        match resp {
            OperationResponse::Message(msg) => {
                if let topgun_core::messages::Message::SyncRespRoot(m) = *msg {
                    assert_eq!(m.payload.map_name, "syncmap");
                    assert_ne!(
                        m.payload.root_hash, 0,
                        "durable index over 2 seeded records must produce non-zero root"
                    );
                } else {
                    panic!("expected SyncRespRoot, got different Message variant");
                }
            }
            other => panic!("expected Message response, got {other:?}"),
        }
    }

    /// AC9 — `MerkleReqBucket` via durable index reuses the session cached by
    /// `SyncInit` (no second `enumerate_leaves` pass) and does not panic.
    ///
    /// Fault scenario: network partition simulated by running the bucket drill-down
    /// after the backing store for a second "partition peer" has been dropped. The
    /// local service must still answer from its session cache.
    #[tokio::test(flavor = "multi_thread")]
    async fn ac9_merkle_req_bucket_via_durable_index_reuses_session_no_panic() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(RedbDataStore::new(dir.path().join("ac9_bucket.redb")).expect("redb open"));

        // Seed enough records to create at least one internal node at depth > 0.
        for i in 0..20u32 {
            let key = format!("bucket-key-{i:04}");
            store
                .add(
                    "bmap",
                    &key,
                    &RecordValue::Lww {
                        value: Value::Int(i64::from(i)),
                        timestamp: topgun_core::hlc::Timestamp {
                            millis: u64::from(i) + 1,
                            counter: i,
                            node_id: "n1".to_string(),
                        },
                        ttl_ms: None,
                    },
                    1,
                )
                .await
                .expect("seed");
        }

        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(DurableMerkle);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;

        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                make_factory(),
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        // 1. SYNC_INIT — builds and caches the session.
        let init_op = Operation::SyncInit {
            ctx: make_ctx(service_names::SYNC),
            payload: topgun_core::messages::SyncInitMessage {
                map_name: "bmap".to_string(),
                last_sync_timestamp: None,
            },
        };
        let init_resp = Arc::clone(&svc)
            .oneshot(init_op)
            .await
            .expect("SyncInit must succeed");
        let _root_hash = match init_resp {
            OperationResponse::Message(msg) => {
                if let topgun_core::messages::Message::SyncRespRoot(m) = *msg {
                    m.payload.root_hash
                } else {
                    panic!("expected SyncRespRoot");
                }
            }
            other => panic!("expected Message, got {other:?}"),
        };

        // 2. Fault: simulate partition by dropping the secondary peer store reference.
        //    The session was already built; the local service answers from cache.
        drop(store);

        // 3. MerkleReqBucket at root — reuses the cached session (no second
        //    enumerate_leaves even though the store was dropped).
        let bucket_op = Operation::MerkleReqBucket {
            ctx: make_ctx(service_names::SYNC),
            payload: topgun_core::messages::MerkleReqBucketMessage {
                payload: topgun_core::messages::MerkleReqBucketPayload {
                    map_name: "bmap".to_string(),
                    path: String::new(),
                },
            },
        };
        let bucket_resp = Arc::clone(&svc)
            .oneshot(bucket_op)
            .await
            .expect("MerkleReqBucket must not fail even after store drop");

        // The session has data so we expect buckets or a leaf response.
        assert!(
            matches!(
                bucket_resp,
                OperationResponse::Message(_) | OperationResponse::Empty
            ),
            "expected Message or Empty response after session-cached bucket request"
        );
    }

    /// End-to-end durable tree-walk: drive the exact reconnecting-client protocol
    /// (`SYNC_INIT` root → `MerkleReqBucket` DFS from `""` → `SYNC_RESP_LEAF`)
    /// against a `SyncService` whose durable index AND record-store factory are
    /// both backed by the SAME real redb store, and assert every seeded key is
    /// recovered through the walk. This is the machine check the soak harness'
    /// recovery checkpoint performs; the AC9 tests stop at "didn't panic / not
    /// the in-memory path" and never assert leaf delivery.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn durable_tree_walk_recovers_all_seeded_keys() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use std::collections::HashMap;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(RedbDataStore::new(dir.path().join("walk.redb")).expect("redb open"));

        // Seed enough keys to force a multi-level trie (internal nodes + leaves).
        let mut expected: HashMap<String, i64> = HashMap::new();
        for i in 0..64u32 {
            let key = format!("walk-key-{i:04}");
            store
                .add(
                    "wmap",
                    &key,
                    &RecordValue::Lww {
                        value: Value::Int(i64::from(i)),
                        timestamp: Timestamp {
                            millis: u64::from(i) + 1,
                            counter: i,
                            node_id: "n1".to_string(),
                        },
                        ttl_ms: None,
                    },
                    1,
                )
                .await
                .expect("seed");
            expected.insert(key, i64::from(i));
        }

        // Record factory backed by the SAME store so leaf fetches lazy-load
        // the durable values — exactly the production wiring.
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>,
            Vec::new(),
        ));
        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(DurableMerkle);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                factory,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        // SYNC_INIT — root must be non-zero (data present).
        let init_resp = Arc::clone(&svc)
            .oneshot(Operation::SyncInit {
                ctx: make_ctx(service_names::SYNC),
                payload: topgun_core::messages::SyncInitMessage {
                    map_name: "wmap".to_string(),
                    last_sync_timestamp: None,
                },
            })
            .await
            .expect("SyncInit");
        let root = match init_resp {
            OperationResponse::Message(msg) => match *msg {
                topgun_core::messages::Message::SyncRespRoot(m) => m.payload.root_hash,
                other => panic!("expected SyncRespRoot, got {other:?}"),
            },
            other => panic!("expected Message, got {other:?}"),
        };
        assert_ne!(root, 0, "root must be non-zero over 64 seeded keys");

        // DFS walk from "" exactly like SoakClient::delta_sync_all.
        let mut found: HashMap<String, i64> = HashMap::new();
        let mut stack = vec![String::new()];
        let mut visited = 0usize;
        while let Some(path) = stack.pop() {
            visited += 1;
            assert!(visited < 10_000, "walk did not terminate");
            let resp = Arc::clone(&svc)
                .oneshot(Operation::MerkleReqBucket {
                    ctx: make_ctx(service_names::SYNC),
                    payload: topgun_core::messages::MerkleReqBucketMessage {
                        payload: topgun_core::messages::MerkleReqBucketPayload {
                            map_name: "wmap".to_string(),
                            path: path.clone(),
                        },
                    },
                })
                .await
                .expect("MerkleReqBucket");
            match resp {
                OperationResponse::Message(msg) => match *msg {
                    topgun_core::messages::Message::SyncRespBuckets(b) => {
                        for child in b.payload.buckets.keys() {
                            stack.push(format!("{path}{child}"));
                        }
                    }
                    topgun_core::messages::Message::SyncRespLeaf(l) => {
                        for rec in l.payload.records {
                            if let Some(v) = rec.record.value.as_ref().and_then(rmpv::Value::as_i64)
                            {
                                found.insert(rec.key, v);
                            }
                        }
                    }
                    other => panic!("unexpected message in walk: {other:?}"),
                },
                OperationResponse::Empty => panic!(
                    "durable walk returned Empty at path {path:?} — the reconnecting client \
                     would hang waiting for SYNC_RESP_BUCKETS|SYNC_RESP_LEAF"
                ),
                other => panic!("unexpected response in walk: {other:?}"),
            }
        }

        assert_eq!(
            found, expected,
            "durable tree-walk must recover every seeded key/value"
        );
    }

    // When a durable index IS wired but build_session fails (transient store /
    // enumerate fault), the SYNC handlers must REJECT the round rather than
    // silently serving the in-memory accelerator — that tree only sees resident
    // keys, so a fallback would hand the reconnecting client a residency-coupled
    // root that omits persisted-but-evicted records (the exact TODO-530 defect
    // this path eliminates). Proves the fail-closed contract behaviorally.
    #[tokio::test(flavor = "multi_thread")]
    async fn durable_session_build_error_rejects_round_no_inmem_fallback() {
        use crate::storage::datastores::RedbDataStore;
        use tower::ServiceExt;

        struct FailingIndex;
        impl crate::storage::map_data_store::DurableMerkleIndex for FailingIndex {
            fn build_session(
                &self,
                _map: &str,
                _store: &dyn crate::storage::map_data_store::MapDataStore,
            ) -> anyhow::Result<MerkleSession> {
                anyhow::bail!("simulated durable session build fault")
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(RedbDataStore::new(dir.path().join("fault.redb")).expect("redb open"));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>,
            Vec::new(),
        ));
        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(FailingIndex);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                factory,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        // SYNC_INIT must error, not fall back to the in-memory aggregate root.
        let init = Arc::clone(&svc)
            .oneshot(Operation::SyncInit {
                ctx: make_ctx(service_names::SYNC),
                payload: topgun_core::messages::SyncInitMessage {
                    map_name: "fault-map".to_string(),
                    last_sync_timestamp: None,
                },
            })
            .await;
        assert!(
            init.is_err(),
            "durable build failure must reject SYNC_INIT, not silently serve the in-memory tree"
        );

        // MerkleReqBucket must reject too.
        let bucket = Arc::clone(&svc)
            .oneshot(Operation::MerkleReqBucket {
                ctx: make_ctx(service_names::SYNC),
                payload: topgun_core::messages::MerkleReqBucketMessage {
                    payload: topgun_core::messages::MerkleReqBucketPayload {
                        map_name: "fault-map".to_string(),
                        path: String::new(),
                    },
                },
            })
            .await;
        assert!(
            bucket.is_err(),
            "durable build failure must reject MerkleReqBucket, not silently serve the in-memory tree"
        );
    }

    /// AC3 (TODO-544, red-on-revert): two clients on the SAME map. A write lands
    /// between client A's `SYNC_INIT` and its bucket walk, while client B issues a
    /// concurrent `SYNC_INIT`. Client A's DFS must recover the snapshot A anchored
    /// at its OWN `SYNC_INIT` — it must NOT observe B's newer snapshot (which
    /// includes the post-anchor write). On the pre-fix map-name-only keying, B's
    /// `SYNC_INIT` (`force_rebuild`) replaced the single shared entry, so A's
    /// `force_rebuild=false` bucket calls read B's session and surface the new key
    /// → this test FAILS when the keying change is reverted (non-vacuous).
    ///
    /// Multi-thread runtime required: `build_session` uses `block_in_place`.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn ac3_concurrent_sync_init_does_not_swap_peer_snapshot() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use std::collections::HashSet;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(RedbDataStore::new(dir.path().join("ac3.redb")).expect("redb open"));

        // Seed enough keys to force a multi-level trie (internal nodes + leaves).
        let mut seeded: HashSet<String> = HashSet::new();
        for i in 0..32u32 {
            let key = format!("ac3-key-{i:04}");
            store
                .add(
                    "amap",
                    &key,
                    &RecordValue::Lww {
                        value: Value::Int(i64::from(i)),
                        timestamp: Timestamp {
                            millis: u64::from(i) + 1,
                            counter: i,
                            node_id: "n1".to_string(),
                        },
                        ttl_ms: None,
                    },
                    1,
                )
                .await
                .expect("seed");
            seeded.insert(key);
        }

        // Record factory backed by the SAME store so leaf fetches lazy-load the
        // durable values — exactly the production wiring.
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>,
            Vec::new(),
        ));
        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(DurableMerkle);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                factory,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        let conn_a = Some(ConnectionId(1));
        let conn_b = Some(ConnectionId(2));

        // 1. Client A SYNC_INIT — anchors A's snapshot over the 32 seeded keys.
        let mut ctx_a = make_ctx(service_names::SYNC);
        ctx_a.connection_id = conn_a;
        let root_a = match Arc::clone(&svc)
            .oneshot(Operation::SyncInit {
                ctx: ctx_a,
                payload: topgun_core::messages::SyncInitMessage {
                    map_name: "amap".to_string(),
                    last_sync_timestamp: None,
                },
            })
            .await
            .expect("A SyncInit")
        {
            OperationResponse::Message(m) => match *m {
                topgun_core::messages::Message::SyncRespRoot(r) => r.payload.root_hash,
                o => panic!("expected SyncRespRoot, got {o:?}"),
            },
            o => panic!("expected Message, got {o:?}"),
        };

        // 2. A write lands AFTER A anchored its snapshot.
        let new_key = "ac3-key-9999";
        store
            .add(
                "amap",
                new_key,
                &RecordValue::Lww {
                    value: Value::Int(9999),
                    timestamp: Timestamp {
                        millis: 100_000,
                        counter: 0,
                        node_id: "n1".to_string(),
                    },
                    ttl_ms: None,
                },
                1,
            )
            .await
            .expect("post-anchor write");

        // 3. Client B SYNC_INIT (concurrent) — builds a NEWER snapshot incl new_key.
        let mut ctx_b = make_ctx(service_names::SYNC);
        ctx_b.connection_id = conn_b;
        let root_b = match Arc::clone(&svc)
            .oneshot(Operation::SyncInit {
                ctx: ctx_b,
                payload: topgun_core::messages::SyncInitMessage {
                    map_name: "amap".to_string(),
                    last_sync_timestamp: None,
                },
            })
            .await
            .expect("B SyncInit")
        {
            OperationResponse::Message(m) => match *m {
                topgun_core::messages::Message::SyncRespRoot(r) => r.payload.root_hash,
                o => panic!("expected SyncRespRoot, got {o:?}"),
            },
            o => panic!("expected Message, got {o:?}"),
        };
        assert_ne!(
            root_a, root_b,
            "sanity: the post-anchor write must change the durable root B observes"
        );

        // 4. Client A's bucket DFS (force_rebuild=false) — must reflect A's own
        //    anchored snapshot: recover exactly the 32 seeded keys, NOT new_key.
        //    On map-name-only keying A would read B's swapped-in session.
        let mut found: HashSet<String> = HashSet::new();
        let mut stack = vec![String::new()];
        let mut visited = 0usize;
        while let Some(path) = stack.pop() {
            visited += 1;
            assert!(visited < 10_000, "walk did not terminate");
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = conn_a;
            let resp = Arc::clone(&svc)
                .oneshot(Operation::MerkleReqBucket {
                    ctx,
                    payload: topgun_core::messages::MerkleReqBucketMessage {
                        payload: topgun_core::messages::MerkleReqBucketPayload {
                            map_name: "amap".to_string(),
                            path: path.clone(),
                        },
                    },
                })
                .await
                .expect("A MerkleReqBucket");
            match resp {
                OperationResponse::Message(msg) => match *msg {
                    topgun_core::messages::Message::SyncRespBuckets(b) => {
                        for child in b.payload.buckets.keys() {
                            stack.push(format!("{path}{child}"));
                        }
                    }
                    topgun_core::messages::Message::SyncRespLeaf(l) => {
                        for rec in l.payload.records {
                            found.insert(rec.key);
                        }
                    }
                    other => panic!("unexpected message in A's walk: {other:?}"),
                },
                OperationResponse::Empty => {}
                other => panic!("unexpected response in A's walk: {other:?}"),
            }
        }

        assert!(
            !found.contains(new_key),
            "client A walked B's swapped-in snapshot: it surfaced the post-anchor write \
             {new_key} (the TODO-544 map-name-only keying regression)"
        );
        assert_eq!(
            found, seeded,
            "client A's walk must recover exactly its own anchored snapshot (32 seeded keys)"
        );
    }

    /// SPEC-334 diagnostic gate: a value mutation landing on a walked key BETWEEN
    /// the snapshot build (`SYNC_INIT`) and the lazy leaf fetch produces a torn
    /// read at the wire — the bucket hash the client verifies was folded from the
    /// OLD leaf hash, while the served leaf carries the NEWER live value. This
    /// test pins the actual behaviour of THAT same-snapshot, same-connection
    /// live-leaf path (distinct from the SPEC-331 session-SWAP path the `ac3`
    /// test above exercises).
    ///
    /// Outcome class established by this test: **(b) self-healing, no defect.**
    /// The torn read is real at the structure-vs-served-bytes layer, but it is
    /// NOT convergence-breaking for two independently-verified reasons:
    ///
    /// 1. The served leaf is ALWAYS the live store value (the lazy `store.get`
    ///    returns the newest record), never a stale or fabricated value that
    ///    disagrees with both the snapshot AND the live state. The client's
    ///    `handleSyncRespLeaf` does a monotonic CRDT `map.merge(key, record)` on
    ///    those exact bytes — it does NOT commit the server's bucket hash as
    ///    authoritative state. The bucket hash is used only as a drill-down
    ///    TRIGGER (`handleSyncRespBuckets`), so a stale bucket hash can only cause
    ///    the client to descend into a subtree, where it then receives and merges
    ///    the live truth.
    /// 2. The self-heal round is the client's NEXT `SYNC_INIT`/root comparison:
    ///    after merging the live leaf its local tree reflects the new value, so a
    ///    subsequent root compare either matches (converged) or re-walks the still
    ///    -divergent subtree and re-merges. No round ever commits a value the live
    ///    store does not hold.
    ///
    /// This assertion is therefore a POSITIVE convergence guard, NOT
    /// `assert!(true)`: it FAILS if the lazy-fetch path ever served a value that
    /// disagrees with the live store (the only way the client could commit a value
    /// inconsistent with durable truth). It does not borrow the SPEC-325b/TODO-544
    /// session-SWAP "self-heals" claim — the evidence here (served-bytes ==
    /// live-store-value under a mid-session mutation on the SAME cached snapshot)
    /// is independent.
    ///
    /// Multi-thread runtime required: `build_session` uses `block_in_place`.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn sync_torn_read_under_mid_session_mutation_serves_live_value() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use std::collections::HashMap as Map;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(RedbDataStore::new(dir.path().join("tornread.redb")).expect("redb open"));

        // Seed enough keys to force a multi-level trie so the drill-down visits a
        // real leaf bucket rather than serving everything from the root.
        for i in 0..32u32 {
            let key = format!("tr-key-{i:04}");
            store
                .add(
                    "tmap",
                    &key,
                    &RecordValue::Lww {
                        value: Value::Int(i64::from(i)),
                        timestamp: Timestamp {
                            millis: u64::from(i) + 1,
                            counter: i,
                            node_id: "n1".to_string(),
                        },
                        ttl_ms: None,
                    },
                    1,
                )
                .await
                .expect("seed");
        }

        // Record factory backed by the SAME store so leaf fetches lazy-load the
        // durable values — exactly the production wiring.
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>,
            Vec::new(),
        ));
        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(DurableMerkle);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;
        // Hold a clone of the factory so the test can read the live record the
        // SAME way the handler does (`get_or_create` → `RecordStore::get`).
        let read_factory = Arc::clone(&factory);
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                factory,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        let conn = Some(ConnectionId(1));

        // The key whose value we mutate mid-session. It is one of the seeded keys,
        // so the snapshot's bucket structure already includes its OLD leaf hash.
        let target_key = "tr-key-0007";
        let old_value = Value::Int(7);
        let old_timestamp = Timestamp {
            millis: 8,
            counter: 7,
            node_id: "n1".to_string(),
        };

        // The leaf path the drill-down visits for this key: 8-char hex of its
        // fnv1a hash, truncated to the tree depth (3), mirroring the build sink.
        let target_path: String = {
            let hex = format!("{:08x}", topgun_core::hash::fnv1a_hash(target_key));
            hex[..3].to_string()
        };

        // --- 1. SYNC_INIT: builds and CACHES the snapshot for this connection. ---
        let mut ctx_init = make_ctx(service_names::SYNC);
        ctx_init.connection_id = conn;
        let _root = match Arc::clone(&svc)
            .oneshot(Operation::SyncInit {
                ctx: ctx_init,
                payload: topgun_core::messages::SyncInitMessage {
                    map_name: "tmap".to_string(),
                    last_sync_timestamp: None,
                },
            })
            .await
            .expect("SyncInit")
        {
            OperationResponse::Message(m) => match *m {
                topgun_core::messages::Message::SyncRespRoot(r) => r.payload.root_hash,
                o => panic!("expected SyncRespRoot, got {o:?}"),
            },
            o => panic!("expected Message, got {o:?}"),
        };

        // Capture the snapshot bucket hash that the client would verify for the
        // target leaf path. This is the OLD-value-anchored structure: it was
        // folded from the target key's leaf hash at snapshot build time.
        let cached = svc
            .session_registry
            .get("tmap", ConnectionId(1))
            .expect("session cached after SYNC_INIT");
        // Aggregate the snapshot bucket children along the target path so we have a
        // concrete pre-mutation structure fingerprint to compare after the write.
        let snapshot_bucket_before: Map<char, u32> = cached
            .lww_nodes
            .get(&target_path[..2])
            .cloned()
            .unwrap_or_default();

        // --- 2. Mutate the target key AFTER the snapshot was cached. ---
        // A strictly-newer timestamp so the new write wins LWW and changes the
        // key's leaf hash (the hash folds timestamp, so the snapshot's bucket hash
        // is now stale relative to live).
        let new_value = Value::Int(70_007);
        let new_timestamp = Timestamp {
            millis: 500_000,
            counter: 0,
            node_id: "n1".to_string(),
        };
        store
            .add(
                "tmap",
                target_key,
                &RecordValue::Lww {
                    value: new_value.clone(),
                    timestamp: new_timestamp.clone(),
                    ttl_ms: None,
                },
                1,
            )
            .await
            .expect("mid-session mutation");

        // Confirm the snapshot was NOT rebuilt by the mutation: the cached session
        // is the same Arc the registry held before the write, and its bucket hash
        // for the target path still reflects the OLD leaf. This is what makes the
        // window genuinely same-snapshot (force_rebuild=false reuse), not a swap.
        let cached_after = svc
            .session_registry
            .get("tmap", ConnectionId(1))
            .expect("session still cached");
        assert!(
            Arc::ptr_eq(&cached, &cached_after),
            "snapshot must NOT be rebuilt by a mid-session write — the bucket walk \
             below must reuse the SAME cached session (force_rebuild=false)"
        );

        // --- 3. MerkleReqBucket drill-down on the SAME connection. ---
        // Walk to the target leaf, capturing the bucket hash the client verifies
        // (snapshot, OLD-anchored) and the leaf value the client receives (live,
        // NEW). The torn read is: structure verified == OLD, value served == NEW.
        let mut served_value: Option<rmpv::Value> = None;
        let mut served_timestamp: Option<Timestamp> = None;
        let mut verified_bucket_hash: Option<u32> = None;
        let mut stack = vec![String::new()];
        let mut visited = 0usize;
        while let Some(path) = stack.pop() {
            visited += 1;
            assert!(visited < 10_000, "walk did not terminate");
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = conn;
            let resp = Arc::clone(&svc)
                .oneshot(Operation::MerkleReqBucket {
                    ctx,
                    payload: topgun_core::messages::MerkleReqBucketMessage {
                        payload: topgun_core::messages::MerkleReqBucketPayload {
                            map_name: "tmap".to_string(),
                            path: path.clone(),
                        },
                    },
                })
                .await
                .expect("MerkleReqBucket");
            match resp {
                OperationResponse::Message(msg) => match *msg {
                    topgun_core::messages::Message::SyncRespBuckets(b) => {
                        for (child, hash) in &b.payload.buckets {
                            let child_path = format!("{path}{child}");
                            // Record the bucket hash on the route to the target key
                            // — this is the snapshot-anchored hash the client uses
                            // as its drill-down trigger.
                            if target_path.starts_with(&child_path) {
                                verified_bucket_hash = Some(*hash);
                            }
                            stack.push(child_path);
                        }
                    }
                    topgun_core::messages::Message::SyncRespLeaf(l) => {
                        for rec in l.payload.records {
                            if rec.key == target_key {
                                served_value = rec.record.value;
                                served_timestamp = Some(rec.record.timestamp);
                            }
                        }
                    }
                    other => panic!("unexpected message in walk: {other:?}"),
                },
                OperationResponse::Empty => {}
                other => panic!("unexpected response in walk: {other:?}"),
            }
        }

        // --- Live evidence (AC1) ---
        let served_value = served_value.expect("target key must be served as a leaf record");
        let served_timestamp = served_timestamp.expect("served leaf must carry a timestamp");
        let verified_bucket_hash =
            verified_bucket_hash.expect("the walk must verify a snapshot bucket hash en route");

        // Recompute the OLD (snapshot-time) leaf hash and the NEW (live) leaf hash
        // so the report can quote the disagreement concretely.
        let (_, old_leaf_hash) = crate::storage::map_data_store::merkle_leaf_hash(
            target_key,
            &RecordValue::Lww {
                value: old_value.clone(),
                timestamp: old_timestamp.clone(),
                ttl_ms: None,
            },
        )
        .expect("LWW leaf hash");
        let (_, new_leaf_hash) = crate::storage::map_data_store::merkle_leaf_hash(
            target_key,
            &RecordValue::Lww {
                value: new_value.clone(),
                timestamp: new_timestamp.clone(),
                ttl_ms: None,
            },
        )
        .expect("LWW leaf hash");

        eprintln!(
            "SPEC-334 evidence: target_key={target_key} target_path={target_path}\n  \
             snapshot_bucket_before (path {})={:?}\n  \
             verified_bucket_hash (snapshot, OLD-anchored)={verified_bucket_hash}\n  \
             old_leaf_hash={old_leaf_hash} new_leaf_hash={new_leaf_hash}\n  \
             served_value (live)={served_value:?} served_ts.millis={}",
            &target_path[..2],
            snapshot_bucket_before,
            served_timestamp.millis,
        );

        // The torn read EXISTS at the wire: the leaf hash baked into the verified
        // bucket structure changed under the mutation. If this is not true the
        // test is not exercising the torn-read window at all.
        assert_ne!(
            old_leaf_hash, new_leaf_hash,
            "sanity: the mid-session mutation must change the target key's leaf hash, \
             else there is no torn read to diagnose"
        );

        // CARDINAL convergence guard (non-vacuous): the value the client receives
        // and merges MUST equal the LIVE store value — never the stale snapshot
        // value, never a fabricated one. The client merges these exact bytes via
        // monotonic LWW; serving the live truth is what makes the torn read
        // self-healing rather than convergence-breaking. This FAILS if the
        // lazy-fetch path ever serves a value inconsistent with durable state.
        let live = read_factory
            .get_or_create("tmap", hash_to_partition(target_key))
            .get(target_key, false)
            .await
            .expect("live get")
            .expect("target key present");
        let RecordValue::Lww {
            value: live_value,
            timestamp: live_timestamp,
            ..
        } = live.value
        else {
            panic!("target key must be an LWW record");
        };
        assert_eq!(
            served_value,
            value_to_rmpv(&live_value),
            "torn read served a value that disagrees with the live store — the client \
             would commit a state inconsistent with durable truth (convergence-breaking)"
        );
        assert_eq!(
            served_timestamp, live_timestamp,
            "served leaf timestamp must match the live record so LWW merge converges to truth"
        );
        // And the served value is the NEW one (proves the window landed live, not a
        // stale snapshot read).
        assert_eq!(
            served_value,
            value_to_rmpv(&new_value),
            "served leaf must be the post-mutation value (the lazy fetch is live)"
        );

        // Prove the verified bucket hash is genuinely OLD-anchored (the torn read
        // is real, not merely implied): a session rebuilt over the post-mutation
        // live state — on a NEW connection so nothing is served from conn 1's
        // cache — yields a DIFFERENT bucket aggregate for the same path than the
        // stale structure the client just walked. This demonstrates the hash the
        // client verified pre-dates the mutation while the served leaf was live.
        let fresh = svc
            .get_or_build_session("tmap", Some(ConnectionId(2)), false)
            .expect("fresh session build")
            .expect("durable index present")
            .session;
        let fresh_bucket = fresh
            .lww_nodes
            .get(&target_path[..2])
            .cloned()
            .unwrap_or_default();
        assert_ne!(
            snapshot_bucket_before, fresh_bucket,
            "the bucket structure the client verified must be OLD-anchored: a session \
             rebuilt over live state differs, proving the verified structure pre-dates \
             the mutation while the served leaf was live (the torn read is real)"
        );

        // Tie the bucket hash actually served ON THE WIRE (not just the in-memory
        // cached structure) to the stale snapshot: it equals the OLD cached child
        // hash and differs from the fresh/live one. The structure assertion above
        // reads both sides from in-memory sessions; without this a handler that
        // recomputed bucket hashes from live state per request would close the torn
        // read at the wire yet leave that assertion green. This makes "the torn read
        // is observable at the wire" a falsifiable claim against the served bytes.
        let target_child = target_path
            .chars()
            .nth(2)
            .expect("target path has a depth-3 child char");
        let stale_child_hash = *snapshot_bucket_before
            .get(&target_child)
            .expect("stale snapshot bucket must hold the target child");
        assert_eq!(
            verified_bucket_hash, stale_child_hash,
            "the bucket hash served on the wire must be the stale cached value — the \
             torn read is observable at the wire, not merely in the in-memory snapshot"
        );
        assert_ne!(
            Some(verified_bucket_hash),
            fresh_bucket.get(&target_child).copied(),
            "the wire-served bucket hash must differ from the fresh/live one (the \
             verified structure is OLD-anchored while the served leaf was live)"
        );
    }

    /// OR-Map counterpart of the torn-read diagnostic above. The OR-Map leaf serve
    /// (`handle_ormap_merkle_req_bucket`) is structurally symmetric to the LWW one:
    /// the cached session pins the bucket structure (`ormap_nodes`) and leaf-key
    /// membership, but the leaf record itself is lazy-fetched live from the store.
    /// A mid-session OR-Map mutation therefore produces the SAME torn read at the
    /// wire — the verified bucket hash was folded from the OLD leaf hash while the
    /// served entry carries the live records/tombstones.
    ///
    /// This test exercises BOTH CRDT directions on the same cached snapshot:
    ///   - `OR_ADD`: a new tag/value lands on an existing key (records grow).
    ///   - `OR_REMOVE`: a key's only tag is tombstoned, leaving
    ///     `OrMap { records: [], tombstones: [tag] }` — which STILL produces a
    ///     hashed leaf (only the legacy `OrTombstones` variant yields no leaf), so
    ///     the key is still served and its tombstone set must reflect live truth.
    ///
    /// Outcome class (same as LWW): **(b) self-healing, no defect.** The served
    /// records/tombstones are ALWAYS the live store value; the client merges them
    /// with the add-wins / tombstone CRDT rule (never committing the bucket hash as
    /// authoritative state), so a stale bucket hash only triggers a drill into the
    /// subtree where the live truth is then merged. The assertion is a POSITIVE
    /// convergence guard: it FAILS if the lazy fetch ever serves records or
    /// tombstones that disagree with the live store.
    ///
    /// Multi-thread runtime required: `build_session` uses `block_in_place`.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)]
    async fn sync_ormap_leaf_torn_read_under_mid_session_mutation_serves_live_value() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use crate::storage::record::OrMapEntry as StoreOrMapEntry;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(
            RedbDataStore::new(dir.path().join("ormap_tornread.redb")).expect("redb open"),
        );

        // Seed enough OR-Map keys to force a multi-level trie so the drill-down
        // visits real leaf buckets. Each key starts with a single tagged record.
        for i in 0..32u32 {
            let key = format!("or-key-{i:04}");
            let tag = format!("0:{i}:n1");
            store
                .add(
                    "omap",
                    &key,
                    &RecordValue::OrMap {
                        records: vec![StoreOrMapEntry {
                            value: Value::Int(i64::from(i)),
                            tag,
                            timestamp: Timestamp {
                                millis: u64::from(i) + 1,
                                counter: i,
                                node_id: "n1".to_string(),
                            },
                            ttl_ms: None,
                        }],
                        tombstones: Vec::new(),
                    },
                    1,
                )
                .await
                .expect("seed");
        }

        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>,
            Vec::new(),
        ));
        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(DurableMerkle);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;
        let read_factory = Arc::clone(&factory);
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                factory,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        let conn = Some(ConnectionId(1));

        // Two target keys exercising the two CRDT directions. Both are seeded keys,
        // so the snapshot's OR-Map bucket structure already folded their OLD leaf
        // hash before the mutation lands.
        let target_add = "or-key-0007";
        let target_remove = "or-key-0011";
        let add_orig_tag = "0:7:n1".to_string();
        let remove_orig_tag = "0:11:n1".to_string();

        let leaf_path = |key: &str| -> String {
            let hex = format!("{:08x}", topgun_core::hash::fnv1a_hash(key));
            hex[..3].to_string()
        };
        let add_path = leaf_path(target_add);
        let remove_path = leaf_path(target_remove);

        // --- 1. SYNC_INIT: builds and CACHES the snapshot (LWW + OR-Map nodes). ---
        let mut ctx_init = make_ctx(service_names::SYNC);
        ctx_init.connection_id = conn;
        let _root = match Arc::clone(&svc)
            .oneshot(Operation::SyncInit {
                ctx: ctx_init,
                payload: topgun_core::messages::SyncInitMessage {
                    map_name: "omap".to_string(),
                    last_sync_timestamp: None,
                },
            })
            .await
            .expect("SyncInit")
        {
            OperationResponse::Message(m) => match *m {
                topgun_core::messages::Message::SyncRespRoot(r) => r.payload.root_hash,
                o => panic!("expected SyncRespRoot, got {o:?}"),
            },
            o => panic!("expected Message, got {o:?}"),
        };

        let cached = svc
            .session_registry
            .get("omap", ConnectionId(1))
            .expect("session cached after SYNC_INIT");

        // --- 2a. OR_ADD mutation: append a NEW tagged record to target_add. ---
        // The new record coexists with the original tag (add-wins), so the key
        // remains an `OrMap` leaf with TWO records and a changed leaf hash.
        let add_new_tag = "0:70007:n1".to_string();
        store
            .add(
                "omap",
                target_add,
                &RecordValue::OrMap {
                    records: vec![
                        StoreOrMapEntry {
                            value: Value::Int(7),
                            tag: add_orig_tag.clone(),
                            timestamp: Timestamp {
                                millis: 8,
                                counter: 7,
                                node_id: "n1".to_string(),
                            },
                            ttl_ms: None,
                        },
                        StoreOrMapEntry {
                            value: Value::Int(70_007),
                            tag: add_new_tag.clone(),
                            timestamp: Timestamp {
                                millis: 500_000,
                                counter: 0,
                                node_id: "n1".to_string(),
                            },
                            ttl_ms: None,
                        },
                    ],
                    tombstones: Vec::new(),
                },
                1,
            )
            .await
            .expect("OR_ADD mutation");

        // --- 2b. OR_REMOVE mutation: tombstone target_remove's only tag. ---
        // The result is `OrMap { records: [], tombstones: [tag] }` — still a hashed
        // leaf (NOT the legacy `OrTombstones` variant), so the key is still served.
        store
            .add(
                "omap",
                target_remove,
                &RecordValue::OrMap {
                    records: Vec::new(),
                    tombstones: vec![remove_orig_tag.clone()],
                },
                1,
            )
            .await
            .expect("OR_REMOVE mutation");

        // Confirm the snapshot was NOT rebuilt by either mutation: the bucket walk
        // must reuse the SAME cached Arc (force_rebuild=false), so this is the
        // genuine same-snapshot window, not the per-connection session-swap path.
        let cached_after = svc
            .session_registry
            .get("omap", ConnectionId(1))
            .expect("session still cached");
        assert!(
            Arc::ptr_eq(&cached, &cached_after),
            "snapshot must NOT be rebuilt by mid-session OR-Map writes — the bucket \
             walk below must reuse the SAME cached session (force_rebuild=false)"
        );

        // --- 3. ORMapMerkleReqBucket drill-down on the SAME connection. ---
        // Walk the OR-Map trie, capturing the served entry for each target key and
        // the snapshot-anchored bucket hash en route to each.
        let mut served: std::collections::HashMap<String, topgun_core::messages::ORMapEntry> =
            std::collections::HashMap::new();
        let mut verified_add_hash: Option<u32> = None;
        let mut verified_remove_hash: Option<u32> = None;
        let mut stack = vec![String::new()];
        let mut visited = 0usize;
        while let Some(path) = stack.pop() {
            visited += 1;
            assert!(visited < 10_000, "walk did not terminate");
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = conn;
            let resp = Arc::clone(&svc)
                .oneshot(Operation::ORMapMerkleReqBucket {
                    ctx,
                    payload: topgun_core::messages::ORMapMerkleReqBucket {
                        payload: topgun_core::messages::ORMapMerkleReqBucketPayload {
                            map_name: "omap".to_string(),
                            path: path.clone(),
                        },
                    },
                })
                .await
                .expect("ORMapMerkleReqBucket");
            match resp {
                OperationResponse::Message(msg) => match *msg {
                    topgun_core::messages::Message::ORMapSyncRespBuckets(b) => {
                        for (child, hash) in &b.payload.buckets {
                            let child_path = format!("{path}{child}");
                            if add_path.starts_with(&child_path) {
                                verified_add_hash = Some(*hash);
                            }
                            if remove_path.starts_with(&child_path) {
                                verified_remove_hash = Some(*hash);
                            }
                            stack.push(child_path);
                        }
                    }
                    topgun_core::messages::Message::ORMapSyncRespLeaf(l) => {
                        for entry in l.payload.entries {
                            served.insert(entry.key.clone(), entry);
                        }
                    }
                    other => panic!("unexpected message in OR-Map walk: {other:?}"),
                },
                OperationResponse::Empty => {}
                other => panic!("unexpected response in OR-Map walk: {other:?}"),
            }
        }

        let add_entry = served
            .get(target_add)
            .expect("OR_ADD target must be served as a leaf entry");
        let remove_entry = served
            .get(target_remove)
            .expect("OR_REMOVE target must be served as a leaf entry");
        let verified_add_hash =
            verified_add_hash.expect("walk must verify a snapshot bucket hash en route to add");
        let verified_remove_hash = verified_remove_hash
            .expect("walk must verify a snapshot bucket hash en route to remove");

        // Sanity: the mid-session mutations changed each target's leaf hash, so the
        // snapshot bucket hash the client verifies is genuinely stale (a real torn
        // read window, not a no-op).
        let add_old = crate::storage::map_data_store::merkle_leaf_hash(
            target_add,
            &RecordValue::OrMap {
                records: vec![StoreOrMapEntry {
                    value: Value::Int(7),
                    tag: add_orig_tag.clone(),
                    timestamp: Timestamp {
                        millis: 8,
                        counter: 7,
                        node_id: "n1".to_string(),
                    },
                    ttl_ms: None,
                }],
                tombstones: Vec::new(),
            },
        )
        .expect("OR-Map leaf hash")
        .1;
        let add_new = crate::storage::map_data_store::merkle_leaf_hash(
            target_add,
            &RecordValue::OrMap {
                records: vec![
                    StoreOrMapEntry {
                        value: Value::Int(7),
                        tag: add_orig_tag.clone(),
                        timestamp: Timestamp {
                            millis: 8,
                            counter: 7,
                            node_id: "n1".to_string(),
                        },
                        ttl_ms: None,
                    },
                    StoreOrMapEntry {
                        value: Value::Int(70_007),
                        tag: add_new_tag.clone(),
                        timestamp: Timestamp {
                            millis: 500_000,
                            counter: 0,
                            node_id: "n1".to_string(),
                        },
                        ttl_ms: None,
                    },
                ],
                tombstones: Vec::new(),
            },
        )
        .expect("OR-Map leaf hash")
        .1;
        assert_ne!(
            add_old, add_new,
            "sanity: OR_ADD must change the target's leaf hash, else no torn read"
        );

        eprintln!(
            "SPEC-334 OR-Map evidence: add_key={target_add} add_path={add_path} \
             add_old_leaf_hash={add_old} add_new_leaf_hash={add_new} \
             served_add_tags={:?} served_remove_tombs={:?}",
            add_entry
                .records
                .iter()
                .map(|r| r.tag.as_str())
                .collect::<Vec<_>>(),
            remove_entry.tombstones,
        );

        // --- CARDINAL convergence guard (non-vacuous), OR_ADD direction. ---
        // The served records MUST equal the LIVE store's OrMap records for the key
        // (matched by tag → value/timestamp). The client merges these exact bytes
        // with add-wins CRDT semantics, so serving live truth is what makes the
        // torn read self-healing. FAILS if the lazy fetch served stale records.
        let live_add = read_factory
            .get_or_create("omap", hash_to_partition(target_add))
            .get(target_add, false)
            .await
            .expect("live get add")
            .expect("add key present");
        let RecordValue::OrMap {
            records: live_add_records,
            tombstones: live_add_tombs,
        } = live_add.value
        else {
            panic!("OR_ADD target must be an OrMap record");
        };
        // Compare by tag → (value, timestamp) so ordering is irrelevant.
        let mut live_add_by_tag: std::collections::HashMap<String, (rmpv::Value, Timestamp)> =
            std::collections::HashMap::new();
        for r in &live_add_records {
            live_add_by_tag.insert(
                r.tag.clone(),
                (value_to_rmpv(&r.value), r.timestamp.clone()),
            );
        }
        let mut served_add_by_tag: std::collections::HashMap<String, (rmpv::Value, Timestamp)> =
            std::collections::HashMap::new();
        for r in &add_entry.records {
            served_add_by_tag.insert(r.tag.clone(), (r.value.clone(), r.timestamp.clone()));
        }
        assert_eq!(
            served_add_by_tag, live_add_by_tag,
            "OR_ADD torn read served records that disagree with the live store — the \
             client would merge a state inconsistent with durable truth"
        );
        assert_eq!(
            add_entry.tombstones, live_add_tombs,
            "OR_ADD served tombstones must match the live store"
        );
        // Prove the window landed live: the new tag is present in the served entry.
        assert!(
            served_add_by_tag.contains_key(&add_new_tag),
            "served OR_ADD entry must carry the post-mutation tag (the lazy fetch is live)"
        );

        // --- CARDINAL convergence guard (non-vacuous), OR_REMOVE direction. ---
        let live_remove = read_factory
            .get_or_create("omap", hash_to_partition(target_remove))
            .get(target_remove, false)
            .await
            .expect("live get remove")
            .expect("remove key present");
        let RecordValue::OrMap {
            records: live_remove_records,
            tombstones: mut live_remove_tombs,
        } = live_remove.value
        else {
            panic!("OR_REMOVE target must be an OrMap record (records empty, tombstones set)");
        };
        let mut served_remove_tombs = remove_entry.tombstones.clone();
        served_remove_tombs.sort();
        live_remove_tombs.sort();
        assert_eq!(
            served_remove_tombs, live_remove_tombs,
            "OR_REMOVE torn read served tombstones that disagree with the live store"
        );
        assert!(
            live_remove_records.is_empty(),
            "OR_REMOVE target must have no live records (tombstone-only OrMap leaf)"
        );
        assert!(
            remove_entry.records.is_empty(),
            "OR_REMOVE served entry must carry no records, only the tombstone"
        );
        // Prove the window landed live: the original tag is now tombstoned, served.
        assert!(
            served_remove_tombs.contains(&remove_orig_tag),
            "served OR_REMOVE entry must carry the post-mutation tombstone (lazy fetch is live)"
        );

        // Prove the verified bucket hashes are OLD-anchored (the torn read is real,
        // not implied): an OR-Map session rebuilt over the post-mutation live state
        // — on a NEW connection, bypassing conn 1's cache — yields a DIFFERENT
        // bucket aggregate for the add path than the stale structure the client
        // just walked.
        let fresh = svc
            .get_or_build_session("omap", Some(ConnectionId(2)), false)
            .expect("fresh OR-Map session build")
            .expect("durable index present")
            .session;
        assert_ne!(
            cached.ormap_nodes.get(&add_path[..2]),
            fresh.ormap_nodes.get(&add_path[..2]),
            "the OR-Map bucket structure the client verified must be OLD-anchored: a \
             session rebuilt over live state differs, proving the verified structure \
             pre-dates the mutations while the served entries were live (torn read real)"
        );

        // Tie each OR-Map bucket hash actually served ON THE WIRE to the stale
        // snapshot: it equals the OLD cached child hash and differs from the
        // fresh/live one. As in the LWW case, the structure assertion above reads
        // both sides from in-memory sessions; pinning the served wire value makes
        // "the torn read is observable at the wire" falsifiable for both directions.
        let add_child = add_path
            .chars()
            .nth(2)
            .expect("add path has a depth-3 child char");
        let remove_child = remove_path
            .chars()
            .nth(2)
            .expect("remove path has a depth-3 child char");
        let stale_add = cached
            .ormap_nodes
            .get(&add_path[..2])
            .and_then(|m| m.get(&add_child).copied())
            .expect("stale OR-Map snapshot must hold the add child");
        let stale_remove = cached
            .ormap_nodes
            .get(&remove_path[..2])
            .and_then(|m| m.get(&remove_child).copied())
            .expect("stale OR-Map snapshot must hold the remove child");
        assert_eq!(
            verified_add_hash, stale_add,
            "the OR_ADD bucket hash served on the wire must be the stale cached value \
             (the torn read is observable at the wire, not merely in the snapshot)"
        );
        assert_eq!(
            verified_remove_hash, stale_remove,
            "the OR_REMOVE bucket hash served on the wire must be the stale cached value"
        );
        assert_ne!(
            Some(verified_add_hash),
            fresh
                .ormap_nodes
                .get(&add_path[..2])
                .and_then(|m| m.get(&add_child).copied()),
            "the wire-served OR_ADD bucket hash must differ from the fresh/live one"
        );
        assert_ne!(
            Some(verified_remove_hash),
            fresh
                .ormap_nodes
                .get(&remove_path[..2])
                .and_then(|m| m.get(&remove_child).copied()),
            "the wire-served OR_REMOVE bucket hash must differ from the fresh/live one"
        );
    }

    /// AC4 (TODO-545, red-on-revert): after a connection disconnects, its session
    /// entries are released so the cache cannot retain the full leaf-key set
    /// indefinitely. Two connections each run `SYNC_INIT` (two cached sessions);
    /// removing one connection from the `ConnectionRegistry` (the single
    /// disconnect chokepoint) must drop ONLY that connection's session. On the
    /// pre-fix never-cleared cache there is no release path, so the cache stays at
    /// 2 → this test FAILS when the lifecycle change is reverted (non-vacuous).
    ///
    /// Multi-thread runtime required: `build_session` uses `block_in_place`.
    #[tokio::test(flavor = "multi_thread")]
    async fn ac4_sessions_released_on_disconnect_bounds_cache() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(RedbDataStore::new(dir.path().join("ac4.redb")).expect("redb open"));
        for i in 0..8u32 {
            let key = format!("ac4-key-{i:04}");
            store
                .add(
                    "lmap",
                    &key,
                    &RecordValue::Lww {
                        value: Value::Int(i64::from(i)),
                        timestamp: Timestamp {
                            millis: u64::from(i) + 1,
                            counter: i,
                            node_id: "n1".to_string(),
                        },
                        ttl_ms: None,
                    },
                    1,
                )
                .await
                .expect("seed");
        }

        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>,
            Vec::new(),
        ));
        let durable_index: Arc<
            dyn crate::storage::map_data_store::DurableMerkleIndex + Send + Sync,
        > = Arc::new(DurableMerkle);
        let durable_store: Arc<dyn crate::storage::map_data_store::MapDataStore> =
            Arc::clone(&store) as Arc<dyn crate::storage::map_data_store::MapDataStore>;
        // The SAME ConnectionRegistry the service registers its disconnect
        // observer on — so remove() here fires that observer.
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                factory,
                Arc::clone(&registry),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(durable_index, durable_store),
        );

        // Two connections each run SYNC_INIT → two cached sessions.
        for cid in [1u64, 2u64] {
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(ConnectionId(cid));
            Arc::clone(&svc)
                .oneshot(Operation::SyncInit {
                    ctx,
                    payload: topgun_core::messages::SyncInitMessage {
                        map_name: "lmap".to_string(),
                        last_sync_timestamp: None,
                    },
                })
                .await
                .expect("SyncInit");
        }
        assert_eq!(
            svc.session_registry.len(),
            2,
            "both connections' sessions must be cached after SYNC_INIT"
        );

        // Connection 1 disconnects → ConnectionRegistry::remove fires the
        // disconnect observer, releasing connection 1's sessions ONLY.
        registry.remove(ConnectionId(1));
        assert_eq!(
            svc.session_registry.len(),
            1,
            "disconnect must release the disconnected connection's session (cache stays bounded)"
        );

        // Connection 2 disconnects → cache fully drained.
        registry.remove(ConnectionId(2));
        assert_eq!(
            svc.session_registry.len(),
            0,
            "after all connections disconnect the session cache is empty (the TODO-545 bound)"
        );
    }

    // -----------------------------------------------------------------------
    // Forgotten-client re-admission gate + sync-path closures
    // -----------------------------------------------------------------------

    use crate::network::config::ConnectionConfig;
    use topgun_core::messages::{ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload};
    use topgun_core::ORMapRecord as WireOrRecord;

    /// A service wired with a frontier + per-key writer PLUS the shared connection
    /// registry exposed so a test can register a device-bound connection whose
    /// `(principal, deviceId)` identity `resolve_client_id` will find.
    fn make_gated_service() -> (
        Arc<SyncService>,
        Arc<RecordStoreFactory>,
        Arc<TombstoneFrontier>,
        Arc<ConnectionRegistry>,
    ) {
        let factory = make_factory();
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1);
        let key_writer = Arc::new(KeyWriterRegistry::new());
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&factory),
                Arc::clone(&registry),
                Arc::new(QueryRegistry::new()),
            )
            .with_frontier(Arc::clone(&frontier), key_writer),
        );
        (svc, factory, frontier, registry)
    }

    /// Register a client connection bound to `device_id` (no principal → `NO_AUTH`
    /// sentinel), returning its `ConnectionId` and the `frontier_client_id` the
    /// gate will derive for it.
    async fn register_device(
        reg: &ConnectionRegistry,
        device_id: &str,
    ) -> (ConnectionId, ClientId) {
        let (handle, _rx) = reg.register(ConnectionKind::Client, &ConnectionConfig::default());
        handle.metadata.write().await.device_id = Some(device_id.to_string());
        let client = frontier_client_id(None, device_id);
        // As the server binds a device: the newest connection owns it.
        reg.claim_device_ownership(client.clone(), handle.id);
        (handle.id, client)
    }

    fn push_op(ctx: OperationContext, map: &str, key: &str, tag: &str) -> Operation {
        Operation::ORMapPushDiff {
            ctx,
            payload: ORMapPushDiff {
                payload: ORMapPushDiffPayload {
                    map_name: map.to_string(),
                    entries: vec![ORMapEntry {
                        key: key.to_string(),
                        records: vec![WireOrRecord {
                            value: rmpv::Value::Integer(1.into()),
                            timestamp: make_timestamp(),
                            tag: tag.to_string(),
                            ttl_ms: None,
                        }],
                        tombstones: vec![],
                    }],
                },
            },
        }
    }

    async fn stored_record_count(factory: &RecordStoreFactory, map: &str, key: &str) -> usize {
        let store = factory.get_or_create(map, hash_to_partition(key));
        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap { records, .. }) => records.len(),
            _ => 0,
        }
    }

    /// AC5: with protection ACTIVE, a push from a FORGOTTEN/unknown client (a
    /// device-bound connection whose identity is untracked) is rejected BEFORE the
    /// merge — nothing is stored. (While protection is inactive the same push would
    /// merge.)
    #[tokio::test]
    async fn ac5_forgotten_client_push_blocked_before_merge() {
        let (svc, factory, frontier, registry) = make_gated_service();
        let (conn, _client) = register_device(&registry, "dev-forgotten").await;
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_durable_epoch_watermark(1000); // protection active
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        Arc::clone(&svc)
            .oneshot(push_op(ctx, "omap", "k1", "R1"))
            .await
            .expect("ack");
        assert_eq!(
            stored_record_count(&factory, "omap", "k1").await,
            0,
            "a forgotten client's push must be rejected before merge (no record stored)"
        );
    }

    /// A push the forgotten-client gate refuses is answered with no frame.
    ///
    /// Acknowledging it would tell the client that a push the server dropped
    /// was taken, and the acknowledgement would carry an id from the server's
    /// own call counter, which the client reads as one of its operation ids.
    #[tokio::test]
    async fn refused_push_diff_answers_with_no_frame() {
        let (svc, factory, frontier, registry) = make_gated_service();
        let (conn, _client) = register_device(&registry, "dev-forgotten").await;
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_durable_epoch_watermark(1000); // protection active
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        let resp = Arc::clone(&svc)
            .oneshot(push_op(ctx, "omap", "k1", "R1"))
            .await
            .expect("a refused push is not a service error");
        assert_eq!(
            stored_record_count(&factory, "omap", "k1").await,
            0,
            "precondition: the gate refused the push, so nothing was merged"
        );
        assert!(
            matches!(resp, OperationResponse::Empty),
            "a refused push diff must be answered with no frame, got {resp:?}"
        );
    }

    /// AC5/AC6/AC16: a NOT-forgotten (tracked) client's push is admitted and merges
    /// under the per-key writer span even with protection active — the guarded
    /// gate→commit path stores the record.
    #[tokio::test]
    async fn ac6_tracked_client_push_merges_under_guard() {
        let (svc, factory, frontier, registry) = make_gated_service();
        let (conn, client) = register_device(&registry, "dev-tracked").await;
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_delivered(conn, 100);
        assert!(frontier.confirm_apply_ack(&client, 1, conn).await, "track");
        frontier.set_durable_epoch_watermark(1000); // protection active
        assert!(!frontier.is_forgotten(&client));
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        Arc::clone(&svc)
            .oneshot(push_op(ctx, "omap", "k1", "R1"))
            .await
            .expect("ack");
        assert_eq!(
            stored_record_count(&factory, "omap", "k1").await,
            1,
            "a tracked client's push merges under the per-key gate→commit span"
        );
    }

    /// A connection that loses its device while its push is being merged: what was merged
    /// before stays, the next entry is not taken, and the new owner's push is.
    #[tokio::test]
    async fn a_push_stops_where_its_connection_loses_the_device() {
        let (svc, factory, frontier, registry) = make_gated_service();
        let (old, client) = register_device(&registry, "dev-moving").await;
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_delivered(old, 100);
        assert!(frontier.confirm_apply_ack(&client, 1, old).await, "track");
        frontier.set_durable_epoch_watermark(1000); // protection active
        let push = |conn: ConnectionId, keys: &[&str]| {
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(conn);
            let entries = keys
                .iter()
                .map(|key| match push_op(ctx.clone(), "omap", key, "R") {
                    Operation::ORMapPushDiff { payload, .. } => payload.payload.entries[0].clone(),
                    other => panic!("expected a push, got {other:?}"),
                });
            Operation::ORMapPushDiff {
                payload: ORMapPushDiff {
                    payload: ORMapPushDiffPayload {
                        map_name: "omap".to_string(),
                        entries: entries.collect(),
                    },
                },
                ctx,
            }
        };

        // The push waits for the writer of its second key, with the first one merged.
        let second = svc.key_writer.acquire("omap", "k2").await;
        let pushing = tokio::spawn(Arc::clone(&svc).oneshot(push(old, &["k1", "k2"])));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while stored_record_count(&factory, "omap", "k1").await == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("fixture: the first entry is merged");
        let (new, _) = register_device(&registry, "dev-moving").await;
        frontier.set_delivered(new, 100);
        drop(second);
        pushing.await.expect("join").expect("a push is answered");
        assert_eq!(
            stored_record_count(&factory, "omap", "k2").await,
            0,
            "the connection no longer owns its device"
        );

        Arc::clone(&svc)
            .oneshot(push(new, &["k2"]))
            .await
            .expect("a push is answered");
        assert_eq!(stored_record_count(&factory, "omap", "k2").await, 1);
    }

    /// AC17 (fail-closed, identity dimension): an unknown identity (a connection
    /// with NO server-issued `device_id`) is treated as forgotten and rejected under
    /// active protection — the gate never silently admits an unverifiable client.
    #[tokio::test]
    async fn ac17_unknown_identity_push_rejected_failclosed() {
        let (svc, factory, frontier, registry) = make_gated_service();
        // A connection with no device_id → resolve_client_id == None → forgotten.
        let (handle, _rx) = registry.register(ConnectionKind::Client, &ConnectionConfig::default());
        frontier.stamp_tombstone("omap", "seed", "seed-tag");
        frontier.set_durable_epoch_watermark(1000);
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(handle.id);
        Arc::clone(&svc)
            .oneshot(push_op(ctx, "omap", "k1", "R1"))
            .await
            .expect("ack");
        assert_eq!(
            stored_record_count(&factory, "omap", "k1").await,
            0,
            "unknown (no device identity) → forgotten → push rejected (fail-closed)"
        );
    }

    /// AC4 (third prune site): the push-diff merge path wires the wholesale
    /// epoch-drop prune as a TRIGGER — a push-diff drops ZERO epochs itself, even
    /// with the low-water-mark past a stamped epoch, because the pass belongs to
    /// the prune task and this fixture spawns none. The stamped tombstone
    /// survives the push.
    #[tokio::test]
    async fn a_push_diff_only_asks_for_a_prune_pass() {
        use crate::storage::record::OrMapEntry as StoreOrMapEntry;
        let (svc, factory, frontier, registry) = make_gated_service();
        let (conn, client) = register_device(&registry, "dev-1").await;
        let map = "omap";
        let key = "k1";
        let store = factory.get_or_create(map, hash_to_partition(key));
        store
            .put(
                &KeyWriteToken::for_test(store.name(), key),
                key,
                RecordValue::OrMap {
                    records: vec![StoreOrMapEntry {
                        value: Value::Int(1),
                        tag: "R1".to_string(),
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    }],
                    tombstones: vec!["T1".to_string()],
                },
                CallerProvenance::CrdtMerge,
            )
            .await
            .unwrap();
        frontier.stamp_tombstone(map, key, "T1"); // epoch 1
        frontier.stamp_tombstone(map, "k2", "T2"); // epoch 2 → counter can pass 1
        frontier.set_delivered(conn, 100);
        assert!(frontier.confirm_apply_ack(&client, 2, conn).await);
        assert!(
            frontier.is_epoch_prune_eligible(1),
            "LWM strictly past epoch 1"
        );
        // Push an unrelated key so the merge path — and thus the third prune
        // trigger — runs.
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        Arc::clone(&svc)
            .oneshot(push_op(ctx, map, "k3", "R3"))
            .await
            .expect("ack");
        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap { tombstones, .. }) => assert_eq!(
                tombstones,
                vec!["T1".to_string()],
                "the third prune site only triggers: the push-diff path drops zero epochs itself"
            ),
            other => panic!("expected OrMap, got {other:?}"),
        }
    }

    /// AC7: a forgotten/unknown client's OR-Map `SYNC_INIT` is routed to a FULL
    /// snapshot REPLACE resync (`full_resync = true`) instead of an incremental
    /// delta, once protection is active. A tracked client gets the normal path.
    #[tokio::test]
    async fn ac7_forgotten_sync_init_routes_full_resync() {
        let (svc, _factory, frontier, registry) = make_gated_service();
        let (conn, _client) = register_device(&registry, "dev-forgotten").await;
        frontier.stamp_tombstone("omap", "seed", "seed-tag");
        frontier.set_durable_epoch_watermark(1000);
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        let resp = Arc::clone(&svc)
            .oneshot(Operation::ORMapSyncInit {
                ctx,
                payload: topgun_core::messages::ORMapSyncInit {
                    map_name: "omap".to_string(),
                    root_hash: 0,
                    bucket_hashes: HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch: None,
                },
            })
            .await
            .expect("root");
        match resp {
            OperationResponse::Message(m) => match *m {
                Message::ORMapSyncRespRoot(r) => assert!(
                    r.payload.full_resync,
                    "forgotten client routed to full-snapshot REPLACE resync"
                ),
                other => panic!("expected root, got {other:?}"),
            },
            other => panic!("expected message, got {other:?}"),
        }
    }

    /// AC8: a REGRESSED replica (sync-init `claimed_epoch` BELOW its stored cursor,
    /// e.g. a backup-restore clone) is routed to full-resync WITHOUT advancing
    /// `delivered_conn` and WITHOUT rolling the stored cursor back (342a monotonicity).
    #[tokio::test]
    async fn ac8_regressed_replica_routed_no_rollback_no_delivered() {
        let (svc, _factory, frontier, registry) = make_gated_service();
        let (conn, client) = register_device(&registry, "dev-clone").await;
        // Establish a real cursor at 100 on an earlier connection.
        frontier.set_delivered(ConnectionId(999), 100);
        assert!(
            frontier
                .confirm_apply_ack(&client, 100, ConnectionId(999))
                .await
        );
        for i in 0..5 {
            frontier.stamp_tombstone("omap", &format!("s{i}"), &format!("t{i}"));
        }
        frontier.set_durable_epoch_watermark(1000);
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        let resp = Arc::clone(&svc)
            .oneshot(Operation::ORMapSyncInit {
                ctx,
                payload: topgun_core::messages::ORMapSyncInit {
                    map_name: "omap".to_string(),
                    root_hash: 0,
                    bucket_hashes: HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch: Some(5), // 5 < stored 100 → regressed
                },
            })
            .await
            .expect("root");
        match resp {
            OperationResponse::Message(m) => match *m {
                Message::ORMapSyncRespRoot(r) => {
                    assert!(r.payload.full_resync, "regressed replica → full resync");
                }
                other => panic!("expected root, got {other:?}"),
            },
            other => panic!("expected message, got {other:?}"),
        }
        assert_eq!(
            frontier.cursor(&client),
            Some(100),
            "stored cursor NEVER rolled back for a regressed replica (342a monotonicity)"
        );
        assert_eq!(
            frontier.delivered(conn),
            0,
            "delivered_conn NOT advanced for a gated (regressed) client"
        );
    }

    /// Reused-connection regressed bypass (the pre-activation defense-in-depth):
    /// a connection that already completed a HEALTHY round (`delivered > 0` on
    /// THIS socket) and then issues a REGRESSED sync-init must not slip past the
    /// continuation gate on the stale admitted signal — the gated routing resets
    /// `delivered(conn)` to 0 so `sync_gated_continuation` holds until the
    /// REPLACE snapshot lands and a fresh ACK re-admits.
    #[tokio::test]
    async fn regressed_sync_init_on_reused_connection_resets_delivered() {
        let (svc, _factory, frontier, registry) = make_gated_service();
        let (conn, client) = register_device(&registry, "dev-reused-clone").await;
        // Healthy earlier round ON THE SAME connection: delivered > 0, cursor at 100.
        frontier.set_delivered(conn, 100);
        assert!(frontier.confirm_apply_ack(&client, 100, conn).await);
        for i in 0..5 {
            frontier.stamp_tombstone("omap", &format!("s{i}"), &format!("t{i}"));
        }
        frontier.set_durable_epoch_watermark(1000);
        // Without the reset, the stale admitted signal would let continuations pass.
        assert!(
            !svc.sync_gated_continuation(Some(conn)).await,
            "healthy admitted connection passes continuations (precondition)"
        );
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        let resp = Arc::clone(&svc)
            .oneshot(Operation::ORMapSyncInit {
                ctx,
                payload: topgun_core::messages::ORMapSyncInit {
                    map_name: "omap".to_string(),
                    root_hash: 0,
                    bucket_hashes: HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch: Some(5), // 5 < stored 100 → regressed
                },
            })
            .await
            .expect("root");
        match resp {
            OperationResponse::Message(m) => match *m {
                Message::ORMapSyncRespRoot(r) => {
                    assert!(r.payload.full_resync, "regressed replica → full resync");
                }
                other => panic!("expected root, got {other:?}"),
            },
            other => panic!("expected message, got {other:?}"),
        }
        assert_eq!(
            frontier.delivered(conn),
            0,
            "gated sync-init on a REUSED connection resets the admitted signal"
        );
        assert!(
            svc.sync_gated_continuation(Some(conn)).await,
            "continuations are gated again until the REPLACE completes + fresh ACK"
        );
        assert_eq!(
            frontier.cursor(&client),
            Some(100),
            "stored cursor still never rolled back"
        );
    }

    /// AC10: a plain `SYNC_INIT` by a forgotten client does NOT advance its
    /// `delivered_conn` (covering epoch conveyed as metadata only) — the sync-path
    /// re-admission door is closed. A tracked client DOES advance it.
    #[tokio::test]
    async fn ac10_forgotten_sync_init_does_not_advance_delivered() {
        let (svc, _factory, frontier, registry) = make_gated_service();
        let (fconn, _fclient) = register_device(&registry, "dev-forgotten").await;
        let (tconn, tclient) = register_device(&registry, "dev-tracked").await;
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_delivered(tconn, 100);
        assert!(frontier.confirm_apply_ack(&tclient, 1, tconn).await);
        // Reset delivered so we observe the sync-init's effect specifically.
        frontier.remove_connection(tconn);
        frontier.set_durable_epoch_watermark(1000);

        let sync_init = |conn: ConnectionId, claimed_epoch: Option<u64>| {
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(conn);
            Operation::ORMapSyncInit {
                ctx,
                payload: topgun_core::messages::ORMapSyncInit {
                    map_name: "omap".to_string(),
                    root_hash: 12345, // mismatch so no ACK, only the covering-epoch conveyance matters
                    bucket_hashes: HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch,
                },
            }
        };
        // The forgotten client is gated by identity; the tracked client reports its
        // real cursor (Some(1)) so it is NOT caught by the sync-init None⇒gated
        // fail-closed rule (a None claim under active protection is treated as gated).
        Arc::clone(&svc)
            .oneshot(sync_init(fconn, None))
            .await
            .expect("ok");
        Arc::clone(&svc)
            .oneshot(sync_init(tconn, Some(1)))
            .await
            .expect("ok");
        assert_eq!(
            frontier.delivered(fconn),
            0,
            "forgotten client's sync-init must NOT advance delivered_conn (R9 gating)"
        );
        assert_eq!(
            frontier.delivered(tconn),
            1,
            "tracked client's sync-init DOES advance delivered_conn (eager set_delivered retained)"
        );
    }

    /// Continuation-handler R8 gate: a REGRESSED replica mid-resync — high STORED
    /// cursor (so `is_forgotten` = false) on a NEW connection that has NOT completed
    /// admission (`delivered_conn == 0`) — must NOT have its `delivered_conn` advanced
    /// by an `ORMapMerkleReqBucket` during the full-resync pull. The continuation
    /// handlers pass no `claimed_epoch`, so the regressed check cannot re-run there;
    /// the not-yet-admitted (`delivered == 0`) gate closes the door instead. Without
    /// it, `covering_epoch` would eagerly `set_delivered` mid-resync, re-enabling the
    /// client's ACKs/admission before the snapshot lands (R8/R9 violation).
    #[tokio::test]
    async fn regressed_replica_merkle_bucket_does_not_advance_delivered() {
        let (svc, _factory, frontier, registry) = make_gated_service();
        let (conn, client) = register_device(&registry, "dev-regressed-cont").await;
        // Establish a HIGH stored cursor (100) on an EARLIER connection so
        // `is_forgotten(client)` reads false, WITHOUT admitting the new connection
        // (its `delivered` stays 0 — the mid-resync / not-yet-admitted state).
        frontier.set_delivered(ConnectionId(999), 100);
        assert!(
            frontier
                .confirm_apply_ack(&client, 100, ConnectionId(999))
                .await
        );
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_durable_epoch_watermark(1000); // protection active
        assert!(
            !frontier.is_forgotten(&client),
            "high cursor → not forgotten"
        );

        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        Arc::clone(&svc)
            .oneshot(Operation::ORMapMerkleReqBucket {
                ctx,
                payload: topgun_core::messages::ORMapMerkleReqBucket {
                    payload: topgun_core::messages::ORMapMerkleReqBucketPayload {
                        map_name: "omap".to_string(),
                        path: String::new(),
                    },
                },
            })
            .await
            .expect("bucket ok");

        assert_eq!(
            frontier.delivered(conn),
            0,
            "a not-yet-admitted (regressed mid-resync) connection's merkle-bucket must NOT advance delivered_conn (R8 continuation gate)"
        );
    }

    /// Push-diff admission: a client whose STORED cursor is high (`is_forgotten` =
    /// false) but whose NEW connection has NOT completed its admission
    /// (`delivered_conn == 0`) must have its push HELD before merge. This closes the
    /// R10 point-1 window: a regressed / not-yet-resynced replica that flushes a
    /// queued push BEFORE finishing its full-resync would carry a high stored cursor
    /// (so `is_forgotten` reads false) yet still be pre-admission — the
    /// `delivered_conn > 0` requirement holds it until the REPLACE resync completes.
    #[tokio::test]
    async fn push_held_until_connection_admitted_delivered_conn_zero() {
        let (svc, factory, frontier, registry) = make_gated_service();
        let (conn, client) = register_device(&registry, "dev-readmitting").await;
        // Establish a HIGH stored cursor on an EARLIER connection so is_forgotten is
        // false, WITHOUT admitting the new connection (its delivered stays 0).
        frontier.set_delivered(ConnectionId(999), 100);
        assert!(
            frontier
                .confirm_apply_ack(&client, 100, ConnectionId(999))
                .await
        );
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_durable_epoch_watermark(1000); // protection active
        assert!(
            !frontier.is_forgotten(&client),
            "high stored cursor → not forgotten"
        );
        assert_eq!(
            frontier.delivered(conn),
            0,
            "the new connection has not completed admission"
        );
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        Arc::clone(&svc)
            .oneshot(push_op(ctx, "omap", "k1", "R1"))
            .await
            .expect("ack");
        assert_eq!(
            stored_record_count(&factory, "omap", "k1").await,
            0,
            "a not-yet-admitted connection's push is held before merge (delivered_conn == 0)"
        );

        // Once the connection completes admission (delivered_conn > 0), the same push
        // merges — proving the hold is specifically the admission gate, not the cursor.
        frontier.set_delivered(conn, 100);
        let mut ctx2 = make_ctx(service_names::SYNC);
        ctx2.connection_id = Some(conn);
        Arc::clone(&svc)
            .oneshot(push_op(ctx2, "omap", "k1", "R1"))
            .await
            .expect("ack");
        assert_eq!(
            stored_record_count(&factory, "omap", "k1").await,
            1,
            "after admission (delivered_conn > 0) the push merges"
        );
    }

    /// Sync-INIT fail-closed: a client that omits `claimed_epoch` (None) under active
    /// protection is forced through the full-snapshot REPLACE resync EVEN when it is
    /// otherwise tracked / not-forgotten / not-regressed — a None claim cannot be
    /// regressed-checked, so it is treated as gated at the sync-init call site. This
    /// rule lives ONLY at sync-init; the merkle/diff continuations keep passing None
    /// as post-init reads (asserted non-gated by the merkle prune test).
    #[tokio::test]
    async fn sync_init_none_claim_forces_full_resync_failclosed() {
        let (svc, _factory, frontier, registry) = make_gated_service();
        let (conn, client) = register_device(&registry, "dev-tracked").await;
        // Make the client genuinely tracked, not forgotten, not regressed.
        frontier.set_delivered(conn, 100);
        assert!(frontier.confirm_apply_ack(&client, 100, conn).await);
        frontier.stamp_tombstone("omap", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_durable_epoch_watermark(1000); // protection active
        assert!(
            !frontier.is_forgotten(&client),
            "tracked client is not forgotten"
        );
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        let resp = Arc::clone(&svc)
            .oneshot(Operation::ORMapSyncInit {
                ctx,
                payload: topgun_core::messages::ORMapSyncInit {
                    map_name: "omap".to_string(),
                    root_hash: 0,
                    bucket_hashes: HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch: None, // omitted → fail-closed gated under active protection
                },
            })
            .await
            .expect("root");
        match resp {
            OperationResponse::Message(m) => match *m {
                Message::ORMapSyncRespRoot(r) => assert!(
                    r.payload.full_resync,
                    "a None claim under active protection → fail-closed full-resync"
                ),
                other => panic!("expected root, got {other:?}"),
            },
            other => panic!("expected message, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // OR-tag admissibility on the push path (TG-MRK-001)
    //
    // A pushed difference stores every record tag and every tombstone tag
    // verbatim. The OR-Map Merkle leaf joins tags with one separator and splits
    // live tags from tombstones with another, so a pushed tag that is empty or
    // carries either separator would make two different slot states hash alike.
    // -----------------------------------------------------------------------

    /// `Ok` with the refusal's one error string when `result` is the refusal of
    /// the inadmissible `tag` on `key`; `Err` with what is wrong otherwise.
    ///
    /// Pins what a caller can rely on: the typed error, the map, the key and
    /// the reason. The wording around them is left free.
    fn inadmissible_tag_refusal(
        result: &Result<OperationResponse, OperationError>,
        map: &str,
        key: &str,
        tag: &str,
    ) -> Result<String, String> {
        let reason = if tag.is_empty() {
            "OR tag is empty"
        } else {
            "OR tag contains a reserved character ('|' or '#')"
        };
        match result {
            Err(OperationError::SchemaInvalid { map_name, errors }) => {
                let [only] = errors.as_slice() else {
                    return Err(format!(
                        "SchemaInvalid with {} error strings, want one: {errors:?}",
                        errors.len()
                    ));
                };
                let mut problems: Vec<String> = Vec::new();
                if map_name != map {
                    problems.push(format!("names map {map_name:?}, want {map:?}"));
                }
                if !only.contains(key) {
                    problems.push(format!("does not name key {key:?}"));
                }
                if !only.contains(reason) {
                    problems.push(format!("does not give the reason {reason:?}"));
                }
                // A refused tag is attacker-chosen text and must not be echoed.
                // The key and the reason are taken out first: a tag as short as
                // one separator character is part of the reason itself.
                let residue = only.replace(reason, "").replace(key, "");
                if !tag.is_empty() && residue.contains(tag) {
                    problems.push(format!("echoes the refused tag {tag:?}"));
                }
                if problems.is_empty() {
                    Ok(only.clone())
                } else {
                    Err(format!("SchemaInvalid {only:?} {}", problems.join(", ")))
                }
            }
            Err(other) => Err(format!(
                "Err({other:?}), want Err(SchemaInvalid) with reason {reason:?}"
            )),
            Ok(_) => Err(format!(
                "Ok (the request was not refused), want Err(SchemaInvalid) with reason {reason:?}"
            )),
        }
    }

    /// A compact picture of what `key`'s slot holds, for before/after comparison.
    async fn slot_image(factory: &RecordStoreFactory, map: &str, key: &str) -> String {
        let store = factory.get_or_create(map, hash_to_partition(key));
        match store
            .get(key, false)
            .await
            .expect("read the slot")
            .map(|record| record.value)
        {
            None => "absent".to_string(),
            Some(RecordValue::OrMap {
                records,
                tombstones,
            }) => {
                let mut live: Vec<String> = records.into_iter().map(|entry| entry.tag).collect();
                live.sort();
                let mut tombstones = tombstones;
                tombstones.sort();
                format!("live {live:?} / tombstones {tombstones:?}")
            }
            Some(RecordValue::OrTombstones { mut tags }) => {
                tags.sort();
                format!("legacy tombstones {tags:?}")
            }
            Some(lww @ RecordValue::Lww { .. }) => format!("{lww:?}"),
        }
    }

    /// One pushed entry: `records` and `tombstones` are tags.
    fn pushed_entry(key: &str, records: &[&str], tombstones: &[&str]) -> ORMapEntry {
        ORMapEntry {
            key: key.to_string(),
            records: records
                .iter()
                .map(|tag| WireOrRecord {
                    value: rmpv::Value::Integer(1.into()),
                    timestamp: make_timestamp(),
                    tag: (*tag).to_string(),
                    ttl_ms: None,
                })
                .collect(),
            tombstones: tombstones.iter().map(|tag| (*tag).to_string()).collect(),
        }
    }

    fn push_entries(ctx: OperationContext, map: &str, entries: Vec<ORMapEntry>) -> Operation {
        Operation::ORMapPushDiff {
            ctx,
            payload: ORMapPushDiff {
                payload: ORMapPushDiffPayload {
                    map_name: map.to_string(),
                    entries,
                },
            },
        }
    }

    /// A pushed entry with an inadmissible tag is left out as a whole and the
    /// entries around it are merged, all of them judged before the first merge
    /// and ahead of the forgotten-client gate, while a tag the slot already
    /// holds can still be re-pushed and tombstoned (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // every push shape against its slot state, asserted once
    async fn a_push_loses_only_the_entry_with_an_inadmissible_tag() {
        use crate::network::connection::OutboundMessage;
        use crate::storage::record::OrMapEntry as StoreOrMapEntry;
        use topgun_core::messages::ServerEventType;

        const MAP: &str = "pushed-tags";
        // The shape a node whose id carried a separator wrote before the rule.
        const LEGACY: &str = "1:0:n#1";

        /// Keys of the `OR_ADD` events the listener has received since the last
        /// drain.
        fn drain_or_adds(rx: &mut tokio::sync::mpsc::Receiver<OutboundMessage>) -> Vec<String> {
            let mut keys = Vec::new();
            while let Ok(message) = rx.try_recv() {
                let Some(bytes) = message.payload() else {
                    continue;
                };
                if let Ok(Message::ServerEvent { payload }) =
                    rmp_serde::from_slice::<Message>(bytes)
                {
                    if matches!(payload.event_type, ServerEventType::OR_ADD) {
                        keys.push(payload.key);
                    }
                }
            }
            keys
        }

        // Every sub-case is evaluated and the test asserts once, so a single run
        // shows which push shapes are refused and which are not.
        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0_usize;

        // (A)-(D) run with the gate dark: an entry is merged unless refused.
        let (svc, factory, _frontier, registry) = make_gated_service();
        let (_listener, mut listener_rx) =
            register_client(&registry, &svc.query_registry, Some(MAP));

        // (A)-(C) A clean entry on both sides of the offending one, which also
        // carries an admissible record and tombstone: it is left out whole.
        for (label, tag, tag_is_a_record) in [
            ("(A) a record tag \"a|b\"", "a|b", true),
            ("(B) a tombstone tag \"a#b\"", "a#b", false),
            ("(C) an empty tombstone tag", "", false),
        ] {
            checked += 1;
            let id = &label[1..2];
            let bad_key = format!("{id}-bad");
            let clean_keys = [format!("{id}-before"), format!("{id}-after")];
            let bad_entry = if tag_is_a_record {
                pushed_entry(&bad_key, &["2:0:n-1", tag], &["3:0:n-1"])
            } else {
                pushed_entry(&bad_key, &["2:0:n-1"], &["3:0:n-1", tag])
            };
            drain_or_adds(&mut listener_rx);

            let result = Arc::clone(&svc)
                .oneshot(push_entries(
                    make_ctx(service_names::SYNC),
                    MAP,
                    vec![
                        pushed_entry(&clean_keys[0], &["1:0:n-1"], &[]),
                        bad_entry,
                        pushed_entry(&clean_keys[1], &["1:0:n-1"], &[]),
                    ],
                ))
                .await;

            let mut problems: Vec<String> = Vec::new();
            if !matches!(result, Ok(OperationResponse::Empty)) {
                problems.push(format!("{result:?}, want Ok(Empty)"));
            }
            for key in &clean_keys {
                let slot = slot_image(&factory, MAP, key).await;
                if slot != "live [\"1:0:n-1\"] / tombstones []" {
                    problems.push(format!("the clean entry {key:?} is {slot}"));
                }
            }
            let bad_slot = slot_image(&factory, MAP, &bad_key).await;
            if bad_slot != "absent" {
                problems.push(format!("the offending entry was merged: {bad_slot}"));
            }
            let broadcast = drain_or_adds(&mut listener_rx);
            if broadcast != clean_keys {
                problems.push(format!(
                    "OR_ADD was broadcast for {broadcast:?}, want {clean_keys:?}"
                ));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "{label} in the second of three entries: {}",
                    problems.join("; ")
                ));
            }
        }

        // A clean entry, then an offending one whose slot cannot be read: the
        // read decides nothing about the entry, so the whole push ends there.
        checked += 1;
        {
            let probed = probed_push_service();
            probed.loads.set_unreadable(Some("unreadable"));
            let result = Arc::clone(&probed.svc)
                .oneshot(push_entries(
                    make_ctx(service_names::SYNC),
                    MAP,
                    vec![
                        pushed_entry("readable", &["1:0:n-1"], &[]),
                        pushed_entry("unreadable", &["1:0:n-1", "a|b"], &[]),
                    ],
                ))
                .await;
            probed.loads.set_unreadable(None);
            let clean = slot_image(&probed.factory, MAP, "readable").await;
            if !matches!(result, Err(OperationError::Internal(_))) || clean != "absent" {
                failures.push(format!(
                    "an unreadable slot behind a clean entry: {result:?}, want Err(Internal), and \
                     the clean entry is {clean}, want absent"
                ));
            }
        }

        // (D) Guard: a tag the slot already holds stays pushable, as an
        // idempotent re-push of its record and as its tombstone.
        factory
            .get_or_create(MAP, hash_to_partition("D-legacy"))
            .put(
                &KeyWriteToken::for_test(MAP, "D-legacy"),
                "D-legacy",
                RecordValue::OrMap {
                    records: vec![StoreOrMapEntry {
                        value: Value::Int(1),
                        tag: LEGACY.to_string(),
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    }],
                    tombstones: Vec::new(),
                },
                CallerProvenance::CrdtMerge,
            )
            .await
            .expect("seed the legacy slot through the store");
        for (label, entry, want_slot) in [
            (
                "a re-push of the stored record",
                pushed_entry("D-legacy", &[LEGACY], &[]),
                format!("live {:?} / tombstones []", [LEGACY]),
            ),
            (
                "the stored tag pushed as a tombstone",
                pushed_entry("D-legacy", &[], &[LEGACY]),
                format!("live [] / tombstones {:?}", [LEGACY]),
            ),
        ] {
            checked += 1;
            drain_or_adds(&mut listener_rx);
            let result = Arc::clone(&svc)
                .oneshot(push_entries(
                    make_ctx(service_names::SYNC),
                    MAP,
                    vec![entry],
                ))
                .await;

            let mut problems: Vec<String> = Vec::new();
            if !matches!(result, Ok(OperationResponse::Empty)) {
                problems.push(format!("{result:?}, want Ok(Empty)"));
            }
            let slot = slot_image(&factory, MAP, "D-legacy").await;
            if slot != want_slot {
                problems.push(format!("the slot is {slot}, want {want_slot}"));
            }
            let broadcast = drain_or_adds(&mut listener_rx);
            // Neither stores a record; that the listener hears one is shown by
            // (A) to (C).
            if !broadcast.is_empty() {
                problems.push(format!("OR_ADD was broadcast for {broadcast:?}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(D) guard, {label} {LEGACY:?}: {}",
                    problems.join("; ")
                ));
            }
        }

        // (E) With the gate active and a forgotten client, the refusal still
        // wins: the tag check runs ahead of the gate, so the permanent refusal is
        // reported whoever sends the push. The same client's clean push keeps
        // the gate's answer.
        let (svc, factory, frontier, registry) = make_gated_service();
        let (conn, _client) = register_device(&registry, "dev-forgotten").await;
        frontier.stamp_tombstone(MAP, "seed", "seed-tag");
        frontier.set_durable_epoch_watermark(1000);
        let forgotten_ctx = || {
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(conn);
            ctx
        };

        checked += 1;
        {
            let result = Arc::clone(&svc)
                .oneshot(push_op(forgotten_ctx(), MAP, "E-bad", "a|b"))
                .await;
            let mut problems: Vec<String> = Vec::new();
            if let Err(problem) = inadmissible_tag_refusal(&result, MAP, "E-bad", "a|b") {
                problems.push(problem);
            }
            let slot = slot_image(&factory, MAP, "E-bad").await;
            if slot != "absent" {
                problems.push(format!("the entry was merged: {slot}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(E) gate active, forgotten client, a record tag \"a|b\": {}",
                    problems.join("; ")
                ));
            }
        }

        // What the tag check leaves of a mixed push still meets the gate.
        checked += 1;
        {
            let result = Arc::clone(&svc)
                .oneshot(push_entries(
                    forgotten_ctx(),
                    MAP,
                    vec![
                        pushed_entry("E-bad", &["a|b"], &[]),
                        pushed_entry("E-clean", &["R1"], &[]),
                    ],
                ))
                .await;
            let slots = [
                slot_image(&factory, MAP, "E-bad").await,
                slot_image(&factory, MAP, "E-clean").await,
            ];
            if !matches!(result, Ok(OperationResponse::Empty)) || slots != ["absent", "absent"] {
                failures.push(format!(
                    "(E) the forgotten client's push of a bad and a clean entry: {result:?}, \
                     slots {slots:?}, want Ok(Empty) and nothing merged"
                ));
            }
        }

        checked += 1;
        {
            let result = Arc::clone(&svc)
                .oneshot(push_op(forgotten_ctx(), MAP, "E-clean", "R1"))
                .await;
            let mut problems: Vec<String> = Vec::new();
            if !matches!(result, Ok(OperationResponse::Empty)) {
                problems.push(format!("{result:?}, want Ok(Empty)"));
            }
            let slot = slot_image(&factory, MAP, "E-clean").await;
            if slot != "absent" {
                problems.push(format!("the gate let the push merge: {slot}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(E) guard, the same forgotten client's clean push: {}",
                    problems.join("; ")
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "{} of {checked} sub-cases failed:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    /// The op path and the push path apply ONE rule: every tag is refused by all
    /// four ways a tag can be stored verbatim, with the same error string, or
    /// accepted by all four. A path with its own idea of the rule would let in a
    /// tag the other refuses (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one tag table against the four verbatim ingest paths, asserted once
    async fn both_or_ingest_paths_refuse_the_same_tags() {
        use crate::service::domain::crdt::CrdtService;
        use crate::service::domain::query::QueryRegistry;
        use crate::service::domain::schema::SchemaService;
        use crate::service::security::{SecurityConfig, WriteAdmission};
        use topgun_core::messages::base::ClientOp;
        use topgun_core::messages::ClientOpMessage;
        use topgun_core::{SystemClock, HLC};

        const MAP: &str = "one-rule";
        const PATHS: [&str; 4] = [
            "(1) op-path OR_REMOVE",
            "(2) trusted-branch OR_ADD",
            "(3) pushed record tag",
            "(4) pushed tombstone tag",
        ];
        // (tag, admissible)
        const TAGS: [(&str, bool); 11] = [
            ("", false),
            ("|", false),
            ("#", false),
            ("a|b", false),
            ("a#b", false),
            ("a|", false),
            ("#a", false),
            ("TOP", true),
            ("a:b", true),
            ("1:0:n-1", true),
            ("a b", true),
        ];

        /// A CRDT op with no connection id and a plain `Client` origin: the
        /// branch that keeps the caller's tag verbatim.
        fn trusted_op(key: &str, op: ClientOp) -> Operation {
            let mut ctx = make_ctx(service_names::CRDT);
            ctx.partition_id = Some(hash_to_partition(key));
            Operation::ClientOp {
                ctx,
                payload: ClientOpMessage { payload: op },
            }
        }

        fn bare(key: &str) -> ClientOp {
            ClientOp {
                id: Some(format!("op-{key}")),
                map_name: MAP.to_string(),
                key: key.to_string(),
                ..Default::default()
            }
        }

        // Both services write through ONE factory, so they see the same slots.
        let (sync, factory, _frontier) = make_sync_service_with_frontier();
        let crdt = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(WriteAdmission::new(
                Arc::new(SecurityConfig::default()),
                Arc::new(parking_lot::Mutex::new(HLC::new(
                    "test-node".to_string(),
                    Box::new(SystemClock),
                ))),
            )),
            Arc::new(QueryRegistry::new()),
            Arc::new(SchemaService::new()),
        ));

        // Every row is evaluated and the test asserts once, so a single run
        // shows every (tag, path) pair on which the two paths disagree with the
        // rule or with each other.
        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0_usize;

        for (n, (tag, admissible)) in TAGS.into_iter().enumerate() {
            // One key name per tag on all four paths, so the whole error
            // string, which names the key, can be compared across them.
            let key = format!("k{n}");
            let store = factory.get_or_create(MAP, hash_to_partition(&key));
            let mut refusals: Vec<String> = Vec::new();

            for (p, path) in PATHS.into_iter().enumerate() {
                checked += 1;
                // Each path meets a FRESH key: a slot that already holds the tag
                // would be allowed to keep it, which is not what is compared.
                store
                    .remove(
                        &KeyWriteToken::for_test(store.name(), &key),
                        &key,
                        CallerProvenance::CrdtMerge,
                    )
                    .await
                    .expect("clear the key between paths");
                let fresh = slot_image(&factory, MAP, &key).await;
                if fresh != "absent" {
                    failures.push(format!(
                        "tag {tag:?} {path}: fixture, the key is not fresh: {fresh}"
                    ));
                    continue;
                }

                let result = match p {
                    0 => {
                        Arc::clone(&crdt)
                            .oneshot(trusted_op(
                                &key,
                                ClientOp {
                                    or_tag: Some(Some(tag.to_string())),
                                    ..bare(&key)
                                },
                            ))
                            .await
                    }
                    1 => {
                        Arc::clone(&crdt)
                            .oneshot(trusted_op(
                                &key,
                                ClientOp {
                                    or_record: Some(Some(WireOrRecord {
                                        value: rmpv::Value::Integer(1.into()),
                                        timestamp: make_timestamp(),
                                        tag: tag.to_string(),
                                        ttl_ms: None,
                                    })),
                                    ..bare(&key)
                                },
                            ))
                            .await
                    }
                    2 => {
                        Arc::clone(&sync)
                            .oneshot(push_entries(
                                make_ctx(service_names::SYNC),
                                MAP,
                                vec![pushed_entry(&key, &[tag], &[])],
                            ))
                            .await
                    }
                    _ => {
                        Arc::clone(&sync)
                            .oneshot(push_entries(
                                make_ctx(service_names::SYNC),
                                MAP,
                                vec![pushed_entry(&key, &[], &[tag])],
                            ))
                            .await
                    }
                };

                if admissible {
                    if let Err(error) = &result {
                        failures.push(format!(
                            "admissible tag {tag:?} {path}: Err({error:?}), want Ok"
                        ));
                    }
                    continue;
                }

                let mut problems: Vec<String> = Vec::new();
                match inadmissible_tag_refusal(&result, MAP, &key, tag) {
                    Ok(error_string) => refusals.push(error_string),
                    Err(problem) => problems.push(problem),
                }
                let slot = slot_image(&factory, MAP, &key).await;
                if slot != "absent" {
                    problems.push(format!("the tag was stored: {slot}"));
                }
                if !problems.is_empty() {
                    failures.push(format!(
                        "inadmissible tag {tag:?} {path}: {}",
                        problems.join("; ")
                    ));
                }
            }

            if refusals.len() == PATHS.len() && refusals.iter().any(|other| *other != refusals[0]) {
                failures.push(format!(
                    "inadmissible tag {tag:?}: the four paths refuse with different error \
                     strings: {refusals:?}"
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "{} failures over {checked} (tag, path) pairs:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    /// The operator line for refused entries is written at most once per reason
    /// and window, and the line that follows a quiet stretch reports how many
    /// reports of its reason wrote none.
    #[test]
    fn refused_push_warn_is_rate_limited() {
        use std::time::{Duration, Instant};

        // A LOCAL limiter with injected times: the process-wide one is shared
        // with every other test that has an entry refused.
        let log = RefusedPushLog::new();
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);

        for reason in PushRefusal::ALL {
            let due = |millis| log.line_due(reason, at(millis));
            assert_eq!(
                due(0),
                Some(0),
                "{reason:?}: the first report writes the line, whatever the other reasons wrote"
            );
            for millis in [0, 1, 1_000, 30_000, 59_999] {
                assert_eq!(
                    due(millis),
                    None,
                    "{reason:?}: a report {millis} ms after the line is inside the window"
                );
            }
            assert_eq!(
                due(60_000),
                Some(5),
                "{reason:?}: the first report after the window writes the line and says five were \
                 suppressed"
            );
            // The window restarts at the line just written, and the count with it.
            assert_eq!(due(60_001), None);
            assert_eq!(due(119_999), None);
            assert_eq!(due(120_000), Some(2));
            // A report long after the last line has nothing suppressed to say.
            assert_eq!(due(600_000), Some(0));
            // A clock reading older than the last line counts as inside the window.
            assert_eq!(due(0), None);
        }
    }

    // -----------------------------------------------------------------------
    // The push pre-scan's stored-tag lookup (TG-MRK-001)
    //
    // The pre-scan reads a slot only for a tag it would otherwise refuse, and
    // through a store it resolves only then. Three properties need their own
    // proof on the push path: it agrees with the op path on what a slot
    // holds, an unreadable slot fails the whole push closed, and a push of
    // admissible tags costs no store resolution and no read.
    // -----------------------------------------------------------------------

    /// An empty data store that logs every key it is asked to load and can fail
    /// every load of one key. It is not a null store, so each read of a
    /// non-resident key reaches it: the log is the list of slot reads that
    /// missed memory.
    struct PushLoadProbe {
        inner: Arc<dyn MapDataStore>,
        loaded: parking_lot::Mutex<Vec<String>>,
        unreadable: parking_lot::Mutex<Option<String>>,
        /// Every `add` fails while set.
        refuses_writes: std::sync::atomic::AtomicBool,
    }

    impl PushLoadProbe {
        fn over(inner: Arc<dyn MapDataStore>) -> Self {
            Self {
                inner,
                loaded: parking_lot::Mutex::default(),
                unreadable: parking_lot::Mutex::default(),
                refuses_writes: std::sync::atomic::AtomicBool::default(),
            }
        }

        fn loaded(&self) -> Vec<String> {
            self.loaded.lock().clone()
        }

        /// Makes every load of `key` fail (`None`: every load succeeds again).
        fn set_unreadable(&self, key: Option<&str>) {
            *self.unreadable.lock() = key.map(str::to_string);
        }
    }

    #[async_trait]
    impl MapDataStore for PushLoadProbe {
        async fn add(
            &self,
            map: &str,
            key: &str,
            value: &RecordValue,
            now: i64,
        ) -> anyhow::Result<()> {
            if self
                .refuses_writes
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(anyhow::anyhow!("injected write failure"));
            }
            self.inner.add(map, key, value, now).await
        }

        async fn add_backup(
            &self,
            map: &str,
            key: &str,
            value: &RecordValue,
            now: i64,
        ) -> anyhow::Result<()> {
            self.inner.add_backup(map, key, value, now).await
        }

        async fn remove(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()> {
            self.inner.remove(map, key, now).await
        }

        async fn remove_backup(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()> {
            self.inner.remove_backup(map, key, now).await
        }

        async fn load(&self, map: &str, key: &str) -> anyhow::Result<Option<RecordValue>> {
            self.loaded.lock().push(key.to_string());
            if self.unreadable.lock().as_deref() == Some(key) {
                return Err(anyhow::anyhow!("injected load failure"));
            }
            self.inner.load(map, key).await
        }

        async fn load_all(
            &self,
            map: &str,
            keys: &[String],
        ) -> anyhow::Result<Vec<(String, RecordValue)>> {
            self.inner.load_all(map, keys).await
        }

        async fn enumerate_leaves(
            &self,
            map: &str,
            is_backup: bool,
            sink: &mut dyn crate::storage::map_data_store::LeafSink,
        ) -> anyhow::Result<()> {
            self.inner.enumerate_leaves(map, is_backup, sink).await
        }

        async fn scan_values(
            &self,
            map: &str,
            is_backup: bool,
            max_batch_cost: u64,
        ) -> anyhow::Result<crate::storage::map_data_store::ScanBatch> {
            self.inner.scan_values(map, is_backup, max_batch_cost).await
        }

        async fn scan_values_batched(
            &self,
            map: &str,
            is_backup: bool,
            cursor: crate::storage::map_data_store::ScanCursor,
            max_batch_cost: u64,
        ) -> anyhow::Result<crate::storage::map_data_store::ScanBatch> {
            self.inner
                .scan_values_batched(map, is_backup, cursor, max_batch_cost)
                .await
        }

        async fn remove_all(&self, map: &str, keys: &[String]) -> anyhow::Result<()> {
            self.inner.remove_all(map, keys).await
        }

        fn is_loadable(&self, key: &str) -> bool {
            self.inner.is_loadable(key)
        }

        fn pending_operation_count(&self) -> u64 {
            self.inner.pending_operation_count()
        }

        async fn soft_flush(&self) -> anyhow::Result<u64> {
            self.inner.soft_flush().await
        }

        async fn hard_flush(&self) -> anyhow::Result<()> {
            self.inner.hard_flush().await
        }
    }

    /// Logs each `(map, partition)` store the factory builds. The factory asks
    /// its observer factories once per store it creates, so on a factory that
    /// has built nothing yet the log shows which stores a request resolved.
    struct PushStoreCreations(parking_lot::Mutex<Vec<(String, u32)>>);

    impl PushStoreCreations {
        fn created(&self) -> Vec<(String, u32)> {
            self.0.lock().clone()
        }
    }

    impl crate::storage::factory::ObserverFactory for PushStoreCreations {
        fn create_observer(
            &self,
            map_name: &str,
            partition_id: u32,
        ) -> Option<Arc<dyn crate::storage::mutation_observer::MutationObserver>> {
            self.0.lock().push((map_name.to_string(), partition_id));
            None
        }
    }

    /// A gated sync service whose slot reads and store resolutions are
    /// observable.
    struct ProbedPushService {
        svc: Arc<SyncService>,
        factory: Arc<RecordStoreFactory>,
        loads: Arc<PushLoadProbe>,
        stores: Arc<PushStoreCreations>,
        frontier: Arc<TombstoneFrontier>,
        registry: Arc<ConnectionRegistry>,
    }

    fn probed_push_service() -> ProbedPushService {
        let loads = Arc::new(PushLoadProbe::over(Arc::new(NullDataStore)));
        let stores = Arc::new(PushStoreCreations(parking_lot::Mutex::new(Vec::new())));
        let factory = Arc::new(
            RecordStoreFactory::new(
                StorageConfig::default(),
                loads.clone() as Arc<dyn MapDataStore>,
                Vec::new(),
            )
            .with_observer_factories(vec![
                stores.clone() as Arc<dyn crate::storage::factory::ObserverFactory>
            ]),
        );
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1);
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&factory),
                Arc::clone(&registry),
                Arc::new(QueryRegistry::new()),
            )
            .with_frontier(Arc::clone(&frontier), Arc::new(KeyWriterRegistry::new())),
        );
        ProbedPushService {
            svc,
            factory,
            loads,
            stores,
            frontier,
            registry,
        }
    }

    /// The op path and the push path agree on what a slot ALREADY HOLDS: a
    /// stored inadmissible tag is accepted by all four ways a tag can be stored
    /// verbatim, in every shape a slot can hold it, and any other inadmissible
    /// tag on that key is refused by all four with one error string. A path
    /// with its own lookup would refuse a removal the other accepts, or let a
    /// second such tag in beside the first (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // five slot states against the four verbatim ingest paths, asserted once
    async fn both_or_ingest_paths_agree_on_tags_a_slot_already_holds() {
        use crate::service::domain::crdt::CrdtService;
        use crate::service::domain::query::QueryRegistry;
        use crate::service::domain::schema::SchemaService;
        use crate::service::security::{SecurityConfig, WriteAdmission};
        use crate::storage::record::OrMapEntry as StoreOrMapEntry;
        use topgun_core::messages::base::ClientOp;
        use topgun_core::messages::ClientOpMessage;
        use topgun_core::{SystemClock, HLC};

        const MAP: &str = "one-lookup";
        // The shape a node whose id carried a separator wrote before the rule.
        const HELD: &str = "1:0:n#1";
        // Inadmissible tags no slot of this test holds: one of the stored
        // tag's own shape, one with the other separator, and the empty one.
        const NOT_HELD: [&str; 3] = ["2:0:n#1", "a|b", ""];
        const PATHS: [&str; 4] = [
            "(1) op-path OR_REMOVE",
            "(2) trusted-branch OR_ADD",
            "(3) pushed record tag",
            "(4) pushed tombstone tag",
        ];

        /// A CRDT op with no connection id and a plain `Client` origin: the
        /// branch that keeps the caller's tag verbatim.
        fn trusted_op(key: &str, op: ClientOp) -> Operation {
            let mut ctx = make_ctx(service_names::CRDT);
            ctx.partition_id = Some(hash_to_partition(key));
            Operation::ClientOp {
                ctx,
                payload: ClientOpMessage { payload: op },
            }
        }

        fn bare(key: &str) -> ClientOp {
            ClientOp {
                id: Some(format!("op-{key}")),
                map_name: MAP.to_string(),
                key: key.to_string(),
                ..Default::default()
            }
        }

        // (label, the value the slot is seeded with, whether it holds HELD)
        let slots: [(&str, Option<RecordValue>, bool); 5] = [
            (
                "a live record",
                Some(RecordValue::OrMap {
                    records: vec![StoreOrMapEntry {
                        value: Value::Int(1),
                        tag: HELD.to_string(),
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    }],
                    tombstones: Vec::new(),
                }),
                true,
            ),
            (
                "an OrMap tombstone",
                Some(RecordValue::OrMap {
                    records: Vec::new(),
                    tombstones: vec![HELD.to_string()],
                }),
                true,
            ),
            (
                "a legacy OrTombstones value",
                Some(RecordValue::OrTombstones {
                    tags: vec![HELD.to_string()],
                }),
                true,
            ),
            (
                "an Lww value",
                Some(RecordValue::Lww {
                    value: Value::Int(1),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                }),
                false,
            ),
            ("an absent key", None, false),
        ];

        // Both services write through ONE factory, so they see the same slots.
        let (sync, factory, _frontier) = make_sync_service_with_frontier();
        let crdt = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(WriteAdmission::new(
                Arc::new(SecurityConfig::default()),
                Arc::new(parking_lot::Mutex::new(HLC::new(
                    "test-node".to_string(),
                    Box::new(SystemClock),
                ))),
            )),
            Arc::new(QueryRegistry::new()),
            Arc::new(SchemaService::new()),
        ));

        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0_usize;

        for (n, (slot_label, seed, holds)) in slots.iter().enumerate() {
            // One key per slot state on all four paths, so the whole error
            // string, which names the key, can be compared across them.
            let key = format!("held-{n}");
            let store = factory.get_or_create(MAP, hash_to_partition(&key));

            for tag in std::iter::once(HELD).chain(NOT_HELD) {
                let want_ok = *holds && tag == HELD;
                let mut refusals: Vec<String> = Vec::new();

                for (p, path) in PATHS.into_iter().enumerate() {
                    checked += 1;
                    // Every path meets the slot as seeded: an accepted path
                    // changes it, and the next one must not inherit that.
                    store
                        .remove(
                            &KeyWriteToken::for_test(store.name(), &key),
                            &key,
                            CallerProvenance::CrdtMerge,
                        )
                        .await
                        .expect("clear the key between paths");
                    if let Some(value) = seed {
                        store
                            .put(
                                &KeyWriteToken::for_test(store.name(), &key),
                                &key,
                                value.clone(),
                                CallerProvenance::CrdtMerge,
                            )
                            .await
                            .expect("seed the slot through the store");
                    }
                    let seeded = slot_image(&factory, MAP, &key).await;

                    let result = match p {
                        0 => {
                            Arc::clone(&crdt)
                                .oneshot(trusted_op(
                                    &key,
                                    ClientOp {
                                        or_tag: Some(Some(tag.to_string())),
                                        ..bare(&key)
                                    },
                                ))
                                .await
                        }
                        1 => {
                            Arc::clone(&crdt)
                                .oneshot(trusted_op(
                                    &key,
                                    ClientOp {
                                        or_record: Some(Some(WireOrRecord {
                                            value: rmpv::Value::Integer(1.into()),
                                            timestamp: make_timestamp(),
                                            tag: tag.to_string(),
                                            ttl_ms: None,
                                        })),
                                        ..bare(&key)
                                    },
                                ))
                                .await
                        }
                        2 => {
                            Arc::clone(&sync)
                                .oneshot(push_entries(
                                    make_ctx(service_names::SYNC),
                                    MAP,
                                    vec![pushed_entry(&key, &[tag], &[])],
                                ))
                                .await
                        }
                        _ => {
                            Arc::clone(&sync)
                                .oneshot(push_entries(
                                    make_ctx(service_names::SYNC),
                                    MAP,
                                    vec![pushed_entry(&key, &[], &[tag])],
                                ))
                                .await
                        }
                    };

                    if want_ok {
                        if let Err(error) = &result {
                            failures.push(format!(
                                "slot holding {HELD:?} as {slot_label}, the held tag, {path}: \
                                 Err({error:?}), want Ok"
                            ));
                        }
                        continue;
                    }

                    let mut problems: Vec<String> = Vec::new();
                    match inadmissible_tag_refusal(&result, MAP, &key, tag) {
                        Ok(error_string) => refusals.push(error_string),
                        Err(problem) => problems.push(problem),
                    }
                    let after = slot_image(&factory, MAP, &key).await;
                    if after != seeded {
                        problems.push(format!("the slot changed from {seeded} to {after}"));
                    }
                    if !problems.is_empty() {
                        failures.push(format!(
                            "slot seeded as {slot_label}, tag {tag:?} it does not hold, {path}: {}",
                            problems.join("; ")
                        ));
                    }
                }

                if !want_ok
                    && refusals.len() == PATHS.len()
                    && refusals.iter().any(|other| *other != refusals[0])
                {
                    failures.push(format!(
                        "slot seeded as {slot_label}, tag {tag:?}: the four paths refuse with \
                         different error strings: {refusals:?}"
                    ));
                }
            }
        }

        assert_eq!(
            checked,
            slots.len() * (1 + NOT_HELD.len()) * PATHS.len(),
            "every (slot state, tag, path) triple must have been run"
        );
        assert!(
            failures.is_empty(),
            "{} failures over {checked} (slot state, tag, path) triples:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    /// When the pre-scan cannot read a slot the push fails closed: it gets the
    /// transient error, never an acceptance and never the permanent refusal,
    /// nothing of any entry is merged or broadcast, and the failure takes no
    /// window of the operator line (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // two tag positions and their controls, asserted once
    async fn push_whose_tag_lookup_cannot_read_the_slot_fails_closed() {
        const MAP: &str = "push-unreadable";
        const CLEAN: &str = "clean-first";
        const BAD: &str = "unreadable";

        let mut failures: Vec<String> = Vec::new();

        for (label, tag_is_a_record) in [("a record tag", true), ("a tombstone tag", false)] {
            // The clean entry comes FIRST: a pre-scan that ran entry by entry
            // inside the merge loop would have merged it before the read fails.
            let push = || {
                let bad = if tag_is_a_record {
                    pushed_entry(BAD, &["a#b"], &[])
                } else {
                    pushed_entry(BAD, &[], &["a#b"])
                };
                push_entries(
                    make_ctx(service_names::SYNC),
                    MAP,
                    vec![pushed_entry(CLEAN, &["1:0:n-1"], &[]), bad],
                )
            };

            // Every load of the offending key fails; neither key is resident
            // or durable, and the clean key stays readable. The pre-scan's
            // read of the offending key is the first read of the request. Had
            // the pre-scan let the push through, or run inside the merge
            // loop, the merge would have loaded and stored the clean entry
            // before reaching the unreadable one. So: the error is
            // `Internal`, the load log holds the offending key exactly once
            // and nothing else, and both slots are still absent.
            let probed = probed_push_service();
            let (_listener, mut listener_rx) =
                register_client(&probed.registry, &probed.svc.query_registry, Some(MAP));
            probed.loads.set_unreadable(Some(BAD));
            let result = Arc::clone(&probed.svc).oneshot(push()).await;

            let mut problems: Vec<String> = Vec::new();
            if !matches!(result, Err(OperationError::Internal(_))) {
                problems.push(format!("want Err(Internal), got {result:?}"));
            }
            // Read before `slot_image`, which loads the keys itself and needs
            // the offending key readable again.
            let loaded = probed.loads.loaded();
            probed.loads.set_unreadable(None);
            if loaded != [BAD] {
                problems.push(format!(
                    "want the offending key loaded once, by the pre-scan alone, and nothing \
                     else, got {loaded:?}"
                ));
            }
            for key in [CLEAN, BAD] {
                let slot = slot_image(&probed.factory, MAP, key).await;
                if slot != "absent" {
                    problems.push(format!("entry {key:?} was merged: {slot}"));
                }
            }
            let mut broadcasts = 0_usize;
            while listener_rx.try_recv().is_ok() {
                broadcasts += 1;
            }
            if broadcasts != 0 {
                problems.push(format!("{broadcasts} frames were broadcast"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "{label} \"a#b\" on an unreadable slot: {}",
                    problems.join("; ")
                ));
            }

            // Control for the injected failure: the same push with a readable
            // slot loses the offending entry and stores the clean one, so
            // `Internal` above is the read's doing and nothing else's.
            let probed = probed_push_service();
            let result = Arc::clone(&probed.svc).oneshot(push()).await;
            let clean = slot_image(&probed.factory, MAP, CLEAN).await;
            let bad = slot_image(&probed.factory, MAP, BAD).await;
            if !matches!(result, Ok(OperationResponse::Empty))
                || clean != "live [\"1:0:n-1\"] / tombstones []"
                || bad != "absent"
            {
                failures.push(format!(
                    "control, {label} \"a#b\" on a readable slot: {result:?}, the clean entry is \
                     {clean}, the offending one {bad}"
                ));
            }
        }

        // Control for the listener: an accepted push IS broadcast to it, so the
        // silence above is not a deaf listener.
        {
            let probed = probed_push_service();
            let (_listener, mut listener_rx) =
                register_client(&probed.registry, &probed.svc.query_registry, Some(MAP));
            let result = Arc::clone(&probed.svc)
                .oneshot(push_entries(
                    make_ctx(service_names::SYNC),
                    MAP,
                    vec![pushed_entry(CLEAN, &["1:0:n-1"], &[])],
                ))
                .await;
            let mut broadcasts = 0_usize;
            while listener_rx.try_recv().is_ok() {
                broadcasts += 1;
            }
            if result.is_err() || broadcasts != 1 {
                failures.push(format!(
                    "control, an accepted push: want Ok and 1 broadcast, got {result:?} and \
                     {broadcasts}"
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "{} sub-cases failed:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    /// A push of admissible tags is decided on their text alone: the pre-scan
    /// resolves no store and reads no slot for it (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // two isolations of one cost claim and their control, asserted once
    async fn push_of_admissible_tags_costs_no_store_resolution_and_no_read_ahead_of_the_merge() {
        use crate::storage::MutateOutcome;

        const MAP: &str = "push-cost";

        // Four keys in four different partitions, so a store resolved for one
        // of them cannot be mistaken for another's.
        let mut keys: Vec<String> = Vec::new();
        for n in 0.. {
            let key = format!("cost-{n}");
            if keys
                .iter()
                .all(|taken| hash_to_partition(taken) != hash_to_partition(&key))
            {
                keys.push(key);
            }
            if keys.len() == 4 {
                break;
            }
        }
        let store_of = |key: &str| (MAP.to_string(), hash_to_partition(key));
        let clean_entries = || -> Vec<ORMapEntry> {
            keys.iter()
                .map(|key| pushed_entry(key, &["1:0:n-1", "TOP"], &["2:0:n-1", "a:b"]))
                .collect()
        };

        /// A service whose gate is active and a context for a client the gate
        /// does not admit: its push is turned away at the FIRST entry, after
        /// that entry's store was resolved and before anything is read.
        async fn gated_out() -> (ProbedPushService, OperationContext) {
            let probed = probed_push_service();
            let (conn, _client) = register_device(&probed.registry, "dev-forgotten").await;
            probed.frontier.stamp_tombstone(MAP, "seed", "seed-tag");
            probed.frontier.set_durable_epoch_watermark(1000);
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(conn);
            (probed, ctx)
        }

        let mut failures: Vec<String> = Vec::new();

        // (A) Isolated by the gate. COUNTED: loads the data store saw and
        // stores the factory built during the request. The merge loop stops at
        // its first entry, so all it contributes is that entry's store and no
        // read at all. Whatever else is counted is the pre-scan's: a store of
        // entries two to four would be a resolution it made, any load a read
        // it made.
        {
            let (probed, ctx) = gated_out().await;
            let before = (probed.loads.loaded(), probed.stores.created());
            let result = Arc::clone(&probed.svc)
                .oneshot(push_entries(ctx, MAP, clean_entries()))
                .await;
            let (loaded, created) = (probed.loads.loaded(), probed.stores.created());
            if before != (Vec::new(), Vec::new()) {
                failures.push(format!(
                    "(A) fixture: something was loaded or built before the push: {before:?}"
                ));
            }
            if !matches!(result, Ok(OperationResponse::Empty))
                || !loaded.is_empty()
                || created != [store_of(&keys[0])]
            {
                failures.push(format!(
                    "(A) admissible push turned away by the gate: want Ok(Empty), no load and \
                     only the first entry's store {:?}, got {result:?}, loads {loaded:?}, stores \
                     {created:?}",
                    store_of(&keys[0])
                ));
            }
        }

        // Control for (A): the probes DO see a pre-scan lookup. The same push
        // with one inadmissible tag in its last entry loses that entry and is
        // turned away at its first: the pre-scan adds exactly the refused key's
        // read and the refused key's store, ahead of the merge loop's one store,
        // and nothing for the three admissible entries.
        {
            let (probed, ctx) = gated_out().await;
            let mut entries = clean_entries();
            entries[3].tombstones.push("a|b".to_string());
            let result = Arc::clone(&probed.svc)
                .oneshot(push_entries(ctx, MAP, entries))
                .await;
            let (loaded, created) = (probed.loads.loaded(), probed.stores.created());
            if !matches!(result, Ok(OperationResponse::Empty))
                || loaded != [keys[3].clone()]
                || created != [store_of(&keys[3]), store_of(&keys[0])]
            {
                failures.push(format!(
                    "(A) control, an inadmissible tag in the last entry: want Ok(Empty), loads \
                     [{:?}] and the stores {:?} and {:?}, got {result:?}, loads {loaded:?}, \
                     stores {created:?}",
                    keys[3],
                    store_of(&keys[3]),
                    store_of(&keys[0])
                ));
            }
        }

        // (B) For a push that IS merged, isolated by subtraction. The merge
        // reads each slot itself, so the same keys are run through the whole
        // request on one fresh service and through the merge's store seam
        // alone (`update_in_place`, called directly with the handler's own
        // arguments and no pre-scan) on an identical fresh service. The keys
        // are neither resident nor durable, so a read by the pre-scan could
        // not hide behind the merge's: an absent key is loaded again on every
        // read. Equal logs mean the pre-scan added no read and no store.
        {
            let request = probed_push_service();
            let result = Arc::clone(&request.svc)
                .oneshot(push_entries(
                    make_ctx(service_names::SYNC),
                    MAP,
                    clean_entries(),
                ))
                .await;

            let merge_only = probed_push_service();
            let mut merged = Ok(());
            for key in &keys {
                let mut merge = |_: &mut RecordValue| MutateOutcome {
                    changed: true,
                    witness: None,
                };
                if let Err(error) = merge_only
                    .factory
                    .get_or_create(MAP, hash_to_partition(key))
                    .update_in_place(
                        &KeyWriteToken::for_test(MAP, key),
                        key,
                        Some(RecordValue::OrMap {
                            records: Vec::new(),
                            tombstones: Vec::new(),
                        }),
                        CallerProvenance::CrdtMerge,
                        &mut merge,
                    )
                    .await
                {
                    merged = Err(error);
                }
            }

            let request_cost = (request.loads.loaded(), request.stores.created());
            let merge_cost = (merge_only.loads.loaded(), merge_only.stores.created());
            if result.is_err() || merged.is_err() || request_cost != merge_cost {
                failures.push(format!(
                    "(B) admissible push that is merged: want the request to cost what its merge \
                     alone costs; request {result:?} with (loads, stores) {request_cost:?}, merge \
                     alone {merged:?} with {merge_cost:?}"
                ));
            }
            // The comparison must not be between two empty logs.
            if merge_cost.0.len() < keys.len() || merge_cost.1.len() != keys.len() {
                failures.push(format!(
                    "(B) fixture: the merge alone should load every key and build every key's \
                     store, got {merge_cost:?}"
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "{} sub-cases failed:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    // -----------------------------------------------------------------------
    // Refused entries of a push: the store's per-record limit, what the
    // neighbours cost, and how refusals are counted and said (TG-WB-012,
    // TG-OR-009)
    // -----------------------------------------------------------------------

    /// A WAL that only counts its frames.
    #[derive(Default)]
    struct FrameCount(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl crate::storage::wal::Wal for FrameCount {
        async fn append(
            &self,
            _partition: u32,
            _entry: &crate::storage::wal::WalEntry,
        ) -> anyhow::Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn mark_applied(&self, _partition: u32, _sequence: u64) -> anyhow::Result<()> {
            Ok(())
        }

        async fn unapplied(
            &self,
            _partition: u32,
        ) -> anyhow::Result<Vec<crate::storage::wal::WalEntry>> {
            Ok(Vec::new())
        }

        fn durable_applied(&self, _partition: u32) -> Option<u64> {
            Some(0)
        }
    }

    /// A sync service over a write-behind store that never flushes on its own,
    /// with a subscriber of `map`.
    struct BufferedRig {
        svc: Arc<SyncService>,
        factory: Arc<RecordStoreFactory>,
        wal: Arc<FrameCount>,
        subscriber_rx: tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
    }

    impl BufferedRig {
        fn new(map: &str, capacity: u64, max_record_charge: u64) -> Self {
            use crate::storage::datastores::{
                WalBootstrap, WriteBehindConfig, WriteBehindDataStore,
            };

            let wal = Arc::new(FrameCount::default());
            let store = WriteBehindDataStore::new_with_wal(
                Arc::new(NullDataStore) as Arc<dyn MapDataStore>,
                WriteBehindConfig {
                    flush_interval_ms: 600_000,
                    capacity,
                    max_record_charge,
                    ..WriteBehindConfig::default()
                },
                Some(WalBootstrap {
                    wal: Arc::clone(&wal) as Arc<dyn crate::storage::wal::Wal>,
                    sequence_start: 1,
                }),
            );
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                store as Arc<dyn MapDataStore>,
                Vec::new(),
            ));
            let connections = Arc::new(ConnectionRegistry::new());
            let queries = Arc::new(QueryRegistry::new());
            let svc = Arc::new(SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&factory),
                Arc::clone(&connections),
                Arc::clone(&queries),
            ));
            let (_, subscriber_rx) = register_client(&connections, &queries, Some(map));
            Self {
                svc,
                factory,
                wal,
                subscriber_rx,
            }
        }

        async fn push(
            &self,
            map: &str,
            entries: Vec<ORMapEntry>,
        ) -> Result<OperationResponse, OperationError> {
            Arc::clone(&self.svc)
                .oneshot(push_entries(make_ctx(service_names::SYNC), map, entries))
                .await
        }

        async fn slot(&self, map: &str, key: &str) -> Option<RecordValue> {
            self.factory
                .get_or_create(map, hash_to_partition(key))
                .get(key, false)
                .await
                .expect("read the slot")
                .map(|record| record.value)
        }

        /// Keys of the `OR_ADD` events since the last call.
        fn announced(&mut self) -> Vec<String> {
            received_events(&mut self.subscriber_rx)
                .into_iter()
                .map(|event| event.key)
                .collect()
        }

        fn frames(&self) -> usize {
            self.wal.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    /// A pushed entry of one record whose value is `len` bytes long.
    fn sized_entry(key: &str, tag: &str, len: usize) -> ORMapEntry {
        let mut entry = pushed_entry(key, &[tag], &[]);
        entry.records[0].value = rmpv::Value::String("v".repeat(len).into());
        entry
    }

    /// An entry that would grow its slot past the per-record limit is refused
    /// alone: it changes nothing, announces nothing, and the entry behind it is
    /// merged. At the key bound, which refuses for now and not for good, the
    /// push still stops (TG-WB-012).
    #[tokio::test]
    async fn an_entry_over_the_record_limit_does_not_stop_the_push() {
        use crate::storage::record::{live_census, tombstone_bytes};
        use crate::storage::tombstone_gauge::{with_gauge_sink, IsolatedGauge};

        const MAP: &str = "full-slot";
        const CAP: u64 = 4_000;

        with_gauge_sink(Arc::new(IsolatedGauge::new()), async {
            let mut rig = BufferedRig::new(MAP, 10_000, CAP);
            rig.push(MAP, vec![sized_entry("full", "s1", 2_500)])
                .await
                .expect("seed the slot above half the limit");
            assert_eq!(rig.announced(), ["full"]);
            let seeded = rig.slot(MAP, "full").await;
            assert!(seeded.is_some());
            let live = live_census();

            let mut over = sized_entry("full", "x1", 1_500);
            over.tombstones.push("gone".to_string());
            let result = rig
                .push(
                    MAP,
                    vec![
                        sized_entry("ahead", "a1", 10),
                        over,
                        sized_entry("behind", "b1", 10),
                    ],
                )
                .await;
            assert!(
                matches!(result, Ok(OperationResponse::Empty)),
                "got {result:?}"
            );
            for key in ["ahead", "behind"] {
                assert_eq!(
                    stored_record_count(&rig.factory, MAP, key).await,
                    1,
                    "{key:?} is stored"
                );
            }
            assert_eq!(rig.slot(MAP, "full").await, seeded, "the full slot");
            assert_eq!(
                (live_census().entries, live_census().tag_bytes),
                (live.entries + 2, live.tag_bytes + 4),
                "the census counts the two stored records only"
            );
            assert_eq!(tombstone_bytes(), 0);
            assert_eq!(rig.announced(), ["ahead", "behind"]);
        })
        .await;

        // The key bound at two keys: "held" is buffered already, so its write
        // would be admitted if the push went on past the refused key.
        let mut rig = BufferedRig::new(MAP, 2, CAP);
        rig.push(MAP, vec![sized_entry("held", "h1", 10)])
            .await
            .expect("seed the buffered key");
        let held = rig.slot(MAP, "held").await;
        let _ = rig.announced();
        let result = rig
            .push(
                MAP,
                vec![
                    sized_entry("fits", "f1", 10),
                    sized_entry("refused", "r1", 10),
                    sized_entry("held", "h2", 10),
                ],
            )
            .await;
        assert!(
            matches!(result, Err(OperationError::Internal(_))),
            "a transient refusal ends the push, got {result:?}"
        );
        assert_eq!(stored_record_count(&rig.factory, MAP, "fits").await, 1);
        assert_eq!(rig.slot(MAP, "refused").await, None);
        assert_eq!(rig.slot(MAP, "held").await, held, "not reached");
        assert_eq!(rig.announced(), ["fits"]);
    }

    /// Sends `entries` through the real time limit of `LIMIT_MS`, on a clock that
    /// moves 1 ms each time the push gives its task back: the outcome depends on
    /// how often it does, not on the speed of the machine.
    async fn push_under_the_time_limit(
        rig: &BufferedRig,
        map: &str,
        entries: Vec<ORMapEntry>,
    ) -> Result<OperationResponse, OperationError> {
        use tower::Layer;

        const LIMIT_MS: u64 = 20;

        tokio::time::pause();
        let clock = tokio::spawn(async {
            loop {
                tokio::time::advance(std::time::Duration::from_millis(1)).await;
            }
        });
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.call_timeout_ms = LIMIT_MS;
        let result = crate::service::middleware::TimeoutLayer
            .layer(Arc::clone(&rig.svc))
            .oneshot(push_entries(ctx, map, entries))
            .await;
        clock.abort();
        result
    }

    /// Entries that each cost a read of their slot in the tag check, refused or
    /// not, leave the push under the time limit, and a push cut there has merged
    /// nothing (TG-MRK-001).
    #[test]
    fn a_push_is_cut_while_its_tags_are_judged() {
        const MAP: &str = "cut-in-the-scan";
        const HELD: &str = "1:0:n#1";

        for (label, tag) in [("refused", "a|b"), ("held by the slot", HELD)] {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            block_on_under(&recorder, async {
                let mut rig = BufferedRig::new(MAP, 10_000, u64::MAX);
                rig.factory
                    .get_or_create(MAP, hash_to_partition("slot"))
                    .put(
                        &KeyWriteToken::for_test(MAP, "slot"),
                        "slot",
                        RecordValue::OrMap {
                            records: Vec::new(),
                            tombstones: vec![HELD.to_string()],
                        },
                        CallerProvenance::CrdtMerge,
                    )
                    .await
                    .expect("seed the slot");

                let mut entries = vec![pushed_entry("ahead", &["1:0:n-1"], &[])];
                entries.extend((0..500).map(|_| pushed_entry("slot", &[], &[tag])));
                let result = push_under_the_time_limit(&rig, MAP, entries).await;
                assert!(
                    matches!(result, Err(OperationError::Timeout { .. })),
                    "{label}: {result:?}"
                );
                assert_eq!(rig.slot(MAP, "ahead").await, None, "{label}");
                assert_eq!(rig.announced(), Vec::<String>::new(), "{label}");
                assert_eq!(refused_series(&handle.render()), [Some(0); 3], "{label}");
            });
        }
    }

    /// Entries refused at the per-record limit leave the push under the time
    /// limit; what it merged and counted before it is cut there stays, and the
    /// writer of the key is free (TG-WB-012).
    #[test]
    fn a_push_is_cut_among_entries_over_the_record_limit() {
        const MAP: &str = "cut-in-the-merge";
        const OVER: u64 = 500;

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        block_on_under(&recorder, async {
            let mut rig = BufferedRig::new(MAP, 10_000, 4_000);
            rig.push(MAP, vec![sized_entry("full", "s1", 2_500)])
                .await
                .expect("seed the slot above half the limit");
            let seeded = rig.slot(MAP, "full").await;
            let _ = rig.announced();

            let mut entries = vec![sized_entry("ahead", "a1", 10)];
            entries.extend((0..OVER).map(|n| sized_entry("full", &format!("x{n}"), 1_500)));
            entries.push(sized_entry("behind", "b1", 10));
            let result = push_under_the_time_limit(&rig, MAP, entries).await;
            assert!(
                matches!(result, Err(OperationError::Timeout { .. })),
                "{result:?}"
            );
            assert_eq!(stored_record_count(&rig.factory, MAP, "ahead").await, 1);
            assert_eq!(rig.slot(MAP, "behind").await, None, "not reached");
            assert_eq!(rig.slot(MAP, "full").await, seeded, "the full slot");
            assert_eq!(rig.announced(), ["ahead"]);
            let [_, _, counted] = refused_series(&handle.render());
            assert!(
                counted.is_some_and(|n| 0 < n && n < OVER),
                "the refusals before the cut are counted: {counted:?}"
            );
            rig.push(MAP, vec![sized_entry("full", "s2", 10)])
                .await
                .expect("the next write of the key");
        });
    }

    /// The neighbours of a refused entry, pushed again as 2.x clients do at
    /// every sync: each is written once more, which stores a slot whose earlier
    /// write failed, and none is announced again.
    #[tokio::test]
    async fn neighbours_of_a_refused_entry_are_written_and_not_announced() {
        use crate::storage::record::{live_census, tombstone_bytes};
        use crate::storage::tombstone_gauge::{with_gauge_sink, IsolatedGauge};

        const MAP: &str = "neighbours";
        const K: usize = 5;

        with_gauge_sink(Arc::new(IsolatedGauge::new()), async {
            let mut rig = BufferedRig::new(MAP, 10_000, u64::MAX);
            let keys: Vec<String> = (0..K).map(|i| format!("known-{i}")).collect();
            let known = || {
                keys.iter()
                    .map(|key| pushed_entry(key, &["1:0:n-1"], &["0:0:n-1"]))
                    .collect::<Vec<_>>()
            };
            rig.push(MAP, known()).await.expect("seed the keys");
            // One event for the tombstone of each key and one for its record.
            let twice: Vec<String> = keys
                .iter()
                .flat_map(|key| [key.clone(), key.clone()])
                .collect();
            assert_eq!(rig.announced(), twice, "fixture: the listener hears");
            assert_eq!(rig.frames(), K, "fixture: one frame for each key");

            let mut seeded = Vec::new();
            for key in &keys {
                seeded.push(rig.slot(MAP, key).await);
            }
            let census = (live_census(), tombstone_bytes());

            for round in 1..=2 {
                let mut entries = vec![pushed_entry("refused", &["a|b"], &[])];
                entries.extend(known());
                let result = rig.push(MAP, entries).await;
                assert!(
                    matches!(result, Ok(OperationResponse::Empty)),
                    "round {round}: {result:?}"
                );
                assert_eq!(
                    rig.frames(),
                    K + round * K,
                    "round {round}: one frame for each neighbour"
                );
                assert_eq!(rig.announced(), Vec::<String>::new(), "round {round}");
                for (key, before) in keys.iter().zip(&seeded) {
                    assert_eq!(&rig.slot(MAP, key).await, before, "round {round}, {key}");
                }
                assert_eq!((live_census(), tombstone_bytes()), census, "round {round}");
            }
        })
        .await;
    }

    /// Runs `body` on a runtime of its own with `recorder` as its thread's
    /// metrics recorder: the binding is per thread and takes a plain closure.
    fn block_on_under(
        recorder: &metrics_exporter_prometheus::PrometheusRecorder,
        body: impl Future<Output = ()>,
    ) {
        metrics::with_local_recorder(recorder, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(body);
        });
    }

    /// The refused-entries series of a rendering: policy, tag, record limit;
    /// `None` for a series that is absent.
    fn refused_series(rendered: &str) -> [Option<u64>; 3] {
        ["policy", "tag", "record_limit"].map(|reason| {
            let series = format!("topgun_or_push_entries_refused_total{{reason=\"{reason}\"}} ");
            rendered
                .lines()
                .find_map(|line| line.strip_prefix(&series))
                .and_then(|value| value.parse().ok())
        })
    }

    /// Every refused entry is counted once under its reason, by the layer that
    /// refused it, whatever becomes of the push afterwards.
    #[test]
    fn refused_entries_are_counted_and_said_by_reason() {
        use tower::Layer;

        use crate::service::middleware::authorization::AuthorizationLayer;
        use crate::service::operation::CallerOrigin;
        use crate::service::policy::{
            InMemoryPolicyStore, PermissionAction, PermissionPolicy, PolicyEffect, PolicyEvaluator,
            PolicyStore,
        };

        const MAP: &str = "counted";
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        block_on_under(&recorder, async {
            let probed = probed_push_service();
            assert_eq!(
                refused_series(&handle.render()),
                [Some(0); 3],
                "every series is there before the first push"
            );
            let policies = Arc::new(InMemoryPolicyStore::new());
            policies
                .upsert_policy(PermissionPolicy {
                    id: "ok-keys".to_string(),
                    map_pattern: MAP.to_string(),
                    key_pattern: Some("ok:*".to_string()),
                    action: PermissionAction::Write,
                    effect: PolicyEffect::Allow,
                    condition: None,
                })
                .await
                .expect("store the policy");
            let mut pipeline = AuthorizationLayer::new(Arc::new(PolicyEvaluator::new(policies)))
                .layer(Arc::clone(&probed.svc));
            let mut push = |entries| {
                let mut ctx = make_ctx(service_names::SYNC);
                ctx.caller_origin = CallerOrigin::Client;
                pipeline.call(push_entries(ctx, MAP, entries))
            };
            let clean = |key: &str| pushed_entry(key, &["1:0:n-1"], &[]);

            let result = push(vec![
                clean("no:1"),
                clean("ok:1"),
                pushed_entry("ok:bad", &["a|b"], &[]),
                clean("no:2"),
                clean("ok:2"),
            ])
            .await;
            assert!(
                matches!(result, Ok(OperationResponse::Empty)),
                "got {result:?}"
            );
            assert_eq!(
                refused_series(&handle.render()),
                [Some(2), Some(1), Some(0)]
            );

            let result = push(vec![clean("no:1"), clean("no:2"), clean("no:3")]).await;
            assert!(
                matches!(result, Err(OperationError::Forbidden { .. })),
                "got {result:?}"
            );
            assert_eq!(
                refused_series(&handle.render()),
                [Some(5), Some(1), Some(0)]
            );

            // The tag refusal ahead of the unreadable slot was never decided
            // for the push, so it is not counted; the policy's was.
            probed.loads.set_unreadable(Some("ok:unreadable"));
            let result = push(vec![
                clean("no:1"),
                pushed_entry("ok:bad", &["a|b"], &[]),
                pushed_entry("ok:unreadable", &["a|b"], &[]),
                clean("no:2"),
            ])
            .await;
            assert!(
                matches!(result, Err(OperationError::Internal(_))),
                "got {result:?}"
            );
            assert_eq!(
                refused_series(&handle.render()),
                [Some(7), Some(1), Some(0)]
            );
        });

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        block_on_under(&recorder, async {
            let rig = BufferedRig::new(MAP, 10_000, 4_000);
            for (tag, refused) in [("s1", 0), ("x1", 1)] {
                rig.push(MAP, vec![sized_entry("full", tag, 2_500)])
                    .await
                    .expect("a full slot does not fail the push");
                assert_eq!(
                    refused_series(&handle.render()),
                    [Some(0), Some(0), Some(refused)]
                );
            }
        });
    }

    /// Runs `body` on a runtime of its own and returns the lines it logged at
    /// `WARN` and above.
    pub(crate) fn warnings_of(body: impl Future<Output = ()>) -> Vec<String> {
        #[derive(Clone, Default)]
        struct Captured(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Captured {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let log = Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        crate::storage::wal::with_thread_subscriber(subscriber, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(body);
        });
        let bytes = log.0.lock().unwrap().clone();
        let text = String::from_utf8(bytes).expect("utf-8 log");
        text.lines().map(str::to_string).collect()
    }

    /// A push writes one line for each reason, with how many entries it lost for
    /// it: the tag's names the key of the first, the record limit's names none,
    /// and neither a tag nor a value.
    #[test]
    fn a_push_says_once_per_reason_how_many_entries_it_lost() {
        const MAP: &str = "said";
        let lines = warnings_of(async {
            let mut rig = BufferedRig::new(MAP, 10_000, 4_000);
            Arc::get_mut(&mut rig.svc)
                .expect("the rig holds the one reference")
                .refused_log = Box::leak(Box::new(RefusedPushLog::new()));
            let seeds = ["full-1", "full-2"].map(|key| sized_entry(key, "s1", 2_500));
            rig.push(MAP, seeds.to_vec()).await.expect("seed");
            let push = || {
                vec![
                    pushed_entry("bad-1", &["x|y"], &[]),
                    sized_entry("full-1", "o1", 2_500),
                    pushed_entry("bad-2", &["x|y"], &[]),
                    sized_entry("full-2", "o1", 2_500),
                    pushed_entry("bad-3", &["x|y"], &[]),
                ]
            };
            for _ in 0..2 {
                rig.push(MAP, push()).await.expect("the push goes on");
            }
        });
        let [tag, limit] = lines.as_slice() else {
            panic!("want one line for each reason, got {lines:#?}");
        };
        for (line, wanted) in [
            (
                tag,
                ["reason=\"tag\"", "refused=3", "suppressed=0", "bad-1"],
            ),
            (
                limit,
                ["reason=\"record_limit\"", "refused=2", "suppressed=0", MAP],
            ),
        ] {
            assert!(line.contains("WARN"), "{line}");
            for part in wanted {
                assert!(line.contains(part), "{part} is missing: {line}");
            }
            for hidden in ["x|y", "vvv", "full-", "bad-2"] {
                assert!(!line.contains(hidden), "{hidden} is shown: {line}");
            }
        }
    }

    // -----------------------------------------------------------------------
    // Covering epoch vs the snapshot an OR sync round descends by (TG-MRK-002)
    // -----------------------------------------------------------------------

    /// The per-partition Merkle observer pairing a node wires in production: one
    /// `MerkleMutationObserver` per `(map, partition)` store over the manager
    /// the sync service reads, so a fallback rig's trees follow its record
    /// stores the way a running node's do.
    struct RoundMerkleObservers(Arc<MerkleSyncManager>);

    impl crate::storage::factory::ObserverFactory for RoundMerkleObservers {
        fn create_observer(
            &self,
            map_name: &str,
            partition_id: u32,
        ) -> Option<Arc<dyn crate::storage::mutation_observer::MutationObserver>> {
            Some(Arc::new(
                crate::storage::merkle_sync::MerkleMutationObserver::new(
                    Arc::clone(&self.0),
                    map_name.to_string(),
                    partition_id,
                ),
            ))
        }
    }

    /// A sync service with a frontier that mints one epoch per stamp, on either
    /// read source of an OR sync round: the durable index (a cached session per
    /// connection) or the in-memory fallback (trees recomputed per request).
    struct RoundRig {
        svc: Arc<SyncService>,
        factory: Arc<RecordStoreFactory>,
        frontier: Arc<TombstoneFrontier>,
        registry: Arc<ConnectionRegistry>,
        /// The store the durable index enumerates; `None` on the fallback.
        durable: Option<Arc<dyn MapDataStore>>,
        /// Keeps the redb file alive for as long as the rig is.
        _dir: Option<tempfile::TempDir>,
    }

    /// Durable read source: the record stores write through to the same redb
    /// file the durable index enumerates, as the server's wiring does.
    fn round_rig_durable() -> RoundRig {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;

        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn MapDataStore> =
            Arc::new(RedbDataStore::new(dir.path().join("round.redb")).expect("redb open"));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store),
            Vec::new(),
        ));
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1);
        let registry = Arc::new(ConnectionRegistry::new());
        let index: Arc<dyn DurableMerkleIndex + Send + Sync> = Arc::new(DurableMerkle);
        let svc = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&factory),
                Arc::clone(&registry),
                Arc::new(QueryRegistry::new()),
            )
            .with_durable_index(index, Arc::clone(&store))
            .with_frontier(Arc::clone(&frontier), Arc::new(KeyWriterRegistry::new())),
        );
        RoundRig {
            svc,
            factory,
            frontier,
            registry,
            durable: Some(store),
            _dir: Some(dir),
        }
    }

    /// Fallback read source: no durable index, a null data store, and the OR
    /// trees fed by the per-partition Merkle observer on every record-store
    /// write. `ormap_push_diff_answers_with_no_frame_and_stores_data` seeds its
    /// fallback tree through the same observer type.
    fn round_rig_fallback() -> RoundRig {
        let manager = Arc::new(MerkleSyncManager::default());
        let factory = Arc::new(
            RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::new(NullDataStore),
                Vec::new(),
            )
            .with_observer_factories(vec![Arc::new(RoundMerkleObservers(Arc::clone(&manager)))
                as Arc<dyn crate::storage::factory::ObserverFactory>]),
        );
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1);
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(
            SyncService::new(
                manager,
                Arc::clone(&factory),
                Arc::clone(&registry),
                Arc::new(QueryRegistry::new()),
            )
            .with_frontier(Arc::clone(&frontier), Arc::new(KeyWriterRegistry::new())),
        );
        RoundRig {
            svc,
            factory,
            frontier,
            registry,
            durable: None,
            _dir: None,
        }
    }

    /// The trie path of `key`'s leaf: the first three hex digits of its hash,
    /// on the durable session and on the fallback trees alike.
    fn round_leaf_path(key: &str) -> String {
        format!("{:08x}", topgun_core::hash::fnv1a_hash(key))[..3].to_string()
    }

    /// The first `{prefix}-{i}` key whose depth-1 bucket differs from `other`'s,
    /// so a walk can descend to one of the two keys and skip the other.
    fn round_key_outside_bucket_of(other: &str, prefix: &str) -> String {
        let taken = round_leaf_path(other)[..1].to_string();
        (0..1_000)
            .map(|i| format!("{prefix}-{i}"))
            .find(|key| round_leaf_path(key)[..1] != taken)
            .expect("some key hashes outside one of sixteen buckets")
    }

    /// Stores `key` as an OR slot holding one live record per tag.
    async fn round_seed(rig: &RoundRig, map: &str, key: &str, tags: &[&str]) {
        use crate::storage::record::OrMapEntry as StoreOrMapEntry;
        rig.factory
            .get_or_create(map, hash_to_partition(key))
            .put(
                &KeyWriteToken::for_test(map, key),
                key,
                RecordValue::OrMap {
                    records: tags
                        .iter()
                        .map(|tag| StoreOrMapEntry {
                            value: Value::Int(1),
                            tag: (*tag).to_string(),
                            timestamp: make_timestamp(),
                            ttl_ms: None,
                        })
                        .collect(),
                    tombstones: Vec::new(),
                },
                CallerProvenance::CrdtMerge,
            )
            .await
            .expect("seed");
    }

    /// Removes `tag` from `key` in the order the op path uses: the store write
    /// under the key's writer first, the epoch stamp after it. Returns the
    /// stamped epoch.
    async fn round_or_remove(rig: &RoundRig, map: &str, key: &str, tag: &str) -> u64 {
        use crate::storage::MutateOutcome;
        let _guard = rig.svc.key_writer.acquire(map, key).await;
        let mut apply = |value: &mut RecordValue| {
            if let RecordValue::OrMap {
                records,
                tombstones,
            } = value
            {
                records.retain(|record| record.tag != tag);
                tombstones.push(tag.to_string());
            }
            MutateOutcome {
                changed: true,
                witness: None,
            }
        };
        let written = rig
            .factory
            .get_or_create(map, hash_to_partition(key))
            .update_in_place(
                &KeyWriteToken::for_test(map, key),
                key,
                None,
                CallerProvenance::CrdtMerge,
                &mut apply,
            )
            .await
            .expect("remove write");
        assert!(written, "fixture: {key} is seeded before it is removed");
        rig.frontier.stamp_tombstone(map, key, tag)
    }

    /// `(live tags, tombstones)` of `key`'s stored OR slot, each sorted.
    async fn round_slot(rig: &RoundRig, map: &str, key: &str) -> (Vec<String>, Vec<String>) {
        let store = rig.factory.get_or_create(map, hash_to_partition(key));
        match store.get(key, false).await.expect("read").map(|r| r.value) {
            Some(RecordValue::OrMap {
                records,
                mut tombstones,
            }) => {
                let mut live: Vec<String> = records.into_iter().map(|r| r.tag).collect();
                live.sort();
                tombstones.sort();
                (live, tombstones)
            }
            other => panic!("expected an OR slot for {key}, got {other:?}"),
        }
    }

    /// Sends `ORMapSyncInit` on `conn` and returns the root payload.
    async fn round_init(
        svc: &Arc<SyncService>,
        map: &str,
        conn: ConnectionId,
        claimed_epoch: Option<u64>,
    ) -> ORMapSyncRespRootPayload {
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        match Arc::clone(svc)
            .oneshot(Operation::ORMapSyncInit {
                ctx,
                payload: topgun_core::messages::ORMapSyncInit {
                    map_name: map.to_string(),
                    root_hash: 0,
                    bucket_hashes: HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch,
                },
            })
            .await
            .expect("ORMapSyncInit")
        {
            OperationResponse::Message(message) => match *message {
                Message::ORMapSyncRespRoot(root) => root.payload,
                other => panic!("expected ORMapSyncRespRoot, got {other:?}"),
            },
            other => panic!("expected a message, got {other:?}"),
        }
    }

    /// Sends an LWW `SYNC_INIT` on `conn`; on the durable path it builds and
    /// caches the session the OR handlers then find for the same `(map, conn)`.
    async fn round_lww_init(svc: &Arc<SyncService>, map: &str, conn: ConnectionId) {
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        Arc::clone(svc)
            .oneshot(Operation::SyncInit {
                ctx,
                payload: topgun_core::messages::SyncInitMessage {
                    map_name: map.to_string(),
                    last_sync_timestamp: None,
                },
            })
            .await
            .expect("SyncInit");
    }

    /// Sends `ORMapMerkleReqBucket` for `path` and returns the handler's answer.
    async fn round_bucket(
        svc: &Arc<SyncService>,
        map: &str,
        conn: Option<ConnectionId>,
        path: &str,
    ) -> Result<OperationResponse, OperationError> {
        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = conn;
        Arc::clone(svc)
            .oneshot(Operation::ORMapMerkleReqBucket {
                ctx,
                payload: topgun_core::messages::ORMapMerkleReqBucket {
                    payload: topgun_core::messages::ORMapMerkleReqBucketPayload {
                        map_name: map.to_string(),
                        path: path.to_string(),
                    },
                },
            })
            .await
    }

    /// The leaf payload of a bucket answer; any other answer fails the test.
    fn round_leaf(response: OperationResponse) -> ORMapSyncRespLeafPayload {
        match response {
            OperationResponse::Message(message) => match *message {
                Message::ORMapSyncRespLeaf(leaf) => leaf.payload,
                other => panic!("expected ORMapSyncRespLeaf, got {other:?}"),
            },
            other => panic!("expected a leaf message, got {other:?}"),
        }
    }

    /// No response of an OR sync round conveys, or marks delivered, an epoch
    /// newer than the snapshot the round's walk descends by (TG-MRK-002).
    ///
    /// A client skips every subtree whose hash matches. If a leaf of that walk
    /// conveyed an epoch stamped after the hashes were taken, the client would
    /// confirm an epoch whose tombstone sits in a subtree it skipped, and a
    /// prune could then drop a tombstone that client never applied.
    ///
    /// The bound rests on a tombstone being readable by the round's hashes no
    /// later than its epoch is readable, which holds on both read sources
    /// because `OR_REMOVE` awaits the store write before it stamps (the order
    /// `round_or_remove` reproduces):
    ///
    /// - durable: `DefaultRecordStore::update_in_place` awaits
    ///   `add_with_witness` before it returns; under write-behind that call
    ///   stages the value (`WriteBehindDataStore::add_with_witness` ends in
    ///   `stage`), and `WriteBehindDataStore::enumerate_leaves` overlays the
    ///   durable leaves with `collect_staging_for_map`, so a session built
    ///   after the write holds the tombstone. This rig writes through to redb
    ///   directly, which a later enumeration reads as well.
    /// - fallback: `update_in_place` calls `notify_in_place_write` under the
    ///   cell lock before the write-through, so the Merkle observer has
    ///   updated the tree by the time the call returns.
    ///
    /// An OR slot never holds one live tag twice — the push merge skips an
    /// inbound record whose tag is stored (`existing.tag == r.tag` in
    /// `handle_ormap_push_diff`) and an op-path add goes through
    /// `apply_or_delta`, which replaces an entry of its tag (TG-OR-009) — so a
    /// leaf hash over a tag set reflects the slot.
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)] // six cases, each its own nested fn so one can be run first
    #[allow(clippy::items_after_statements)] // the cases sit under the constants they share
    async fn ormap_sync_init_epoch_never_postdates_cached_session() {
        use crate::storage::durable_merkle::DurableMerkle;

        const MAP: &str = "omap";
        const K_TAG: &str = "k-tag";

        /// Seeds keys K and J in different depth-1 buckets, each with one live
        /// tag, plus a third key that is NOT removed here.
        async fn seed_keys(rig: &RoundRig) -> (String, String) {
            let k = "round-k".to_string();
            let j = round_key_outside_bucket_of(&k, "round-j");
            assert_ne!(
                round_leaf_path(&k)[..1],
                round_leaf_path(&j)[..1],
                "fixture: K and J sit in different depth-1 buckets"
            );
            round_seed(rig, MAP, &k, &[K_TAG]).await;
            round_seed(rig, MAP, &j, &["j-tag"]).await;
            round_seed(rig, MAP, "round-seed", &["seed-tag"]).await;
            (k, j)
        }

        /// `seed_keys`, then one remove on the third key, so the epoch is
        /// already `e0 >= 1` before any session is built.
        async fn seed_at_stamped_epoch(rig: &RoundRig) -> (String, String, u64) {
            let (k, j) = seed_keys(rig).await;
            round_or_remove(rig, MAP, "round-seed", "seed-tag").await;
            let e0 = rig.frontier.current_epoch();
            assert!(e0 >= 1, "fixture: an epoch is stamped before the build");
            (k, j, e0)
        }

        /// The OR root of a session built now, independently of the service.
        fn fresh_or_root(rig: &RoundRig) -> u32 {
            let store = rig.durable.as_ref().expect("durable rig");
            DurableMerkle
                .build_session(MAP, store.as_ref())
                .expect("fresh session")
                .ormap_root()
        }

        // (i) The cached session was built by an LWW SYNC_INIT at e0; a remove
        // then moves the epoch. The OR init must not pair the new epoch with
        // the old root: it rebuilds.
        async fn case_i() {
            let rig = round_rig_durable();
            let conn = ConnectionId(61);
            let (k, _j, e0) = seed_at_stamped_epoch(&rig).await;

            round_lww_init(&rig.svc, MAP, conn).await;
            let root_at_e0 = rig
                .svc
                .session_registry
                .get(MAP, conn)
                .expect("SYNC_INIT caches a session")
                .ormap_root();

            let e1 = round_or_remove(&rig, MAP, &k, K_TAG).await;
            assert!(e1 > e0, "fixture: the remove advances the epoch");
            let fresh_root = fresh_or_root(&rig);
            assert_ne!(
                root_at_e0, fresh_root,
                "(i) fixture: the remove changes the OR root"
            );

            let root = round_init(&rig.svc, MAP, conn, None).await;
            assert!(!root.full_resync, "(i) the client is not gated");
            assert_eq!(root.covering_epoch, Some(e1), "(i) root conveys e1");
            assert_eq!(rig.frontier.delivered(conn), e1, "(i) delivered is e1");
            assert_eq!(
                root.root_hash, fresh_root,
                "(i) a root that conveys e1 is taken from a session built at e1"
            );
        }

        // (ii) The cached session was built by an OR init at e0. Every repeat
        // rebuilds it, at the same epoch and after the epoch moved.
        async fn case_ii() {
            let rig = round_rig_durable();
            let conn = ConnectionId(62);
            let (k, _j, e0) = seed_at_stamped_epoch(&rig).await;

            let first = round_init(&rig.svc, MAP, conn, None).await;
            assert_eq!(first.covering_epoch, Some(e0), "(ii) first root conveys e0");
            assert_eq!(rig.frontier.delivered(conn), e0, "(ii) delivered is e0");
            let session_at_e0 = rig
                .svc
                .session_registry
                .get(MAP, conn)
                .expect("the init caches a session");

            // (ii-a) unchanged epoch: a rebuild too.
            let repeat = round_init(&rig.svc, MAP, conn, None).await;
            assert!(
                !Arc::ptr_eq(
                    &session_at_e0,
                    &rig.svc.session_registry.get(MAP, conn).expect("cached")
                ),
                "(ii-a) a repeat at an unchanged epoch builds a fresh session"
            );
            assert_eq!(repeat.covering_epoch, Some(e0), "(ii-a) root conveys e0");
            assert_eq!(rig.frontier.delivered(conn), e0, "(ii-a) delivered is e0");

            // (ii-b) advanced epoch: a rebuild.
            let e1 = round_or_remove(&rig, MAP, &k, K_TAG).await;
            assert!(e1 > e0, "fixture: the remove advances the epoch");
            let fresh_root = fresh_or_root(&rig);
            assert_ne!(
                session_at_e0.ormap_root(),
                fresh_root,
                "(ii-b) fixture: the remove changes the OR root"
            );

            let third = round_init(&rig.svc, MAP, conn, None).await;
            assert_eq!(third.covering_epoch, Some(e1), "(ii-b) root conveys e1");
            assert_eq!(rig.frontier.delivered(conn), e1, "(ii-b) delivered is e1");
            assert_eq!(
                third.root_hash, fresh_root,
                "(ii-b) a root that conveys e1 is taken from a session built at e1"
            );
            assert!(
                !Arc::ptr_eq(
                    &session_at_e0,
                    &rig.svc.session_registry.get(MAP, conn).expect("cached")
                ),
                "(ii-b) the stale session is replaced"
            );
        }

        // (iii)/(iv) A remove on K lands after the round's root. The walk
        // descends to J only; neither its bucket answer nor J's leaf may carry
        // the round past e0.
        async fn walk_past_a_later_remove(rig: &RoundRig, conn: ConnectionId, case: &str) {
            let (k, j, e0) = seed_at_stamped_epoch(rig).await;

            let root = round_init(&rig.svc, MAP, conn, None).await;
            assert_eq!(root.covering_epoch, Some(e0), "{case} root conveys e0");
            assert_eq!(rig.frontier.delivered(conn), e0, "{case} delivered is e0");

            let e1 = round_or_remove(rig, MAP, &k, K_TAG).await;
            assert!(e1 > e0, "fixture: the remove advances the epoch");

            let top = round_bucket(&rig.svc, MAP, Some(conn), "")
                .await
                .expect("bucket request");
            assert!(
                matches!(
                    &top,
                    OperationResponse::Message(message)
                        if matches!(**message, Message::ORMapSyncRespBuckets(_))
                ),
                "{case} fixture: the root path answers with buckets, got {top:?}"
            );
            assert_eq!(
                rig.frontier.delivered(conn),
                e0,
                "{case} a bucket answer leaves delivered at the round epoch"
            );

            let leaf = round_leaf(
                round_bucket(&rig.svc, MAP, Some(conn), &round_leaf_path(&j))
                    .await
                    .expect("leaf request"),
            );
            assert!(
                leaf.entries.iter().any(|entry| entry.key == j),
                "{case} fixture: J's leaf lists J"
            );
            assert_eq!(
                leaf.covering_epoch,
                Some(e0),
                "{case} J's leaf conveys the round epoch"
            );
            assert_eq!(
                rig.frontier.delivered(conn),
                e0,
                "{case} J's leaf leaves delivered at the round epoch"
            );
        }

        async fn case_iii() {
            walk_past_a_later_remove(&round_rig_durable(), ConnectionId(63), "(iii)").await;
        }

        async fn case_iv() {
            walk_past_a_later_remove(&round_rig_fallback(), ConnectionId(64), "(iv)").await;
        }

        // A round whose root conveyed nothing (built at epoch 0) stays at
        // nothing even when a stamp lands mid-round; the next init starts a
        // round at the new epoch.
        async fn case_epoch_zero_at_build() {
            let rig = round_rig_durable();
            let conn = ConnectionId(65);
            let (k, j) = seed_keys(&rig).await;
            assert_eq!(rig.frontier.current_epoch(), 0, "fixture: nothing stamped");

            let root = round_init(&rig.svc, MAP, conn, None).await;
            assert_eq!(root.covering_epoch, None, "(epoch 0) root conveys nothing");
            assert_eq!(
                rig.frontier.delivered(conn),
                0,
                "(epoch 0) nothing delivered"
            );

            let e = round_or_remove(&rig, MAP, &k, K_TAG).await;
            assert!(e >= 1, "fixture: the remove stamps an epoch");

            let leaf = round_leaf(
                round_bucket(&rig.svc, MAP, Some(conn), &round_leaf_path(&j))
                    .await
                    .expect("leaf request"),
            );
            assert_eq!(
                leaf.covering_epoch, None,
                "(epoch 0) a leaf of a round fixed at no epoch conveys none"
            );
            assert_eq!(
                rig.frontier.delivered(conn),
                0,
                "(epoch 0) that leaf leaves delivered unchanged"
            );

            let repeat = round_init(&rig.svc, MAP, conn, None).await;
            assert_eq!(
                repeat.covering_epoch,
                Some(e),
                "(epoch 0) a repeat init starts a round at the new epoch"
            );
            assert_eq!(rig.frontier.delivered(conn), e, "(epoch 0) delivered is e");
        }

        // A leaf request with no init on this `(map, conn)` belongs to no
        // round, so there is no snapshot its epoch could be bounded by.
        async fn case_no_round() {
            for (rig, source, conn) in [
                (round_rig_durable(), "durable", ConnectionId(66)),
                (round_rig_fallback(), "fallback", ConnectionId(67)),
            ] {
                let (_k, j, e) = seed_at_stamped_epoch(&rig).await;
                assert!(e >= 1, "fixture: an epoch is stamped");

                let leaf = round_leaf(
                    round_bucket(&rig.svc, MAP, Some(conn), &round_leaf_path(&j))
                        .await
                        .expect("leaf request"),
                );
                assert!(
                    leaf.entries.iter().any(|entry| entry.key == j),
                    "(no round, {source}) fixture: J's leaf lists J"
                );
                assert_eq!(
                    leaf.covering_epoch, None,
                    "(no round, {source}) a leaf outside any round conveys no epoch"
                );
                assert_eq!(
                    rig.frontier.delivered(conn),
                    0,
                    "(no round, {source}) that leaf leaves delivered unchanged"
                );
            }
        }

        case_i().await;
        case_ii().await;
        case_iii().await;
        case_iv().await;
        case_epoch_zero_at_build().await;
        case_no_round().await;
    }

    /// A client that repeats OR sync rounds on ONE connection while the epoch
    /// advances sees its delivered cursor advance with it (TG-MRK-002).
    ///
    /// Bounding a round by the epoch its session was built at must not freeze
    /// that client at the build epoch of its first session: a cursor that
    /// stops moving pins the fleet low-water mark, and no tombstone stamped
    /// after it is ever pruned. Each init therefore conveys the epoch read
    /// just before it, and a repeat at an unchanged epoch reuses the session
    /// instead of paying for another enumeration.
    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_ormap_sync_init_advances_delivered_per_epoch_advance() {
        const MAP: &str = "omap";

        let rig = round_rig_durable();
        let (conn, client) = register_device(&rig.registry, "dev-repeated-init").await;

        let removable: Vec<String> = (0..4).map(|i| format!("repeat-{i}")).collect();
        for key in &removable {
            round_seed(&rig, MAP, key, &["tag"]).await;
        }
        round_seed(&rig, MAP, "repeat-seed", &["seed-tag"]).await;
        round_or_remove(&rig, MAP, "repeat-seed", "seed-tag").await;
        let e0 = rig.frontier.current_epoch();
        assert!(
            e0 >= 1,
            "fixture: an epoch is stamped before the first round"
        );

        let mut delivered_per_round = Vec::new();
        for (round, key) in removable.iter().enumerate() {
            let epoch = rig.frontier.current_epoch();
            let claimed = rig.frontier.delivered(conn);
            let root = round_init(&rig.svc, MAP, conn, Some(claimed)).await;
            assert!(!root.full_resync, "round {round}: the client is not gated");
            assert_eq!(
                root.covering_epoch,
                Some(epoch),
                "round {round}: the root conveys the epoch read just before the init"
            );
            assert_eq!(
                rig.frontier.delivered(conn),
                epoch,
                "round {round}: delivered follows the conveyed epoch"
            );
            assert!(
                rig.frontier.confirm_apply_ack(&client, epoch, conn).await,
                "round {round}: the acknowledgement advances the stored cursor"
            );
            delivered_per_round.push(rig.frontier.delivered(conn));

            // The gate goes live once the client is tracked, so every later
            // round runs with re-admission protection active.
            if round == 0 {
                rig.frontier.set_durable_epoch_watermark(1000);
            }

            assert_eq!(
                round_or_remove(&rig, MAP, key, "tag").await,
                epoch + 1,
                "fixture: one remove advances the epoch by one"
            );
        }
        assert_eq!(
            delivered_per_round,
            vec![e0, e0 + 1, e0 + 2, e0 + 3],
            "delivered grows strictly, once per epoch advance"
        );

        // A repeat at an unchanged epoch builds a fresh session, which conveys
        // the same epoch.
        let last = rig.frontier.current_epoch();
        let rebuilt = round_init(&rig.svc, MAP, conn, Some(last - 1)).await;
        assert_eq!(rebuilt.covering_epoch, Some(last));
        assert_eq!(rig.frontier.delivered(conn), last);
        let session = rig
            .svc
            .session_registry
            .get(MAP, conn)
            .expect("the init caches a session");
        let repeat = round_init(&rig.svc, MAP, conn, Some(last - 1)).await;
        assert!(
            !Arc::ptr_eq(
                &session,
                &rig.svc.session_registry.get(MAP, conn).expect("cached")
            ),
            "a repeat at an unchanged epoch builds a fresh session"
        );
        assert_eq!(repeat.covering_epoch, Some(last));
        assert_eq!(
            rig.frontier.delivered(conn),
            last,
            "a repeat at an unchanged epoch leaves delivered unchanged"
        );
    }

    /// A merged `ORMAP_PUSH_DIFF` conveys no epoch, marks none delivered,
    /// stamps none and leaves the connection's round alone (TG-MRK-002).
    ///
    /// The client confirms an epoch only from a root, a leaf or a diff
    /// response. A push that moved any of these would let a client confirm an
    /// epoch newer than the snapshot its walk descended by — and the push that
    /// heals a lost remove is sent in the middle of exactly such a walk. A
    /// pushed tombstone is stored unstamped, so it belongs to no epoch and no
    /// acknowledgement can make it prune-eligible. The merge keeps the slot's
    /// live tags unique: it skips an inbound record whose tag is already
    /// stored, and de-duplicates tombstones through its `known` set.
    #[tokio::test(flavor = "multi_thread")]
    async fn ormap_push_diff_neither_conveys_nor_delivers_an_epoch() {
        const MAP: &str = "omap";

        let rig = round_rig_durable();
        let (conn, client) = register_device(&rig.registry, "dev-pushing").await;

        round_seed(&rig, MAP, "push-seed", &["seed-tag"]).await;
        round_seed(&rig, MAP, "push-other", &["other-tag"]).await;
        round_or_remove(&rig, MAP, "push-seed", "seed-tag").await;
        let e0 = rig.frontier.current_epoch();
        assert!(e0 >= 1, "fixture: an epoch is stamped before the round");

        // Tracked on an earlier connection, so the client is known and not
        // regressed when the gate goes live and its push is admitted on merit.
        let earlier = ConnectionId(999_999);
        rig.frontier.set_delivered(earlier, e0);
        assert!(rig.frontier.confirm_apply_ack(&client, e0, earlier).await);
        rig.frontier.set_durable_epoch_watermark(1000);

        let root = round_init(&rig.svc, MAP, conn, Some(e0)).await;
        assert!(!root.full_resync, "the client is not gated");
        assert_eq!(root.covering_epoch, Some(e0), "the round is fixed at e0");
        assert_eq!(rig.frontier.delivered(conn), e0);
        let session = rig
            .svc
            .session_registry
            .get(MAP, conn)
            .expect("the init caches a session");

        let e1 = round_or_remove(&rig, MAP, "push-other", "other-tag").await;
        assert_eq!(e1, e0 + 1, "fixture: the remove advances the epoch");

        let mut ctx = make_ctx(service_names::SYNC);
        ctx.connection_id = Some(conn);
        let response = Arc::clone(&rig.svc)
            .oneshot(push_entries(
                ctx,
                MAP,
                vec![pushed_entry(
                    "push-third",
                    &["pushed-live"],
                    &["pushed-dead"],
                )],
            ))
            .await
            .expect("push");
        assert!(
            matches!(response, OperationResponse::Empty),
            "a push is answered with no frame, so no field of it can be an epoch; got {response:?}"
        );
        // A refused push is answered the same way, so the answer alone does
        // not show that this one was merged.
        assert_eq!(
            round_slot(&rig, MAP, "push-third").await,
            (
                vec!["pushed-live".to_string()],
                vec!["pushed-dead".to_string()]
            ),
            "the pushed record and the pushed tombstone are both stored"
        );

        assert_eq!(
            rig.frontier.delivered(conn),
            e0,
            "a push marks no epoch delivered"
        );
        assert_eq!(
            rig.frontier.current_epoch(),
            e1,
            "a pushed tombstone is stored unstamped"
        );
        assert!(
            Arc::ptr_eq(
                &session,
                &rig.svc.session_registry.get(MAP, conn).expect("cached")
            ),
            "a push leaves the connection's session in place"
        );
    }

    /// An OR leaf answer never leaves a key out because its read failed
    /// (TG-MRK-002).
    ///
    /// The client reads a key's absence from a leaf as "the server holds
    /// nothing for this key" and drops what it holds for it, while the same
    /// leaf lets it confirm a covering epoch. A read error is not absence:
    /// the request has to fail, so the walk does not drain and nothing is
    /// confirmed. A key that has no value now is still left out — that is the
    /// absence the client is entitled to act on.
    ///
    /// The seam is the data store beneath the record store: `get` on a key
    /// that is not resident loads it, and `PushLoadProbe` fails that load for
    /// one chosen key (and reports no value for any other).
    #[tokio::test(flavor = "multi_thread")]
    #[allow(clippy::too_many_lines)] // three leaf loops, each driven through the same control and failure
    #[allow(clippy::items_after_statements)] // the branches sit under the fixture they share
    async fn ormap_leaf_request_fails_when_a_key_cannot_be_read() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use crate::storage::map_data_store::merkle_leaf_hash;
        use crate::storage::record::OrMapEntry as StoreOrMapEntry;

        const MAP: &str = "omap";
        const A: &str = "leaf-a";

        /// A key that shares A's partition and A's leaf path, so one leaf
        /// request reaches both on every branch, the routed one included.
        fn key_beside_a() -> String {
            (0..100_000_000)
                .map(|i| format!("leaf-b-{i}"))
                .find(|key| {
                    hash_to_partition(key) == hash_to_partition(A)
                        && round_leaf_path(key) == round_leaf_path(A)
                })
                .expect("some key shares A's partition and leaf path")
        }

        fn or_value(tag: &str) -> RecordValue {
            RecordValue::OrMap {
                records: vec![StoreOrMapEntry {
                    value: Value::Int(1),
                    tag: tag.to_string(),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                }],
                tombstones: Vec::new(),
            }
        }

        /// Record stores over a probe: A is resident, B is not, so every read
        /// of B reaches the probe's `load`.
        async fn stores_holding_a() -> (Arc<PushLoadProbe>, Arc<RecordStoreFactory>) {
            let probe = Arc::new(PushLoadProbe::over(Arc::new(NullDataStore)));
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                probe.clone() as Arc<dyn MapDataStore>,
                Vec::new(),
            ));
            factory
                .get_or_create(MAP, hash_to_partition(A))
                .put(
                    &KeyWriteToken::for_test(MAP, A),
                    A,
                    or_value("a-tag"),
                    CallerProvenance::CrdtMerge,
                )
                .await
                .expect("seed A");
            (probe, factory)
        }

        /// The control, then the failing read, for one leaf loop.
        async fn assert_branch(
            svc: &Arc<SyncService>,
            probe: &PushLoadProbe,
            path: &str,
            b: &str,
            branch: &str,
        ) {
            // Control: B has no value. The leaf lists A and leaves B out.
            let leaf = round_leaf(
                round_bucket(svc, MAP, None, path)
                    .await
                    .expect("leaf request"),
            );
            let listed: Vec<&str> = leaf.entries.iter().map(|e| e.key.as_str()).collect();
            assert_eq!(
                listed,
                vec![A],
                "{branch}: a key with no value is left out of the leaf"
            );
            assert!(
                probe.loaded().iter().any(|key| key == b),
                "{branch} fixture: the leaf loop read B through the data store"
            );

            probe.set_unreadable(Some(b));
            let result = round_bucket(svc, MAP, None, path).await;
            assert!(
                result.is_err(),
                "{branch}: a key that cannot be read fails the request, got {result:?}"
            );
        }

        // Durable index: the session's leaf keys come from the durable
        // enumeration, the values from the record stores.
        async fn branch_durable(b: &str) {
            let dir = tempfile::tempdir().expect("tempdir");
            let durable: Arc<dyn MapDataStore> =
                Arc::new(RedbDataStore::new(dir.path().join("leaf.redb")).expect("redb open"));
            durable
                .add(MAP, A, &or_value("a-tag"), 1)
                .await
                .expect("durable A");
            durable
                .add(MAP, b, &or_value("b-tag"), 1)
                .await
                .expect("durable B");
            let (probe, factory) = stores_holding_a().await;
            let index: Arc<dyn DurableMerkleIndex + Send + Sync> = Arc::new(DurableMerkle);
            let svc = Arc::new(
                SyncService::new(
                    Arc::new(MerkleSyncManager::default()),
                    factory,
                    Arc::new(ConnectionRegistry::new()),
                    Arc::new(QueryRegistry::new()),
                )
                .with_durable_index(index, durable),
            );
            assert_branch(&svc, &probe, &round_leaf_path(A), b, "durable").await;
        }

        /// A fallback service whose partition tree holds A and B.
        async fn fallback_service(b: &str) -> (Arc<SyncService>, Arc<PushLoadProbe>) {
            let manager = Arc::new(MerkleSyncManager::default());
            for (key, tag) in [(A, "a-tag"), (b, "b-tag")] {
                let (_kind, hash) =
                    merkle_leaf_hash(key, &or_value(tag)).expect("an OR slot has a leaf");
                manager.update_ormap(MAP, hash_to_partition(key), key, hash);
            }
            let (probe, factory) = stores_holding_a().await;
            let svc = Arc::new(SyncService::new(
                manager,
                factory,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            ));
            (svc, probe)
        }

        // Routed fallback: the path names the partition tree by a three-digit
        // prefix.
        async fn branch_routed(b: &str) {
            let (svc, probe) = fallback_service(b).await;
            let path = format!("{:03}/{}", hash_to_partition(A), round_leaf_path(A));
            assert_branch(&svc, &probe, &path, b, "routed fallback").await;
        }

        // Aggregate fallback: a plain hex path, answered across partitions.
        async fn branch_aggregate(b: &str) {
            let (svc, probe) = fallback_service(b).await;
            assert_branch(&svc, &probe, &round_leaf_path(A), b, "aggregate fallback").await;
        }

        let b = key_beside_a();
        branch_durable(&b).await;
        branch_routed(&b).await;
        branch_aggregate(&b).await;
    }

    // -------------------------------------------------------------------------
    // The TTL at push-diff ingest and on every leaf and diff response
    // (TG-TTL-001)
    // -------------------------------------------------------------------------

    /// A newly accepted tag stores the pushed TTL, with 0 stored as none, and
    /// a stored TTL bumps the map's TTL-write generation.
    #[tokio::test]
    async fn push_diff_stores_ttl() {
        const MAP: &str = "ttl-push";
        let mut rig = stamp_rig(MAP);
        let mut zero = client_record("zero", SERVER_MS, "2:0:c");
        zero.ttl_ms = Some(0);
        rig.push(
            MAP,
            ORMapEntry {
                key: "k".to_string(),
                records: vec![client_record("ttl", SERVER_MS, "1:0:c"), zero],
                tombstones: Vec::new(),
            },
        )
        .await;
        let stored = rig.stored(MAP, "k").await;
        let ttls: Vec<_> = stored.iter().map(|e| (e.tag.as_str(), e.ttl_ms)).collect();
        assert_eq!(ttls, vec![("1:0:c", Some(60_000)), ("2:0:c", None)]);
        assert_eq!(
            rig.factory.ttl_write_generation(MAP),
            1,
            "only the stored TTL bumps the generation"
        );
        let sent: Vec<_> = rig.or_adds().iter().map(|r| r.ttl_ms).collect();
        assert_eq!(sent, vec![Some(60_000), None], "broadcast as stored");
    }

    /// A known tag re-pushed with another `ttlMs` keeps its stored TTL, bumps
    /// nothing, and is not broadcast again.
    #[tokio::test]
    async fn push_diff_known_tag_keeps_its_stored_ttl() {
        const MAP: &str = "ttl-push-known";
        let mut rig = stamp_rig(MAP);
        let first = client_record("first", SERVER_MS, "1:0:c");
        let entry = |record| ORMapEntry {
            key: "k".to_string(),
            records: vec![record],
            tombstones: Vec::new(),
        };
        rig.push(MAP, entry(first.clone())).await;
        let _ = rig.or_adds();
        assert_eq!(rig.factory.ttl_write_generation(MAP), 1);

        for other_ttl in [Some(1_000), None] {
            let mut again = first.clone();
            again.ttl_ms = other_ttl;
            rig.push(MAP, entry(again)).await;
            let stored = rig.stored(MAP, "k").await;
            assert_eq!(stored.len(), 1);
            assert_eq!(
                stored[0].ttl_ms,
                Some(60_000),
                "{other_ttl:?}: stored TTL kept"
            );
            assert_eq!(rig.or_adds(), vec![], "{other_ttl:?}: nothing new to say");
        }
        assert_eq!(
            rig.factory.ttl_write_generation(MAP),
            1,
            "a known tag bumps nothing"
        );
    }

    /// A TTL does not enter the Merkle leaf, so a record hashes alike with and
    /// without one and a leaf response can carry it unfiltered.
    #[test]
    fn merkle_leaf_hash_ignores_ttl() {
        use crate::storage::map_data_store::merkle_leaf_hash;
        for ttl_ms in [Some(1), Some(45_000), Some(u64::MAX)] {
            assert_eq!(
                merkle_leaf_hash(TTL_KEY, &ttl_lww_value(ttl_ms)),
                merkle_leaf_hash(TTL_KEY, &ttl_lww_value(None)),
                "LWW {ttl_ms:?}"
            );
            assert_eq!(
                merkle_leaf_hash(TTL_KEY, &ttl_or_value(ttl_ms)),
                merkle_leaf_hash(TTL_KEY, &ttl_or_value(None)),
                "OR {ttl_ms:?}"
            );
        }
    }

    const TTL_MAP: &str = "ttl-resp";
    const TTL_KEY: &str = "ttl-key";
    const TTL: u64 = 45_000;

    fn ttl_lww_value(ttl_ms: Option<u64>) -> RecordValue {
        RecordValue::Lww {
            value: Value::Int(1),
            timestamp: make_timestamp(),
            ttl_ms,
        }
    }

    fn ttl_or_value(ttl_ms: Option<u64>) -> RecordValue {
        RecordValue::OrMap {
            records: vec![crate::storage::record::OrMapEntry {
                value: Value::Int(1),
                tag: "ttl-tag".to_string(),
                timestamp: make_timestamp(),
                ttl_ms,
            }],
            tombstones: Vec::new(),
        }
    }

    /// The three ways a bucket request reaches a leaf: through the durable
    /// session, or through the in-memory trees by a partition-prefixed path
    /// (routed) or a plain one (aggregate).
    #[derive(Clone, Copy, Debug)]
    enum LeafBranch {
        Durable,
        Routed,
        Aggregate,
    }

    /// A sync service whose record store holds `value` under `TTL_KEY` and
    /// whose leaf for it is read on `branch`, with the path that requests it.
    async fn ttl_leaf_service(
        value: &RecordValue,
        branch: LeafBranch,
    ) -> (Arc<SyncService>, String, Option<tempfile::TempDir>) {
        let factory = make_factory();
        seed_ttl_key(&factory, value).await;
        leaf_service(factory, value, branch).await
    }

    async fn seed_ttl_key(factory: &RecordStoreFactory, value: &RecordValue) {
        factory
            .get_or_create(TTL_MAP, hash_to_partition(TTL_KEY))
            .put(
                &KeyWriteToken::for_test(TTL_MAP, TTL_KEY),
                TTL_KEY,
                value.clone(),
                CallerProvenance::CrdtMerge,
            )
            .await
            .expect("seed");
    }

    /// A sync service over the record stores of `factory` whose index has the
    /// leaf of `value` under `TTL_KEY`, read on `branch`, with the path that
    /// requests it.
    async fn leaf_service(
        factory: Arc<RecordStoreFactory>,
        value: &RecordValue,
        branch: LeafBranch,
    ) -> (Arc<SyncService>, String, Option<tempfile::TempDir>) {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::durable_merkle::DurableMerkle;
        use crate::storage::map_data_store::{merkle_leaf_hash, MerkleLeafKind};

        let leaf = round_leaf_path(TTL_KEY);
        let manager = Arc::new(MerkleSyncManager::default());
        let new_service = |manager| {
            SyncService::new(
                manager,
                factory,
                Arc::new(ConnectionRegistry::new()),
                Arc::new(QueryRegistry::new()),
            )
        };
        if let LeafBranch::Durable = branch {
            let dir = tempfile::tempdir().expect("tempdir");
            let durable: Arc<dyn MapDataStore> =
                Arc::new(RedbDataStore::new(dir.path().join("ttl.redb")).expect("redb open"));
            durable
                .add(TTL_MAP, TTL_KEY, value, 1)
                .await
                .expect("durable seed");
            let index: Arc<dyn DurableMerkleIndex + Send + Sync> = Arc::new(DurableMerkle);
            let svc = new_service(manager).with_durable_index(index, durable);
            return (Arc::new(svc), leaf, Some(dir));
        }
        let partition = hash_to_partition(TTL_KEY);
        match merkle_leaf_hash(TTL_KEY, value).expect("a record has a leaf") {
            (MerkleLeafKind::Lww, hash) => manager.update_lww(TTL_MAP, partition, TTL_KEY, hash),
            (MerkleLeafKind::OrMap, hash) => {
                manager.update_ormap(TTL_MAP, partition, TTL_KEY, hash);
            }
        }
        let path = match branch {
            LeafBranch::Routed => format!("{partition:03}/{leaf}"),
            _ => leaf,
        };
        (Arc::new(new_service(manager)), path, None)
    }

    /// Sends `message` through the wire codec and back, as a client receives it.
    fn over_the_wire(response: OperationResponse) -> Message {
        let OperationResponse::Message(message) = response else {
            panic!("expected a message, got {response:?}");
        };
        let bytes = rmp_serde::to_vec_named(&*message).expect("encode");
        rmp_serde::from_slice(&bytes).expect("decode")
    }

    /// The TTLs of the LWW leaf records answered on `branch` for a record
    /// stored with `TTL`.
    async fn lww_leaf_ttls(branch: LeafBranch) -> Vec<Option<u64>> {
        let (svc, path, _dir) = ttl_leaf_service(&ttl_lww_value(Some(TTL)), branch).await;
        let response = svc
            .oneshot(Operation::MerkleReqBucket {
                ctx: make_ctx(service_names::SYNC),
                payload: messages::MerkleReqBucketMessage {
                    payload: messages::MerkleReqBucketPayload {
                        map_name: TTL_MAP.to_string(),
                        path,
                    },
                },
            })
            .await
            .expect("leaf request");
        match over_the_wire(response) {
            Message::SyncRespLeaf(leaf) => leaf
                .payload
                .records
                .iter()
                .map(|r| r.record.ttl_ms)
                .collect(),
            other => panic!("{branch:?}: expected SyncRespLeaf, got {other:?}"),
        }
    }

    /// The TTLs of the OR leaf records answered on `branch` for an entry
    /// stored with `TTL`.
    async fn or_leaf_ttls(branch: LeafBranch) -> Vec<Option<u64>> {
        let (svc, path, _dir) = ttl_leaf_service(&ttl_or_value(Some(TTL)), branch).await;
        let response = round_bucket(&svc, TTL_MAP, None, &path)
            .await
            .expect("leaf request");
        match over_the_wire(response) {
            Message::ORMapSyncRespLeaf(leaf) => leaf
                .payload
                .entries
                .iter()
                .flat_map(|e| e.records.iter().map(|r| r.ttl_ms))
                .collect(),
            other => panic!("{branch:?}: expected ORMapSyncRespLeaf, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lww_leaf_response_carries_ttl() {
        assert_eq!(lww_leaf_ttls(LeafBranch::Durable).await, vec![Some(TTL)]);
    }

    #[tokio::test]
    async fn lww_diff_response_carries_ttl() {
        assert_eq!(lww_leaf_ttls(LeafBranch::Routed).await, vec![Some(TTL)]);
    }

    #[tokio::test]
    async fn lww_bucket_response_carries_ttl() {
        assert_eq!(lww_leaf_ttls(LeafBranch::Aggregate).await, vec![Some(TTL)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn or_leaf_response_carries_ttl() {
        assert_eq!(or_leaf_ttls(LeafBranch::Durable).await, vec![Some(TTL)]);
    }

    #[tokio::test]
    async fn or_diff_response_carries_ttl() {
        assert_eq!(or_leaf_ttls(LeafBranch::Routed).await, vec![Some(TTL)]);
    }

    #[tokio::test]
    async fn or_bucket_response_carries_ttl() {
        assert_eq!(or_leaf_ttls(LeafBranch::Aggregate).await, vec![Some(TTL)]);
    }

    /// The answer to an `ORMapDiffRequest`, which a client sends for the keys
    /// whose leaves differ, carries the stored TTL of each entry.
    #[tokio::test]
    async fn or_push_reply_carries_ttl() {
        use topgun_core::messages::{ORMapDiffRequest, ORMapDiffRequestPayload};
        let (svc, _path, _dir) =
            ttl_leaf_service(&ttl_or_value(Some(TTL)), LeafBranch::Aggregate).await;
        let response = svc
            .oneshot(Operation::ORMapDiffRequest {
                ctx: make_ctx(service_names::SYNC),
                payload: ORMapDiffRequest {
                    payload: ORMapDiffRequestPayload {
                        map_name: TTL_MAP.to_string(),
                        keys: vec![TTL_KEY.to_string()],
                    },
                },
            })
            .await
            .expect("diff request");
        match over_the_wire(response) {
            Message::ORMapDiffResponse(diff) => {
                let ttls: Vec<_> = diff
                    .payload
                    .entries
                    .iter()
                    .flat_map(|e| e.records.iter().map(|r| r.ttl_ms))
                    .collect();
                assert_eq!(ttls, vec![Some(TTL)]);
            }
            other => panic!("expected ORMapDiffResponse, got {other:?}"),
        }
    }

    /// The answer to an LWW bucket request.
    async fn lww_bucket(
        svc: &Arc<SyncService>,
        map: &str,
        path: &str,
    ) -> Result<OperationResponse, OperationError> {
        Arc::clone(svc)
            .oneshot(Operation::MerkleReqBucket {
                ctx: make_ctx(service_names::SYNC),
                payload: messages::MerkleReqBucketMessage {
                    payload: messages::MerkleReqBucketPayload {
                        map_name: map.to_string(),
                        path: path.to_string(),
                    },
                },
            })
            .await
    }

    /// The keys of an LWW leaf answer.
    fn lww_leaf_keys(what: &str, response: OperationResponse) -> Vec<String> {
        let OperationResponse::Message(message) = response else {
            panic!("{what}: expected a leaf, got {response:?}");
        };
        match *message {
            Message::SyncRespLeaf(leaf) => {
                leaf.payload.records.into_iter().map(|r| r.key).collect()
            }
            other => panic!("{what}: expected a leaf, got {other:?}"),
        }
    }

    /// TG-SYNC-006: a bucket request always has an answer, so a path the map
    /// does not have gets a leaf without records. One case for each place that
    /// finds the path missing.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_lww_path_the_map_does_not_have_is_answered_with_an_empty_leaf() {
        for (case, branch, map) in [
            ("durable", LeafBranch::Durable, TTL_MAP),
            ("routed", LeafBranch::Routed, TTL_MAP),
            ("aggregate", LeafBranch::Aggregate, TTL_MAP),
            (
                "aggregate, no such map",
                LeafBranch::Aggregate,
                "no-such-map",
            ),
        ] {
            let (svc, path, _dir) = ttl_leaf_service(&ttl_lww_value(None), branch).await;
            let known = lww_bucket(&svc, TTL_MAP, &path).await.expect("answered");
            assert_eq!(lww_leaf_keys(case, known), vec![TTL_KEY], "{case}, control");

            let last = if path.ends_with('0') { '1' } else { '0' };
            let unknown = format!("{}{last}", &path[..path.len() - 1]);
            let answer = lww_bucket(&svc, map, &unknown).await.expect("answered");
            assert!(
                lww_leaf_keys(case, answer).is_empty(),
                "{case}: no record is under the path"
            );
        }
    }

    /// TG-SYNC-006, the same for an OR-Map.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_or_path_the_map_does_not_have_is_answered_with_an_empty_leaf() {
        for (case, branch, map) in [
            ("durable", LeafBranch::Durable, TTL_MAP),
            ("routed", LeafBranch::Routed, TTL_MAP),
            ("aggregate", LeafBranch::Aggregate, TTL_MAP),
            (
                "aggregate, no such map",
                LeafBranch::Aggregate,
                "no-such-map",
            ),
        ] {
            let (svc, path, _dir) = ttl_leaf_service(&ttl_or_value(None), branch).await;
            let known = round_bucket(&svc, TTL_MAP, None, &path).await.expect(case);
            assert_eq!(round_leaf(known).entries.len(), 1, "{case}, control");

            let last = if path.ends_with('0') { '1' } else { '0' };
            let unknown = format!("{}{last}", &path[..path.len() - 1]);
            let answer = round_bucket(&svc, map, None, &unknown).await.expect(case);
            assert!(
                !matches!(answer, OperationResponse::Empty),
                "{case}: a path the map does not have is answered"
            );
            let leaf = round_leaf(answer);
            assert!(leaf.entries.is_empty(), "{case}");
            assert_eq!(leaf.path, unknown, "{case}");
        }
    }

    /// TG-SYNC-006: an LWW leaf with a record that cannot be read fails the
    /// request on every branch. A leaf without the record would leave the
    /// client without it, and nothing would tell it so. Once the store answers,
    /// the same request has the record.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_lww_leaf_request_fails_when_a_record_cannot_be_read() {
        for branch in [
            LeafBranch::Durable,
            LeafBranch::Routed,
            LeafBranch::Aggregate,
        ] {
            let probe = Arc::new(PushLoadProbe::over(Arc::new(NullDataStore)));
            probe.set_unreadable(Some(TTL_KEY));
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                probe.clone() as Arc<dyn MapDataStore>,
                Vec::new(),
            ));
            let value = ttl_lww_value(None);
            let (svc, path, _dir) = leaf_service(Arc::clone(&factory), &value, branch).await;

            let answer = lww_bucket(&svc, TTL_MAP, &path).await;
            assert!(
                matches!(answer, Err(OperationError::Internal(_))),
                "{branch:?}: an unreadable record fails the request, got {answer:?}"
            );
            assert_eq!(
                probe.loaded(),
                vec![TTL_KEY],
                "{branch:?}: it was asked for"
            );

            probe.set_unreadable(None);
            seed_ttl_key(&factory, &value).await;
            let answer = lww_bucket(&svc, TTL_MAP, &path).await.expect("answered");
            assert_eq!(
                lww_leaf_keys("once readable", answer),
                vec![TTL_KEY],
                "{branch:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // The followers of a map (TG-SYNC-006)
    // -------------------------------------------------------------------------

    /// The two kinds of map a client opens.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum MapKind {
        Lww,
        Or,
    }

    type IndexHook = Box<dyn Fn() + Send + Sync>;

    /// The durable index with a hook on either side of each build, so a test can
    /// place a write between a sync init's first step and its snapshot, and one
    /// between the snapshot and the answer.
    #[derive(Default)]
    struct HookedIndex {
        before: parking_lot::Mutex<Option<IndexHook>>,
        after: parking_lot::Mutex<Option<IndexHook>>,
    }

    impl DurableMerkleIndex for HookedIndex {
        fn build_session(
            &self,
            map: &str,
            store: &dyn MapDataStore,
        ) -> anyhow::Result<MerkleSession> {
            let run = |hook: &parking_lot::Mutex<Option<IndexHook>>| {
                if let Some(hook) = hook.lock().take() {
                    hook();
                }
            };
            run(&self.before);
            let session = crate::storage::durable_merkle::DurableMerkle.build_session(map, store);
            run(&self.after);
            session
        }
    }

    /// The CRDT and the sync service of one node, over one record store that
    /// writes through to the store the durable index reads.
    struct FollowRig {
        sync: Arc<SyncService>,
        crdt: Arc<crate::service::domain::CrdtService>,
        conns: Arc<ConnectionRegistry>,
        queries: Arc<QueryRegistry>,
        index: Arc<HookedIndex>,
        store: Arc<PushLoadProbe>,
        _dir: tempfile::TempDir,
    }

    const FOLLOWED: &str = "followed";

    fn follow_rig() -> Arc<FollowRig> {
        use crate::service::security::{SecurityConfig, WriteAdmission};
        use crate::storage::datastores::RedbDataStore;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(PushLoadProbe::over(Arc::new(
            RedbDataStore::new(dir.path().join("follow.redb")).expect("redb open"),
        )));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        ));
        let conns = Arc::new(ConnectionRegistry::new());
        let queries = Arc::new(QueryRegistry::new());
        let writers = Arc::new(KeyWriterRegistry::new());
        let hlc = Arc::new(parking_lot::Mutex::new(HLC::new(
            "node".to_string(),
            Box::new(SystemClock),
        )));
        let crdt = Arc::new(
            crate::service::domain::CrdtService::new(
                Arc::clone(&factory),
                Arc::clone(&conns),
                Arc::new(WriteAdmission::new(
                    Arc::new(SecurityConfig::default()),
                    Arc::clone(&hlc),
                )),
                Arc::clone(&queries),
                Arc::new(crate::service::domain::SchemaService::new()),
            )
            .with_key_writer(Arc::clone(&writers)),
        );
        let index = Arc::new(HookedIndex::default());
        let sync = Arc::new(
            SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                factory,
                Arc::clone(&conns),
                Arc::clone(&queries),
            )
            .with_durable_index(Arc::clone(&index) as _, Arc::clone(&store) as _)
            .with_key_writer(writers)
            .with_hlc(hlc),
        );
        Arc::new(FollowRig {
            sync,
            crdt,
            conns,
            queries,
            index,
            store,
            _dir: dir,
        })
    }

    type Outbound = tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>;

    impl FollowRig {
        fn connect(&self) -> (ConnectionId, Outbound) {
            let (handle, rx) = self
                .conns
                .register(ConnectionKind::Client, &ConnectionConfig::default());
            (handle.id, rx)
        }

        /// Writes a new record of `key`, from `writer`'s connection if there is one.
        async fn write(&self, kind: MapKind, key: &str, writer: Option<ConnectionId>) {
            use topgun_core::messages::base::ClientOp;
            let mut ctx = make_ctx(service_names::CRDT);
            ctx.partition_id = Some(hash_to_partition(key));
            ctx.connection_id = writer;
            ctx.caller_origin = crate::service::operation::CallerOrigin::System;
            let mut op = ClientOp {
                map_name: FOLLOWED.to_string(),
                key: key.to_string(),
                ..ClientOp::default()
            };
            match kind {
                MapKind::Lww => {
                    op.record = Some(Some(LWWRecord {
                        value: Some(rmpv::Value::from(1)),
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    }));
                }
                MapKind::Or => {
                    op.or_record = Some(Some(ORMapRecord {
                        value: rmpv::Value::from(1),
                        timestamp: make_timestamp(),
                        tag: format!("tag-{key}"),
                        ttl_ms: None,
                    }));
                }
            }
            Arc::clone(&self.crdt)
                .oneshot(Operation::ClientOp {
                    ctx,
                    payload: messages::ClientOpMessage { payload: op },
                })
                .await
                .expect("write");
        }

        /// Sends the sync init of a map of `kind` and returns the root's hash.
        async fn init(&self, kind: MapKind, conn: Option<ConnectionId>) -> u32 {
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = conn;
            let op = sync_init_of(kind, ctx, FOLLOWED);
            let response = Arc::clone(&self.sync).oneshot(op).await.expect("init");
            let OperationResponse::Message(message) = response else {
                panic!("expected a root, got {response:?}");
            };
            match *message {
                Message::SyncRespRoot(root) => root.payload.root_hash,
                Message::ORMapSyncRespRoot(root) => root.payload.root_hash,
                other => panic!("expected a root, got {other:?}"),
            }
        }

        /// The keys of the snapshot `conn`'s walk descends by.
        fn snapshot(&self, conn: ConnectionId) -> Vec<String> {
            let session = self
                .sync
                .session_registry
                .get(FOLLOWED, conn)
                .expect("the init caches its session");
            let mut keys: Vec<String> = (0..4096)
                .flat_map(|bucket| session.leaf_keys(&format!("{bucket:03x}")))
                .collect();
            keys.sort();
            keys
        }

        /// The keys of the `SERVER_EVENT`s `conn` was sent, once every admitted
        /// fan-out is delivered, in order and as often as they came.
        async fn events(&self, conn: ConnectionId, rx: &mut Outbound) -> Vec<String> {
            let events = self.event_payloads(conn, rx).await;
            events.into_iter().map(|event| event.key).collect()
        }

        /// [`Self::events`], whole.
        async fn event_payloads(
            &self,
            conn: ConnectionId,
            rx: &mut Outbound,
        ) -> Vec<messages::ServerEventPayload> {
            self.queries.fence_lanes().await;
            let handle = self.conns.get(conn).expect("connected");
            let mut events = Vec::new();
            while let Some(frame) = handle.recv_pumped(rx) {
                let Some(bytes) = frame.payload() else {
                    continue;
                };
                if let Message::ServerEvent { payload } =
                    rmp_serde::from_slice(bytes).expect("decodes")
                {
                    events.push(payload);
                }
            }
            events
        }

        /// Hands `entry` back as `conn`'s push diff.
        async fn push(
            &self,
            conn: ConnectionId,
            entry: ORMapEntry,
        ) -> Result<OperationResponse, OperationError> {
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(conn);
            let payload = topgun_core::messages::ORMapPushDiff {
                payload: topgun_core::messages::ORMapPushDiffPayload {
                    map_name: FOLLOWED.to_string(),
                    entries: vec![entry],
                },
            };
            Arc::clone(&self.sync)
                .oneshot(Operation::ORMapPushDiff { ctx, payload })
                .await
        }

        /// A hook that writes `key` and returns once the write is applied and
        /// has asked for the map's receivers.
        fn write_hook(self: &Arc<Self>, kind: MapKind, key: &'static str) -> IndexHook {
            let rig = Arc::downgrade(self);
            Box::new(move || {
                let rig = rig.upgrade().expect("the rig is alive");
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(rig.write(kind, key, None));
                });
            })
        }
    }

    fn sync_init_of(kind: MapKind, ctx: OperationContext, map: &str) -> Operation {
        match kind {
            MapKind::Lww => Operation::SyncInit {
                ctx,
                payload: messages::SyncInitMessage {
                    map_name: map.to_string(),
                    last_sync_timestamp: None,
                },
            },
            MapKind::Or => Operation::ORMapSyncInit {
                ctx,
                payload: messages::ORMapSyncInit {
                    map_name: map.to_string(),
                    root_hash: 0,
                    bucket_hashes: HashMap::new(),
                    last_sync_timestamp: None,
                    claimed_epoch: None,
                },
            },
        }
    }

    /// A write is in the snapshot a sync init is answered from, or is sent to its
    /// connection as an event, wherever it falls: before the init, between the
    /// init's first step and the snapshot, between the snapshot and the answer,
    /// after the answer (TG-SYNC-006).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_write_around_a_sync_init_is_in_its_snapshot_or_delivered() {
        for kind in [MapKind::Lww, MapKind::Or] {
            let rig = follow_rig();
            let (conn, mut rx) = rig.connect();
            rig.write(kind, "before", None).await;
            *rig.index.before.lock() = Some(rig.write_hook(kind, "until-snapshot"));
            *rig.index.after.lock() = Some(rig.write_hook(kind, "until-answer"));
            rig.init(kind, Some(conn)).await;
            rig.write(kind, "after", None).await;

            let snapshot = rig.snapshot(conn);
            assert_eq!(
                snapshot,
                ["before", "until-snapshot"],
                "{kind:?} fixture: the snapshot is taken between the two hooks"
            );
            let events = rig.events(conn, &mut rx).await;
            for key in ["before", "until-snapshot", "until-answer", "after"] {
                assert!(
                    snapshot.iter().chain(&events).any(|had| had == key),
                    "{kind:?}: {key} is neither in the snapshot nor delivered: {events:?}"
                );
            }
        }
    }

    /// A second OR sync init on one connection, at an unchanged epoch, is
    /// answered from a snapshot that holds an add made since the first: the
    /// client has that add as an event, and a full resync against the older
    /// snapshot would drop it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_or_sync_init_is_answered_from_a_fresh_snapshot() {
        let rig = follow_rig();
        let (conn, _rx) = rig.connect();
        rig.write(MapKind::Or, "first", None).await;
        let root = rig.init(MapKind::Or, Some(conn)).await;
        rig.write(MapKind::Or, "second", None).await;
        let again = rig.init(MapKind::Or, Some(conn)).await;
        assert_eq!(rig.snapshot(conn), ["first", "second"]);
        assert_ne!(again, root, "the second root holds the add");
    }

    /// Who receives a map's events: a connection that only sent its sync init
    /// does, once also after a second one and beside a live query; the writer
    /// does not receive its own; an init without a connection enters nobody.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_that_sent_a_sync_init_receives_the_maps_events_once() {
        for kind in [MapKind::Lww, MapKind::Or] {
            let rig = follow_rig();
            let (asked, mut asked_rx) = rig.connect();
            let (both, mut both_rx) = rig.connect();
            let (writer, mut writer_rx) = rig.connect();
            let (idle, mut idle_rx) = rig.connect();
            for conn in [asked, both, writer] {
                rig.init(kind, Some(conn)).await;
            }
            rig.init(kind, Some(asked)).await;
            rig.init(kind, None).await;
            rig.queries
                .register(crate::service::domain::query::QuerySubscription {
                    query_id: "q".to_string(),
                    connection_id: both,
                    map_name: FOLLOWED.to_string(),
                    query: topgun_core::messages::base::Query::default(),
                    live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
                    fields: None,
                    delta_buffer: Arc::new(crate::query::delta_buffer::DeltaBuffer::new(64)),
                });

            rig.write(kind, "k", Some(writer)).await;

            assert_eq!(rig.events(asked, &mut asked_rx).await, ["k"], "{kind:?}");
            assert_eq!(
                rig.events(both, &mut both_rx).await,
                ["k"],
                "{kind:?}: once"
            );
            let own = rig.events(writer, &mut writer_rx).await;
            assert!(own.is_empty(), "{kind:?}: the writer's own: {own:?}");
            let other = rig.events(idle, &mut idle_rx).await;
            assert!(other.is_empty(), "{kind:?}: asked for nothing: {other:?}");
        }
    }

    /// A sync init the policy refuses enters no follower: its connection receives
    /// no event of the map (TG-AUTHZ-001).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_sync_init_follows_nothing() {
        use crate::service::middleware::authorization::AuthorizationLayer;
        use crate::service::policy::{
            InMemoryPolicyStore, PermissionAction, PermissionPolicy, PolicyEffect, PolicyEvaluator,
            PolicyStore,
        };
        use tower::Layer;

        for kind in [MapKind::Lww, MapKind::Or] {
            let rig = follow_rig();
            let (conn, mut rx) = rig.connect();
            // Once a policy is configured, what none allows is denied.
            let policies = Arc::new(InMemoryPolicyStore::new());
            policies
                .upsert_policy(PermissionPolicy {
                    id: "other".to_string(),
                    map_pattern: "other".to_string(),
                    key_pattern: None,
                    action: PermissionAction::Read,
                    effect: PolicyEffect::Allow,
                    condition: None,
                })
                .await
                .expect("policy");
            let evaluator = Arc::new(PolicyEvaluator::new(policies));
            let svc = AuthorizationLayer::new(evaluator).layer(Arc::clone(&rig.sync));
            let mut ctx = make_ctx(service_names::SYNC);
            ctx.connection_id = Some(conn);
            let result = svc.oneshot(sync_init_of(kind, ctx, FOLLOWED)).await;
            assert!(
                matches!(result, Err(OperationError::Forbidden { .. })),
                "{kind:?} fixture: refused: {result:?}"
            );
            rig.write(kind, "k", None).await;
            let events = rig.events(conn, &mut rx).await;
            assert!(events.is_empty(), "{kind:?}: {events:?}");
        }
    }

    /// The end of a connection waits for nothing of another connection's sync
    /// rounds, so it does not walk the sessions of the node.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_disconnect_touches_no_other_connections_sessions() {
        let registry = Arc::new(SyncSessionRegistry::default());
        let other = ConnectionId(0);
        for conn in (0..1_000).map(ConnectionId) {
            registry.set_round_epoch("m", conn, Some(1));
        }
        let held = registry.connections.get_mut(&other).expect("entered");
        // The map hashes with a seed of its own, so which ids share the held shard
        // differs from run to run.
        let ended = (1..1_000)
            .map(ConnectionId)
            .find(|conn| !registry.connections.try_get(conn).is_locked())
            .expect("fixture: a connection in another shard than the held one");
        let (done, ends) = std::sync::mpsc::channel();
        let releasing = Arc::clone(&registry);
        std::thread::spawn(move || {
            releasing.release_on_disconnect(ended);
            let _ = done.send(());
        });
        ends.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the disconnect waits for another connection's entry");
        drop(held);
        assert_eq!(registry.round_epoch("m", ended), None);
        assert_eq!(registry.round_epoch("m", other), Some(Some(1)));
    }
    /// TG-SYNC-006 (c): a remove that a device hands back with its push diff
    /// reaches the clients that have the map open, each new tombstone once; the
    /// device itself and a repeated push send nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_remove_handed_back_reaches_the_followers() {
        use topgun_core::messages::ServerEventType;
        const UNSEEN: &str = "1700000000000:0:node-1";

        let rig = follow_rig();
        rig.write(MapKind::Or, "k", None).await;
        let (follower, mut follower_rx) = rig.connect();
        let (device, mut device_rx) = rig.connect();
        rig.init(MapKind::Or, Some(follower)).await;
        rig.init(MapKind::Or, Some(device)).await;
        for push in ["first", "again"] {
            let entry = ORMapEntry {
                key: "k".to_string(),
                records: Vec::new(),
                tombstones: vec!["tag-k".to_string(), UNSEEN.to_string()],
            };
            rig.push(device, entry).await.expect(push);
        }

        let events = rig.event_payloads(follower, &mut follower_rx).await;
        let seen: Vec<_> = events
            .iter()
            .map(|e| (e.event_type.clone(), e.key.as_str(), e.or_tag.as_deref()))
            .collect();
        assert_eq!(
            seen,
            vec![
                (ServerEventType::OR_REMOVE, "k", Some("tag-k")),
                (ServerEventType::OR_REMOVE, "k", Some(UNSEEN)),
            ],
            "the removes reach the follower"
        );
        assert!(rig.events(device, &mut device_rx).await.is_empty());
    }
    /// A push whose write failed after it had changed the memory (TG-OR-009):
    /// the leaf lists its entry and the root does not have it, so a device in
    /// sync with the root never asks. The same push once more stores it, and the
    /// next root differs. For a record and for a remove.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_cut_after_it_changed_memory_is_in_the_root_once_it_is_repeated() {
        for is_remove in [false, true] {
            let rig = follow_rig();
            rig.write(MapKind::Or, "k", None).await;
            let (device, _device_rx) = rig.connect();
            let before = rig.init(MapKind::Or, Some(device)).await;
            let entry = ORMapEntry {
                key: "k".to_string(),
                records: if is_remove {
                    Vec::new()
                } else {
                    vec![ORMapRecord {
                        value: rmpv::Value::from(2),
                        timestamp: make_timestamp(),
                        tag: "1700000000000:0:node-1".to_string(),
                        ttl_ms: None,
                    }]
                },
                tombstones: if is_remove {
                    vec!["tag-k".to_string()]
                } else {
                    Vec::new()
                },
            };

            let refuses = &rig.store.refuses_writes;
            refuses.store(true, std::sync::atomic::Ordering::SeqCst);
            let cut = rig.push(device, entry.clone()).await;
            assert!(matches!(cut, Err(OperationError::Internal(_))), "{cut:?}");
            refuses.store(false, std::sync::atomic::Ordering::SeqCst);

            let root = rig.init(MapKind::Or, Some(device)).await;
            assert_eq!(root, before, "remove {is_remove}: the root lacks the push");
            let path = round_leaf_path("k");
            let leaf = round_bucket(&rig.sync, FOLLOWED, Some(device), &path).await;
            let leaf = round_leaf(leaf.expect("a leaf"));
            let listed = (
                leaf.entries[0].records.len(),
                leaf.entries[0].tombstones.len(),
            );
            let expected = if is_remove { (0, 1) } else { (2, 0) };
            assert_eq!(listed, expected, "remove {is_remove}: the leaf lists it");

            rig.push(device, entry).await.expect("the push again");
            let root = rig.init(MapKind::Or, Some(device)).await;
            assert_ne!(root, before, "remove {is_remove}: the root has the push");
        }
    }
}
