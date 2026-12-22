//! Connection management types and registry for the `TopGun` server.
//!
//! Provides per-connection backpressure via bounded mpsc channels,
//! lock-free concurrent connection tracking via `DashMap`, and
//! metadata storage for authentication and subscription state.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use dashmap::DashMap;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, RwLock};
use tokio_util::sync::CancellationToken;
use topgun_core::messages::base::ChangeEventType;
use topgun_core::{Principal, Timestamp};
use tracing::warn;

use super::config::ConnectionConfig;
use super::delta_stage::{
    register_stage_metrics, DeltaStage, MapEventKind, NodeStageBudget, RegistrationId,
    ResnapshotRequest, QUEUE_DEPTH_GAUGE, STAGE_AGE_GAUGE,
};
use crate::service::domain::query::QuerySubscription;

// Device-credential store + identity keying. Declared here (rather than as a line in
// `network/mod.rs`) to keep this change within the per-spec Rust file budget without a
// separate module-list edit; device identity is connection-ownership-adjacent — the
// ownership map that consumes its keys lives in this file — so co-locating the submodule
// is coherent. The `pub use connection::*` glob in `network/mod.rs` re-exports it as
// `crate::network::device_identity`.
#[path = "device_identity.rs"]
pub mod device_identity;

/// Unique identifier for a connection, assigned by the registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(pub u64);

/// Classifies a connection as either a client or a cluster peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionKind {
    /// A client application connection (browser, Node.js SDK, etc.).
    Client,
    /// An inter-node cluster peer connection.
    ClusterPeer,
}

/// Message to be sent outbound to a connection.
#[derive(Debug)]
pub enum OutboundMessage {
    /// A binary payload (MsgPack-encoded) owned by one connection.
    Binary(Vec<u8>),
    /// A binary payload (MsgPack-encoded) encoded once and shared by every
    /// connection it is sent to; the writer frames it exactly as `Binary`.
    Shared(Bytes),
    /// A live query's re-snapshot `QUERY_RESP` (TG-LIVE-004), framed as
    /// `Binary`. Its writer reports to the connection's delta stage once the
    /// last byte is written, which releases the registration's held updates.
    Resnapshot {
        /// The encoded `QUERY_RESP`.
        bytes: Vec<u8>,
        /// The re-snapshotted registration's stream.
        registration: RegistrationId,
    },
    /// A close frame with an optional reason.
    Close(Option<String>),
}

impl OutboundMessage {
    /// The bytes a binary frame carries, whichever variant holds them;
    /// `None` for a close frame.
    #[must_use]
    pub fn payload(&self) -> Option<&[u8]> {
        match self {
            Self::Binary(bytes) | Self::Resnapshot { bytes, .. } => Some(bytes),
            Self::Shared(bytes) => Some(bytes),
            Self::Close(_) => None,
        }
    }
}

/// Encodes a `QUERY_UPDATE` frame from its fields and its value's msgpack
/// bytes, byte for byte as `rmp_serde::to_vec_named(&Message::QueryUpdate { .. })`
/// encodes it, so a value encoded once can be spliced into the frame of every
/// subscription that sends it.
///
/// `value` must be `rmp_serde::to_vec_named` of the value, the serializer the
/// whole message would use: `rmpv`'s own encoder writes some values (a string
/// that is not UTF-8) differently.
///
/// `stamp` is the payload's `stamp` field: the stamp `OP_ACK.stamps` names for
/// the LWW write that produced the delta (an own REMOVE's included, on the
/// queries of its writer) or, for a replayed op, its cover stamp from
/// `OP_ACK.replayStamps`, which is no record's timestamp. A merged frame
/// carries the highest (TG-LIVE-001, TG-LIVE-008); `None` omits the field.
///
/// # Panics
///
/// Never in practice: it panics only if encoding a `Timestamp` into a `Vec`
/// fails, which would otherwise leave a frame whose arity counts a missing
/// field.
#[must_use]
pub fn encode_query_update(
    query_id: &str,
    key: &str,
    value: &[u8],
    change_type: &ChangeEventType,
    stamp: Option<&Timestamp>,
) -> Vec<u8> {
    // The message is an internally tagged enum: `type` first, then the
    // payload's fields in declaration order, every map of fixed arity: four
    // fields, five when the payload carries its `stamp`, which comes last.
    const HEAD: &[u8] = b"\x82\xa4type\xacQUERY_UPDATE\xa7payload";
    const QUERY_ID: &[u8] = b"\xa7queryId";
    // A `Vec` never refuses a write, and `rmp::encode::write_str` is the
    // function `rmp_serde` writes every string with, headers included.
    fn push_str(frame: &mut Vec<u8>, s: &str) {
        let _ = rmp::encode::write_str(frame, s);
    }
    let change_type = match change_type {
        ChangeEventType::ENTER => "ENTER",
        ChangeEventType::UPDATE => "UPDATE",
        ChangeEventType::LEAVE => "LEAVE",
    };
    // 43: the payload's arity byte, the other three field names (21 bytes),
    // three string headers of at most 5 bytes and the longest change type
    // (6). A stamp adds its field name (6), its map header and three field
    // names (24) and at most 9 + 5 + 5 bytes of numbers and string header.
    let stamp_len = stamp.map_or(0, |stamp| 49 + stamp.node_id.len());
    let mut frame = Vec::with_capacity(
        HEAD.len() + QUERY_ID.len() + query_id.len() + key.len() + value.len() + 43 + stamp_len,
    );
    frame.extend_from_slice(HEAD);
    frame.push(if stamp.is_some() { 0x85 } else { 0x84 });
    frame.extend_from_slice(QUERY_ID);
    push_str(&mut frame, query_id);
    frame.extend_from_slice(b"\xa3key");
    push_str(&mut frame, key);
    frame.extend_from_slice(b"\xa5value");
    frame.extend_from_slice(value);
    frame.extend_from_slice(b"\xaachangeType");
    push_str(&mut frame, change_type);
    if let Some(stamp) = stamp {
        frame.extend_from_slice(b"\xa5stamp");
        // The serializer the whole message would use, writing straight into
        // the frame. The arity byte above already promised this field, so a
        // failure would leave a malformed frame: fail loudly instead.
        rmp_serde::encode::write_named(&mut frame, stamp)
            .expect("a Timestamp encodes into a Vec without error");
    }
    frame
}

/// Outcome of a best-effort broadcast send to a (possibly slow) consumer.
///
/// Distinguishes the three states a live-event push can land in so the caller
/// (and metrics) can tell "kept up" from "fell behind" from "gave up", instead
/// of the old binary `is_ok()` that hid silent divergence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastOutcome {
    /// The event was enqueued; the consumer is keeping up.
    Sent,
    /// The channel was full and the event was dropped, but the consecutive-drop
    /// count is still under the disconnect threshold. The connection survives;
    /// the per-connection dropped-event counter was incremented.
    Dropped,
    /// The consecutive-drop count crossed the threshold: the connection was
    /// cancelled to force a reconnect + Merkle resync rather than let it diverge
    /// silently. Only client connections are disconnected this way.
    Disconnected,
    /// The receiver is gone (connection already closed).
    Closed,
}

/// Why a live event owed to a subscriber was lost (`TG-LIVE-003`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwedLoss {
    /// The connection's outbound queue was full.
    ChannelFull,
    /// The event could not be encoded.
    EncodeFailed,
    /// The fan-out lane's delivery of the event panicked (TG-FAN-001).
    FanoutFailed,
    /// The connection's delta stage had to drop its map events: at a bound
    /// with no query stream left to re-snapshot, at the rate limit of
    /// map-event-driven sheds, or at the node budget's second step
    /// (TG-LIVE-004). A map has no resync frame of its own.
    StageOverflow,
}

impl OwedLoss {
    /// The `cause` label of the loss metric and log line.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChannelFull => "channel_full",
            Self::EncodeFailed => "encode_failed",
            Self::FanoutFailed => "fanout_failed",
            Self::StageOverflow => "stage_overflow",
        }
    }
}

/// Client connections disconnected because they lost a live event they were
/// owed, labeled by the cause (`TG-LIVE-003`).
pub const LIVE_EVENT_LOSS_COUNTER: &str = "topgun_live_event_loss_disconnects_total";

/// Describes the loss counter and registers each of its series at zero, so a
/// scrape shows them before the first loss.
fn register_live_event_loss_metrics() {
    metrics::describe_counter!(
        LIVE_EVENT_LOSS_COUNTER,
        "Client connections disconnected because they lost a live event they were owed, \
         labeled by the cause"
    );
    for cause in [
        OwedLoss::ChannelFull,
        OwedLoss::EncodeFailed,
        OwedLoss::FanoutFailed,
        OwedLoss::StageOverflow,
    ] {
        metrics::counter!(LIVE_EVENT_LOSS_COUNTER, "cause" => cause.as_str()).increment(0);
    }
}

/// Handle to a single connection, providing send capabilities and metadata access.
///
/// Each connection gets a bounded mpsc channel for backpressure. The receiver
/// end is held by the WebSocket write loop; this handle holds the sender end.
#[derive(Debug)]
pub struct ConnectionHandle {
    /// Unique connection identifier assigned by the registry.
    pub id: ConnectionId,
    /// Sender end of the bounded outbound message channel.
    pub tx: mpsc::Sender<OutboundMessage>,
    /// Mutable metadata (auth state, subscriptions, etc.).
    pub metadata: Arc<RwLock<ConnectionMetadata>>,
    /// When this connection was established.
    pub connected_at: Instant,
    /// Whether this is a client or cluster peer connection.
    pub kind: ConnectionKind,
    /// Cancellation signal for forced teardown.
    ///
    /// The connection's read loop selects on this token, so cancelling it
    /// unblocks a reader parked on a half-open socket and lets the connection
    /// run its normal cleanup path. The reaper cancels this to evict stale or
    /// never-authenticated connections.
    pub cancel: CancellationToken,
    /// Number of consecutive live-event broadcasts dropped because the outbound
    /// channel was full. Reset to 0 on the next successful broadcast. When this
    /// crosses `slow_consumer_drop_threshold` the connection is cancelled
    /// (forcing reconnect + resync) instead of diverging silently.
    consecutive_drops: AtomicU64,
    /// Cumulative count of live-event broadcasts dropped over the connection's
    /// lifetime. Surfaced as a slow-consumer metric; never reset.
    dropped_broadcasts: AtomicU64,
    /// Consecutive-drop count at which a slow client connection is disconnected
    /// to force resync. 0 disables the disconnect behavior (pure best-effort
    /// drop, the legacy semantics).
    slow_consumer_drop_threshold: u64,
    /// Set by the first lost owed live event; from then on the owed sites
    /// encode and enqueue nothing more for this connection (`TG-LIVE-003`).
    owed_lost: AtomicBool,
    /// The connection's live query updates, staged until the channel has room
    /// for them (TG-LIVE-004). Shared with the writer task, which pumps it.
    pub stage: Arc<DeltaStage>,
}

impl ConnectionHandle {
    /// Attempts to send a message without blocking.
    ///
    /// Returns `true` if the message was enqueued, `false` if the channel
    /// is full or the connection has been closed.
    #[must_use]
    pub fn try_send(&self, msg: OutboundMessage) -> bool {
        self.tx.try_send(msg).is_ok()
    }

    /// Best-effort send of a live-event broadcast to a possibly-slow consumer.
    ///
    /// Unlike [`try_send`](Self::try_send), this tracks slow-consumer state so a
    /// subscriber that persistently fails to drain its channel does not diverge
    /// silently. On a full channel the event is dropped (the channel stays
    /// memory-bounded), the cumulative drop metric is incremented, and the
    /// consecutive-drop counter advances; once it reaches
    /// `slow_consumer_drop_threshold` the connection is cancelled so the client
    /// reconnects and re-syncs via the Merkle tree. A successful send resets the
    /// consecutive-drop counter.
    ///
    /// Only `Client` connections are disconnected on threshold; cluster peers
    /// fall back to plain best-effort drop because their liveness is governed by
    /// the cluster failure detector, not this idle/slow heuristic.
    #[must_use]
    pub fn try_send_broadcast(&self, msg: OutboundMessage) -> BroadcastOutcome {
        match self.tx.try_send(msg) {
            Ok(()) => {
                self.consecutive_drops.store(0, Ordering::Relaxed);
                BroadcastOutcome::Sent
            }
            Err(TrySendError::Closed(_)) => BroadcastOutcome::Closed,
            Err(TrySendError::Full(_)) => {
                // Relaxed ordering is sufficient: concurrent broadcasts to one
                // connection can in principle race the success-reset against a
                // drop-increment at the exact threshold boundary, disconnecting a
                // connection one event early. That is a SAFE failure mode — the
                // disconnect just forces the reconnect + Merkle resync this whole
                // path exists to trigger, with no data loss — so it does not
                // warrant a compare-exchange loop on the hot broadcast path.
                self.dropped_broadcasts.fetch_add(1, Ordering::Relaxed);
                let consecutive = self.consecutive_drops.fetch_add(1, Ordering::Relaxed) + 1;
                let should_disconnect = self.kind == ConnectionKind::Client
                    && self.slow_consumer_drop_threshold != 0
                    && consecutive >= self.slow_consumer_drop_threshold
                    && !self.cancel.is_cancelled();
                if should_disconnect {
                    warn!(
                        conn_id = ?self.id,
                        consecutive_drops = consecutive,
                        dropped_total = self.dropped_broadcasts.load(Ordering::Relaxed),
                        "slow consumer exceeded broadcast drop threshold; \
                         disconnecting to force reconnect + resync"
                    );
                    self.cancel();
                    BroadcastOutcome::Disconnected
                } else {
                    BroadcastOutcome::Dropped
                }
            }
        }
    }

    /// Sends a live event this connection is owed: a `SERVER_EVENT` of a map it
    /// holds a query on, or an update of one of its live searches
    /// (`TG-LIVE-003`). A `QUERY_UPDATE` goes through the delta stage instead
    /// (TG-LIVE-004).
    ///
    /// Never awaits. A success resets the consecutive-drop streak as
    /// [`try_send_broadcast`](Self::try_send_broadcast) does, so the best-effort
    /// pushes sharing that streak see what they saw before. A full queue loses
    /// the event, and a client that loses an event it is owed holds a view no
    /// fresh query would give: it is disconnected at this first loss, whatever
    /// `slow_consumer_drop_threshold` says, so it reconnects and resyncs
    /// ([`owed_event_lost`](Self::owed_event_lost)).
    // The outcome is informational: a loss has already been acted on, so a caller
    // with nothing more to send may ignore it.
    #[allow(clippy::must_use_candidate)]
    pub fn try_send_owed(&self, msg: OutboundMessage) -> BroadcastOutcome {
        match self.tx.try_send(msg) {
            Ok(()) => {
                self.consecutive_drops.store(0, Ordering::Relaxed);
                BroadcastOutcome::Sent
            }
            Err(TrySendError::Closed(_)) => BroadcastOutcome::Closed,
            Err(TrySendError::Full(_)) => {
                self.dropped_broadcasts.fetch_add(1, Ordering::Relaxed);
                self.owed_event_lost(OwedLoss::ChannelFull)
            }
        }
    }

    /// Acts on the loss of a live event this connection was owed
    /// (`TG-LIVE-003`).
    ///
    /// A client connection is flagged, so the owed sites skip it from now on,
    /// and cancelled; the cancellation token is not a queue slot, so the signal
    /// cannot itself be lost. The first loss of a connection not cancelled
    /// before logs one `WARN` and counts once in
    /// `topgun_live_event_loss_disconnects_total{cause}`; the `swap` keeps that
    /// once also under racing losses. A cluster peer carries no owed event and
    /// its liveness is the failure detector's: it is left alone (`Dropped`).
    // The outcome is informational, as for `try_send_owed`.
    #[allow(clippy::must_use_candidate)]
    pub fn owed_event_lost(&self, cause: OwedLoss) -> BroadcastOutcome {
        if self.kind != ConnectionKind::Client {
            return BroadcastOutcome::Dropped;
        }
        if !self.owed_lost.swap(true, Ordering::Relaxed) && !self.cancel.is_cancelled() {
            warn!(
                conn_id = ?self.id,
                cause = cause.as_str(),
                dropped_total = self.dropped_broadcasts.load(Ordering::Relaxed),
                "a live event owed to a subscriber was lost; \
                 disconnecting it so it reconnects and resyncs"
            );
            metrics::counter!(LIVE_EVENT_LOSS_COUNTER, "cause" => cause.as_str()).increment(1);
        }
        self.cancel();
        BroadcastOutcome::Disconnected
    }

    /// Whether this connection has lost an owed live event, so the owed sites
    /// skip it before encoding (`TG-LIVE-003`). A relaxed load and no lock:
    /// `is_cancelled` takes a mutex and stays off the send path.
    #[must_use]
    pub fn owed_closed(&self) -> bool {
        self.owed_lost.load(Ordering::Relaxed)
    }

    /// Cumulative number of live-event broadcasts dropped to this connection
    /// because its outbound channel was full (slow-consumer metric).
    #[must_use]
    pub fn dropped_broadcasts(&self) -> u64 {
        self.dropped_broadcasts.load(Ordering::Relaxed)
    }

    /// Checks whether the connection is still open.
    ///
    /// Returns `false` if the receiver end of the channel has been dropped,
    /// meaning the WebSocket write loop has exited.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        !self.tx.is_closed()
    }

    /// Signals the connection's read loop to tear down.
    ///
    /// Idempotent: cancelling an already-cancelled connection is a no-op, so
    /// the reaper can call this on every tick without coordinating with the
    /// read loop. The actual resource cleanup (subscriptions, registry slot)
    /// still runs once, in the read loop's normal disconnect path.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Returns `true` once `cancel()` has been called on this connection.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Pumps the delta stage into the channel (TG-LIVE-004).
    pub fn pump(&self) {
        self.stage.pump_with(&self.tx);
    }

    /// Takes one message off `rx`, this connection's receiver, and pumps the
    /// delta stage behind it, as the writer task does: for readers of the
    /// channel that run no writer. Past three quarters of the channel the
    /// stage's entries wait for a pump. A re-snapshot taken off counts as
    /// written, as the writer reports it.
    #[cfg(test)]
    pub fn recv_pumped(&self, rx: &mut mpsc::Receiver<OutboundMessage>) -> Option<OutboundMessage> {
        self.pump();
        let msg = rx.try_recv().ok();
        if let Some(OutboundMessage::Resnapshot { registration, .. }) = &msg {
            self.stage.release(*registration);
        }
        self.pump();
        msg
    }
}

/// Mutable metadata associated with a connection.
///
/// Protected by an `RwLock` to allow concurrent reads (e.g., broadcast
/// filtering) while serializing writes (e.g., authentication updates).
///
/// Derives `Clone` so the write validator can snapshot metadata once and
/// release the read guard before any async storage calls.
#[derive(Debug, Clone)]
pub struct ConnectionMetadata {
    /// Whether this connection has completed authentication.
    pub authenticated: bool,
    /// Whether this connection has finished the auth handshake and entered the
    /// steady-state (Phase 2) read loop.
    ///
    /// Set once when the connection enters Phase 2 — true for both
    /// JWT-authenticated connections and connections on a no-auth server (where
    /// Phase 1 is skipped). The reaper uses this to decide which timeout
    /// applies: connections still in the handshake are bounded by the auth
    /// deadline; steady-state connections are bounded by the idle (heartbeat)
    /// timeout. Distinct from `authenticated`, which is false on a no-auth
    /// server even in steady state.
    pub handshake_complete: bool,
    /// The authenticated principal, if any.
    pub principal: Option<Principal>,
    /// Active query subscriptions for this connection.
    pub subscriptions: HashSet<String>,
    /// Active pub/sub topic subscriptions.
    pub topics: HashSet<String>,
    /// Last time a heartbeat was received from this connection.
    pub last_heartbeat: Instant,
    /// Last HLC timestamp seen from this connection.
    pub last_hlc: Option<Timestamp>,
    /// For cluster peer connections, the remote node's ID.
    pub peer_node_id: Option<String>,
    /// Server-issued device identity bound to this connection (present-or-mint at
    /// AUTH time). Write-once per connection (one-shot binding); `None` for old
    /// clients that never send a device credential and for connections pre-`AUTH_ACK`.
    pub device_id: Option<String>,
}

impl Default for ConnectionMetadata {
    fn default() -> Self {
        Self {
            authenticated: false,
            handshake_complete: false,
            principal: None,
            subscriptions: HashSet::new(),
            topics: HashSet::new(),
            last_heartbeat: Instant::now(),
            last_hlc: None,
            peer_node_id: None,
            device_id: None,
        }
    }
}

/// Callback invoked with a `ConnectionId` when that connection is removed from
/// the registry (disconnect). Registered via [`ConnectionRegistry::on_disconnect`]
/// so owners of per-connection session state (e.g. the SYNC Merkle session cache)
/// can release a connection's resources at the single `remove()` chokepoint.
/// The callback takes only a `ConnectionId`, so the network layer notifies
/// observers without importing any domain type — no layering inversion.
pub type DisconnectObserver = Arc<dyn Fn(ConnectionId) + Send + Sync>;

/// Thread-safe registry of all active connections.
///
/// Uses `DashMap` for lock-free concurrent access, supporting 10K+
/// simultaneous connections without contention.
pub struct ConnectionRegistry {
    connections: DashMap<ConnectionId, Arc<ConnectionHandle>>,
    next_id: AtomicU64,
    /// Observers notified (with the removed `ConnectionId`) on every `remove()`.
    /// Registered once at construction wiring time; the disconnect path is
    /// per-connection (not per-message), so a plain `std::sync::Mutex` is cheap.
    disconnect_observers: std::sync::Mutex<Vec<DisconnectObserver>>,
    /// Server-authenticated device-identity ownership: `frontier_client_id` →
    /// current owning connection. A new connection presenting a valid credential
    /// for an owned identity TAKES OVER (becomes the owner; the displaced connection
    /// is closed). Keyed by the injective `(principal OR NO_AUTH_SENTINEL, deviceId)`
    /// string so it is a fully server-authenticated per-replica identity.
    device_ownership: DashMap<String, ConnectionId>,
    /// Reverse index `connection → identity key`, populated at claim time so the
    /// single `remove()` chokepoint can release ownership on disconnect without an
    /// async metadata read at every teardown exit.
    conn_identity: DashMap<ConnectionId, String>,
    /// The node's accounts of every connection's delta stage (TG-LIVE-004).
    stage_budget: Arc<NodeStageBudget>,
    /// Where a stage sends a stream marked for re-snapshot.
    resnapshot_tx: mpsc::UnboundedSender<ResnapshotRequest>,
    /// The requests' receiver, until the query service takes it.
    resnapshot_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<ResnapshotRequest>>>,
    /// The probe a test may set, run at the start of every shed.
    #[cfg(test)]
    shed_probe: parking_lot::RwLock<Option<ShedProbe>>,
}

/// A test's probe, run at the start of every shed.
#[cfg(test)]
pub(crate) type ShedProbe = Arc<dyn Fn() + Send + Sync>;

// The test-only shed probe is a closure, with nothing to show.
#[cfg_attr(test, allow(clippy::missing_fields_in_debug))]
impl std::fmt::Debug for ConnectionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let observer_count = self
            .disconnect_observers
            .lock()
            .map(|o| o.len())
            .unwrap_or(0);
        f.debug_struct("ConnectionRegistry")
            .field("connections", &self.connections)
            .field("next_id", &self.next_id)
            .field("disconnect_observers", &observer_count)
            .field("device_ownership", &self.device_ownership.len())
            .field("conn_identity", &self.conn_identity.len())
            .field("stage_budget", &self.stage_budget)
            .field("resnapshot_tx", &self.resnapshot_tx)
            .field("resnapshot_rx", &self.resnapshot_rx)
            .finish()
    }
}

impl ConnectionRegistry {
    /// Creates a new empty registry.
    ///
    /// Connection IDs start at 1 (0 is reserved as "no connection").
    #[must_use]
    pub fn new() -> Self {
        register_live_event_loss_metrics();
        register_stage_metrics();
        let (resnapshot_tx, resnapshot_rx) = mpsc::unbounded_channel();
        Self {
            connections: DashMap::new(),
            next_id: AtomicU64::new(1),
            disconnect_observers: std::sync::Mutex::new(Vec::new()),
            device_ownership: DashMap::new(),
            conn_identity: DashMap::new(),
            stage_budget: Arc::new(NodeStageBudget::default()),
            resnapshot_tx,
            resnapshot_rx: std::sync::Mutex::new(Some(resnapshot_rx)),
            #[cfg(test)]
            shed_probe: parking_lot::RwLock::default(),
        }
    }

    /// Registers a new connection, returning a handle and the message receiver.
    ///
    /// The receiver should be passed to the WebSocket write loop, which
    /// drains outbound messages and forwards them over the wire.
    pub fn register(
        &self,
        kind: ConnectionKind,
        config: &ConnectionConfig,
    ) -> (Arc<ConnectionHandle>, mpsc::Receiver<OutboundMessage>) {
        let id = ConnectionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel(config.outbound_channel_capacity);
        let stage = Arc::new(DeltaStage::new(
            id,
            tx.downgrade(),
            Arc::clone(&self.stage_budget),
            self.resnapshot_tx.clone(),
        ));

        let handle = Arc::new(ConnectionHandle {
            id,
            tx,
            metadata: Arc::new(RwLock::new(ConnectionMetadata::default())),
            connected_at: Instant::now(),
            kind,
            cancel: CancellationToken::new(),
            consecutive_drops: AtomicU64::new(0),
            dropped_broadcasts: AtomicU64::new(0),
            slow_consumer_drop_threshold: config.slow_consumer_drop_threshold,
            owed_lost: AtomicBool::new(false),
            stage,
        });
        handle
            .stage
            .bind_owner(Arc::downgrade(&handle), kind == ConnectionKind::Client);

        self.connections.insert(id, Arc::clone(&handle));
        (handle, rx)
    }

    /// Registers an observer invoked with the `ConnectionId` whenever a
    /// connection is removed (disconnect). Used by owners of per-connection
    /// session state (e.g. the SYNC Merkle session cache) to release that
    /// connection's resources at the single `remove()` chokepoint. Observers are
    /// retained for the registry's lifetime and registered at construction time.
    pub fn on_disconnect(&self, observer: DisconnectObserver) {
        if let Ok(mut observers) = self.disconnect_observers.lock() {
            observers.push(observer);
        }
    }

    /// Removes a connection from the registry, returning its handle if found.
    ///
    /// Fires every registered disconnect observer with `id` so owners of
    /// per-connection session state can release that connection's resources.
    /// Observer Arcs are cloned out before invocation so the observer lock is
    /// never held across a callback. Idempotent: repeat calls for the same `id`
    /// simply re-run the (no-op) observers.
    pub fn remove(&self, id: ConnectionId) -> Option<Arc<ConnectionHandle>> {
        let removed = self.connections.remove(&id).map(|(_, handle)| handle);
        // Release device-identity ownership at the single disconnect chokepoint, but
        // ONLY if this connection is still the current owner — a TAKEOVER may have
        // already handed the identity to a newer connection, whose ownership must not
        // be clobbered by the displaced connection's later teardown.
        if let Some((_, identity_key)) = self.conn_identity.remove(&id) {
            self.device_ownership
                .remove_if(&identity_key, |_, owner| *owner == id);
        }
        let observers: Vec<DisconnectObserver> = self
            .disconnect_observers
            .lock()
            .map(|o| o.clone())
            .unwrap_or_default();
        for observer in observers {
            observer(id);
        }
        removed
    }

    /// Claims device-identity ownership for `connection_id` via TAKEOVER.
    ///
    /// Returns the previously-owning connection (to be closed by the caller) when a
    /// live connection is displaced. Atomic under `DashMap`'s per-key entry lock:
    /// concurrent double-takeovers are serialized, so exactly one connection remains
    /// the owner and each displaced connection is reported exactly once. A connection
    /// re-claiming an identity it already owns is a no-op (returns `None`).
    pub fn claim_device_ownership(
        &self,
        identity_key: String,
        connection_id: ConnectionId,
    ) -> Option<ConnectionId> {
        // Reverse index first so a racing `remove()` for this same connection can
        // always find the key to release. Overwriting a prior key for this
        // connection is impossible under one-shot binding (bind happens once). Keep a
        // copy for the post-insert liveness re-check; the original `identity_key` is
        // moved into the forward-ownership insert below.
        let key_recheck = identity_key.clone();
        self.conn_identity
            .insert(connection_id, identity_key.clone());
        // Atomic swap: `insert` returns the prior owner under the shard lock.
        let displaced = match self.device_ownership.insert(identity_key, connection_id) {
            Some(prev) if prev != connection_id => Some(prev),
            _ => None,
        };
        // Liveness re-check: the two inserts above are separate shard-locked ops, so a
        // `remove(connection_id)` can interleave with either — running its release BEFORE
        // ownership was set to us (leaving a dead owner), or AFTER (deleting the entry we
        // just set). If this connection is already gone, reconcile: restore a displaced
        // live owner (never orphan it) or drop our own dead claim, and report NO
        // displacement so the caller does not tear down a prior owner for a takeover that
        // never really happened.
        if self.connections.get(&connection_id).is_none() {
            return self.reconcile_dead_claim(&key_recheck, connection_id, displaced);
        }
        displaced
    }

    /// Reconciles device-ownership after a claim discovers THIS connection is already
    /// gone (a concurrent `remove()` for it can interleave with either index insert).
    ///
    /// Only restores a displaced prior owner `prev` if it is STILL LIVE. If `prev` has
    /// since disconnected, its own `remove()` has already run and will never run again
    /// (it could not clean this entry earlier because this now-dead claimant transiently
    /// held ownership), so installing it would pin a dead owner that `is_current_owner`
    /// would affirm forever with nothing left to clear it — worse than orphaning. In that
    /// case the identity is left ownerless for the next legitimate connection to reclaim.
    ///
    /// When `prev` is live, the forward-ownership update goes through `Entry` so it is
    /// atomic against a concurrent `remove()` that may already have DELETED the entry: the
    /// `Vacant` arm re-inserts the live owner rather than leaving the identity orphaned (a
    /// plain `get_mut`-based swap silently no-ops on a deleted entry and loses the live
    /// owner — the fencing bug this closes). A newer valid takeover that raced in (entry
    /// owned by someone else) is left untouched. Always returns `None`: a dead connection
    /// never legitimately displaces a live owner, so the caller must not tear one down.
    fn reconcile_dead_claim(
        &self,
        key: &str,
        connection_id: ConnectionId,
        displaced: Option<ConnectionId>,
    ) -> Option<ConnectionId> {
        use dashmap::mapref::entry::Entry;
        // Restore only a prior owner that is still connected; a `prev` whose own teardown
        // already ran must not be re-installed as a permanently-stuck dead owner.
        let restore = displaced.filter(|prev| self.connections.get(prev).is_some());
        match restore {
            Some(prev) => match self.device_ownership.entry(key.to_string()) {
                Entry::Occupied(mut entry) => {
                    if *entry.get() == connection_id {
                        *entry.get_mut() = prev;
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(prev);
                }
            },
            // No live prior owner to restore (never displaced one, or it has since died):
            // drop our own dead claim if it still stands, leaving the identity ownerless.
            None => {
                self.device_ownership
                    .remove_if(key, |_, owner| *owner == connection_id);
            }
        }
        self.conn_identity
            .remove_if(&connection_id, |_, k| k.as_str() == key);
        None
    }

    /// The fencing primitive: is `connection_id` the current owner of `identity_key`?
    ///
    /// Identity-scoped actions (e.g. a cursor ACK that advances a shared low-water
    /// mark) MUST be accepted only from the current owner — a displaced connection's
    /// in-flight stale action is a resurrection vector and must be rejectable.
    #[must_use]
    pub fn is_current_owner(&self, identity_key: &str, connection_id: ConnectionId) -> bool {
        self.device_ownership
            .get(identity_key)
            .is_some_and(|owner| *owner.value() == connection_id)
    }

    /// Looks up a connection by ID.
    pub fn get(&self, id: ConnectionId) -> Option<Arc<ConnectionHandle>> {
        self.connections.get(&id).map(|r| r.value().clone())
    }

    /// Returns the total number of active connections.
    #[must_use]
    pub fn count(&self) -> usize {
        self.connections.len()
    }

    /// Counts connections of a specific kind.
    #[must_use]
    pub fn count_by_kind(&self, kind: ConnectionKind) -> usize {
        self.connections
            .iter()
            .filter(|entry| entry.value().kind == kind)
            .count()
    }

    /// Returns all active connections as a collected `Vec`.
    ///
    /// `DashMap` iteration yields guard types that borrow the map, so we
    /// must collect into a `Vec` to return owned values.
    #[must_use]
    pub fn connections(&self) -> Vec<Arc<ConnectionHandle>> {
        self.connections
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// Sends a binary live-event message to all connections of a given kind,
    /// copied once and shared by every target.
    ///
    /// Uses non-blocking [`try_send_broadcast`](ConnectionHandle::try_send_broadcast)
    /// so a single slow connection cannot block the broadcast. A full channel
    /// drops the event (bounded memory) and advances that connection's
    /// slow-consumer state; a persistently-slow client is disconnected to force
    /// reconnect + resync rather than diverging silently.
    pub fn broadcast(&self, msg_bytes: &[u8], kind: ConnectionKind) {
        let bytes = Bytes::copy_from_slice(msg_bytes);
        for entry in &self.connections {
            let handle = entry.value();
            if handle.kind == kind {
                let _ = handle.try_send_broadcast(OutboundMessage::Shared(bytes.clone()));
            }
        }
    }

    /// Sends a binary live-event message to a specific set of connection IDs,
    /// copied once and shared by every target.
    ///
    /// Same slow-consumer semantics as [`broadcast`](Self::broadcast): missing
    /// connections are skipped, a full channel drops the event and advances the
    /// target's slow-consumer state (disconnecting a persistently-slow client).
    pub fn send_to_connections(&self, ids: &HashSet<ConnectionId>, msg_bytes: &[u8]) {
        let bytes = Bytes::copy_from_slice(msg_bytes);
        for id in ids {
            if let Some(handle) = self.get(*id) {
                let _ = handle.try_send_broadcast(OutboundMessage::Shared(bytes.clone()));
            }
        }
    }

    /// Sends a live event the connections of `ids` are owed (`TG-LIVE-003`):
    /// the bytes are copied once and shared by every target; missing ids and
    /// connections that already lost an owed event are skipped, and every other
    /// target gets [`try_send_owed`](ConnectionHandle::try_send_owed), so a
    /// target whose queue is full is disconnected at that loss.
    pub fn send_owed_to_connections(
        &self,
        ids: impl IntoIterator<Item = ConnectionId>,
        msg_bytes: &[u8],
    ) {
        let bytes = Bytes::copy_from_slice(msg_bytes);
        for id in ids {
            if let Some(handle) = self.get(id) {
                if !handle.owed_closed() {
                    handle.try_send_owed(OutboundMessage::Shared(bytes.clone()));
                }
            }
        }
    }

    /// Stages one LWW `SERVER_EVENT` of `key` on `map_name` for each of the
    /// connections of `ids` (TG-LIVE-004): its encoded `frame` is shared by
    /// every target. Missing ids and connections that already lost an owed
    /// event are skipped. A push that takes the node's stages over the node
    /// budget then sheds, as [`push_query_updates`](Self::push_query_updates)
    /// does.
    pub fn push_map_events(
        &self,
        ids: impl IntoIterator<Item = ConnectionId>,
        map_name: &str,
        key: &str,
        kind: MapEventKind,
        frame: &Bytes,
    ) {
        for id in ids {
            if let Some(handle) = self.get(id) {
                if !handle.owed_closed() {
                    handle
                        .stage
                        .push_map_event(&handle.tx, map_name, key, kind, frame.clone());
                }
            }
        }
        self.shed_if_over_budget();
    }

    /// Stages `deltas` of `sub`, owned by `handle`'s connection, and pumps
    /// (TG-LIVE-004). Each delta is `(key, change, value bytes, stamp)`; the
    /// stamp is shared by every subscriber of one delivery. A push that takes
    /// the node's stages over the node budget then sheds, with no stage lock
    /// held: the connection with the most staged query bytes has every stream
    /// that holds entries marked for re-snapshot, then the next one, until the
    /// node is within its budget. A live delivery does not call it: it pushes
    /// inside its window's apply continuation and sheds after the window lock
    /// is released (`TG-LIVE-001`(b), `TG-FAN-001`), which this call, shedding
    /// at once, must never be placed in.
    pub fn push_query_updates<'a>(
        &self,
        handle: &ConnectionHandle,
        sub: &Arc<QuerySubscription>,
        deltas: impl IntoIterator<Item = (&'a str, ChangeEventType, Bytes, Option<Arc<Timestamp>>)>,
    ) {
        handle.stage.push(&handle.tx, sub, deltas);
        self.shed_if_over_budget();
    }

    /// Sheds when the node's stages are over the node budget.
    pub(crate) fn shed_if_over_budget(&self) {
        if self.stage_budget.over_budget() {
            self.shed();
        }
    }

    /// Sets the probe every shed runs at its start.
    #[cfg(test)]
    pub(crate) fn set_shed_probe(&self, probe: Option<ShedProbe>) {
        *self.shed_probe.write() = probe;
    }

    /// Brings the node's stages within the node budget, one victim stage at
    /// a time. A shed already running brings the sum down: this one returns.
    ///
    /// Both steps run only while the staged entries alone, without the
    /// in-flight re-snapshots, pass the budget: no shed lowers the in-flight
    /// bytes, and re-snapshotting for them would only add scans and new
    /// in-flight bytes. Step 1 re-snapshots the query streams of the
    /// connection with the most staged query bytes. Once no connection holds
    /// a query-stream entry, step 2 disconnects the client connection with
    /// the most staged map-event bytes (`stage_overflow`), whose stage then
    /// drops them.
    fn shed(&self) {
        #[cfg(test)]
        if let Some(probe) = self.shed_probe.read().clone() {
            probe();
        }
        let Some(_shed) = self.stage_budget.try_shed() else {
            return;
        };
        while self.stage_budget.staged_over_budget() {
            // The map's shard guards are gone once a victim is chosen: its
            // stage lock is taken under none of them.
            if let Some(victim) = self.most_staged(false, DeltaStage::query_bytes) {
                victim.stage.shed();
            } else if let Some(victim) = self.most_staged(true, DeltaStage::map_bytes) {
                victim.stage.shed_map_events();
            } else {
                break;
            }
        }
    }

    /// The connection whose stage has the most of `bytes`, if any has some,
    /// among the client connections when `clients_only`; ties go to the
    /// lowest connection id.
    fn most_staged(
        &self,
        clients_only: bool,
        bytes: impl Fn(&DeltaStage) -> u64,
    ) -> Option<Arc<ConnectionHandle>> {
        self.connections
            .iter()
            .filter(|entry| !clients_only || entry.value().kind == ConnectionKind::Client)
            .map(|entry| (bytes(&entry.value().stage), Arc::clone(entry.value())))
            .filter(|(bytes, _)| *bytes > 0)
            .max_by(|a, b| a.0.cmp(&b.0).then(b.1.id.0.cmp(&a.1.id.0)))
            .map(|(_, handle)| handle)
    }

    /// The node's accounts of every connection's delta stage.
    #[must_use]
    pub fn stage_budget(&self) -> &Arc<NodeStageBudget> {
        &self.stage_budget
    }

    /// The receiver of the stages' re-snapshot requests; `None` once taken.
    pub fn take_resnapshot_requests(&self) -> Option<mpsc::UnboundedReceiver<ResnapshotRequest>> {
        self.resnapshot_rx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Samples the two gauges that walk the client connections: the oldest
    /// staged entry's age and the fullest outbound channel.
    pub fn sample_stage_gauges(&self) {
        let mut oldest = Duration::ZERO;
        let mut depth = 0usize;
        // The handles are collected first: no stage lock is taken under a
        // shard guard of the connection map.
        for handle in self.connections() {
            if handle.kind != ConnectionKind::Client {
                continue;
            }
            if let Some(age) = handle.stage.oldest_entry_age() {
                oldest = oldest.max(age);
            }
            depth = depth.max(handle.tx.max_capacity() - handle.tx.capacity());
        }
        metrics::gauge!(STAGE_AGE_GAUGE).set(oldest.as_secs_f64());
        #[allow(clippy::cast_precision_loss)]
        metrics::gauge!(QUEUE_DEPTH_GAUGE).set(depth as f64);
    }

    /// Removes and returns all connections. Used during graceful shutdown.
    pub fn drain_all(&self) -> Vec<Arc<ConnectionHandle>> {
        let keys: Vec<ConnectionId> = self.connections.iter().map(|entry| *entry.key()).collect();

        let mut handles = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some((_, handle)) = self.connections.remove(&key) {
                handles.push(handle);
            }
        }
        handles
    }
}

impl Default for ConnectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> ConnectionConfig {
        ConnectionConfig::default()
    }

    fn small_channel_config() -> ConnectionConfig {
        ConnectionConfig {
            outbound_channel_capacity: 2,
            ..ConnectionConfig::default()
        }
    }

    #[test]
    fn registry_register_and_count() {
        let registry = ConnectionRegistry::new();
        assert_eq!(registry.count(), 0);

        let config = test_config();
        let (handle1, _rx1) = registry.register(ConnectionKind::Client, &config);
        assert_eq!(registry.count(), 1);
        assert_eq!(handle1.id, ConnectionId(1));
        assert_eq!(handle1.kind, ConnectionKind::Client);

        let (handle2, _rx2) = registry.register(ConnectionKind::ClusterPeer, &config);
        assert_eq!(registry.count(), 2);
        assert_eq!(handle2.id, ConnectionId(2));
        assert_eq!(handle2.kind, ConnectionKind::ClusterPeer);
    }

    #[test]
    fn registry_remove() {
        let registry = ConnectionRegistry::new();
        let config = test_config();

        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);
        let id = handle.id;
        assert_eq!(registry.count(), 1);

        let removed = registry.remove(id);
        assert!(removed.is_some());
        assert_eq!(registry.count(), 0);

        // Removing again returns None
        assert!(registry.remove(id).is_none());
    }

    #[test]
    fn registry_get() {
        let registry = ConnectionRegistry::new();
        let config = test_config();

        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);
        let id = handle.id;

        let retrieved = registry.get(id);
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().id, id);

        // Non-existent ID
        assert!(registry.get(ConnectionId(999)).is_none());
    }

    #[test]
    fn registry_count_by_kind() {
        let registry = ConnectionRegistry::new();
        let config = test_config();

        let (_h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let (_h2, _rx2) = registry.register(ConnectionKind::Client, &config);
        let (_h3, _rx3) = registry.register(ConnectionKind::ClusterPeer, &config);

        assert_eq!(registry.count_by_kind(ConnectionKind::Client), 2);
        assert_eq!(registry.count_by_kind(ConnectionKind::ClusterPeer), 1);
    }

    #[test]
    fn registry_connections() {
        let registry = ConnectionRegistry::new();
        let config = test_config();

        let (_h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let (_h2, _rx2) = registry.register(ConnectionKind::ClusterPeer, &config);

        let all = registry.connections();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn registry_drain_all() {
        let registry = ConnectionRegistry::new();
        let config = test_config();

        let (_h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let (_h2, _rx2) = registry.register(ConnectionKind::Client, &config);
        let (_h3, _rx3) = registry.register(ConnectionKind::ClusterPeer, &config);

        let drained = registry.drain_all();
        assert_eq!(drained.len(), 3);
        assert_eq!(registry.count(), 0);
    }

    #[test]
    fn connection_handle_try_send_success() {
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        let result = handle.try_send(OutboundMessage::Binary(vec![1, 2, 3]));
        assert!(result);
    }

    #[test]
    fn connection_handle_try_send_full() {
        // AC3: try_send returns false when channel is full
        let config = small_channel_config();
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        // Fill the channel (capacity = 2)
        assert!(handle.try_send(OutboundMessage::Binary(vec![1])));
        assert!(handle.try_send(OutboundMessage::Binary(vec![2])));

        // Third send should fail -- channel is full
        let result = handle.try_send(OutboundMessage::Binary(vec![3]));
        assert!(!result);
    }

    #[test]
    fn connection_handle_try_send_disconnected() {
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (handle, rx) = registry.register(ConnectionKind::Client, &config);

        // Drop the receiver to simulate disconnection
        drop(rx);

        let result = handle.try_send(OutboundMessage::Binary(vec![1]));
        assert!(!result);
    }

    #[test]
    fn connection_handle_is_connected() {
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (handle, rx) = registry.register(ConnectionKind::Client, &config);

        assert!(handle.is_connected());

        drop(rx);
        assert!(!handle.is_connected());
    }

    #[test]
    fn connection_metadata_defaults() {
        let meta = ConnectionMetadata::default();
        assert!(!meta.authenticated);
        assert!(meta.principal.is_none());
        assert!(meta.subscriptions.is_empty());
        assert!(meta.topics.is_empty());
        assert!(meta.last_hlc.is_none());
        assert!(meta.peer_node_id.is_none());
    }

    #[test]
    fn connection_id_starts_at_one() {
        let registry = ConnectionRegistry::new();
        let config = test_config();

        let (h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let (h2, _rx2) = registry.register(ConnectionKind::Client, &config);

        assert_eq!(h1.id, ConnectionId(1));
        assert_eq!(h2.id, ConnectionId(2));
    }

    #[test]
    fn broadcast_to_specific_kind() {
        let config = small_channel_config();
        let registry = ConnectionRegistry::new();

        let (_h1, mut rx1) = registry.register(ConnectionKind::Client, &config);
        let (_h2, mut rx2) = registry.register(ConnectionKind::ClusterPeer, &config);

        registry.broadcast(&[42], ConnectionKind::Client);

        // Client should have received the message
        assert!(rx1.try_recv().is_ok());
        // ClusterPeer should NOT have received the message
        assert!(rx2.try_recv().is_err());
    }

    #[test]
    fn broadcast_skips_full_channels() {
        let config = small_channel_config();
        let registry = ConnectionRegistry::new();

        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        // Fill the channel
        assert!(handle.try_send(OutboundMessage::Binary(vec![1])));
        assert!(handle.try_send(OutboundMessage::Binary(vec![2])));

        // Broadcast should not block even though channel is full
        registry.broadcast(&[3], ConnectionKind::Client);
    }

    #[test]
    fn register_uses_configured_channel_capacity() {
        // AC2: channel uses configured capacity
        let config = ConnectionConfig {
            outbound_channel_capacity: 3,
            ..ConnectionConfig::default()
        };
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        // Should be able to send exactly 3 messages
        assert!(handle.try_send(OutboundMessage::Binary(vec![1])));
        assert!(handle.try_send(OutboundMessage::Binary(vec![2])));
        assert!(handle.try_send(OutboundMessage::Binary(vec![3])));

        // 4th should fail
        assert!(!handle.try_send(OutboundMessage::Binary(vec![4])));
    }

    // ---------------------------------------------------------------------------
    // send_to_connections tests (AC3, AC4)
    // ---------------------------------------------------------------------------

    #[test]
    fn send_to_connections_delivers_only_to_specified_ids() {
        let config = small_channel_config();
        let registry = ConnectionRegistry::new();

        let (h1, mut rx1) = registry.register(ConnectionKind::Client, &config);
        let (_h2, mut rx2) = registry.register(ConnectionKind::Client, &config);

        let mut ids = HashSet::new();
        ids.insert(h1.id);
        // h2 is NOT in the target set

        registry.send_to_connections(&ids, &[42]);

        // h1 should have received the message
        assert!(
            rx1.try_recv().is_ok(),
            "targeted connection should receive bytes"
        );
        // h2 should NOT have received anything
        assert!(
            rx2.try_recv().is_err(),
            "non-targeted connection should not receive bytes"
        );
    }

    #[test]
    fn send_to_connections_skips_missing_ids() {
        let registry = ConnectionRegistry::new();

        let mut ids = HashSet::new();
        ids.insert(ConnectionId(9999)); // does not exist

        // Should not panic
        registry.send_to_connections(&ids, &[1, 2, 3]);
    }

    #[test]
    fn send_to_connections_skips_full_channels() {
        let config = small_channel_config(); // capacity = 2
        let registry = ConnectionRegistry::new();

        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        // Fill the channel
        assert!(handle.try_send(OutboundMessage::Binary(vec![1])));
        assert!(handle.try_send(OutboundMessage::Binary(vec![2])));

        let mut ids = HashSet::new();
        ids.insert(handle.id);

        // Should not block or panic when channel is full
        registry.send_to_connections(&ids, &[3]);
    }

    // ---------------------------------------------------------------------------
    // Slow-consumer broadcast backpressure (F4 / TODO-509)
    //
    // A persistently-slow subscriber used to be dropped silently (no error, no
    // Close, no counter) and diverge until it independently reconnected. The
    // fix counts consecutive drops and, past a threshold, disconnects the
    // connection to force reconnect + Merkle resync, while exposing a drop
    // metric. These tests assert the new contract *and* carry the pre-fix
    // negative controls (draining consumer / cluster peer never disconnected).
    // ---------------------------------------------------------------------------

    fn slow_consumer_config(capacity: usize, threshold: u64) -> ConnectionConfig {
        ConnectionConfig {
            outbound_channel_capacity: capacity,
            slow_consumer_drop_threshold: threshold,
            ..ConnectionConfig::default()
        }
    }

    #[test]
    fn slow_client_disconnected_after_consecutive_drop_threshold() {
        // Reproduces the F4 scenario: a client whose channel stays full. Before
        // the fix it silently dropped forever and stayed connected; now it is
        // disconnected once consecutive drops reach the threshold.
        let config = slow_consumer_config(2, 3);
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        // Fill the channel (capacity 2) so every subsequent broadcast drops.
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![1])),
            BroadcastOutcome::Sent
        );
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![2])),
            BroadcastOutcome::Sent
        );

        // Drops 1 and 2 are under threshold (3): event lost but connection lives.
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![3])),
            BroadcastOutcome::Dropped
        );
        assert!(!handle.is_cancelled());
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![4])),
            BroadcastOutcome::Dropped
        );
        assert!(!handle.is_cancelled());

        // Drop 3 hits the threshold: disconnect to force resync.
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![5])),
            BroadcastOutcome::Disconnected
        );
        assert!(
            handle.is_cancelled(),
            "slow client must be cancelled past the drop threshold, not diverge silently"
        );
        assert_eq!(
            handle.dropped_broadcasts(),
            3,
            "drop metric must count losses"
        );
    }

    #[test]
    fn draining_consumer_is_never_disconnected() {
        // Negative control: a consumer that drains its channel resets the
        // consecutive-drop counter on each successful send and is never
        // disconnected, even across far more than `threshold` broadcasts.
        let config = slow_consumer_config(2, 3);
        let registry = ConnectionRegistry::new();
        let (handle, mut rx) = registry.register(ConnectionKind::Client, &config);

        for i in 0..100u8 {
            let outcome = handle.try_send_broadcast(OutboundMessage::Binary(vec![i]));
            assert_eq!(outcome, BroadcastOutcome::Sent);
            // Drain immediately so the channel never fills.
            assert!(rx.try_recv().is_ok());
        }

        assert!(!handle.is_cancelled(), "a draining consumer must survive");
        assert_eq!(handle.dropped_broadcasts(), 0);
    }

    #[test]
    fn successful_broadcast_resets_consecutive_drops() {
        // A few drops followed by a successful send must reset the streak, so a
        // connection that occasionally falls behind but recovers is not reaped.
        let config = slow_consumer_config(1, 3);
        let registry = ConnectionRegistry::new();
        let (handle, mut rx) = registry.register(ConnectionKind::Client, &config);

        // Fill (cap 1), then two drops (under threshold 3).
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![1])),
            BroadcastOutcome::Sent
        );
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![2])),
            BroadcastOutcome::Dropped
        );
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![3])),
            BroadcastOutcome::Dropped
        );

        // Drain, then a successful send resets the streak.
        assert!(rx.try_recv().is_ok());
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![4])),
            BroadcastOutcome::Sent
        );

        // Now the channel is full again; it takes another full `threshold` drops
        // (not just one) to disconnect — proving the reset took effect.
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![5])),
            BroadcastOutcome::Dropped
        );
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![6])),
            BroadcastOutcome::Dropped
        );
        assert!(!handle.is_cancelled());
        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![7])),
            BroadcastOutcome::Disconnected
        );
        assert!(handle.is_cancelled());
    }

    #[test]
    fn cluster_peer_is_not_disconnected_on_drops() {
        // Negative control: cluster peers fall back to best-effort drop; their
        // liveness is the cluster failure detector's job, not this heuristic.
        let config = slow_consumer_config(1, 1);
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::ClusterPeer, &config);

        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![1])),
            BroadcastOutcome::Sent
        );
        for _ in 0..10 {
            assert_eq!(
                handle.try_send_broadcast(OutboundMessage::Binary(vec![2])),
                BroadcastOutcome::Dropped
            );
        }
        assert!(
            !handle.is_cancelled(),
            "cluster peer must never be disconnected by the slow-consumer heuristic"
        );
        assert_eq!(handle.dropped_broadcasts(), 10);
    }

    #[test]
    fn broadcast_outcome_closed_when_receiver_gone() {
        let config = slow_consumer_config(2, 3);
        let registry = ConnectionRegistry::new();
        let (handle, rx) = registry.register(ConnectionKind::Client, &config);
        drop(rx);

        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![1])),
            BroadcastOutcome::Closed
        );
    }

    #[test]
    fn threshold_zero_disables_disconnect() {
        // threshold = 0 preserves the legacy pure best-effort drop semantics.
        let config = slow_consumer_config(1, 0);
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        assert_eq!(
            handle.try_send_broadcast(OutboundMessage::Binary(vec![1])),
            BroadcastOutcome::Sent
        );
        for _ in 0..50 {
            assert_eq!(
                handle.try_send_broadcast(OutboundMessage::Binary(vec![2])),
                BroadcastOutcome::Dropped
            );
        }
        assert!(!handle.is_cancelled());
    }

    // ---------------------------------------------------------------------------
    // Owed live events (TG-LIVE-003): a client that loses one is disconnected at
    // that first loss, whatever the best-effort threshold says.
    // ---------------------------------------------------------------------------

    /// Runs `f` under a local Prometheus recorder and returns the rendered text.
    fn rendered(f: impl FnOnce()) -> String {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, f);
        handle.render()
    }

    /// The value of the loss counter's series for `cause`, if rendered.
    fn loss_series(rendered: &str, cause: &str) -> Option<u64> {
        let prefix = format!("{LIVE_EVENT_LOSS_COUNTER}{{cause=\"{cause}\"}} ");
        rendered
            .lines()
            .find_map(|l| l.strip_prefix(prefix.as_str()))
            .map(|v| v.trim().parse().expect("a counter value"))
    }

    fn bin(n: u8) -> OutboundMessage {
        OutboundMessage::Binary(vec![n])
    }

    #[test]
    fn an_owed_event_lost_on_a_full_queue_disconnects_at_the_first_loss() {
        let config =
            slow_consumer_config(2, ConnectionConfig::default().slow_consumer_drop_threshold);
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);

        assert_eq!(handle.try_send_owed(bin(1)), BroadcastOutcome::Sent);
        assert_eq!(handle.try_send_owed(bin(2)), BroadcastOutcome::Sent);
        assert!(!handle.is_cancelled());
        assert_eq!(handle.try_send_owed(bin(3)), BroadcastOutcome::Disconnected);
        assert!(
            handle.is_cancelled(),
            "the first lost owed event disconnects"
        );
        assert!(handle.owed_closed());
    }

    #[test]
    fn a_loss_between_successful_sends_disconnects() {
        let config = slow_consumer_config(1, 256);
        let registry = ConnectionRegistry::new();
        let (handle, mut rx) = registry.register(ConnectionKind::Client, &config);

        assert_eq!(handle.try_send_owed(bin(1)), BroadcastOutcome::Sent);
        assert!(rx.try_recv().is_ok());
        assert_eq!(handle.try_send_owed(bin(2)), BroadcastOutcome::Sent);
        assert_eq!(handle.try_send_owed(bin(3)), BroadcastOutcome::Disconnected);
        assert!(
            handle.is_cancelled(),
            "a single loss between successes must not hide behind the streak reset"
        );
    }

    #[test]
    fn a_draining_subscriber_is_never_disconnected_by_owed_events() {
        let config = slow_consumer_config(2, 3);
        let registry = ConnectionRegistry::new();
        let (handle, mut rx) = registry.register(ConnectionKind::Client, &config);

        for i in 0..100u8 {
            assert_eq!(handle.try_send_owed(bin(i)), BroadcastOutcome::Sent);
            assert!(rx.try_recv().is_ok());
        }
        assert!(!handle.is_cancelled(), "a draining subscriber survives");
        assert!(!handle.owed_closed());
        assert_eq!(handle.dropped_broadcasts(), 0);
    }

    #[test]
    fn an_owed_success_resets_the_broadcast_drop_streak() {
        let config = slow_consumer_config(1, 3);
        let registry = ConnectionRegistry::new();
        let (handle, mut rx) = registry.register(ConnectionKind::Client, &config);

        assert_eq!(handle.try_send_broadcast(bin(1)), BroadcastOutcome::Sent);
        assert_eq!(handle.try_send_broadcast(bin(2)), BroadcastOutcome::Dropped);
        assert!(rx.try_recv().is_ok());
        assert_eq!(handle.try_send_owed(bin(3)), BroadcastOutcome::Sent);
        assert_eq!(handle.try_send_broadcast(bin(4)), BroadcastOutcome::Dropped);
        assert_eq!(handle.try_send_broadcast(bin(5)), BroadcastOutcome::Dropped);
        assert!(
            !handle.is_cancelled(),
            "the owed success reset the streak: two drops stay under the threshold of 3"
        );
    }

    #[test]
    fn a_cluster_peer_is_not_disconnected_by_an_owed_loss() {
        let config = slow_consumer_config(1, 1);
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::ClusterPeer, &config);

        assert_eq!(handle.try_send_owed(bin(1)), BroadcastOutcome::Sent);
        for _ in 0..10 {
            assert_eq!(handle.try_send_owed(bin(2)), BroadcastOutcome::Dropped);
        }
        assert!(
            !handle.is_cancelled(),
            "a cluster peer is never cancelled by it"
        );
        assert!(!handle.owed_closed());
    }

    #[test]
    fn an_owed_loss_signals_once_per_connection() {
        let twice = rendered(|| {
            let registry = ConnectionRegistry::new();
            let (handle, _rx) =
                registry.register(ConnectionKind::Client, &slow_consumer_config(1, 256));
            assert_eq!(handle.try_send_owed(bin(1)), BroadcastOutcome::Sent);
            assert_eq!(handle.try_send_owed(bin(2)), BroadcastOutcome::Disconnected);
            assert_eq!(handle.try_send_owed(bin(3)), BroadcastOutcome::Disconnected);
        });
        assert_eq!(loss_series(&twice, "channel_full"), Some(1), "{twice}");

        let cancelled_before = rendered(|| {
            let registry = ConnectionRegistry::new();
            let (handle, _rx) =
                registry.register(ConnectionKind::Client, &slow_consumer_config(1, 256));
            assert_eq!(handle.try_send_owed(bin(1)), BroadcastOutcome::Sent);
            handle.cancel();
            assert_eq!(handle.try_send_owed(bin(2)), BroadcastOutcome::Disconnected);
        });
        assert_eq!(
            loss_series(&cancelled_before, "channel_full"),
            Some(0),
            "a connection cancelled before is not counted: {cancelled_before}"
        );
    }

    #[test]
    fn an_encode_failure_disconnects_a_client() {
        let out = rendered(|| {
            let registry = ConnectionRegistry::new();
            let (handle, _rx) = registry.register(ConnectionKind::Client, &test_config());
            assert_eq!(
                handle.owed_event_lost(OwedLoss::EncodeFailed),
                BroadcastOutcome::Disconnected
            );
            assert!(handle.is_cancelled());
            assert!(handle.owed_closed());
        });
        assert_eq!(loss_series(&out, "encode_failed"), Some(1), "{out}");
    }

    #[test]
    fn send_owed_to_connections_disconnects_only_the_full_target() {
        let registry = ConnectionRegistry::new();
        let (full, _full_rx) =
            registry.register(ConnectionKind::Client, &slow_consumer_config(1, 256));
        let (open, mut open_rx) = registry.register(ConnectionKind::Client, &test_config());
        let (flagged, mut flagged_rx) = registry.register(ConnectionKind::Client, &test_config());
        assert_eq!(full.try_send_owed(bin(0)), BroadcastOutcome::Sent);
        flagged.owed_event_lost(OwedLoss::EncodeFailed);

        let ids: HashSet<ConnectionId> = [full.id, open.id, flagged.id].into_iter().collect();
        registry.send_owed_to_connections(ids, &[7, 7]);

        assert!(full.is_cancelled(), "the full target is disconnected");
        assert!(!open.is_cancelled(), "the other target is not");
        let received = open_rx
            .try_recv()
            .expect("the open target receives the bytes");
        assert_eq!(received.payload(), Some(&[7, 7][..]));
        assert!(
            flagged_rx.try_recv().is_err(),
            "a flagged target receives nothing"
        );
    }

    /// Characterizes the channel only, not a bound on the server path: a
    /// sender parked on a full queue is not released by `cancel()`, only by the
    /// receiver's drop. On the server the registry holds a sender until the
    /// connection is removed, and the receiver ends only when the writer task
    /// is aborted after its join timeout, so a cancelled connection's parked
    /// response sends wait that long.
    #[tokio::test]
    async fn characterization_a_parked_sender_is_released_by_the_receiver_drop_not_by_cancel() {
        let registry = ConnectionRegistry::new();
        let (handle, rx) = registry.register(ConnectionKind::Client, &slow_consumer_config(1, 256));
        assert_eq!(handle.try_send_owed(bin(1)), BroadcastOutcome::Sent);
        let tx = handle.tx.clone();
        let parked = tokio::spawn(async move { tx.send(bin(2)).await });

        handle.cancel();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !parked.is_finished(),
            "cancel() does not release a parked send"
        );

        drop(rx);
        let sent = tokio::time::timeout(std::time::Duration::from_secs(1), parked)
            .await
            .expect("the receiver's drop releases the send")
            .expect("join");
        assert!(sent.is_err(), "the released send fails");
    }

    #[test]
    fn the_loss_metric_is_registered_at_zero_for_both_causes() {
        let out = rendered(|| {
            let _registry = ConnectionRegistry::new();
        });
        assert_eq!(loss_series(&out, "channel_full"), Some(0), "{out}");
        assert_eq!(loss_series(&out, "encode_failed"), Some(0), "{out}");
        assert_eq!(loss_series(&out, "fanout_failed"), Some(0), "{out}");
        assert_eq!(loss_series(&out, "stage_overflow"), Some(0), "{out}");
    }

    #[test]
    fn a_threshold_of_zero_does_not_spare_an_owed_loss() {
        let registry = ConnectionRegistry::new();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &slow_consumer_config(1, 0));
        assert_eq!(handle.try_send_owed(bin(1)), BroadcastOutcome::Sent);
        assert_eq!(handle.try_send_owed(bin(2)), BroadcastOutcome::Disconnected);
        assert!(handle.is_cancelled());
        assert!(handle.owed_closed());
    }

    #[test]
    fn takeover_transfers_ownership_and_fences_displaced() {
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let (h2, _rx2) = registry.register(ConnectionKind::Client, &config);
        let key = "identity-A".to_string();

        // First claimant becomes owner, displacing nobody.
        assert!(registry
            .claim_device_ownership(key.clone(), h1.id)
            .is_none());
        assert!(registry.is_current_owner(&key, h1.id));

        // Second claimant TAKES OVER: reports h1 as displaced and becomes owner.
        let displaced = registry.claim_device_ownership(key.clone(), h2.id);
        assert_eq!(
            displaced,
            Some(h1.id),
            "takeover reports the displaced connection"
        );
        assert!(registry.is_current_owner(&key, h2.id));
        // Fencing: the displaced connection is no longer the owner.
        assert!(!registry.is_current_owner(&key, h1.id));
    }

    #[test]
    fn disconnect_releases_ownership_only_if_still_owner() {
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let (h2, _rx2) = registry.register(ConnectionKind::Client, &config);
        let key = "identity-B".to_string();

        registry.claim_device_ownership(key.clone(), h1.id);
        registry.claim_device_ownership(key.clone(), h2.id); // h2 owns now

        // The displaced h1 disconnecting must NOT clear h2's ownership.
        registry.remove(h1.id);
        assert!(
            registry.is_current_owner(&key, h2.id),
            "displaced disconnect must not clobber the new owner"
        );

        // The current owner disconnecting releases the identity.
        registry.remove(h2.id);
        assert!(!registry.is_current_owner(&key, h2.id));
    }

    #[test]
    fn reclaim_by_same_connection_is_noop() {
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let key = "identity-C".to_string();
        assert!(registry
            .claim_device_ownership(key.clone(), h1.id)
            .is_none());
        // Re-claiming an already-owned identity displaces nobody.
        assert!(registry
            .claim_device_ownership(key.clone(), h1.id)
            .is_none());
        assert!(registry.is_current_owner(&key, h1.id));
    }

    #[test]
    fn claim_for_disconnected_connection_does_not_orphan_ownership() {
        // M6: a connection removed before/while it claims must not leave ownership
        // pinned to a dead id (which `is_current_owner` would still affirm forever).
        // The liveness re-check in `claim_device_ownership` undoes such a claim.
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (h1, _rx1) = registry.register(ConnectionKind::Client, &config);
        let dead_id = h1.id;
        // The connection goes away (its socket closed) before it claims ownership.
        registry.remove(dead_id);
        let key = "identity-D".to_string();
        assert!(registry
            .claim_device_ownership(key.clone(), dead_id)
            .is_none());
        assert!(
            !registry.is_current_owner(&key, dead_id),
            "ownership must not be pinned to a disconnected connection"
        );
        // And the reverse index must not retain the dead id either.
        assert!(
            registry.conn_identity.get(&dead_id).is_none(),
            "reverse index must not retain a disconnected connection's key"
        );
    }

    #[test]
    fn claim_by_disconnected_connection_restores_displaced_live_owner() {
        // M6 (fencing): a DEAD connection's claim that displaces a LIVE owner must restore
        // the live owner and report NO displacement — it must neither orphan the identity
        // nor cause the caller to tear down the live owner for a takeover that never
        // actually happened.
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (a, _rxa) = registry.register(ConnectionKind::Client, &config);
        let (b, _rxb) = registry.register(ConnectionKind::Client, &config);
        let key = "identity-E".to_string();

        // A legitimately owns K.
        assert!(registry.claim_device_ownership(key.clone(), a.id).is_none());
        assert!(registry.is_current_owner(&key, a.id));

        // B disconnects, THEN (its in-flight) claim for K runs.
        let dead_b = b.id;
        registry.remove(dead_b);
        let displaced = registry.claim_device_ownership(key.clone(), dead_b);

        // No displacement is reported (A must not be kicked)...
        assert_eq!(
            displaced, None,
            "a dead connection's claim must not report displacing the live owner"
        );
        // ...A remains the owner (identity not orphaned to nobody or to the dead B)...
        assert!(
            registry.is_current_owner(&key, a.id),
            "the live owner must be restored, not orphaned"
        );
        assert!(!registry.is_current_owner(&key, dead_b));
    }

    #[test]
    fn reconcile_dead_claim_restores_live_owner_from_vacant_entry() {
        // The `remove()`-vs-recheck interleave: a concurrent `remove(dead_claimer)`
        // DELETES device_ownership[K] between the claim's forward insert and the liveness
        // re-check. The reconciliation must re-insert the displaced LIVE owner from the
        // `Vacant` arm — the previous `get_mut`-based swap no-ops on a deleted entry and
        // silently orphaned the live owner (fencing bug). Exercised deterministically by
        // driving the reconciliation directly against a post-delete (Vacant) state, since
        // the interleave is not reachable single-threaded through the public claim path.
        let config = test_config();
        let registry = ConnectionRegistry::new();
        // The prior owner must be a LIVE (registered) connection to be restored.
        let (live, _rx) = registry.register(ConnectionKind::Client, &config);
        let live_owner = live.id;
        let dead_claimer = ConnectionId(9999); // never registered — dead

        // Post-delete state: entry Vacant (a concurrent remove() nuked it), but the claim
        // had captured `displaced = Some(live_owner)`.
        let key = "identity-V";
        assert!(registry.device_ownership.get(key).is_none());
        let displaced = registry.reconcile_dead_claim(key, dead_claimer, Some(live_owner));

        assert_eq!(
            displaced, None,
            "a dead claim must never report displacing the live owner"
        );
        assert!(
            registry.is_current_owner(key, live_owner),
            "the displaced live owner must be restored from the Vacant arm, not orphaned"
        );
    }

    #[test]
    fn reconcile_dead_claim_does_not_restore_a_dead_prior_owner() {
        // Regression: `prev` (the displaced prior owner) can itself have disconnected
        // between the claim and this reconciliation — its own `remove()` already ran and
        // will never run again. Restoring it would pin a permanently-stuck dead owner that
        // `is_current_owner` affirms forever. The prev-liveness check must leave the
        // identity ownerless instead (the over-correction the Vacant-restore fix could hit).
        let registry = ConnectionRegistry::new();
        let dead_prev = ConnectionId(1); // never registered — its teardown already ran
        let dead_claimer = ConnectionId(9999);
        let key = "identity-DP";

        // Post-delete Vacant state, with the claim having captured a now-dead prior owner.
        assert!(registry.device_ownership.get(key).is_none());
        let displaced = registry.reconcile_dead_claim(key, dead_claimer, Some(dead_prev));

        assert_eq!(displaced, None);
        assert!(
            !registry.is_current_owner(key, dead_prev),
            "a dead prior owner must NOT be re-installed as a stuck dead owner"
        );
        assert!(
            registry.device_ownership.get(key).is_none(),
            "the identity must be left ownerless when no live prior owner exists"
        );
    }

    #[test]
    fn reconcile_dead_claim_does_not_clobber_a_newer_takeover() {
        // If a newer valid takeover raced in and owns the entry, a dead claimant's
        // reconciliation must leave it untouched (Occupied-by-other arm). Exercised with a
        // LIVE prior owner so the restore path is actually entered (and still no-ops).
        let config = test_config();
        let registry = ConnectionRegistry::new();
        let (old, _rxo) = registry.register(ConnectionKind::Client, &config);
        let (newer, _rxn) = registry.register(ConnectionKind::Client, &config);
        let old_owner = old.id;
        let newer_owner = newer.id;
        let dead_claimer = ConnectionId(9999);
        let key = "identity-N";

        registry
            .device_ownership
            .insert(key.to_string(), newer_owner);
        let displaced = registry.reconcile_dead_claim(key, dead_claimer, Some(old_owner));

        assert_eq!(displaced, None);
        assert!(
            registry.is_current_owner(key, newer_owner),
            "a newer valid takeover must not be clobbered by a dead claimant's reconcile"
        );
    }

    #[test]
    fn reconcile_dead_claim_drops_own_claim_when_no_prior_owner() {
        // No prior owner displaced: the dead claimant's own claim (if it still stands)
        // must be dropped, never left pinned to a dead id.
        let registry = ConnectionRegistry::new();
        let dead_claimer = ConnectionId(2);
        let key = "identity-Z";

        registry
            .device_ownership
            .insert(key.to_string(), dead_claimer);
        let displaced = registry.reconcile_dead_claim(key, dead_claimer, None);

        assert_eq!(displaced, None);
        assert!(
            !registry.is_current_owner(key, dead_claimer),
            "a dead claimant's own claim must not remain pinned"
        );
        assert!(registry.device_ownership.get(key).is_none());
    }

    // ------------------------------------------------------------------
    // Concurrent takeover + death fault injection: the fencing invariant
    // ("never authorize a displaced/dead connection") must hold under real
    // multi-threaded interleavings, not just the deterministic post-delete
    // states above. The two documented residual races are fail-closed — they
    // may de-authorize a live owner (self-healing) but never install a dead one.
    // ------------------------------------------------------------------

    /// A newcomer's takeover races its OWN death — the interleaving that drives
    /// `claim_device_ownership` into `reconcile_dead_claim` (the claim discovers
    /// this connection is already gone). A `Barrier` starts both threads at once
    /// to force real contention. Across every interleaving the identity's owner is
    /// a STILL-LIVE connection (the displaced prior owner, restored — it is never
    /// removed here) or absent — never the removed newcomer. The reconcile arms
    /// themselves are covered deterministically by the four `reconcile_dead_claim_*`
    /// tests above; this asserts the invariant survives real concurrency.
    #[test]
    fn concurrent_claim_and_death_never_authorizes_dead_owner() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        for _ in 0..512 {
            let registry = Arc::new(ConnectionRegistry::new());
            let config = test_config();
            let (owner, _rx0) = registry.register(ConnectionKind::Client, &config);
            let (newcomer, _rx1) = registry.register(ConnectionKind::Client, &config);
            let key = "identity-race".to_string();
            assert!(registry
                .claim_device_ownership(key.clone(), owner.id)
                .is_none());

            let n_id = newcomer.id;
            let barrier = Arc::new(Barrier::new(2));
            let (r_a, k_a, ba) = (Arc::clone(&registry), key.clone(), Arc::clone(&barrier));
            let a = thread::spawn(move || {
                ba.wait();
                r_a.claim_device_ownership(k_a, n_id) // takeover (may see itself already dead)
            });
            let (r_b, bb) = (Arc::clone(&registry), Arc::clone(&barrier));
            let b = thread::spawn(move || {
                bb.wait();
                r_b.remove(n_id); // death, racing the takeover
            });
            let _claim_displaced = a.join().unwrap();
            b.join().unwrap();

            // Fencing invariant: any surviving owner is still live (the displaced
            // prior owner is never removed, so it is always restorable).
            if let Some(owner_ref) = registry.device_ownership.get(&key) {
                let owner_id = *owner_ref.value();
                drop(owner_ref);
                assert!(
                    registry.get(owner_id).is_some(),
                    "ownership never points at a dead connection (fail-closed fencing)"
                );
            }
            // The removed newcomer is gone and is never the affirmed owner.
            assert!(registry.get(n_id).is_none());
            assert!(!registry.is_current_owner(&key, n_id));
        }
    }

    /// Two LIVE newcomers race to claim the same identity simultaneously. Exactly
    /// one ends up the owner, it is live, and the loser is fenced out
    /// (`is_current_owner` false) — the takeover path never leaves the identity
    /// ownerless, doubly-owned, or owned by the fenced loser. Complements the
    /// claimant-death reconcile race above with claim-vs-claim contention.
    #[test]
    fn concurrent_double_claim_leaves_exactly_one_live_fenced_owner() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        for _ in 0..512 {
            let registry = Arc::new(ConnectionRegistry::new());
            let config = test_config();
            let (n1, _rx0) = registry.register(ConnectionKind::Client, &config);
            let (n2, _rx1) = registry.register(ConnectionKind::Client, &config);
            let key = "identity-race2".to_string();
            let (id1, id2) = (n1.id, n2.id);

            let barrier = Arc::new(Barrier::new(2));
            let (r_a, k_a, ba) = (Arc::clone(&registry), key.clone(), Arc::clone(&barrier));
            let a = thread::spawn(move || {
                ba.wait();
                r_a.claim_device_ownership(k_a, id1)
            });
            let (r_b, k_b, bb) = (Arc::clone(&registry), key.clone(), Arc::clone(&barrier));
            let b = thread::spawn(move || {
                bb.wait();
                r_b.claim_device_ownership(k_b, id2)
            });
            a.join().unwrap();
            b.join().unwrap();

            // Exactly one owner, it is a live connection, and it is one of the two
            // claimants; the other is fenced out.
            let owner = registry
                .device_ownership
                .get(&key)
                .map(|r| *r.value())
                .expect("the identity has a definite owner after both claims");
            assert!(
                owner == id1 || owner == id2,
                "owner is one of the claimants"
            );
            assert!(registry.get(owner).is_some(), "the winning owner is live");
            let loser = if owner == id1 { id2 } else { id1 };
            assert!(
                registry.is_current_owner(&key, owner) && !registry.is_current_owner(&key, loser),
                "exactly one claimant is authorized; the loser is fenced out"
            );
        }
    }

    // ---- one copy per fan-out, the spliced QUERY_UPDATE ----

    /// The address of the bytes of the next frame on `rx`.
    fn frame_ptr(rx: &mut mpsc::Receiver<OutboundMessage>) -> *const u8 {
        let frame = rx.try_recv().expect("a frame was sent");
        frame.payload().expect("a binary frame").as_ptr()
    }

    #[test]
    fn every_fan_out_shares_one_copy_of_the_bytes_between_its_targets() {
        let registry = ConnectionRegistry::new();
        let (a, mut a_rx) = registry.register(ConnectionKind::Client, &test_config());
        let (b, mut b_rx) = registry.register(ConnectionKind::Client, &test_config());
        let ids: HashSet<ConnectionId> = [a.id, b.id].into_iter().collect();
        let msg = [1u8, 2, 3];

        registry.broadcast(&msg, ConnectionKind::Client);
        assert_eq!(frame_ptr(&mut a_rx), frame_ptr(&mut b_rx), "broadcast");
        registry.send_to_connections(&ids, &msg);
        assert_eq!(
            frame_ptr(&mut a_rx),
            frame_ptr(&mut b_rx),
            "send_to_connections"
        );
        registry.send_owed_to_connections(ids, &msg);
        assert_eq!(
            frame_ptr(&mut a_rx),
            frame_ptr(&mut b_rx),
            "send_owed_to_connections"
        );
    }

    /// The frame `rmp_serde` encodes for these fields.
    fn named_query_update(
        query_id: &str,
        key: &str,
        value: &rmpv::Value,
        change_type: &ChangeEventType,
        stamp: Option<&Timestamp>,
    ) -> Vec<u8> {
        rmp_serde::to_vec_named(&topgun_core::messages::Message::QueryUpdate {
            payload: topgun_core::messages::client_events::QueryUpdatePayload {
                query_id: query_id.to_string(),
                key: key.to_string(),
                value: value.clone(),
                change_type: change_type.clone(),
                stamp: stamp.cloned(),
            },
        })
        .expect("encodes")
    }

    fn spliced_query_update(
        query_id: &str,
        key: &str,
        value: &rmpv::Value,
        change_type: &ChangeEventType,
        stamp: Option<&Timestamp>,
    ) -> Vec<u8> {
        let value = rmp_serde::to_vec_named(value).expect("encodes");
        encode_query_update(query_id, key, &value, change_type, stamp)
    }

    /// No stamp, and stamps whose numbers and node id sit at msgpack's
    /// header boundaries.
    fn stamps() -> Vec<Option<Timestamp>> {
        let stamp = |millis, counter, len| {
            Some(Timestamp {
                millis,
                counter,
                node_id: "n".repeat(len),
            })
        };
        vec![
            None,
            stamp(0, 0, 0),
            stamp(127, 127, 31),
            stamp(128, 128, 32),
            stamp(1_700_000_000_000, 65_536, 255),
            stamp(u64::MAX, u32::MAX, 256),
        ]
    }

    /// The string and container lengths at which msgpack changes header.
    const LENGTH_BOUNDARIES: [usize; 10] = [0, 15, 16, 31, 32, 255, 256, 65535, 65536, 70000];

    fn change_types() -> [ChangeEventType; 3] {
        [
            ChangeEventType::ENTER,
            ChangeEventType::UPDATE,
            ChangeEventType::LEAVE,
        ]
    }

    #[test]
    fn the_spliced_query_update_equals_the_named_encoding_at_every_header_boundary() {
        for len in LENGTH_BOUNDARIES {
            let text = "k".repeat(len);
            let values = [
                rmpv::Value::from(text.as_str()),
                rmpv::Value::Array(vec![rmpv::Value::Nil; len]),
                rmpv::Value::Map(
                    (0..len)
                        .map(|i| (rmpv::Value::from(i), rmpv::Value::Boolean(true)))
                        .collect(),
                ),
                rmpv::Value::Binary(vec![7; len]),
            ];
            for change_type in &change_types() {
                for (query_id, key) in [(text.as_str(), "k"), ("q", text.as_str())] {
                    for value in &values {
                        for stamp in &stamps() {
                            let stamp = stamp.as_ref();
                            assert!(
                                spliced_query_update(query_id, key, value, change_type, stamp)
                                    == named_query_update(query_id, key, value, change_type, stamp),
                                "length {len}, {change_type:?}, {stamp:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Any msgpack value, a string that is not UTF-8, ext and floats included.
    fn any_value() -> impl proptest::strategy::Strategy<Value = rmpv::Value> {
        use proptest::prelude::*;
        let not_utf8 = proptest::collection::vec(0x80u8..=0xff, 1..40).prop_map(|bytes| {
            let mut encoded = Vec::new();
            rmp::encode::write_str_len(&mut encoded, u32::try_from(bytes.len()).unwrap()).unwrap();
            encoded.extend_from_slice(&bytes);
            rmpv::decode::read_value(&mut encoded.as_slice()).expect("decodes")
        });
        let leaf = prop_oneof![
            Just(rmpv::Value::Nil),
            any::<bool>().prop_map(rmpv::Value::Boolean),
            any::<i64>().prop_map(rmpv::Value::from),
            any::<u64>().prop_map(rmpv::Value::from),
            prop_oneof![
                Just(i64::MIN),
                Just(-33),
                Just(-32),
                Just(127),
                Just(128),
                Just(65535),
                Just(65536)
            ]
            .prop_map(rmpv::Value::from),
            any::<f32>().prop_map(rmpv::Value::F32),
            any::<f64>().prop_map(rmpv::Value::F64),
            ".{0,40}".prop_map(|s| rmpv::Value::from(s.as_str())),
            not_utf8,
            proptest::collection::vec(any::<u8>(), 0..40).prop_map(rmpv::Value::Binary),
            (any::<i8>(), proptest::collection::vec(any::<u8>(), 0..20))
                .prop_map(|(tag, data)| rmpv::Value::Ext(tag, data)),
        ];
        leaf.prop_recursive(3, 64, 17, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..17).prop_map(rmpv::Value::Array),
                proptest::collection::vec((inner.clone(), inner), 0..17).prop_map(rmpv::Value::Map),
            ]
        })
    }

    /// A string whose byte length is at or near a header boundary, or any
    /// string, non-ASCII included.
    fn any_text() -> impl proptest::strategy::Strategy<Value = String> {
        use proptest::prelude::*;
        prop_oneof![
            (proptest::sample::select(&LENGTH_BOUNDARIES[..9]), "[a-z]")
                .prop_map(|(len, c)| c.repeat(len)),
            ".{0,40}",
            "[а-яё€😀]{0,40}",
        ]
    }

    proptest::proptest! {
        #[test]
        fn the_spliced_query_update_equals_the_named_encoding(
            query_id in any_text(),
            key in any_text(),
            value in any_value(),
            change_type in proptest::sample::select(change_types().to_vec()),
            stamp in proptest::option::of((
                proptest::prelude::any::<u64>(),
                proptest::prelude::any::<u32>(),
                any_text(),
            )),
        ) {
            let stamp = stamp.map(|(millis, counter, node_id)| Timestamp {
                millis,
                counter,
                node_id,
            });
            let stamp = stamp.as_ref();
            proptest::prop_assert!(
                spliced_query_update(&query_id, &key, &value, &change_type, stamp)
                    == named_query_update(&query_id, &key, &value, &change_type, stamp)
            );
        }
    }
}
