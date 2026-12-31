//! CRDT domain service handling `ClientOp` and `OpBatch` operations.
//!
//! Merges LWW-Map and OR-Map data into the `RecordStore` and broadcasts
//! `ServerEvent` messages to subscribed client connections.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use bytes::Bytes;
use tower::Service;

use topgun_core::messages::sync::OpStamp;
use topgun_core::messages::{
    ClientOp, ClientOpMessage, JournalEventData, JournalEventType, Message, OpAckMessage,
    OpAckPayload, OpBatchMessage, ServerEventPayload, ServerEventType, WriteConcern,
};
use topgun_core::types::Value;
use topgun_core::{hash_to_partition, LWWRecord, Timestamp};

use tracing::Instrument;

use crate::network::connection::{ConnectionId, ConnectionMetadata, ConnectionRegistry, OwedLoss};
use crate::network::delta_stage::MapEventKind;
use crate::network::device_identity::frontier_client_id;
use crate::service::domain::journal::JournalStore;
use crate::service::domain::key_writer::{KeyWriteToken, KeyWriterRegistry, OpMarkRef};
use crate::service::domain::predicate::value_to_rmpv;
use crate::service::domain::query::QueryRegistry;
use crate::service::operation::{
    service_names, CallerOrigin, Operation, OperationContext, OperationError, OperationResponse,
};
use crate::service::registry::{ManagedService, ServiceContext};
use crate::service::security::WriteAdmission;
use crate::storage::expiry::{expired_or_tags, lww_is_live, ExpiryExpectation};
use crate::storage::record::{OrMapEntry, RecordValue};
use crate::storage::wal::{OrDelta, RecoveredOpMark};
use crate::storage::{CallerProvenance, MutateOutcome, RecordStore, RecordStoreFactory};
use crate::tombstone_frontier::{Epoch, PruneEpochRecord, PruneExit, PrunePassRecord};
use crate::tombstone_frontier_impl::{PruneRequest, TombstoneFrontier, TombstoneRef};
use crate::traits::SchemaProvider;

pub mod applied_ops;

use applied_ops::{AppliedOps, ReplayCheck, ReplayEvidence, ReplayKey, ReplayScope};

/// Serializes a `ServerEventPayload` as `MsgPack` and sends it only to the affected
/// map's receivers, the connections that query or follow it, never to the writer.
///
/// Every live data event goes through here, so a connection that neither queries
/// nor follows a map — and so was never authorized to read it — receives
/// none of its events (TG-AUTHZ-001). The one `SERVER_EVENT` that does not is
/// part of an answer: it names to the sender of an add the tag that add
/// carries, when that tag is removed (TG-OR-009 (e)).
///
/// An LWW event (`PUT`, `REMOVE`) is staged in each target's delta stage,
/// folded per key (TG-LIVE-004), so all events of one LWW key take one path.
/// An OR-Map event goes straight into the channel and its loss disconnects
/// the target (TG-LIVE-003): an OR event is not folded.
///
/// Skips serialization entirely when the map has no receiver, avoiding
/// unnecessary `rmp_serde::to_vec_named` calls.
pub(crate) fn broadcast_server_event(
    query_registry: &QueryRegistry,
    connection_registry: &ConnectionRegistry,
    payload: &ServerEventPayload,
    exclude_connection_id: Option<ConnectionId>,
) -> Result<(), OperationError> {
    let subscribers = query_registry.subscribers(&payload.map_name);
    // Without the writing client, so it does not receive its own event back.
    let targets = || {
        let ids = subscribers.connection_ids.iter().copied();
        ids.filter(|id| Some(*id) != exclude_connection_id)
    };
    if targets().next().is_none() {
        return Ok(());
    }

    let msg = Message::ServerEvent {
        payload: payload.clone(),
    };
    let encoded = rmp_serde::to_vec_named(&msg);
    #[cfg(test)]
    let encoded = if query_registry
        .fanout_lanes()
        .take_server_event_encode_failure()
    {
        Err(rmp_serde::encode::Error::Syntax("injected".to_string()))
    } else {
        encoded
    };
    let bytes = match encoded {
        Ok(bytes) => bytes,
        Err(error) => {
            // Every target is owed this event: a subscriber that silently missed
            // it would hold a view no fresh query gives (`TG-LIVE-003`).
            tracing::error!(
                map = %payload.map_name,
                key = %payload.key,
                kind = "server_event",
                %error,
                "a live event owed to subscribers could not be encoded; disconnecting them"
            );
            for id in targets() {
                if let Some(handle) = connection_registry.get(id) {
                    handle.owed_event_lost(OwedLoss::EncodeFailed);
                }
            }
            return Err(OperationError::Internal(anyhow::anyhow!(
                "serialize error: {error}"
            )));
        }
    };
    let kind = match payload.event_type {
        ServerEventType::PUT if payload.record.is_some() => MapEventKind::Put,
        ServerEventType::PUT => MapEventKind::Empty,
        ServerEventType::REMOVE => MapEventKind::Remove,
        ServerEventType::OR_ADD | ServerEventType::OR_REMOVE => {
            connection_registry.send_owed_to_connections(targets(), &bytes);
            return Ok(());
        }
    };
    connection_registry.push_map_events(
        targets(),
        &payload.map_name,
        &payload.key,
        kind,
        &Bytes::from(bytes),
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// CrdtService
// ---------------------------------------------------------------------------

/// Real CRDT domain service handling `ClientOp` and `OpBatch` operations.
///
/// Replaces the `domain_stub!(CrdtService, ...)` macro-generated stub.
/// Merges LWW and OR-Map data into the `RecordStore` and broadcasts
/// `ServerEvent` messages to connected clients.
///
/// Validation order: auth/size (`WriteAdmission`) → schema (`SchemaProvider`) → CRDT merge.
pub struct CrdtService {
    record_store_factory: Arc<RecordStoreFactory>,
    connection_registry: Arc<ConnectionRegistry>,
    write_validator: Arc<WriteAdmission>,
    query_registry: Arc<QueryRegistry>,
    schema_provider: Arc<dyn SchemaProvider>,
    /// Optional Event Journal sink. When present (production wiring), every
    /// applied mutation is appended to the shared `JournalStore` and pushed to
    /// matching `JournalSubscribe` connections as a `JOURNAL_EVENT`. `None` in
    /// unit tests that do not exercise the journal — `record_journal` is then a
    /// no-op, so the journal never perturbs CRDT-only test behaviour.
    journal: Option<Arc<JournalStore>>,
    /// Per-KEY single-writer registry. Serializes the `OR_ADD` apply RMW
    /// (`store.get` -> merge -> `store.put`) so concurrent `OR_ADD`s on the
    /// SAME key cannot both read the pre-mutation state and race to `put`,
    /// which would silently drop one add (a lost-update race).
    /// Internal-only: not exposed via `new()` so existing call sites are
    /// unaffected.
    ///
    /// Correctness precondition: this registry is owned per `CrdtService`, and a
    /// `CrdtService` is 1:1 with its backing store (`record_store_factory`) — one
    /// service is constructed over each store and registered as the router's sole
    /// CRDT handle. Serialization therefore covers every `OR_ADD` that can reach
    /// that store. If a future deployment ever constructs a SECOND `CrdtService`
    /// over the SAME store (e.g. in-process sharding), it MUST share this same
    /// registry — two registries over one store would mint distinct mutexes per
    /// key and reopen the lost-update race.
    key_writer: Arc<KeyWriterRegistry>,
    /// Optional shared causal frontier. When present (production wiring), each
    /// genuinely-new tombstone is stamped with the current server epoch at
    /// `OR_REMOVE` apply, and the wholesale epoch-drop prune is run over the OR
    /// write path. `None` in unit tests that do not exercise epoch stamping — the
    /// stamp/prune then no-op. This MUST be the SAME `Arc<TombstoneFrontier>`
    /// held in `AppState` and shared with `SyncService`, so the epoch counter and
    /// the low-water-mark it reads are one authority (a second frontier would
    /// stamp epochs no client ever ACKs).
    frontier: Option<Arc<TombstoneFrontier>>,
    /// The applied-op replay index, created here so every construction of the
    /// service owns one. Not shared: it describes the ops this service applied.
    applied_ops: AppliedOps,
    #[cfg(test)]
    /// The one park a test may arm in front of this service's writer acquire.
    before_acquire_park: BeforeAcquirePark,
    #[cfg(test)]
    /// The park a test may arm between a client op's apply and its fan-out
    /// enqueue, with the key's writer and the op's lane ticket held.
    after_apply_park: BeforeAcquirePark,
    #[cfg(test)]
    /// The park a test may arm right after a client op released its key's
    /// writer, as a preempted task would stop there.
    after_release_park: BeforeAcquirePark,
    #[cfg(test)]
    /// The mark the writer token of each client op answered *apply* carried,
    /// taken before fan-out admission, so an op admission then refuses is in
    /// it too; ordered per key only, as ops on different keys interleave.
    /// Nothing reads the mark yet, so this is what observes it.
    op_marks_seen: std::sync::Mutex<Vec<Option<SeenOpMark>>>,
}

/// Marks every op whose mark recovery rebuilt from the WAL (TG-WAL-016), so
/// a re-send of it after the restart is acknowledged and not applied again.
///
/// Each mark is keyed exactly as the live apply keys it, through
/// `replay_key` on the op it names, so the fingerprint and the partition
/// (the key's, never the frame's WAL partition) cannot drift from the live
/// ones; seeded marks count against the index's bounds like any other. The
/// marks are in WAL-partition and sequence order, so within a partition the
/// newest are marked last and evicted last. Two frames of one op (applied
/// twice before the crash) give one mark: marking is idempotent.
fn seed_recovered_op_marks(applied_ops: &AppliedOps, marks: Vec<RecoveredOpMark>) {
    for RecoveredOpMark { map, key, mark } in marks {
        let op = ClientOp {
            map_name: map,
            key,
            id: Some(mark.id.to_string()),
            op_origin: Some(mark.origin),
            ..ClientOp::default()
        };
        let scope = ReplayScope {
            tenant: mark.tenant.as_deref(),
            principal_id: &mark.principal_id,
            kind: mark.kind,
        };
        if let Some(replay) = applied_ops.replay_key(scope, &op) {
            applied_ops.mark(&replay);
        }
    }
}

impl CrdtService {
    /// Creates a new `CrdtService` with its required dependencies.
    #[must_use]
    pub fn new(
        record_store_factory: Arc<RecordStoreFactory>,
        connection_registry: Arc<ConnectionRegistry>,
        write_validator: Arc<WriteAdmission>,
        query_registry: Arc<QueryRegistry>,
        schema_provider: Arc<dyn SchemaProvider>,
    ) -> Self {
        let applied_ops = AppliedOps::new();
        seed_recovered_op_marks(
            &applied_ops,
            record_store_factory.data_store().take_recovered_op_marks(),
        );
        Self {
            record_store_factory,
            connection_registry,
            write_validator,
            query_registry,
            schema_provider,
            journal: None,
            key_writer: Arc::new(KeyWriterRegistry::new()),
            frontier: None,
            applied_ops,
            #[cfg(test)]
            before_acquire_park: BeforeAcquirePark::default(),
            #[cfg(test)]
            after_apply_park: BeforeAcquirePark::default(),
            #[cfg(test)]
            after_release_park: BeforeAcquirePark::default(),
            #[cfg(test)]
            op_marks_seen: std::sync::Mutex::default(),
        }
    }

    /// The query registry this service enqueues fan-out on, so a simulation
    /// can park, release and fence its lanes.
    #[cfg(feature = "simulation")]
    #[must_use]
    pub fn query_registry(&self) -> &Arc<QueryRegistry> {
        &self.query_registry
    }

    /// Attaches the shared Event Journal sink, enabling write-path journaling.
    ///
    /// Production wiring calls this with the same `Arc<JournalStore>` held by the
    /// `PersistenceService` so appended events are readable via `JournalRead`.
    #[must_use]
    pub fn with_journal(mut self, journal: Arc<JournalStore>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Attaches the shared causal frontier, enabling server-authoritative epoch
    /// stamping at `OR_REMOVE` apply and the wake of the prune task after it; the
    /// pass itself runs on that task ([`spawn_prune_task`]), not on the write
    /// path. Production wiring MUST pass the SAME `Arc<TombstoneFrontier>`
    /// held in `AppState` and shared with `SyncService`.
    #[must_use]
    pub fn with_frontier(mut self, frontier: Arc<TombstoneFrontier>) -> Self {
        self.frontier = Some(frontier);
        self
    }

    /// Replaces the internal per-key writer with a SHARED registry, so a prune
    /// sweep run from `SyncService` and an `OR` write run here serialize per key
    /// against each other. Production wiring passes the SAME
    /// `Arc<KeyWriterRegistry>` into both services; without sharing, a SYNC-leaf
    /// prune and an OR write on the same key would mint distinct mutexes and race.
    #[must_use]
    pub fn with_key_writer(mut self, key_writer: Arc<KeyWriterRegistry>) -> Self {
        self.key_writer = key_writer;
        self
    }
}

// ---------------------------------------------------------------------------
// ManagedService implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl ManagedService for CrdtService {
    fn name(&self) -> &'static str {
        service_names::CRDT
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

impl Service<Operation> for Arc<CrdtService> {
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
                    Operation::ClientOp { ctx, payload } => {
                        svc.handle_client_op(&ctx, payload).await
                    }
                    Operation::OpBatch { ctx, payload } => svc.handle_op_batch(&ctx, payload).await,
                    Operation::ExpireRecord {
                        map_name,
                        key,
                        expected,
                        ..
                    } => svc.handle_expire_record(&map_name, &key, &expected).await,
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

/// Where the stamp of a client write comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StampPolicy {
    /// The server mints the stamp, inside the op's critical section. Every
    /// client origin: a client-supplied stamp is never trusted.
    Mint,
    /// The caller's stamp is kept as it arrived. Trusted origins only, so
    /// cross-node convergence is not perturbed.
    Verbatim,
}

impl CrdtService {
    /// Handles a single `ClientOp` message: validates, applies CRDT merge, and broadcasts event.
    async fn handle_client_op(
        &self,
        ctx: &OperationContext,
        msg: ClientOpMessage,
    ) -> Result<OperationResponse, OperationError> {
        let op = &msg.payload;
        let partition_id = ctx.partition_id.unwrap_or(0);
        // Dropped after the op was applied.
        let _prune_request;

        // Acquire metadata snapshot if a connection_id is present.
        // None means internal/system call — skip validation.
        //
        // Only the minting branches with a principal get a replay scope
        // (TG-SYNC-005): an anonymous or a trusted op has no caller whose
        // evidence could be kept, and is applied as it always was.
        let (stamp, scope) = if let Some(conn_id) = ctx.connection_id {
            let metadata_snapshot = self.snapshot_metadata(conn_id).await?;
            let value_size = estimate_value_size(op);
            self.write_validator
                .admit_write(ctx, &metadata_snapshot, &op.map_name, value_size)?;
            // Schema validation runs after auth/size admission checks.
            self.validate_schema_for_op(op)?;
            // Last, so an unauthorised op is refused before its slot is read.
            self.admit_or_op(op, Some(partition_id), true).await?;
            _prune_request =
                self.hold_tombstones_for_adder(&metadata_snapshot, std::slice::from_ref(op));
            (
                StampPolicy::Mint,
                ctx.principal.as_ref().map(ReplayScope::of),
            )
        } else if ctx.caller_origin == CallerOrigin::HttpClient {
            // HTTP /sync carries no per-connection handle, but the JWT-validated
            // identity is on ctx.principal (set eagerly by the HTTP handler before
            // dispatch). Derive an honest authenticated flag from it so admit_write's
            // auth gate passes for legitimate writes and fail-closes if a principal is
            // ever absent. Then re-stamp the HLC so a forged client
            // timestamp cannot win Last-Write-Wins forever.
            let metadata_snapshot = ConnectionMetadata {
                authenticated: ctx.principal.is_some(),
                principal: ctx.principal.clone(),
                ..Default::default()
            };
            let value_size = estimate_value_size(op);
            self.write_validator
                .admit_write(ctx, &metadata_snapshot, &op.map_name, value_size)?;
            self.validate_schema_for_op(op)?;
            self.admit_or_op(op, Some(partition_id), true).await?;
            (
                StampPolicy::Mint,
                ctx.principal.as_ref().map(ReplayScope::of),
            )
        } else if ctx.caller_origin == CallerOrigin::Anonymous {
            // Anonymous HTTP /sync write (no connection_id, no JWT identity).
            // Auth admission for this path is enforced at the HTTP handler
            // (require_auth / enforce_auth) BEFORE dispatch, so admit_write is not
            // re-run here — it would unconditionally reject Anonymous and break the
            // no-auth dev/demo tier. The HLC, however, is still client-supplied and
            // MUST be re-stamped: otherwise a forged millis:u64::MAX wins
            // Last-Write-Wins forever and survives a later auth upgrade. HLC
            // re-stamp is an integrity control gated on transport (client/http),
            // not on auth state.
            self.validate_schema_for_op(op)?;
            self.admit_or_op(op, Some(partition_id), true).await?;
            (StampPolicy::Mint, None)
        } else {
            // Genuine internal/system/forwarded call (trusted origin) — preserve
            // the caller's HLC so cross-node convergence is not perturbed.
            //
            // A trusted OR_ADD keeps its tag verbatim, so this branch is an
            // ingest path and runs the tag admission like the others: the OR-Map
            // Merkle leaf identifies a key's state only while no stored tag is
            // empty or carries a leaf separator (TG-MRK-001). The price falls on
            // whatever copies stored records between nodes: a tag stored before
            // the rule is refused on a node whose slot does not hold it. A
            // future replication, migration or backup-ingest path must therefore
            // not re-validate tags already stored on its source — it either does
            // not route through this admission or carries an explicit exemption.
            self.admit_or_op(op, Some(partition_id), false).await?;
            (StampPolicy::Verbatim, None)
        };

        // Deliberately NO forgotten-client gate on the op path. A client OR add
        // keeps its tag (TG-OR-009), so an add replayed after its tombstone was
        // pruned is applied again; that is decided, not overlooked. A device
        // whose claim is live pins a tombstone until it has confirmed it, and
        // holds it map-wide afterwards: its next walk pushes the tag back as the
        // key's tombstone, which removes the replayed entry. Only a device with
        // no live claim can bring a value back for good, and a gate cannot tell
        // its replay from its first delivery of an offline add, which must be
        // applied. A gate keyed on the frontier's "unknown == forgotten" would
        // instead silently drop writes from every device that has not yet
        // completed its first ACK round (a fresh device flushing its pending
        // oplog on connect), while still returning OP_ACK — the client then
        // clears the op from its local oplog and the write is permanently lost on
        // both sides. The push path (ORMapPushDiff) keeps its load-bearing gate.

        let replay = scope.and_then(|scope| self.applied_ops.replay_key(scope, op));
        let outcome = self
            .apply_op_under_writer(op, partition_id, stamp, ctx.connection_id, replay)
            .await?;
        let mut answer = Answer::default();
        answer.push(op, outcome);

        let last_id = op.id.clone().unwrap_or_else(|| "unknown".to_string());
        Ok(answer.into_response(last_id))
    }

    /// Handles an `OpBatch` message: validates all ops atomically, then applies each sequentially.
    ///
    /// Atomic rejection: if any op fails validation, no ops are applied.
    /// Each op gets its own sanitized HLC timestamp, minted inside that op's own
    /// critical section immediately before the op is applied.
    #[allow(clippy::too_many_lines)]
    async fn handle_op_batch(
        &self,
        ctx: &OperationContext,
        msg: OpBatchMessage,
    ) -> Result<OperationResponse, OperationError> {
        let ops = &msg.payload.ops;

        // Floors arrive as an op-less batch, so they are raised before the
        // empty-batch return; ops of the same batch run after the raise and see
        // it. Only a minting caller with a principal has a scope to raise them
        // under (TG-SYNC-005); anyone else's floors are ignored.
        if let (Some(floors), Some(principal)) = (&msg.payload.op_origin_floors, &ctx.principal) {
            if ctx.connection_id.is_some() || ctx.caller_origin == CallerOrigin::HttpClient {
                self.applied_ops
                    .raise_floors(ReplayScope::of(principal), floors);
            }
        }

        if ops.is_empty() {
            // An empty batch carries no operation id to acknowledge, so it is
            // answered with no frame: any acknowledgement here would name an id
            // the client never sent and retire writes nobody applied (TG-SYNC-004).
            return Ok(OperationResponse::Empty);
        }

        let mut last_id = "unknown".to_string();
        let mut answer = Answer::default();

        // Validate all ops before applying any (atomic batch rejection).
        // Snapshot metadata once at batch start to avoid per-op lock acquisition.
        if let Some(conn_id) = ctx.connection_id {
            let scope = ctx.principal.as_ref().map(ReplayScope::of);
            let metadata_snapshot = self.snapshot_metadata(conn_id).await?;
            for op in ops {
                let value_size = estimate_value_size(op);
                self.write_validator.admit_write(
                    ctx,
                    &metadata_snapshot,
                    &op.map_name,
                    value_size,
                )?;
                // Schema validation runs after auth/ACL/size checks, before any apply.
                self.validate_schema_for_op(op)?;
                // Last, so an unauthorised op is refused before its slot is read.
                self.admit_or_op(op, None, true).await?;
            }
            let _prune_request = self.hold_tombstones_for_adder(&metadata_snapshot, ops);
            // All ops validated — apply them sequentially with sanitized timestamps.
            // Each op's partition is derived from its own key. A batch a transport
            // dispatches is already split and carries its partition; a batch built
            // by hand may still carry none, so the batch's own label is not relied on.
            for op in ops {
                let outcome = self
                    .apply_batch_op(op, StampPolicy::Mint, ctx.connection_id, scope)
                    .await?;
                answer.push(op, outcome);
                if let Some(id) = &op.id {
                    last_id = id.clone();
                }
            }
        } else if ctx.caller_origin == CallerOrigin::HttpClient {
            let scope = ctx.principal.as_ref().map(ReplayScope::of);
            // HTTP /sync batch: no per-connection handle, but the JWT-validated
            // identity is on ctx.principal (set eagerly by the HTTP handler before
            // dispatch). Snapshot an honest authenticated flag from it once at batch
            // start so admit_write's auth gate passes for legitimate writes and
            // fail-closes if a principal is ever absent. Then re-stamp every op's HLC so
            // a forged client timestamp cannot win Last-Write-Wins forever.
            let metadata_snapshot = ConnectionMetadata {
                authenticated: ctx.principal.is_some(),
                principal: ctx.principal.clone(),
                ..Default::default()
            };
            for op in ops {
                let value_size = estimate_value_size(op);
                self.write_validator.admit_write(
                    ctx,
                    &metadata_snapshot,
                    &op.map_name,
                    value_size,
                )?;
                // Schema validation runs after auth/ACL/size checks, before any apply.
                self.validate_schema_for_op(op)?;
                // Last, so an unauthorised op is refused before its slot is read.
                self.admit_or_op(op, None, true).await?;
            }
            // All ops validated — apply them sequentially with sanitized timestamps.
            for op in ops {
                let outcome = self
                    .apply_batch_op(op, StampPolicy::Mint, ctx.connection_id, scope)
                    .await?;
                answer.push(op, outcome);
                if let Some(id) = &op.id {
                    last_id = id.clone();
                }
            }
        } else if ctx.caller_origin == CallerOrigin::Anonymous {
            // Anonymous HTTP /sync batch (no connection_id, no JWT identity). Auth
            // admission is enforced at the HTTP handler before dispatch, so
            // admit_write is not re-run here (it would reject Anonymous and break
            // the no-auth tier). Every op's client-supplied HLC is still re-stamped
            // so a forged timestamp cannot win Last-Write-Wins — integrity gated on
            // transport, not auth.
            for op in ops {
                self.validate_schema_for_op(op)?;
                self.admit_or_op(op, None, true).await?;
            }
            for op in ops {
                let outcome = self
                    .apply_batch_op(op, StampPolicy::Mint, ctx.connection_id, None)
                    .await?;
                answer.push(op, outcome);
                if let Some(id) = &op.id {
                    last_id = id.clone();
                }
            }
        } else {
            // Genuine internal/system/forwarded call (trusted origin) — preserve
            // the caller's HLC so cross-node convergence is not perturbed.
            //
            // A trusted OR_ADD keeps its tag verbatim, so this branch is an
            // ingest path and runs the tag admission like the others (TG-MRK-001),
            // for every op before the first one applies: a refused batch must
            // have applied nothing. The price falls on whatever copies stored
            // records between nodes: a tag stored before the rule is refused on
            // a node whose slot does not hold it. A future replication, migration
            // or backup-ingest path must therefore not re-validate tags already
            // stored on its source — it either does not route through this
            // admission or carries an explicit exemption.
            for op in ops {
                self.admit_or_op(op, None, false).await?;
            }
            for op in ops {
                let outcome = self
                    .apply_batch_op(op, StampPolicy::Verbatim, ctx.connection_id, None)
                    .await?;
                answer.push(op, outcome);
                if let Some(id) = &op.id {
                    last_id = id.clone();
                }
            }
        }

        Ok(answer.into_response(last_id))
    }

    /// Makes the tombstone prune wait for the device behind `connection` before
    /// admitted `ops` that hold an OR add are applied (`TG-OR-010`). The device may
    /// lose the ack and send the add again after somebody removed the value, and then
    /// only the tombstone tells the resend from a new add.
    ///
    /// The identity is read off the connection, never off the wire.
    ///
    /// The result is to be kept until the ops are applied.
    fn hold_tombstones_for_adder(
        &self,
        connection: &ConnectionMetadata,
        ops: &[ClientOp],
    ) -> Option<PruneRequest<'_>> {
        let (frontier, device_id) = (self.frontier.as_ref()?, connection.device_id.as_ref()?);
        if !ops.iter().any(|op| classify_op(op) == OpClass::OrAdd) {
            return None;
        }
        let principal = connection.principal.as_ref().map(|p| p.id.as_str());
        frontier.hold_tombstones_for(&frontier_client_id(principal, device_id))
    }

    /// Snapshots connection metadata by ID, releasing the read lock immediately.
    ///
    /// Returns `Err(OperationError::Unauthorized)` if the connection is not found
    /// (e.g., disconnected between routing and handling).
    async fn snapshot_metadata(
        &self,
        conn_id: ConnectionId,
    ) -> Result<ConnectionMetadata, OperationError> {
        let handle = self
            .connection_registry
            .get(conn_id)
            .ok_or(OperationError::Unauthorized)?;
        // Clone out of the lock immediately so we don't hold the read guard across async ops.
        let snapshot = handle.metadata.read().await.clone();
        Ok(snapshot)
    }

    /// This path deliberately carries no forgotten-client gate on OR-bearing ops
    /// arriving over a direct client connection (see the inline comment above the
    /// `apply_op_under_writer` call in `handle_client_op` for the full
    /// reasoning): a client OR add keeps its tag (TG-OR-009), so an add replayed
    /// after its tombstone was pruned is applied, and the device that removed it
    /// heals it with its next walk when its claim is live; gating on
    /// unknown-connection == forgotten would silently drop first-sync writes from
    /// any device that has not yet completed its first ACK round while still
    /// returning `OP_ACK` — turning that ack into permanent client-side data loss.
    /// The `ORMapPushDiff` sync path keeps the load-bearing gate instead.
    /// Applies a single `ClientOp` to the `RecordStore` and returns the `ServerEventPayload`
    /// to broadcast, or why the op changed no entry and owes no event.
    ///
    /// `sanitized_ts` — when `Some`, replaces client-provided timestamps in stored records.
    /// When `None` (a trusted origin), the client timestamp is used as-is.
    ///
    /// # The writer token
    ///
    /// `writer` is the token of the per-key writer of `(op.map_name, op.key)`
    /// (TG-KEY-001). Nothing in here takes the writer: every branch below is a
    /// read-modify-write or a staged write of that one key and relies on the
    /// caller for its exclusion. The branches hand the token on to the store,
    /// which does not compile without one and refuses a token acquired for
    /// another key (TG-KEY-002).
    ///
    /// Still the caller's alone: to have acquired the token before the stamp
    /// is minted and before the first read the op depends on, and to hold it
    /// until the fan-out that fixes the op's order is done. The borrow covers
    /// this call, not that region.
    #[allow(clippy::too_many_lines)]
    async fn apply_single_op(
        &self,
        writer: &KeyWriteToken<'_>,
        op: &ClientOp,
        partition_id: u32,
        sanitized_ts: Option<&Timestamp>,
    ) -> Result<SlotEffect, OperationError> {
        let store = self
            .record_store_factory
            .get_or_create(&op.map_name, partition_id);

        // Determine the operation type and build the event payload. The class
        // comes from the one classifier the write admission also reads, so an
        // op can never be admitted as one kind and applied as another.
        let class = classify_op(op);
        let is_remove = class == OpClass::Remove;
        let is_or_add = class == OpClass::OrAdd;
        let is_or_remove = class == OpClass::OrRemove;

        if is_remove {
            // REMOVE/OR_REMOVE: no timestamp sanitization needed (removes are idempotent).
            // Runs under the key's writer, the one every in-place write of the key
            // holds: the remove stages its durable delete before it empties the
            // engine, and an in-place write in between would mutate the still-
            // resident slot and re-stage it over that delete (TG-OR-007).
            let old = store
                .remove(writer, &op.key, CallerProvenance::CrdtMerge)
                .await
                .map_err(OperationError::Internal)?;
            // The old slot leaves the live OR census. Only a resident slot comes
            // back; a non-resident one is the known gap of TG-OR-008 (TODO-874).
            if let Some(old) = &old {
                crate::storage::record::sub_live_census_of(old);
            }

            Ok(SlotEffect::Changed(Arc::new(ServerEventPayload {
                map_name: op.map_name.clone(),
                event_type: ServerEventType::REMOVE,
                key: op.key.clone(),
                record: None,
                or_record: None,
                or_tag: None,
            })))
        } else if is_or_add {
            // Safe: matched Some(Some(_)) above
            let or_rec = op
                .or_record
                .as_ref()
                .and_then(|o| o.as_ref())
                .expect("or_record is Some(Some(_))");

            // A client origin's add keeps its tag, the OR identity the client
            // holds, and takes the server stamp in place of the client's. The
            // tag of that stamp is kept aside: the closure falls back to it for
            // a tag the slot cannot take as it is (TG-OR-009).
            let mut stored_or_rec = or_rec.clone();
            let minted_tag = sanitized_ts.map(|ts| {
                stored_or_rec.timestamp = ts.clone();
                format!("{}:{}:{}", ts.millis, ts.counter, ts.node_id)
            });
            // The broadcast carries the TTL as stored, so a `ttlMs: 0` reaches
            // subscribers as absent, the way it is kept (TG-TTL-001).
            stored_or_rec.ttl_ms = stored_ttl_ms(stored_or_rec.ttl_ms);
            let new_entry = OrMapEntry {
                value: rmpv_to_value(&stored_or_rec.value),
                tag: stored_or_rec.tag.clone(),
                timestamp: stored_or_rec.timestamp.clone(),
                ttl_ms: stored_or_rec.ttl_ms,
            };
            // Before the store write: a bump for a write that then fails only stops
            // the expiry sweep from skipping the map; a missed bump hides it.
            if new_entry.ttl_ms.is_some() {
                self.record_store_factory.note_ttl_write(&op.map_name);
            }

            // The compound read-modify-write below relies on the key's writer the
            // caller holds: without it, two concurrent OR_ADDs on the SAME key
            // could each read the pre-mutation state and race to the store, with
            // the second silently clobbering the first's merge and losing an
            // update.
            //
            // Merge the new entry into the resident OR-Map slot IN PLACE rather
            // than reading a full clone, rebuilding, and re-putting the whole
            // ~130 KB snapshot every op. The add-wins / remove-wins algebra
            // itself lives in `apply_or_delta` — the single implementation every
            // OR op path routes through, so the resident slot and any later replay
            // of the same mutation cannot diverge. SYNC OR ingest
            // (`handle_ormap_push_diff`) merges with its own algebra: on a same-tag
            // conflict it keeps the stored record where `apply_or_delta` replaces it.
            //
            // `Option::take` moves the entry into the delta without a clone; the
            // closure runs exactly once (per key, under the caller's writer),
            // so the take can never come up empty (TG-OR-001).
            let mut new_entry_opt = Some(new_entry);
            // Read the witness demand ONCE per op, before the closure exists: when
            // nothing beneath the store consumes deltas the closure keeps the
            // zero-copy shape above and builds no witness at all, so the hot path
            // pays a predicate call rather than a clone.
            let witness_wanted = store.or_witness_wanted();
            // What the closure decided, carried out for the event: whether the
            // entry went into the slot, whether under the minted tag, and
            // whether the op's own tag was met as a tombstone. The last is not
            // `!added`: a minted tag can be suppressed while the op's is live.
            let mut added = false;
            let mut under_minted_tag = false;
            let mut own_tag_removed = false;
            let mut merge_add = |value: &mut RecordValue| {
                // Upgrade a legacy non-OrMap resident slot (an OrTombstones blob
                // from an older server) to the unified OrMap shape first, matching
                // the prior get -> read_or_map_state -> put path — otherwise the add
                // is dropped and the legacy blob re-persisted unchanged. Its
                // shape-change report is irrelevant on this path: the closure
                // re-persists unconditionally below, so the write is already owed.
                normalize_to_or_map(value);
                let mut entry = new_entry_opt
                    .take()
                    .expect("OR_ADD merge closure runs exactly once");
                // A client add is decided by its tag, on the slot as it is now.
                // A tombstoned tag is left to the algebra, which suppresses it. A
                // live tag holding an equal value is this add delivered again:
                // nothing changes. A live tag holding another value is not
                // replaced, and neither is the leaf taught a tag it cannot encode
                // unambiguously: both take the minted tag, which goes through the
                // algebra like any tag, so a slot never holds one tag twice.
                if let (
                    Some(minted),
                    RecordValue::OrMap {
                        records,
                        tombstones,
                    },
                ) = (&minted_tag, &*value)
                {
                    if tombstones.contains(&entry.tag) {
                        own_tag_removed = true;
                    } else {
                        match records.iter().find(|held| held.tag == entry.tag) {
                            Some(held) if same_stored_value(&held.value, &entry.value) => {
                                // Re-persisted all the same: when the first
                                // delivery's write-through was cut or refused
                                // after the engine mutation, this replay is the
                                // one write certain to follow it.
                                return MutateOutcome {
                                    changed: true,
                                    witness: None,
                                };
                            }
                            None if or_tag_refusal(&entry.tag).is_none() => {}
                            Some(_) | None => {
                                entry.tag.clone_from(minted);
                                under_minted_tag = true;
                            }
                        }
                    }
                }
                // A tag survives the move so the applied entry can be found again
                // afterwards; one `String`, and only when a consumer asked for a
                // witness at all.
                let witness_tag = if witness_wanted {
                    Some(entry.tag.clone())
                } else {
                    None
                };
                // The apply consumes the delta, so the tag length is read first.
                let tag_len = entry.tag.len() as u64;
                let outcome = apply_or_delta(OrDelta::Add { entry }, value);
                added = outcome.added;
                // Live OR census, under the key's writer like the tombstone
                // bytes: the accepted entry joins, the same-tag entries it
                // replaced leave. Two calls, never a difference that could
                // underflow when a slot held the tag twice.
                if outcome.added {
                    crate::storage::record::add_live_census(1, tag_len);
                    let removed = outcome.live_removed as u64;
                    crate::storage::record::sub_live_census(removed, removed * tag_len);
                }
                // A witness, when one is owed, is read back out of the slot the
                // apply just wrote it into, so it is literally the post-image
                // entry rather than anything re-derived from a before/after
                // comparison. Remove-wins may have suppressed the add, and a
                // suppressed op has nothing to record: only `added` yields one.
                // `apply_or_delta` retains-then-pushes by tag, so at most one
                // resident entry can carry it.
                let witness_owed = witness_tag.is_some() && outcome.added;
                let witness = match (witness_tag, outcome.added, &*value) {
                    (Some(tag), true, RecordValue::OrMap { records, .. }) => records
                        .iter()
                        .find(|resident| resident.tag == tag)
                        .map(|applied| OrDelta::Add {
                            entry: applied.clone(),
                        }),
                    _ => None,
                };
                // An owed witness that comes back `None` is the silent-divergence
                // shape: the lookup missed, the caller falls back to a full
                // snapshot, and a consumer sees nothing while believing it is
                // being fed. Only two states can produce it — the apply reported
                // `added` without leaving the tag resident, or it left a shape
                // other than `OrMap` behind — and the algebra admits neither, so
                // the conjunction is enforced here rather than only argued.
                debug_assert!(
                    !witness_owed || witness.is_some(),
                    "an accepted OR_ADD owes a witness: the post-image lookup for \
                     the applied tag must find the entry the apply just wrote"
                );
                // Match the prior path, which always re-persisted the slot even
                // when remove-wins suppressed the add.
                MutateOutcome {
                    changed: true,
                    witness,
                }
            };
            store
                .update_in_place(
                    writer,
                    &op.key,
                    Some(RecordValue::OrMap {
                        records: Vec::new(),
                        tombstones: Vec::new(),
                    }),
                    CallerProvenance::CrdtMerge,
                    &mut merge_add,
                )
                .await
                .map_err(OperationError::Internal)?;

            // A client add that changed no entry owes no event. The trusted
            // branch keeps its event, as it always had.
            if let Some(minted) = minted_tag {
                if !added {
                    return Ok(if own_tag_removed {
                        SlotEffect::Suppressed
                    } else {
                        SlotEffect::Unchanged
                    });
                }
                if under_minted_tag {
                    stored_or_rec.tag = minted;
                }
            }

            Ok(SlotEffect::Changed(Arc::new(ServerEventPayload {
                map_name: op.map_name.clone(),
                event_type: ServerEventType::OR_ADD,
                key: op.key.clone(),
                record: None,
                or_record: Some(stored_or_rec.clone()),
                or_tag: Some(stored_or_rec.tag.clone()),
            })))
        } else if is_or_remove {
            // Safe: matched Some(Some(_)) above
            let tag = op
                .or_tag
                .as_ref()
                .and_then(|o| o.as_ref())
                .expect("or_tag is Some(Some(_))");

            // OR_REMOVE is tag-based; no timestamp sanitization needed.
            // The RMW below runs under the key's writer the caller holds (the same
            // primitive as OR_ADD), so the tombstone append and any concurrent
            // prune sweep on this key preserve tombstone-set monotonicity (no
            // pruned tag flickering back in mid-window).
            //
            // Read-modify-write over the unified OrMap shape IN PLACE: drop only the
            // matched tag from records (preserving every concurrent survivor) and
            // append the removed tag to the tombstone set, mutating the resident
            // slot rather than cloning + rebuilding + re-putting the whole snapshot.
            // Writing the legacy destructive OrTombstones blob here would clobber
            // all concurrent records, which is the data-loss bug.
            let mut stamped_new_tombstone = false;
            {
                // Read the witness demand ONCE per op, before the closure exists
                // (see OR_ADD): with no consumer beneath the store nothing is
                // built.
                let witness_wanted = store.or_witness_wanted();
                let mut apply_remove = |value: &mut RecordValue| {
                    // Upgrade a legacy OrTombstones blob to OrMap first (see OR_ADD);
                    // otherwise the tombstone append is dropped on the upgrade path.
                    // Shape-change report ignored for the same reason as OR_ADD:
                    // this closure returns true unconditionally.
                    normalize_to_or_map(value);
                    // Only a genuinely-new tag is counted and epoch-stamped, which
                    // the apply reports back via `new_tombstone`.
                    let outcome = apply_or_delta(OrDelta::Remove { tag: tag.clone() }, value);
                    // The entries this remove dropped leave the live OR census,
                    // whether or not the tombstone itself is new.
                    let removed = outcome.live_removed as u64;
                    crate::storage::record::sub_live_census(removed, removed * tag.len() as u64);
                    if outcome.new_tombstone {
                        // Feeds the residency-independent soak leak gauge. Counted
                        // here, atomically with the resident push (under the engine's
                        // per-key lock) rather than after the durable write, so a
                        // failed write + client retry counts the tag exactly once
                        // (the retry sees it already resident): a post-write
                        // increment would miss it on retry and later underflow the
                        // gauge on prune. Eviction/rehydration never move this number.
                        crate::storage::record::add_tombstone_bytes(tag.len() as u64);
                        stamped_new_tombstone = true;
                    }
                    // Only a genuinely-new tombstone changed the OR state, so only
                    // that op has anything to record; a duplicate remove hands back
                    // nothing.
                    let witness = if witness_wanted && outcome.new_tombstone {
                        Some(OrDelta::Remove { tag: tag.clone() })
                    } else {
                        None
                    };
                    // Match the prior path, which always re-persisted the slot even
                    // for a duplicate (already-tombstoned) remove.
                    MutateOutcome {
                        changed: true,
                        witness,
                    }
                };
                store
                    .update_in_place(
                        writer,
                        &op.key,
                        Some(RecordValue::OrMap {
                            records: Vec::new(),
                            tombstones: Vec::new(),
                        }),
                        CallerProvenance::CrdtMerge,
                        &mut apply_remove,
                    )
                    .await
                    .map_err(OperationError::Internal)?;
            }

            // Stamp the genuinely-new tombstone with the current server epoch —
            // server-authoritative, derived from the epoch counter, NEVER from the
            // client tag's `millis`. The wire `tombstones: Vec<String>` byte layout is
            // unchanged; the epoch lives only in the server-side frontier index.
            if stamped_new_tombstone {
                if let Some(frontier) = self.frontier.as_ref() {
                    frontier.stamp_tombstone(&op.map_name, &op.key, tag);
                }
            }

            // Ask for a prune pass; do NOT run one here. A pass walks every
            // eligible ref and re-acquires the per-key writer per dropped tag, so
            // on this timeline it would run inside the request's own timeout
            // budget: a writer held anywhere in the eligible set makes the budget
            // elapse, the layer cancels the call mid-pass, and the caller is told
            // the write timed out while the server kept it. This trigger is O(1)
            // and never awaits, so an op's latency no longer depends on the size
            // of the backlog it happens to follow. The write-triggered cadence is
            // unchanged — permits coalesce, so a burst still yields one pass after
            // it — for as long as the task consuming the wake lives; nothing supervises it.
            if let Some(frontier) = self.frontier.as_ref() {
                frontier.request_prune();
            }

            Ok(SlotEffect::Changed(Arc::new(ServerEventPayload {
                map_name: op.map_name.clone(),
                event_type: ServerEventType::OR_REMOVE,
                key: op.key.clone(),
                record: None,
                or_record: None,
                or_tag: Some(tag.clone()),
            })))
        } else {
            // LWW PUT: record may be None (no-op put with no value) or Some(Some(rec))
            let lww_rec = op.record.as_ref().and_then(|o| o.as_ref());

            let broadcast_rec = if let Some(rec) = lww_rec {
                // Replace client timestamp with sanitized server timestamp if provided.
                let mut stored_rec = rec.clone();
                if let Some(ts) = sanitized_ts {
                    stored_rec.timestamp = ts.clone();
                }
                // The broadcast carries the TTL as stored, so a `ttlMs: 0` reaches
                // subscribers as absent, the way it is kept (TG-TTL-001).
                stored_rec.ttl_ms = stored_ttl_ms(stored_rec.ttl_ms);
                let record_value = lww_record_to_record_value(&stored_rec);
                // Before the store write: a bump for a write that then fails only stops
                // the expiry sweep from skipping the map; a missed bump hides it.
                if matches!(
                    record_value,
                    RecordValue::Lww {
                        ttl_ms: Some(_),
                        ..
                    }
                ) {
                    self.record_store_factory.note_ttl_write(&op.map_name);
                }
                let old = store
                    .put(writer, &op.key, record_value, CallerProvenance::CrdtMerge)
                    .await
                    .map_err(OperationError::Internal)?;
                // An OR slot this put replaced leaves the live OR census. A slot
                // that is not resident when the put reaches memory (TODO-874),
                // and a put whose write-through is refused after it reached
                // memory (TODO-992), are the known gaps of TG-OR-008.
                if let Some(old) = &old {
                    crate::storage::record::sub_live_census_of(old);
                }
                Some(stored_rec)
            } else {
                None
            };

            Ok(SlotEffect::Changed(Arc::new(ServerEventPayload {
                map_name: op.map_name.clone(),
                event_type: ServerEventType::PUT,
                key: op.key.clone(),
                // Broadcast the sanitized record (with server timestamp), not the original client record
                record: broadcast_rec,
                or_record: None,
                or_tag: None,
            })))
        }
    }

    /// Applies one op from an `OpBatch` in its own critical section.
    ///
    /// Partition is derived from the key because a batch spans many partitions.
    /// The per-origin validation that precedes the apply loop stays at the call
    /// site, and so does the choice of the replay `scope` (`None` for a caller
    /// with no evidence).
    async fn apply_batch_op(
        &self,
        op: &ClientOp,
        stamp: StampPolicy,
        exclude_connection_id: Option<ConnectionId>,
        scope: Option<ReplayScope<'_>>,
    ) -> Result<WriterOutcome, OperationError> {
        let partition_id = hash_to_partition(&op.key);
        let replay = scope.and_then(|scope| self.applied_ops.replay_key(scope, op));
        self.apply_op_under_writer(op, partition_id, stamp, exclude_connection_id, replay)
            .await
    }

    /// The critical section of one client write, under the key's per-key
    /// writer (TG-KEY-001): admits the op to its key's fan-out lane and takes
    /// its lane ticket, stamps it, applies it, enqueues its fan-out on the lane
    /// and records it in the journal (TG-FAN-001). The lane, not this task,
    /// runs the server-event broadcast and the live-query updates, after the
    /// writer is released, in the key's enqueue order.
    ///
    /// Every client op of every class passes through here, whichever worker it
    /// arrived on, so two writers of one key are applied one after the other.
    /// The stamp is minted under the writer because the store keeps whichever
    /// write arrived last without comparing stamps: minted outside, a writer
    /// could take the lower stamp and still reach the store second, leaving an
    /// acknowledged newer write replaced by an older one. The enqueue and the
    /// journal stay under the writer, so the lane and the journal see one key's
    /// writes in apply order; neither awaits. The admission comes before the
    /// stamp, so a refused op changes nothing.
    ///
    /// A `Verbatim` op keeps its caller's stamp, so for it the writer orders
    /// the engine and the durable store by arrival only.
    ///
    /// An op with a `replay` key is applied once (TG-SYNC-005): under the
    /// writer, before anything else, an op its evidence shows applied returns
    /// `Ok` — accepted for the ack — and changes nothing; an op applied with
    /// `Ok` is marked before the writer is dropped. Every copy of one op takes
    /// the same writer, so the check and the mark are atomic for them. There
    /// is no await between the apply's return and the mark: a future dropped
    /// by the operation timeout is dropped inside the apply (unmarked, so a
    /// re-send applies it again) or not at all before the mark.
    ///
    /// Returns `Applied` with the stamp minted for the op — the one value
    /// `apply_single_op` stored and the fan-out broadcast — so the
    /// acknowledgement names that stamp and not a second one; `None` for a
    /// `Verbatim` op, which minted none. A replay returns `Replayed` with the
    /// cover stamp [`cover_replay`](Self::cover_replay) minted for it, or
    /// `None` when it has none.
    ///
    /// An OR add that came over a connection and stored nothing because its
    /// tag is removed returns `Removed` instead (TG-OR-009 (e)): the merge
    /// itself met the tombstone, or a skipped replay looked at the slot
    /// ([`or_tag_is_removed`](Self::or_tag_is_removed)). A look that fails
    /// refuses the replay as transient; its mark stays, so the next copy is
    /// skipped and looked at again.
    ///
    /// The caller must hold no key writer: a task takes one at a time.
    async fn apply_op_under_writer(
        &self,
        op: &ClientOp,
        partition_id: u32,
        stamp: StampPolicy,
        exclude_connection_id: Option<ConnectionId>,
        replay: Option<ReplayKey<'_>>,
    ) -> Result<WriterOutcome, OperationError> {
        #[cfg(test)]
        self.before_acquire_park.pass(&op.map_name, &op.key).await;
        let key_guard = self.key_writer.acquire(&op.map_name, &op.key).await;
        if let Some(key) = &replay {
            if let ReplayCheck::Replay(evidence) = self.applied_ops.check(key) {
                let outcome = match nameable_or_add_tag(op, exclude_connection_id) {
                    Some(tag) => self
                        .or_tag_is_removed(op, tag, partition_id, evidence)
                        .await
                        .map(|removed| {
                            if removed {
                                WriterOutcome::Removed(tag.to_string())
                            } else {
                                WriterOutcome::Replayed(None)
                            }
                        }),
                    None => self
                        .cover_replay(op, partition_id, exclude_connection_id)
                        .await
                        .map(WriterOutcome::Replayed),
                };
                drop(key_guard);
                return outcome;
            }
        }
        // Only an op answered *apply* carries its mark: the token is checked
        // against every key it writes (TG-KEY-002), so the mark reaches only
        // this op's own key.
        let key_guard = match &replay {
            Some(key) => {
                let scope = key.scope();
                key_guard.with_op_mark(OpMarkRef {
                    tenant: scope.tenant,
                    principal_id: scope.principal_id,
                    kind: scope.kind,
                    origin: key.origin(),
                    id: key.id(),
                })
            }
            None => key_guard,
        };
        #[cfg(test)]
        self.see_op_mark(&key_guard);
        let ticket = self.query_registry.admit_fanout(&op.map_name, &op.key)?;

        let sanitized_ts = match stamp {
            StampPolicy::Mint => Some(self.write_validator.sanitize_hlc()),
            StampPolicy::Verbatim => None,
        };
        let effect = self
            .apply_single_op(&key_guard, op, partition_id, sanitized_ts.as_ref())
            .await?;
        #[cfg(test)]
        self.after_apply_park.pass(&op.map_name, &op.key).await;
        // An op that changed no entry is neither fanned out nor journaled; its
        // lane ticket is given back when it is dropped.
        if let SlotEffect::Changed(event_payload) = &effect {
            // The writer's live queries confirm exactly the ops its OP_ACK
            // stamps, under that stamp (TG-LIVE-008, TG-LWW-002): a write with
            // no connection (HTTP `/sync`, trusted) has nobody to confirm to,
            // and a trusted write keeps its own stamp, so no ack stamp exists.
            let confirm = exclude_connection_id
                .zip(sanitized_ts.clone())
                .filter(|_| acks_with_stamp(op));
            self.query_registry.enqueue_fanout(
                ticket,
                Arc::clone(event_payload),
                exclude_connection_id,
                confirm,
                Arc::clone(&self.connection_registry),
                Arc::clone(&self.record_store_factory),
            );
            self.record_journal(event_payload, sanitized_ts.as_ref(), None);
        }
        // Marked whether or not the apply changed an entry: a re-send of an op
        // that changed nothing would change nothing either.
        if let Some(key) = &replay {
            self.applied_ops.mark(key);
        }

        drop(key_guard);
        #[cfg(test)]
        self.after_release_park.pass(&op.map_name, &op.key).await;
        if matches!(effect, SlotEffect::Suppressed) {
            if let Some(tag) = nameable_or_add_tag(op, exclude_connection_id) {
                return Ok(WriterOutcome::Removed(tag.to_string()));
            }
        }
        Ok(WriterOutcome::Applied(sanitized_ts))
    }

    /// Whether `tag`, of an OR add skipped as a replay on `evidence`, is
    /// certainly removed (TG-OR-009 (e)). Runs under the key's writer; reads
    /// the slot once.
    ///
    /// A slot that holds the tag decides by itself. One that does not proves a
    /// removal only together with a mark: the mark says that this store applied
    /// the add, while a floor says only that some acknowledgement accepted it,
    /// and a store that lost it to a power failure must not make its sender
    /// drop the last copy. The null store proves nothing by absence: it forgets
    /// an evicted record.
    async fn or_tag_is_removed(
        &self,
        op: &ClientOp,
        tag: &str,
        partition_id: u32,
        evidence: ReplayEvidence,
    ) -> Result<bool, OperationError> {
        let slot = self
            .record_store_factory
            .get_or_create(&op.map_name, partition_id)
            .get(&op.key, false)
            .await
            .map_err(OperationError::Internal)?
            .map(|record| record.value);
        if slot_holds_or_tag(slot.as_ref(), tag) {
            let live = matches!(
                &slot,
                Some(RecordValue::OrMap { records, .. })
                    if records.iter().any(|entry| entry.tag == tag)
            );
            return Ok(!live);
        }
        Ok(evidence == ReplayEvidence::Mark && !self.record_store_factory.data_store().is_null())
    }

    /// Gives a replayed op its cover stamp (TG-LIVE-008 (c), TG-SYNC-005 (d)):
    /// for an op that came over a connection and is acknowledged with a stamp
    /// (`acks_with_stamp`), reads the key's stored record, admits a lane
    /// ticket, mints `r` and enqueues an own-only entry of the key confirmed
    /// at `r` to that connection; returns `r`. Any other replay has none.
    ///
    /// Runs under the key's writer, which the caller holds from before its
    /// replay check until this returns: the record cannot change between the
    /// read and the enqueue, and the lane takes the entry after every earlier
    /// write of the key. `r` is minted after the check found the op applied,
    /// so above the stamp of a copy applied in this process. A failed read is
    /// refused before a ticket is taken, and a refused ticket before a stamp
    /// is minted, so a refused replay changes nothing and is resent. No
    /// journal record is made: a replay changes nothing.
    async fn cover_replay(
        &self,
        op: &ClientOp,
        partition_id: u32,
        connection: Option<ConnectionId>,
    ) -> Result<Option<Timestamp>, OperationError> {
        let Some(connection) = connection.filter(|_| acks_with_stamp(op)) else {
            return Ok(None);
        };
        let stored = self
            .record_store_factory
            .get_or_create(&op.map_name, partition_id)
            .get(&op.key, false)
            .await
            .map_err(OperationError::Internal)?;
        let ticket = self.query_registry.admit_fanout(&op.map_name, &op.key)?;
        let cover = self.write_validator.sanitize_hlc();
        // The key's current record, as the write that stored it broadcast it:
        // a null value is a value-less record. An absent record and an OR slot
        // are carried as a REMOVE with no record, as every OR write's is.
        let (event_type, record) = match stored.map(|record| record.value) {
            Some(RecordValue::Lww {
                value,
                timestamp,
                ttl_ms,
            }) => (
                ServerEventType::PUT,
                Some(LWWRecord {
                    value: (value != Value::Null).then(|| value_to_rmpv(&value)),
                    timestamp,
                    ttl_ms,
                }),
            ),
            _ => (ServerEventType::REMOVE, None),
        };
        self.query_registry.enqueue_own_confirm(
            ticket,
            Arc::new(ServerEventPayload {
                map_name: op.map_name.clone(),
                event_type,
                key: op.key.clone(),
                record,
                or_record: None,
                or_tag: None,
            }),
            (connection, cover.clone()),
            Arc::clone(&self.connection_registry),
            Arc::clone(&self.record_store_factory),
        );
        Ok(Some(cover))
    }

    /// Removes `key` of `map_name` if it is still expired as the expiry sweep
    /// saw it (`expected`), as an ordinary REMOVE or `OR_REMOVE` (TG-TTL-001).
    ///
    /// The decision is taken again under the key's writer, against the stored
    /// value and the factory clock, because the sweep read the record without
    /// the writer: a write that landed since then either replaced the record
    /// (another LWW timestamp, another shape) or added live OR entries, and
    /// neither may be deleted. What is removed goes through `apply_single_op`
    /// and the same fan-out lane as a client remove, so subscribers, live
    /// queries, indexes, Merkle trees and the journal see an ordinary delete;
    /// the journal event also carries `reason = "expired"`. Every removal of
    /// the key is admitted to the lane at once, before the first is applied:
    /// a refusal (`Overloaded`) removes none, and the sweep keeps the candidate
    /// and backs off (TG-FAN-001).
    ///
    /// A map that is neither resident nor in the data store is never created:
    /// the op bypasses authorization, so this check is what keeps an expiry
    /// from bringing back the map of a dropped tenant (TG-TEN-002).
    async fn handle_expire_record(
        &self,
        map_name: &str,
        key: &str,
        expected: &ExpiryExpectation,
    ) -> Result<OperationResponse, OperationError> {
        let partition_id = hash_to_partition(key);
        // Taken before the store read under the writer below, which creates the
        // map's store object for itself; the re-check must not count that object
        // as the map.
        let resident = !self
            .record_store_factory
            .get_all_for_map(map_name)
            .is_empty();
        if !resident && !self.map_is_stored(map_name).await? {
            return Ok(expiry_skipped("absent"));
        }

        #[cfg(test)]
        self.before_acquire_park.pass(map_name, key).await;
        let key_guard = self.key_writer.acquire(map_name, key).await;

        // A tenant drop may have finished while this op waited for the writer.
        if !resident && !self.map_is_stored(map_name).await? {
            return Ok(expiry_skipped("absent"));
        }

        let stored = self
            .record_store_factory
            .get_or_create(map_name, partition_id)
            .get(key, false)
            .await
            .map_err(OperationError::Internal)?;
        let now = self.record_store_factory.now_ms();

        let removals: Vec<ClientOp> = match (stored.map(|record| record.value), expected) {
            (None, _) => return Ok(expiry_skipped("absent")),
            (
                Some(RecordValue::Lww {
                    timestamp, ttl_ms, ..
                }),
                ExpiryExpectation::Lww { timestamp: seen },
            ) => {
                if timestamp != *seen {
                    return Ok(expiry_skipped("changed"));
                }
                if lww_is_live(&timestamp, ttl_ms, now) {
                    return Ok(expiry_skipped("not_expired"));
                }
                vec![expiry_client_op(map_name, key, Some("REMOVE"), None)]
            }
            // An LWW record where the sweep saw an OR slot, or a legacy
            // tombstone-only blob, is not the record the sweep saw: it is gone.
            (Some(RecordValue::Lww { .. } | RecordValue::OrTombstones { .. }), _) => {
                return Ok(expiry_skipped("changed"));
            }
            // Whatever the sweep saw, an expired OR entry is already invisible
            // to every reader, so removing exactly the entries expired now is
            // safe: a live entry added since is never among them.
            (Some(value @ RecordValue::OrMap { .. }), _) => {
                let tags = expired_or_tags(&value, now);
                if tags.is_empty() {
                    return Ok(expiry_skipped("not_expired"));
                }
                tags.into_iter()
                    .map(|tag| expiry_client_op(map_name, key, None, Some(tag)))
                    .collect()
            }
        };

        let tickets = self
            .query_registry
            .admit_fanout_many(map_name, key, removals.len())?;
        let reason =
            std::collections::HashMap::from([("reason".to_string(), rmpv::Value::from("expired"))]);
        for (op, ticket) in removals.iter().zip(tickets) {
            // A remove always comes back with its event; one that did not would
            // be fanned out, journaled and counted nowhere, so it is not passed over
            // in silence.
            let SlotEffect::Changed(event_payload) = self
                .apply_single_op(&key_guard, op, partition_id, None)
                .await?
            else {
                debug_assert!(false, "an expiry removal came back without its event");
                tracing::warn!(
                    map = map_name,
                    key,
                    "expiry removal applied without an event: not fanned out or journaled"
                );
                continue;
            };
            let kind = if op.or_tag.is_some() {
                "or_tag"
            } else {
                "lww_record"
            };
            metrics::counter!(crate::service::expiry::METRIC_EXPIRY_REMOVED_TOTAL, "kind" => kind)
                .increment(1);
            self.query_registry.enqueue_fanout(
                ticket,
                Arc::clone(&event_payload),
                None,
                None,
                Arc::clone(&self.connection_registry),
                Arc::clone(&self.record_store_factory),
            );
            // One stamp per event, as a client remove gets, so no expiry
            // DELETE falls back to the zero stamp.
            let stamp = self.write_validator.sanitize_hlc();
            self.record_journal(&event_payload, Some(&stamp), Some(reason.clone()));
        }

        drop(key_guard);
        Ok(OperationResponse::Empty)
    }

    /// Whether the data store holds `map_name`.
    async fn map_is_stored(&self, map_name: &str) -> Result<bool, OperationError> {
        let maps = self
            .record_store_factory
            .data_store()
            .list_maps()
            .await
            .map_err(OperationError::Internal)?;
        Ok(maps.iter().any(|name| name == map_name))
    }

    /// Appends an applied mutation to the Event Journal and pushes a
    /// `JOURNAL_EVENT` to every matching `JournalSubscribe` connection.
    ///
    /// Called on the write path immediately after `apply_single_op`, in apply
    /// order, so the journal's monotonic sequence reflects mutation order. The
    /// append always happens (so `JournalRead` sees history even with no live
    /// subscribers); serialization + push happen only when subscribers exist.
    /// A no-op when no journal is attached (unit tests) or the journal is
    /// disabled via `TOPGUN_JOURNAL_ENABLED=false`.
    ///
    /// Push delivery is best-effort (at-most-once): a subscriber on a closed or
    /// backpressured channel may miss the live event. The event is still in the
    /// ring buffer, so subscribers recover gaps via `JournalRead`/`readFrom`.
    ///
    /// `value` is captured from the applied record; `previous_value` is not yet
    /// populated (reserved — capturing it requires a dedicated pre-read on the
    /// hot path, tracked as a follow-up). Event type collapses the CRDT op kind
    /// to the journal's coarser vocabulary: `PUT`/`OR_ADD` → `PUT`,
    /// `REMOVE`/`OR_REMOVE` → `DELETE`. `metadata` is written into the event
    /// as given: an expiry passes `{"reason": "expired"}`, a client write `None`.
    fn record_journal(
        &self,
        event_payload: &ServerEventPayload,
        sanitized_ts: Option<&Timestamp>,
        metadata: Option<std::collections::HashMap<String, rmpv::Value>>,
    ) {
        let Some(journal) = self.journal.as_ref() else {
            return;
        };
        if !journal.is_enabled() {
            return;
        }

        let event_type = match event_payload.event_type {
            ServerEventType::PUT | ServerEventType::OR_ADD => JournalEventType::PUT,
            ServerEventType::REMOVE | ServerEventType::OR_REMOVE => JournalEventType::DELETE,
        };

        let (value, ts) = match event_payload.event_type {
            ServerEventType::PUT => (
                event_payload.record.as_ref().and_then(|r| r.value.clone()),
                event_payload.record.as_ref().map(|r| r.timestamp.clone()),
            ),
            ServerEventType::OR_ADD => (
                event_payload.or_record.as_ref().map(|r| r.value.clone()),
                event_payload
                    .or_record
                    .as_ref()
                    .map(|r| r.timestamp.clone()),
            ),
            ServerEventType::REMOVE | ServerEventType::OR_REMOVE => (None, None),
        };

        // Prefer the stored record's HLC; fall back to the sanitized server HLC
        // (removes carry no record); last-resort zero stamp for trusted internal
        // removes that supply neither.
        let timestamp = ts.or_else(|| sanitized_ts.cloned()).unwrap_or(Timestamp {
            millis: 0,
            counter: 0,
            node_id: String::new(),
        });
        let node_id = timestamp.node_id.clone();

        let mut entry = JournalEventData {
            sequence: String::new(),
            event_type: event_type.clone(),
            map_name: event_payload.map_name.clone(),
            key: event_payload.key.clone(),
            value,
            previous_value: None,
            timestamp,
            node_id,
            metadata,
        };

        let seq = journal.append(entry.clone());

        let subscribers = journal.subscribers_for(&event_payload.map_name, &event_type);
        if subscribers.is_empty() {
            return;
        }

        entry.sequence = seq.to_string();
        let msg = Message::JournalEvent { event: entry };
        match rmp_serde::to_vec_named(&msg) {
            Ok(bytes) => {
                let ids: std::collections::HashSet<ConnectionId> =
                    subscribers.into_iter().collect();
                self.connection_registry.send_to_connections(&ids, &bytes);
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to serialize JOURNAL_EVENT");
            }
        }
    }

    /// Refuses `op` when it would store an OR tag the Merkle leaf cannot encode
    /// unambiguously (TG-MRK-001), unless the key's slot already holds that tag.
    ///
    /// Which tag is checked follows the op's class, read from the same
    /// classifier the apply uses, so the admission inspects exactly the tag the
    /// apply would store:
    ///
    /// - a whole-key remove and an LWW put store no tag: nothing is checked;
    /// - an OR add's record tag is checked only when `regenerates` is `false`
    ///   (the trusted branch). `true` (a client branch) checks nothing: the
    ///   apply stores the client's tag unless it is inadmissible and the slot
    ///   does not hold it, and then falls back to a minted tag, so no client add
    ///   is refused for its tag (TG-OR-009). A co-present `or_tag` is ignored, as
    ///   the apply ignores it;
    /// - an OR remove stores `or_tag` as a tombstone on every branch.
    ///
    /// `partition_id` is the partition the apply will use when the caller
    /// already knows it (`Some`, the single-op path). `None` means the apply
    /// derives it from the key (the batch path), and then so does the lookup —
    /// but only inside the store resolver, which runs for an inadmissible tag
    /// alone. An op that checks nothing, and an op whose tag is admissible,
    /// therefore hash no key, resolve no store and read nothing: the LWW hot
    /// path pays the classification and one branch.
    ///
    /// Must run after the op's own authorisation and schema checks (an
    /// unauthorised op must not cause a store read) and, for a batch, for every
    /// op before the first one applies.
    async fn admit_or_op(
        &self,
        op: &ClientOp,
        partition_id: Option<u32>,
        regenerates: bool,
    ) -> Result<(), OperationError> {
        let tag = match classify_op(op) {
            OpClass::OrAdd if !regenerates => match &op.or_record {
                Some(Some(record)) => record.tag.as_str(),
                _ => return Ok(()),
            },
            OpClass::OrRemove => match &op.or_tag {
                Some(Some(tag)) => tag.as_str(),
                _ => return Ok(()),
            },
            OpClass::Remove | OpClass::OrAdd | OpClass::Lww => return Ok(()),
        };
        admit_or_tags(
            || {
                let partition_id = partition_id.unwrap_or_else(|| hash_to_partition(&op.key));
                self.record_store_factory
                    .get_or_create(&op.map_name, partition_id)
            },
            &op.map_name,
            &op.key,
            std::iter::once(tag),
        )
        .await
    }

    /// Validates a single `ClientOp` against the registered schema for its map.
    ///
    /// Returns `Ok(())` immediately for:
    /// - REMOVE operations (no value to validate): detected via `op_type == "REMOVE"` or
    ///   `record == Some(None)` (tombstone pattern), mirroring `apply_single_op`.
    /// - `OR_REMOVE` operations (tag-based, no value).
    /// - LWW records where the inner value is `None` (partial tombstone).
    /// - Maps with no registered schema (optional mode: passthrough).
    ///
    /// Returns `Err(OperationError::SchemaInvalid)` when the value fails validation.
    fn validate_schema_for_op(&self, op: &ClientOp) -> Result<(), OperationError> {
        // Mirror the same REMOVE detection as apply_single_op.
        let is_remove = op.op_type.as_deref() == Some("REMOVE") || matches!(&op.record, Some(None));
        let is_or_remove = matches!(&op.or_tag, Some(Some(_))) && op.or_record.is_none();

        if is_remove || is_or_remove {
            return Ok(());
        }

        // Extract the rmpv::Value to validate.
        let rmpv_val: Option<rmpv::Value> = if let Some(Some(or_rec)) = &op.or_record {
            // OR_ADD: validate the value field of the ORMapRecord.
            Some(or_rec.value.clone())
        } else if let Some(Some(lww_rec)) = &op.record {
            // LWW PUT: LWWRecord.value is Option<rmpv::Value>.
            // None inner value means no data to validate — skip.
            lww_rec.value.clone()
        } else {
            // No record payload — nothing to validate.
            None
        };

        let Some(rmpv_val) = rmpv_val else {
            return Ok(());
        };

        let value = topgun_core::types::Value::from(rmpv_val);
        match self.schema_provider.validate(&op.map_name, &value) {
            topgun_core::ValidationResult::Valid => Ok(()),
            topgun_core::ValidationResult::Invalid { errors } => {
                Err(OperationError::SchemaInvalid {
                    map_name: op.map_name.clone(),
                    errors,
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Op classification
// ---------------------------------------------------------------------------

/// What a `ClientOp` does to its key's slot, which decides both how it is
/// applied and which of its tags (if any) it would store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpClass {
    /// Whole-key remove: drops the slot and stores no tag.
    Remove,
    /// OR-Map add: stores one live record under a tag.
    OrAdd,
    /// OR-Map remove: stores its tag as a tombstone.
    OrRemove,
    /// Last-Write-Wins put: stores no tag.
    Lww,
}

/// Whether `op`, once a stamp is minted for it, is acknowledged with that
/// stamp: an LWW write with an id, a REMOVE or a PUT that carries a record. A
/// PUT without a record stores nothing, and an OR op keeps its stamp per tag,
/// so neither has a stamp the client could hold its key under.
fn acks_with_stamp(op: &ClientOp) -> bool {
    let lww_write = match classify_op(op) {
        OpClass::Remove => true,
        OpClass::Lww => matches!(&op.record, Some(Some(_))),
        OpClass::OrAdd | OpClass::OrRemove => false,
    };
    lww_write && op.id.is_some()
}

/// The acknowledgement entry of `op` stamped `minted`, when
/// [`acks_with_stamp`] holds.
fn ack_stamp(op: &ClientOp, minted: Option<Timestamp>) -> Option<OpStamp> {
    let minted = minted.filter(|_| acks_with_stamp(op))?;
    Some(OpStamp::new(op.id.clone()?, minted))
}

/// The tag of `op` that its sender is told of once it is removed (TG-OR-009
/// (e)): of an OR add that came over a connection. A tag the leaf cannot take
/// is never told of: for a skipped replay its absence proves nothing, because
/// the value was stored under a minted tag. The rule holds for a suppressed add
/// too, whose tag an old slot holds as a tombstone.
fn nameable_or_add_tag(op: &ClientOp, connection: Option<ConnectionId>) -> Option<&str> {
    connection?;
    match (classify_op(op), &op.or_record) {
        (OpClass::OrAdd, Some(Some(record))) => {
            Some(record.tag.as_str()).filter(|tag| or_tag_refusal(tag).is_none())
        }
        _ => None,
    }
}

/// What `apply_single_op` did to the key's slot.
#[derive(Debug)]
enum SlotEffect {
    /// Changed it: the event to fan out and journal.
    Changed(Arc<ServerEventPayload>),
    /// Changed no entry.
    Unchanged,
    /// Changed no entry: the slot holds the add's own tag as a tombstone.
    Suppressed,
}

/// What a client op's critical section did, for its answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WriterOutcome {
    /// Applied, with the stamp minted for it (`None` for a verbatim op).
    Applied(Option<Timestamp>),
    /// Answered as a replay (TG-SYNC-005), with its cover stamp if it got one
    /// (TG-LIVE-008 (c)).
    Replayed(Option<Timestamp>),
    /// Accepted without storing the add: its tag, given here, is removed
    /// (TG-OR-009 (e)). An OR op has no acknowledgement stamp.
    Removed(String),
}

/// What an accepted exchange is answered with: the two stamp lists of its
/// `OP_ACK` and the events that go ahead of it. A record stamp goes to
/// `stamps`, which the client adopts as the key's stamp (TG-LWW-002); a
/// replay's cover stamp is no record stamp and goes to `replay_stamps`.
#[derive(Debug, Default)]
struct Answer {
    /// One `OR_REMOVE` per add whose tag is removed.
    removed_adds: Vec<Message>,
    stamps: Vec<OpStamp>,
    replay_stamps: Vec<OpStamp>,
}

impl Answer {
    fn push(&mut self, op: &ClientOp, outcome: WriterOutcome) {
        match outcome {
            WriterOutcome::Applied(minted) => self.stamps.extend(ack_stamp(op, minted)),
            WriterOutcome::Replayed(cover) => self.replay_stamps.extend(ack_stamp(op, cover)),
            WriterOutcome::Removed(tag) => self.removed_adds.push(Message::ServerEvent {
                payload: ServerEventPayload {
                    map_name: op.map_name.clone(),
                    event_type: ServerEventType::OR_REMOVE,
                    key: op.key.clone(),
                    or_tag: Some(tag),
                    ..Default::default()
                },
            }),
        }
    }

    /// The answer, whose ack names `last_id`. The events stand ahead of the
    /// ack: a client that saw the ack first would take the add for stored, and
    /// a connection lost in between would leave it so.
    fn into_response(self, last_id: String) -> OperationResponse {
        let some = |list: Vec<OpStamp>| (!list.is_empty()).then_some(list);
        let ack = Message::OpAck(OpAckMessage {
            payload: OpAckPayload {
                last_id,
                // The CRDT merge succeeded in memory: report APPLIED durability.
                achieved_level: Some(WriteConcern::APPLIED),
                results: None,
                stamps: some(self.stamps),
                replay_stamps: some(self.replay_stamps),
            },
        });
        let mut frames = self.removed_adds;
        if frames.is_empty() {
            return OperationResponse::Message(Box::new(ack));
        }
        frames.push(ack);
        OperationResponse::Messages(frames)
    }
}

/// Counts an expiry op that removed nothing, under `reason`, and answers it.
fn expiry_skipped(reason: &'static str) -> OperationResponse {
    metrics::counter!(crate::service::expiry::METRIC_EXPIRY_SKIPPED_TOTAL, "reason" => reason)
        .increment(1);
    OperationResponse::Empty
}

/// The REMOVE (`op_type` `"REMOVE"`) or `OR_REMOVE` (`or_tag`) an expiry applies
/// to `key`; built by the server only, so it never passes the write admission.
fn expiry_client_op(
    map_name: &str,
    key: &str,
    op_type: Option<&str>,
    or_tag: Option<String>,
) -> ClientOp {
    ClientOp {
        map_name: map_name.to_string(),
        key: key.to_string(),
        op_type: op_type.map(str::to_string),
        or_tag: or_tag.map(Some),
        ..Default::default()
    }
}

/// Classifies `op` by the fields it carries, in priority order:
///
/// 1. explicit `op_type == "REMOVE"`, or a tombstone `record: Some(None)` → [`OpClass::Remove`];
/// 2. `or_record: Some(Some(_))` → [`OpClass::OrAdd`], whatever `or_tag` says;
/// 3. `or_tag: Some(Some(_))` with `or_record` absent → [`OpClass::OrRemove`]
///    (`or_record: Some(None)` beside an `or_tag` is not a remove);
/// 4. anything else → [`OpClass::Lww`].
///
/// Field inspection only: it runs once per op on the write hot path.
pub(crate) fn classify_op(op: &ClientOp) -> OpClass {
    if op.op_type.as_deref() == Some("REMOVE") || matches!(&op.record, Some(None)) {
        OpClass::Remove
    } else if matches!(&op.or_record, Some(Some(_))) {
        OpClass::OrAdd
    } else if matches!(&op.or_tag, Some(Some(_))) && op.or_record.is_none() {
        OpClass::OrRemove
    } else {
        OpClass::Lww
    }
}

// ---------------------------------------------------------------------------
// Value size estimation
// ---------------------------------------------------------------------------

/// Estimates the serialized byte length of the record payload in a `ClientOp`.
///
/// Uses `rmp_serde::to_vec_named()` on the `record` or `or_record` field.
/// For REMOVE and `OR_REMOVE` operations, returns 0 (removes are never rejected on size).
/// If serialization fails, returns `u64::MAX` so the op is rejected by size check.
fn estimate_value_size(op: &ClientOp) -> u64 {
    let is_remove = op.op_type.as_deref() == Some("REMOVE") || matches!(&op.record, Some(None));
    let is_or_remove = matches!(&op.or_tag, Some(Some(_))) && op.or_record.is_none();

    if is_remove || is_or_remove {
        return 0;
    }

    if let Some(Some(or_rec)) = &op.or_record {
        return rmp_serde::to_vec_named(or_rec)
            .map(|v| v.len() as u64)
            .unwrap_or(u64::MAX);
    }

    if let Some(Some(rec)) = &op.record {
        return rmp_serde::to_vec_named(rec)
            .map(|v| v.len() as u64)
            .unwrap_or(u64::MAX);
    }

    // No record payload (e.g., LWW PUT with no value)
    0
}

// ---------------------------------------------------------------------------
// Conversion helpers
// ---------------------------------------------------------------------------

/// Recursively converts an `rmpv::Value` (wire format) into a `topgun_core::types::Value`
/// (storage format).
///
/// No `From<rmpv::Value>` conversion exists between these types, so this
/// manual recursive conversion is required.
pub(crate) fn rmpv_to_value(v: &rmpv::Value) -> Value {
    match v {
        rmpv::Value::Boolean(b) => Value::Bool(*b),
        rmpv::Value::Integer(i) => {
            // Try signed first; fall back to unsigned (values exceeding i64::MAX).
            let n = if let Some(s) = i.as_i64() {
                s
            } else {
                // Intentional wrap: values > i64::MAX map to negative i64.
                #[allow(clippy::cast_possible_wrap)]
                let u = i.as_u64().unwrap_or(0) as i64;
                u
            };
            Value::Int(n)
        }
        rmpv::Value::F32(f) => Value::Float(f64::from(*f)),
        rmpv::Value::F64(f) => Value::Float(*f),
        rmpv::Value::String(s) => Value::String(s.as_str().unwrap_or("").to_string()),
        rmpv::Value::Binary(b) => Value::Bytes(b.clone()),
        rmpv::Value::Array(arr) => Value::Array(arr.iter().map(rmpv_to_value).collect()),
        rmpv::Value::Map(map) => {
            let btree: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v): &(rmpv::Value, rmpv::Value)| {
                    // Extract the raw string from rmpv::Value::String to avoid
                    // the Display impl which wraps strings in quotes.
                    let key = match k {
                        rmpv::Value::String(s) => s.as_str().unwrap_or("").to_string(),
                        other => other.to_string(),
                    };
                    (key, rmpv_to_value(v))
                })
                .collect();
            Value::Map(btree)
        }
        // Nil and Extension types are not represented in topgun_core::types::Value;
        // fall back to Null rather than panicking.
        rmpv::Value::Nil | rmpv::Value::Ext(_, _) => Value::Null,
    }
}

/// Converts a wire-format `LWWRecord<rmpv::Value>` into a storage `RecordValue::Lww`.
fn lww_record_to_record_value(record: &LWWRecord<rmpv::Value>) -> RecordValue {
    let value = record.value.as_ref().map_or(Value::Null, rmpv_to_value);
    RecordValue::Lww {
        value,
        timestamp: record.timestamp.clone(),
        ttl_ms: stored_ttl_ms(record.ttl_ms),
    }
}

/// The TTL a client write is stored with: a `ttlMs` of 0 means no TTL, as on the
/// client, so it is kept as `None` rather than as a record that expires at once
/// (TG-TTL-001).
pub(crate) fn stored_ttl_ms(ttl_ms: Option<u64>) -> Option<u64> {
    ttl_ms.filter(|t| *t > 0)
}

/// Reads the current OR-Map state (active records + observed-remove tombstones)
/// from a stored value, normalizing every prior storage shape into the unified pair.
///
/// Folds the retained read-only `OrTombstones` legacy blob into the tombstone set on
/// read so legacy records participate in remove-wins on first touch (a subsequent
/// add then correctly sees the tombstones and does not resurrect a removed tag).
/// An absent or non-OR value yields empty state.
fn read_or_map_state(value: Option<RecordValue>) -> (Vec<OrMapEntry>, Vec<String>) {
    match value {
        Some(RecordValue::OrMap {
            records,
            tombstones,
        }) => (records, tombstones),
        Some(RecordValue::OrTombstones { tags }) => (Vec::new(), tags),
        _ => (Vec::new(), Vec::new()),
    }
}

/// Normalize a resident slot to the unified `OrMap` shape in place before an
/// in-place OR merge. A legacy `OrTombstones` blob persisted by an older server
/// is converted to `OrMap { records: [], tombstones: tags }`, exactly as the
/// prior get -> `read_or_map_state` -> put path did; a slot that is already
/// `OrMap` is left untouched. Without this the in-place merge closure would fail
/// its `OrMap` pattern match, silently drop the mutation, and re-persist the
/// legacy blob unchanged — losing an acked write on the upgrade path.
///
/// Returns `true` iff the slot's shape actually changed (a non-`OrMap` slot was
/// replaced), and `false` when the slot was already `OrMap`. A shape change IS a
/// value change, so a caller whose closure returns "was anything modified?" owes
/// a durable write for it: reporting `false` there would leave the resident slot
/// upgraded with a stale `metadata.cost` while the durable record keeps the legacy
/// shape until some unrelated later write happens to re-persist it.
pub(crate) fn normalize_to_or_map(value: &mut RecordValue) -> bool {
    if matches!(value, RecordValue::OrMap { .. }) {
        return false;
    }
    let (records, tombstones) = read_or_map_state(Some(std::mem::replace(
        value,
        RecordValue::OrMap {
            records: Vec::new(),
            tombstones: Vec::new(),
        },
    )));
    *value = RecordValue::OrMap {
        records,
        tombstones,
    };
    true
}

/// Whether two values are the same value as stored: structural equality,
/// with floats compared by bit pattern, so a `NaN` equals itself and `0.0`
/// differs from `-0.0`.
fn same_stored_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_stored_value(a, b))
        }
        // Pairwise in iteration order, which is the key order of a `BTreeMap`;
        // a map type without a sorted order would need a lookup per key.
        (Value::Map(a), Value::Map(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((ka, va), (kb, vb))| ka == kb && same_stored_value(va, vb))
        }
        _ => a == b,
    }
}

/// Why `tag` may not enter a slot as an OR-Map tag, or `None` when it may.
///
/// The OR-Map Merkle leaf joins a key's tags with `|` and separates its live
/// tags from its tombstones with `#`. Equal leaves imply equal (live set,
/// tombstone set) for a key only while every stored tag is non-empty and
/// carries neither character (TG-MRK-001), so a tag is admissible iff it is
/// non-empty and contains neither `|` nor `#`.
///
/// This is the only definition of the rule and of its two reason strings;
/// every ingest path reaches it through [`admit_or_tags`]. Pure, and it never
/// returns the tag: a refused tag is caller-chosen text.
#[must_use]
pub(crate) fn or_tag_refusal(tag: &str) -> Option<&'static str> {
    if tag.is_empty() {
        Some("OR tag is empty")
    } else if tag.contains(['|', '#']) {
        Some("OR tag contains a reserved character ('|' or '#')")
    } else {
        None
    }
}

/// Whether a slot's value holds `tag`: as the tag of a live record or as a
/// tombstone of an `OrMap` value, or as a tag of a legacy `OrTombstones` value.
/// An absent key and an `Lww` value hold no tag.
fn slot_holds_or_tag(value: Option<&RecordValue>, tag: &str) -> bool {
    match value {
        Some(RecordValue::OrMap {
            records,
            tombstones,
        }) => {
            records.iter().any(|entry| entry.tag == tag)
                || tombstones.iter().any(|held| held == tag)
        }
        Some(RecordValue::OrTombstones { tags }) => tags.iter().any(|held| held == tag),
        Some(RecordValue::Lww { .. }) | None => false,
    }
}

/// Admits the OR `tags` a request would store verbatim under `key`, refusing
/// the request at the first tag that is inadmissible (see [`or_tag_refusal`])
/// and that `key`'s slot does not already hold.
///
/// A tag the slot already holds is admitted whatever it contains: a tag stored
/// before the rule existed must stay removable and idempotently re-sendable,
/// and admitting it adds nothing the slot did not have. "Holds" is decided on
/// the slot as read here, once, with `RecordStore::get(key, false)`, which
/// also sees a key that is durable but not resident.
///
/// # Cost
///
/// Everything the lookup needs is resolved lazily. For admissible tags the
/// whole call is an emptiness check and a character search per tag: `store` is
/// not called and nothing is read. `store` is called at most once per call,
/// and only once some tag has a refusal reason; the slot is read at most once
/// per call, however many inadmissible tags follow.
///
/// # Contract for the caller
///
/// - Call it for every key of the request **before anything of that request
///   is applied** and before the key's writer is taken. It takes no writer and
///   makes no durable write, so it is safe ahead of the apply; it is not
///   strictly read-only, because reading a non-resident key brings its record
///   into memory.
/// - `store` must resolve the **same store the apply of this request will use
///   for `key`** (the same map and the same partition), or the lookup inspects
///   a slot the apply never touches. It is a plain closure and cannot fail:
///   resolving a store only looks up, or builds in memory, the map's partition
///   store, and involves no I/O. The one fallible step is the read, and this
///   function owns it.
/// - `tags` must yield every tag the request would store verbatim under `key`
///   (for a pushed entry: its record tags, then its tombstone tags), and no tag
///   the server will replace with one it generates.
/// - Refuse what the tags belong to. An op, or a batch of ops, ends with the
///   error as its result. A push leaves out the one entry `SchemaInvalid` was
///   returned for and merges the others, and only `Internal` ends it. The two
///   must not be confused: one is permanent, the other is retried, so an
///   entry whose slot could not be read is never left out as refused.
///
/// The verdict describes the slot at the time of the read. A writer that drops
/// the tag between this call and the apply can let the request re-add a tag
/// the slot held at admission; no interleaving lets in a tag it did not hold.
///
/// # Errors
///
/// - [`OperationError::SchemaInvalid`] naming `map_name`, with one error string
///   that gives the key and the reason and never echoes the tag: an
///   inadmissible tag the slot does not hold.
/// - [`OperationError::Internal`]: the slot could not be read. An unreadable
///   slot is never treated as holding the tag, and never as a refusal.
pub(crate) async fn admit_or_tags<'t, S, T>(
    store: S,
    map_name: &str,
    key: &str,
    tags: T,
) -> Result<(), OperationError>
where
    S: FnOnce() -> Arc<dyn RecordStore>,
    T: IntoIterator<Item = &'t str>,
{
    // Taken on the first inadmissible tag, so the store is resolved and the
    // slot read at most once per call.
    let mut resolve = Some(store);
    let mut slot: Option<RecordValue> = None;
    for tag in tags {
        let Some(reason) = or_tag_refusal(tag) else {
            continue;
        };
        if let Some(resolve) = resolve.take() {
            slot = resolve()
                .get(key, false)
                .await
                .map_err(OperationError::Internal)?
                .map(|record| record.value);
        }
        if !slot_holds_or_tag(slot.as_ref(), tag) {
            return Err(OperationError::SchemaInvalid {
                map_name: map_name.to_string(),
                errors: vec![format!("key '{key}': {reason}")],
            });
        }
    }
    Ok(())
}

/// What one [`apply_or_delta`] call did.
///
/// Callers key their own side effects (the tombstone-bytes gauge, the epoch
/// frontier stamp, the "re-persist this slot" signal) off these flags, which is
/// what lets the apply itself stay pure.
///
/// Deliberately carries no copy of the delta: the apply consumes its argument,
/// and an accepted add leaves the resident slot as the entry's only owner. A
/// caller that needs to record what it applied reads its own copy back out of
/// the post-image slot AFTER these flags report an effect, and only when a
/// consumer beneath the store has demanded a witness at all — so the copy that
/// gives an entry a second owner costs one entry per *effective* op under an
/// armed consumer, and nothing whatsoever where no store demands one. The flags
/// below are the only thing a caller cannot derive for itself.
#[derive(Debug)]
pub(crate) struct OrApplyOutcome {
    /// `Add`: the entry was inserted (`false` = suppressed by remove-wins), which
    /// is what tells a witness-building caller a suppressed add apart from an
    /// applied one.
    pub added: bool,
    /// `Remove`: a genuinely-new tombstone tag was appended (`false` = duplicate remove).
    pub new_tombstone: bool,
    /// `Prune`: how many tombstone tags were actually dropped.
    pub pruned: usize,
    /// `Add`/`Remove`: how many live entries the delta dropped from `records`
    /// (an add drops the entries with its own tag before pushing itself).
    pub live_removed: usize,
}

/// Applies exactly ONE [`OrDelta`] to a resident OR-Map slot, consuming it.
///
/// Takes the delta BY VALUE and moves its payload straight into the slot, so an
/// accepted add transfers the entry exactly once with no copy; the delta is gone
/// afterwards, by design. A caller that must durably record what it applied
/// therefore keeps its own delta-sized copy — for an add, the post-image entry
/// recovered from the slot by tag; for a remove or a prune, the tag or tag list
/// it already holds — and hands it back as the mutate closure's witness. That
/// copy is taken only where a consumer beneath the store has demanded a witness
/// and only after this function has reported an effect, so a path with no
/// consumer allocates nothing for it.
///
/// This is the ONE implementation of the add-wins / remove-wins / prune algebra:
/// the live `OR_ADD`, `OR_REMOVE` and epoch-prune paths all route through it, so a
/// recovery fold that delegates here cannot drift from what the write path did
/// (TG-OR-003). The algebra matches core-rust `ORMap` (retain survivors, skip
/// tombstoned re-adds); it lives here rather than wiring core-rust `ORMap`
/// because that primitive owns its own HLC + Merkle and is keyed map-wide.
///
/// PURE: no gauge counters, no tombstone frontier, no I/O. Every side effect
/// belongs to the caller at the position it occupies there — in particular the
/// prune decrement must stay outside this function, because it may only fire
/// once the durable write has succeeded, so that the gauge tracks bytes actually
/// resident rather than bytes removed from an in-memory copy (TG-OR-004).
///
/// A `value` that is not [`RecordValue::OrMap`] is a no-op: callers normalize the
/// resident slot first, because upgrading a legacy storage shape is a concern of
/// the slot, not of the algebra.
pub(crate) fn apply_or_delta(delta: OrDelta, value: &mut RecordValue) -> OrApplyOutcome {
    let mut added = false;
    let mut new_tombstone = false;
    let mut pruned = 0usize;
    let mut live_removed = 0usize;

    if let RecordValue::OrMap {
        records,
        tombstones,
    } = value
    {
        match delta {
            OrDelta::Add { entry } => {
                // Remove-wins: a tag already observed-removed is never resurrected.
                if !tombstones.contains(&entry.tag) {
                    // Remove any existing entry with the same tag (idempotent re-add).
                    let before = records.len();
                    records.retain(|e| e.tag != entry.tag);
                    live_removed = before - records.len();
                    // Moved, not copied: the slot becomes the entry's only owner.
                    records.push(entry);
                    added = true;
                }
            }
            OrDelta::Remove { tag } => {
                // Drop only the matched tag, preserving every concurrent survivor.
                let before = records.len();
                records.retain(|e| e.tag != tag);
                live_removed = before - records.len();
                // Dedup: a re-issued remove must not duplicate the tombstone, so
                // only a genuinely-new tag is reported back to the caller (which
                // is what keeps its gauge and epoch stamp exactly-once).
                if !tombstones.contains(&tag) {
                    tombstones.push(tag);
                    new_tombstone = true;
                }
            }
            OrDelta::Prune { tags } => {
                let before = tombstones.len();
                tombstones.retain(|t| !tags.contains(t));
                pruned = before - tombstones.len();
            }
        }
    }

    OrApplyOutcome {
        added,
        new_tombstone,
        pruned,
        live_removed,
    }
}

/// Order-independent semantic view of an OR-Map slot: the live `(tag, value)`
/// set and the tombstone set, each canonicalized by sorting, so two slots that
/// hold the same CRDT state but in a different `Vec` order compare equal.
///
/// This is the equivalence oracle for the planned delta-fold recovery path (see
/// [`crate::storage::wal::OrDeltaFold`]): the differential recovery test folds
/// a random OR op sequence through BOTH the delta path and the full-snapshot path
/// and asserts their views are equal under this type.
///
/// Values are canonicalized to their `{:?}` debug string rather than kept as
/// `Value`, so equality on the view is a **total, reflexive** relation. A raw
/// `Value` is only `PartialEq`, and a float `NaN` is not equal to itself — a view
/// holding a `NaN`-valued entry would then compare unequal to its own recovery,
/// producing a false-positive "data loss" signal in the differential test.
/// Debug-string canonicalization removes that hole (`NaN` maps to the same
/// string as itself). This relies on `Value::Debug` being injective across live
/// variants (distinct values → distinct strings), which holds for the current
/// `Value` enum; if a future variant summarizes or truncates in `Debug`, the
/// oracle must switch to a dedicated canonical key on `Value` instead.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "recovery-equivalence oracle for the delta-fold seam; the differential \
              recovery test is the first consumer — defined here as the \
              interface, not yet wired to a recovery path"
)]
pub(crate) struct OrMapSemanticView {
    /// Live entries as `(tag, canonical-value-string)` pairs, sorted, for a
    /// canonical, order-independent comparison. The value is its `{:?}` string so
    /// the relation stays reflexive under float `NaN` (see the type doc). The HLC
    /// timestamp is excluded: a tag is unique per add, so `(tag, value)` already
    /// identifies a survivor, and the fold must reproduce the same survivors
    /// regardless of insertion order.
    pub live: Vec<(String, String)>,
    /// Observed-remove tombstone tags, sorted.
    pub tombstones: Vec<String>,
}

/// Extract the [`OrMapSemanticView`] equivalence key from any OR-carrying
/// `RecordValue`.
///
/// ## Recovery-equivalence invariant decision: SEMANTIC-SET (not byte-for-byte)
///
/// The resident `RecordValue::OrMap` is NOT canonically ordered. Evidence from
/// the OR write path in this file, all of it inside [`apply_or_delta`]:
///
/// - `Add` builds `records` with `records.retain(|e| e.tag != entry.tag)` then
///   `records.push(...)` — the vector is in **operation-insertion order**, never
///   sorted.
/// - `Remove` appends with `tombstones.push(tag)` — also insertion order.
/// - `Prune` `retain`s in place, preserving whatever order was there.
/// - `storage/record.rs` declares `records: Vec<OrMapEntry>` / `tombstones:
///   Vec<String>` with no ordering invariant, and OR-Map cross-node convergence
///   is set-based (add-wins / remove-wins), so no canonical byte ordering is
///   required or guaranteed anywhere.
///
/// A delta-fold could therefore reconstruct a semantically-identical slot whose
/// `Vec` order differs from the full-snapshot slot, so **byte-for-byte equality
/// would be a false-positive "data loss" signal** and is rejected as the
/// invariant. The testable invariant the differential test asserts is
/// semantic-set equivalence: same live `(tag, value)` set, same tombstone set
/// (and, for a prune, the same pruned-tag set — observable as the removed
/// tombstones). Byte-for-byte would only be defensible if a canonical ordering
/// were imposed on the resident representation, which today it is not.
#[allow(
    dead_code,
    reason = "equivalence oracle for the delta-fold seam; first consumed by the \
              differential recovery test — the interface is defined here only"
)]
pub(crate) fn or_map_semantic_view(value: Option<RecordValue>) -> OrMapSemanticView {
    let (records, mut tombstones) = read_or_map_state(value);
    let mut live: Vec<(String, String)> = records
        .into_iter()
        .map(|e| (e.tag, format!("{:?}", e.value)))
        .collect();
    live.sort();
    tombstones.sort();
    OrMapSemanticView { live, tombstones }
}

/// Owner of one prune pass's un-settled tombstone refs and of that pass's whole ledger.
///
/// A prune pass is a future, and its caller may stop polling it at any await. A ref that
/// has left the index but has not yet been settled is then named by nobody: the drain
/// removes the index entry BEFORE the tag is dropped from storage, so no later sweep can
/// retry that tag and the tombstone bytes it names stay in storage for the life of the
/// process. Keeping those refs in here is what makes that unreachable — `Drop` runs on the
/// cancellation path exactly as it runs on the normal one, and hands back every ref still
/// inside.
///
/// The ledger lives here for the same reason. A pass that emitted its records from the end
/// of the function body would emit nothing at all when cancelled, so the pass-level series
/// would silently describe only the passes that happened to finish — the one population
/// whose behaviour is already known to be fine.
struct PrunePassGuard<'a> {
    /// The index every un-settled ref goes back into.
    frontier: &'a TombstoneFrontier,
    /// The ref the loop body is working on right now, if any.
    ///
    /// Held here rather than moved out to the body, so a cancellation at any of that
    /// body's three awaits still finds it. This slot is the whole difference between "the
    /// pass stopped while working on a ref" and "that ref is gone".
    in_flight: Option<(Epoch, TombstoneRef)>,
    /// The refs the loop has not begun yet, in drain order.
    pending: VecDeque<(Epoch, TombstoneRef)>,
    /// The pass ledger. Emitted from `Drop`, never from the loop.
    pass: PrunePassRecord,
    /// The per-epoch ledger. Emitted from `Drop`, never from the loop.
    per_epoch: BTreeMap<Epoch, PruneEpochRecord>,
}

impl<'a> PrunePassGuard<'a> {
    /// Take ownership of a drain's refs. Called before the pass can await anything.
    fn new(frontier: &'a TombstoneFrontier, drained: Vec<(Epoch, TombstoneRef)>) -> Self {
        // One record per invocation, empty drains included: a pass that drains nothing is
        // exactly the regime this record has to be able to describe, so the pass is counted
        // here rather than behind any eligibility or per-ref condition. A pass counted
        // inside the loop would read zero during a total stall.
        let empty_drain = drained.is_empty();
        Self {
            frontier,
            in_flight: None,
            pending: drained.into(),
            pass: PrunePassRecord {
                empty_drain,
                ..PrunePassRecord::default()
            },
            per_epoch: BTreeMap::new(),
        }
    }

    /// Begin the next ref and hand the loop body a COPY of it to work with.
    ///
    /// The ref itself stays in `in_flight` until `settle` records its exit, which is what
    /// makes the body's three awaits cancellation-safe: whatever the body was in the middle
    /// of, the ref is still inside the guard. The copy is how that coexists with a body
    /// that also has to call `&mut self` methods on the guard — borrowing the ref out of
    /// the guard across those awaits would forbid it. Three short strings cloned per ref is
    /// far below the cost of the storage read and write the body is about to do with them.
    fn begin_next_ref(&mut self) -> Option<(Epoch, TombstoneRef)> {
        self.in_flight = self.pending.pop_front();
        self.in_flight.clone()
    }

    /// Record one ref's exit. This is the ONLY way a ref leaves this guard.
    ///
    /// `considered` and the exit's own counter move together here, on the pass record and
    /// on the epoch record alike, so `considered == Σ exits` holds after every individual
    /// call rather than only at the end of a completed loop. Counting a ref as considered
    /// where the body BEGINS it would break the identity on precisely the path the
    /// cancelled exit exists for: a pass stopped while awaiting the in-flight ref would
    /// have counted that ref and could never record an exit for it.
    ///
    /// `bytes_freed` is part of the exit rather than a separate credit, because only
    /// [`PruneExit::Dropped`] frees anything and a byte total recorded apart from the exit
    /// that earned it is free to drift from it.
    fn settle(&mut self, epoch: Epoch, exit: PruneExit, bytes_freed: u64) {
        // The in-flight slot empties HERE and nowhere else. On the cancellation path it is
        // already empty (`Drop` took it), and clearing it again is a no-op.
        self.in_flight = None;
        let epoch_record = self.per_epoch.entry(epoch).or_insert(PruneEpochRecord {
            epoch,
            ..PruneEpochRecord::default()
        });
        self.pass.considered += 1;
        epoch_record.considered += 1;
        self.pass.bytes_freed += bytes_freed;
        epoch_record.bytes_freed += bytes_freed;
        // One `+= 1` pair for every exit, so the two ledgers cannot be wired to different
        // exits by an edit that touches only one of them.
        let (pass_exit, epoch_exit) = match exit {
            PruneExit::Dropped => (&mut self.pass.dropped, &mut epoch_record.dropped),
            PruneExit::MatchedNothing => (
                &mut self.pass.matched_nothing,
                &mut epoch_record.matched_nothing,
            ),
            PruneExit::AbsentKey => (&mut self.pass.absent, &mut epoch_record.absent),
            PruneExit::RestoredReadError => (
                &mut self.pass.restored_read_error,
                &mut epoch_record.restored_read_error,
            ),
            PruneExit::RestoredEvicted => (
                &mut self.pass.restored_evicted,
                &mut epoch_record.restored_evicted,
            ),
            PruneExit::RestoredWriteError => (
                &mut self.pass.restored_write_error,
                &mut epoch_record.restored_write_error,
            ),
            PruneExit::RestoredCancelled => (
                &mut self.pass.restored_cancelled,
                &mut epoch_record.restored_cancelled,
            ),
        };
        *pass_exit += 1;
        *epoch_exit += 1;
    }
}

impl Drop for PrunePassGuard<'_> {
    /// The pass's single emission site, and the only part of it that survives a dropped
    /// future.
    ///
    /// Nothing here can panic: the restore is infallible and its lock recovers from
    /// poisoning, and `tracing` and `metrics` calls do not panic. That is a property to
    /// hold rather than an accident — a panic in a `drop` during an unwind aborts the
    /// process, and this runs on a path a caller reaches by giving up on the pass.
    fn drop(&mut self) {
        // Both values come OUT of `self` first, so the chain below borrows nothing while
        // the loop settles back into `self`.
        let in_flight = self.in_flight.take();
        let pending = std::mem::take(&mut self.pending);
        // ONE chained iteration, the in-flight ref ahead of the remainder. Two loops would
        // be two restore call sites, and a second restore path is exactly how a divergent
        // one gets added later.
        for (epoch, r) in in_flight.into_iter().chain(pending) {
            // Settled BEFORE the restore, so a ref has already left the guard by the time
            // it re-enters the index and no ref can be handed back twice.
            self.settle(epoch, PruneExit::RestoredCancelled, 0);
            self.frontier.restore_tombstone_ref(epoch, r);
        }
        if self.pass.restored_cancelled > 0 {
            // Emitted ahead of the pass row below, which stays the last row a pass emits.
            tracing::warn!(
                restored_cancelled = self.pass.restored_cancelled,
                "prune pass cancelled; {} un-settled refs re-indexed for the next pass",
                self.pass.restored_cancelled
            );
        }
        self.pass.epochs_drained = self.per_epoch.len() as u64;
        for epoch_record in self.per_epoch.values() {
            self.frontier
                .prune_observer()
                .observe_drained_epoch(epoch_record);
            // One settlement line per drained epoch, joined to that epoch's exit row by
            // `epoch` — a field populated on every row of both ledgers, so the join needs
            // no wall clock. This is the only place the per-epoch seven-exit identity is
            // observable end to end: `PruneEpochRecord` has no Prometheus series of its
            // own, so without this line the per-epoch counters would be provably correct
            // in-process yet unreadable by anything outside it.
            tracing::info!(
                target: "topgun_server::tombstone_frontier::settlement",
                epoch = epoch_record.epoch,
                considered = epoch_record.considered,
                dropped = epoch_record.dropped,
                matched_nothing = epoch_record.matched_nothing,
                absent = epoch_record.absent,
                restored_read_error = epoch_record.restored_read_error,
                restored_evicted = epoch_record.restored_evicted,
                restored_write_error = epoch_record.restored_write_error,
                restored_cancelled = epoch_record.restored_cancelled,
                bytes_freed = epoch_record.bytes_freed,
                "prune epoch settlement"
            );
        }
        // Exactly one pass observation per invocation — the recorder counts the pass
        // itself, so a second or a conditional call would break the pass identity.
        self.frontier.prune_observer().observe_pass(&self.pass);
        // The pass row: `considered` and `empty_drain` have no other `tracing` transport,
        // so neither term is readable in-process by anything that cannot bind the
        // (permanently no-op, outside its own recorder binding) Prometheus handles. Fires
        // on EVERY pass, empty drains and cancelled passes included, unconditionally —
        // that unconditional placement is what makes this row individuate a pass on the
        // capture: it is always the last row a pass emits.
        tracing::info!(
            target: "topgun_server::tombstone_frontier::residency",
            kind = "prune_pass",
            considered = self.pass.considered,
            empty_drain = self.pass.empty_drain,
            "prune pass"
        );
    }
}

/// Run the wholesale epoch-drop prune over the storage backing `factory`.
///
/// Drains every currently prune-eligible epoch's tombstone refs out of the
/// frontier index (BOTH call-site conjuncts —
/// `is_epoch_prune_eligible(E) && durable_epoch_watermark >= E`) and drops each
/// tag from its OR-Map record in the engine and the durable store under the
/// per-key writer, so a concurrent OR write on the same key cannot flicker a pruned
/// tag back in.
///
/// The drain stores the prune boundary, synced, before it hands a ref out
/// (TG-OR-010), and hands out nothing if the store refuses it.
///
/// The real gate is the conjunction of both call-site checks:
/// `is_epoch_prune_eligible(E)` (derived from the reclamation ceiling, which is
/// the fleet MIN over live claims less the safety margin) AND
/// `durable_epoch_watermark >= E`. Neither is a fixed constant — the ceiling is
/// recomputed from the live claim set per query, so it rises as tracked clients
/// confirm-apply and falls when a laggard rejoins, and the durable watermark
/// advances as the durable backend catches up, so the drained set grows over
/// time in production rather than staying permanently empty. Its one production
/// caller is the prune task; the OR write path (`crdt.rs`) and the SYNC paths
/// (`sync.rs`) only wake it (`request_prune`).
///
/// A ref whose storage drop FAILS (read or write error) is handed back to the
/// frontier via `restore_tombstone_ref` so a later sweep retries it — dropping
/// it here would orphan the tag un-prunable in storage forever, since the drain
/// already removed its index entry. The same restore covers the one non-error
/// case that also reclaimed nothing: the key was evicted between the residency
/// check and the in-place write, so the mutate closure never ran. That is told
/// apart from "the closure ran and the tag was already gone" — which must NOT be
/// restored, or the prune loop livelocks on it — by a flag the closure itself
/// sets, because the `Ok(bool)` from `update_in_place` conflates the two.
///
/// Every ref leaves the loop body through exactly one of seven counted exits, so
/// `considered == dropped + matched_nothing + absent + restored_read_error +
/// restored_evicted + restored_write_error + restored_cancelled` holds by
/// construction. The tombstone-byte
/// decrement stays where it already was — in the post-write success arm, behind
/// `dropped` — because a decrement moved to follow the ledger would credit bytes the
/// durable write never actually freed.
///
/// The seventh of those exits is not recorded by this body at all. The pass is a future
/// its caller may stop polling at any of the loop's three awaits, so every ref the drain
/// returned is held by [`PrunePassGuard`] until its own exit is recorded; whatever is
/// still inside the guard when the future is dropped is re-indexed and counted as
/// `restored_cancelled` by the guard's `Drop`. That is also the single site every emission
/// happens from — the per-epoch settlement rows, the pass observation and the pass row all
/// fire from there, on the cancelled path exactly as on the completed one, so a cancelled
/// pass is a recorded pass rather than a silent gap in the series.
///
/// # WHAT THIS PASS RECORD CANNOT TELL YOU (read before drawing a conclusion from it)
///
/// The pass's own terms are built from the drain's RETURN VALUE, so all three of
/// `considered`, `empty_drain` and `epochs_drained` are blind to a distinction that
/// matters:
///
/// - `considered` increments once per ref the drain RETURNED, inside the loop below.
/// - `empty_drain` is `drained.is_empty()`, over that same returned vector.
/// - `epochs_drained` is the size of the per-epoch map, which only the same loop fills.
///
/// So `considered = 0`, `empty_drain = true`, `epochs_drained = 0` is what this pass
/// reports for ALL of these, and it CANNOT DISTINGUISH THEM:
///
/// 1. no epoch was eligible, so nothing was removed at all;
/// 2. an eligible epoch WAS removed from the index and returned zero refs; and
/// 3. epochs were taken out and handed back, because the store refused the prune
///    boundary. One `WARN` of the frontier names that.
///
/// Case 2 is not hypothetical — the frontier attributes that removal as a completed
/// drain and reports entry-side bytes for it, while this record reports the pass as
/// having done nothing. The two components are each internally coherent and disagree
/// with each other, because one emits at the removal site and the other reads the
/// return value.
///
/// Nothing here is widened to close that: the discriminating fact is emitted at the
/// removal site itself, on its own `tracing` target, carrying what the removal
/// returned beside what the slot recorded at entry. Read that line when this record
/// says a pass did nothing. Reconciling the two ledgers is deferred and tracked in
/// `TODO-634`.
// Split along exactly one seam, and this is the side that stays: the loop, its three
// awaits and the tombstone-byte decrement live in this body, so the "exactly one
// decrement, in the post-write arm behind `dropped`" siting is still assertable
// against this function. What moved into `PrunePassGuard` is the ledger's STORAGE and
// its EMISSION, because the guard is the only part of a pass that survives a dropped
// future: a ledger owned by this body would be lost on the very path the cancelled
// exit exists to describe, and the refs it had not yet settled would be lost with it.
#[allow(clippy::too_many_lines)]
pub(crate) async fn prune_epoch_tombstones(
    frontier: &TombstoneFrontier,
    factory: &RecordStoreFactory,
    key_writer: &KeyWriterRegistry,
) {
    let drained = frontier.drain_prunable_tombstones();
    // The epoch/watermark state is NOT read here. The drain has already released the
    // frontier lock, so three accessor calls would be three independent acquisitions
    // and could tear against a concurrent ACK; the frontier publishes that state
    // itself, from a snapshot taken under the drain's own lock.
    //
    // The drained vector moves into the guard before this function can await anything:
    // there is no suspension point between the two statements, so there is no instant
    // at which a ref is outside both the index and the guard.
    let mut guard = PrunePassGuard::new(frontier, drained);

    while let Some((epoch, r)) = guard.begin_next_ref() {
        let store = factory.get_or_create(&r.map, hash_to_partition(&r.key));
        // Serialize the drop against concurrent OR writes on this key.
        let key_guard = key_writer.acquire(&r.map, &r.key).await;
        // Residency check before the in-place drop. A resident key needs no read:
        // the in-place write below mutates it, and materializes it itself should it
        // be evicted in between (TG-OR-007), so a read would only clone the whole
        // slot and drop the copy. A NON-resident key still goes through the store's
        // read, for the two roles the write cannot play: telling a key gone
        // everywhere (`AbsentKey`, ref consumed) apart from one the write failed to
        // reach (`RestoredEvicted`, ref re-indexed) — init=None on an absent key
        // never runs the closure, so without the read that ref would be re-indexed on
        // every pass forever — and surfacing a backend read error as
        // `RestoredReadError` so the ref is retried.
        if !store.exists_in_memory(&r.key) {
            match store.get(&r.key, false).await {
                Ok(Some(_)) => {}
                // Truly gone (no resident and no durable record): nothing to reclaim.
                // The ref is consumed WITHOUT a tombstone-byte decrement, so it is
                // counted apart from a drop rather than folded into a "not dropped"
                // bucket: a growing share here is a candidate mechanism for a falling
                // reclaim fraction that no other instrument can see.
                Ok(None) => {
                    guard.settle(epoch, PruneExit::AbsentKey, 0);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(map = %r.map, key = %r.key, epoch, "prune read failed, re-indexing tombstone for retry: {e}");
                    guard.settle(epoch, PruneExit::RestoredReadError, 0);
                    frontier.restore_tombstone_ref(epoch, r);
                    continue;
                }
            }
        }
        // Drop the tag from the key's tombstone set IN PLACE (init=None → mutate
        // only a record that exists, never create one), owing a durable write
        // only when a tombstone was actually removed.
        let mut dropped = false;
        // Whether the mutate closure ran at all. `update_in_place` reports only
        // `Ok(bool)` here, which cannot tell "the key was evicted between the
        // residency check above and this write, so nothing was mutated" apart from
        // "the closure ran and found no matching tag". Those two need opposite
        // dispositions below, and only the closure itself knows which happened.
        let mut ran = false;
        // Read the witness demand ONCE per op, before the closure exists (see the
        // OR_ADD path): with no consumer beneath the store nothing is built.
        let witness_wanted = store.or_witness_wanted();
        let result = {
            let mut drop_tag = |value: &mut RecordValue| {
                ran = true;
                // Upgrade a legacy OrTombstones blob to OrMap first, as the live
                // add/remove closures do — otherwise the prune would fail its
                // OrMap match and silently re-persist the legacy blob. Not
                // reachable today (the drop below is the only mutation on this
                // path), so this is a defence against a future caller, not a fix.
                let shape_changed = normalize_to_or_map(value);
                // Same apply as the live add/remove paths, so a pruned tag is
                // removed by exactly the algebra the write path defines. The
                // gauge decrement deliberately stays OUT of the closure (see the
                // post-write arm below).
                let tags = vec![r.tag.clone()];
                // The apply consumes the tag list, so a second copy is retained
                // across it -- but only when a consumer asked for a witness.
                let witness_tags = if witness_wanted {
                    Some(tags.clone())
                } else {
                    None
                };
                let outcome = apply_or_delta(OrDelta::Prune { tags }, value);
                dropped = outcome.pruned > 0;
                // A sweep that matched nothing changed no OR state and so has
                // nothing to record, even where it still owes a write for the
                // shape upgrade below.
                let witness = match witness_tags {
                    Some(tags) if outcome.pruned > 0 => Some(OrDelta::Prune { tags }),
                    _ => None,
                };
                // A normalize that upgraded the shape owes a durable write even
                // with nothing pruned: the production store keeps the closure's
                // mutation to the resident slot on a `false` return but skips the
                // re-cost and the write-through, which would leave the slot
                // upgraded with a stale cost and no durable counterpart.
                MutateOutcome {
                    changed: shape_changed || dropped,
                    witness,
                }
            };
            store
                .update_in_place(
                    &key_guard,
                    &r.key,
                    None,
                    CallerProvenance::CrdtMerge,
                    &mut drop_tag,
                )
                .await
        };
        match result {
            // The tag is durably gone from storage only once the write-through
            // succeeds — decrement here so the gauge tracks bytes actually
            // resident, not bytes merely removed from an in-memory copy.
            Ok(_) => {
                if dropped {
                    crate::storage::record::sub_tombstone_bytes(r.tag.len() as u64);
                    guard.settle(epoch, PruneExit::Dropped, r.tag.len() as u64);
                }
                // The closure never ran: the key left memory between the
                // residency check and this write and the store could not
                // materialize it again (the default store does, and reclaims the
                // tag), so init=None mutated nothing while a durable tombstone
                // may well still exist. Hand the ref
                // back so a later sweep retries it — the drain already removed
                // its index entry, so dropping it here would orphan the tag
                // un-prunable forever. Keyed off `ran` and never off the
                // `update_in_place` bool, so a normalize-only write (which
                // reports "changed" with nothing pruned) cannot livelock the
                // loop by getting the ref restored on every pass. `dropped`
                // implies `ran`, so the gauge above and this arm are exclusive.
                // `dropped` implies `ran`, so these three dispositions are mutually
                // exclusive and together cover every way out of a successful write —
                // which is what makes the exit ledger sum back to `considered`.
                if !ran {
                    tracing::debug!(
                        map = %r.map,
                        key = %r.key,
                        epoch,
                        "prune found key evicted mid-write, re-indexing tombstone for retry"
                    );
                    guard.settle(epoch, PruneExit::RestoredEvicted, 0);
                    frontier.restore_tombstone_ref(epoch, r);
                } else if !dropped {
                    // The closure ran and matched no tag; it may still have owed the
                    // shape-upgrade write above, but no tombstone was reclaimed.
                    guard.settle(epoch, PruneExit::MatchedNothing, 0);
                }
            }
            Err(e) => {
                // Operator-visible: a swallowed storage error on the prune path
                // would silently stall tombstone reclamation.
                tracing::warn!(map = %r.map, key = %r.key, epoch, "prune update failed, re-indexing tombstone for retry: {e}");
                guard.settle(epoch, PruneExit::RestoredWriteError, 0);
                frontier.restore_tombstone_ref(epoch, r);
            }
        }
    }

    // Nothing is emitted here. `guard` goes out of scope on the next line and its
    // `Drop` writes the whole ledger out: on this path with nothing left pending and
    // `restored_cancelled == 0`, on the cancelled path with whatever the pass never
    // settled. One emission site, reached the same way either way.
}

/// The spawned prune task's hold on its frontier's single-flight claim.
///
/// Owned BY the spawned future rather than released by code placed after the loop, because the
/// loop has no normal exit: every way the task ends — `JoinHandle::abort` before or after the
/// first poll, runtime teardown, a panic that escapes the pass boundary — ends it by DROPPING
/// the future. A drop guard is the only release site every one of those routes passes through.
struct PruneTaskLease {
    frontier: Arc<TombstoneFrontier>,
}

impl Drop for PruneTaskLease {
    fn drop(&mut self) {
        // Warned before the release, so the row is emitted while the frontier still reads as
        // claimed. Operator-visible because a prune task that is gone is not a degraded mode
        // that heals: every trigger afterwards only leaves a permit nobody consumes.
        tracing::warn!(
            "the prune task exited; no tombstone reclamation runs for this frontier until a \
             prune task is spawned again. Expected during runtime teardown, which is how a \
             graceful shutdown ends this task"
        );
        // Last statement, and panic-free by contract: a panic in a drop that is itself running
        // during an unwind aborts the process.
        self.frontier.release_prune_task();
    }
}

/// The panic payload's own message, for attribution in the caught-panic row.
///
/// `panic!` with a literal yields a `&'static str` payload and a formatted one a `String`;
/// anything else is a payload this process does not produce, and naming it is more useful than
/// rendering nothing.
pub(crate) fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "<panic payload was neither &str nor String>"
    }
}

/// Spawn the ONE long-lived prune task for this frontier.
///
/// Returns `None`, having spawned nothing, when a task was already claimed for this frontier,
/// so a second call cannot put a second concurrent pass over the same index. Two loops would
/// each drain refs the other never sees settle. Must be called from inside a tokio runtime.
///
/// The pass belongs here rather than on a caller's timeline because a request-path pass is a
/// future under that request's own timeout budget: a slow pass makes the budget elapse, the
/// layer drops the future mid-pass, and the work is cancelled for reasons that have nothing to
/// do with the op that happened to trigger it. Nothing on this task wraps the pass in a
/// timeout and nothing here runs under a request budget, so a pass ends when it finishes, when
/// it panics, or at runtime teardown — and never because some unrelated caller ran out of time.
///
/// A frontier wired into a service **without** this spawn never prunes at all: every
/// `TombstoneFrontier::request_prune` then only leaves a permit nobody ever consumes, while
/// each trigger site keeps returning successfully and the wiring keeps looking correct. That is
/// deliberately the shape every unit-test fixture has, and it is why this call is the required
/// partner of the trigger: a production assembly that omits it reclaims nothing, silently.
///
/// The task owns its three `Arc`s for the lifetime of the process. Whatever assembled them
/// keeps them alive anyway, so this closes no reference cycle and needs no `Weak`. Runtime
/// teardown drops the task, and `PrunePassGuard` re-indexes the in-flight pass's unsettled refs
/// as that future is dropped, so a torn-down pass loses no ref from the index — in RAM only;
/// the restart rebuild remains the authoritative recovery.
///
/// # A pass that panics
///
/// The panic is caught at the pass boundary, around the `poll` of ONE pass future, so it ends
/// that pass and not this task. By the time the catch returns, the guard has already re-indexed
/// every ref the pass never settled — counted as restored-cancelled, because what the guard
/// observed is a pass future that stopped being polled, and unwinding is one of the two ways
/// that happens. A `warn!` then names the panic's own message and the number of refs this pass
/// re-indexed, and the task goes back to waiting for the next permit. It does NOT re-trigger
/// itself: a deterministically panicking pass would otherwise become a hot loop, and waiting is
/// the same cadence the task has for every other pass.
///
/// What a LATER pass does then depends on where the panic fired.
///
/// - **After the engine mutation** — anywhere in the post-mutation window of the record store's
///   in-place write: the observer notifications, the datastore write-through and the engine's
///   own mark-stored call all run only once the prune has already been applied to the resident
///   slot. One panic, one `warn!`. On the next pass that reaches the restored ref the closure
///   matches no tag, the store returns early before any write-through, and the ref settles as a
///   match against nothing. The durable tombstone then stays until the restart rebuild — the
///   same shape as a failed prune write.
/// - **Before or inside the engine mutation** — the prune closure, or the engine. That repeats
///   on every pass that reaches the key; the refs drained after it in a pass are re-indexed each
///   time, and the `warn!` repeats with it. A store write that panics is a bug to fix, not a
///   steady state, and there is deliberately no quarantine: isolating such a ref would need an
///   eighth exit and a change to the exit-ledger invariant.
///
/// # When the task ends
///
/// It ends only by being dropped — `JoinHandle::abort`, runtime teardown, or a panic that
/// escapes the catch. An exit lease owned by the future releases the single-flight claim, sets
/// the liveness gauge to `0` and warns on every one of those routes, so a later
/// `spawn_prune_task` over the same frontier succeeds instead of finding it claimed by nothing.
///
/// The catch is inert under `panic = "abort"`, which no profile in this workspace sets; a
/// structural test pins that, because under an aborting profile this supervision would be
/// silently absent rather than visibly broken.
#[must_use]
pub fn spawn_prune_task(
    frontier: Arc<TombstoneFrontier>,
    factory: Arc<RecordStoreFactory>,
    key_writer: Arc<KeyWriterRegistry>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !frontier.claim_prune_task() {
        return None;
    }
    let lease = PruneTaskLease {
        frontier: Arc::clone(&frontier),
    };
    let wake = frontier.prune_wake();
    Some(tokio::spawn(async move {
        // A NAMED binding, so the lease lives as long as this future. A `_` pattern would drop
        // it here and release the claim while the loop below still runs.
        let _lease = lease;
        loop {
            wake.notified().await;
            // Read before the pass future exists, so the delta below covers the whole pass and
            // nothing outside it. Exact because a frontier admits one pass at a time and every
            // production re-index runs inside one.
            let restored_before = frontier.index_conservation_snapshot().restored_refs_total;
            let outcome = {
                // Pinned once per iteration and polled through a catch. Catching HERE rather
                // than running each pass on its own `tokio::spawn` is what preserves single
                // flight: dropping a `JoinHandle` does not abort the task behind it, so a
                // supervisor reading `JoinError` would detach a live pass over the index and
                // could then let a second one start beside it.
                let mut pass =
                    std::pin::pin!(prune_epoch_tombstones(&frontier, &factory, &key_writer));
                std::future::poll_fn(|cx| {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        std::future::Future::poll(pass.as_mut(), cx)
                    })) {
                        Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
                        Ok(std::task::Poll::Ready(())) => std::task::Poll::Ready(Ok(())),
                        // Ready, so this future is never polled again: the pass's state machine
                        // is poisoned by the unwind and polling it again is undefined.
                        Err(payload) => std::task::Poll::Ready(Err(payload)),
                    }
                })
                .await
            };
            if let Err(payload) = outcome {
                let restored = frontier
                    .index_conservation_snapshot()
                    .restored_refs_total
                    .saturating_sub(restored_before);
                // The attribution the counters cannot carry: the guard's own row calls every
                // unwind a cancellation, and this row is what tells the two apart.
                tracing::warn!(
                    restored,
                    panic_message = %panic_payload_message(payload.as_ref()),
                    "prune pass panicked; `restored` counts the refs re-indexed by this pass, \
                     and the prune task keeps running, waiting for the next trigger"
                );
            }
        }
    }))
}

#[cfg(test)]
/// The parked op's ends of the two signals of a park: it sends "parked" and
/// awaits "release".
type BeforeAcquireGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
/// At most one armed park, for one `(map, key)`, in front of the writer
/// acquire of `apply_op_under_writer`. It belongs to one service, so tests
/// running side by side in one process cannot consume each other's park.
#[derive(Default)]
struct BeforeAcquirePark(std::sync::Mutex<Option<(String, String, BeforeAcquireGate)>>);

#[cfg(test)]
impl BeforeAcquirePark {
    /// Parks the caller iff the park is armed for this key: reports "parked",
    /// then waits until the test releases it or drops its end. The gate is
    /// taken out of the slot, which is what makes the park fire once.
    async fn pass(&self, map: &str, key: &str) {
        let gate = {
            let mut slot = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot
                .as_ref()
                .is_some_and(|(m, k, _)| m.as_str() == map && k.as_str() == key)
            {
                slot.take().map(|(_, _, gate)| gate)
            } else {
                None
            }
        };
        if let Some((parked, release)) = gate {
            let _ = parked.send(());
            let _ = release.await;
        }
    }

    /// Arms the park for the next caller of `(map, key)`.
    fn arm(&self, map: &str, key: &str) -> BeforeAcquireParkHandle {
        let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((map.to_string(), key.to_string(), (parked_tx, release_rx)));
        BeforeAcquireParkHandle {
            parked: Some(parked_rx),
            release: Some(release_tx),
        }
    }
}

#[cfg(test)]
/// The test's side of the park in front of the writer acquire. Dropping it
/// releases the parked op, so a failing test never leaves a task parked.
pub(crate) struct BeforeAcquireParkHandle {
    parked: Option<tokio::sync::oneshot::Receiver<()>>,
    release: Option<tokio::sync::oneshot::Sender<()>>,
}

#[cfg(test)]
impl BeforeAcquireParkHandle {
    /// Waits until the op parks; panics after two seconds, which means the
    /// setup never reached the park point.
    pub(crate) async fn wait_parked(&mut self) {
        let parked = self.parked.take().expect("wait_parked called once");
        tokio::time::timeout(std::time::Duration::from_secs(2), parked)
            .await
            .expect("the op never parked: the setup did not reach the park point")
            .expect("park dropped before parking");
    }

    pub(crate) fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

#[cfg(test)]
/// An owned copy of a token's mark: tenant, principal id, kind, origin, id.
type SeenOpMark = (
    Option<String>,
    String,
    topgun_core::types::PrincipalKind,
    topgun_core::messages::base::OpOrigin,
    u64,
);

#[cfg(test)]
impl CrdtService {
    /// Arms the park for the next client op of `(map, key)` on this service:
    /// that op stops immediately before it asks for the key's writer, holding
    /// neither the writer nor a stamp.
    fn test_park_before_acquire(&self, map: &str, key: &str) -> BeforeAcquireParkHandle {
        self.before_acquire_park.arm(map, key)
    }

    /// Arms the park for the next client op of `(map, key)` on this service:
    /// that op stops after its apply returned and before its fan-out enqueue,
    /// holding the key's writer and its lane ticket.
    pub(crate) fn test_park_after_apply(&self, map: &str, key: &str) -> BeforeAcquireParkHandle {
        self.after_apply_park.arm(map, key)
    }

    /// Arms the park for the next client op of `(map, key)` on this service:
    /// that op stops right after it released the key's writer.
    fn test_park_after_release(&self, map: &str, key: &str) -> BeforeAcquireParkHandle {
        self.after_release_park.arm(map, key)
    }

    fn see_op_mark(&self, token: &KeyWriteToken<'_>) {
        let seen = token.op_mark().map(|m| {
            (
                m.tenant.map(str::to_owned),
                m.principal_id.to_owned(),
                m.kind,
                m.origin,
                m.id,
            )
        });
        self.op_marks_seen.lock().expect("not poisoned").push(seen);
    }

    /// The marks seen so far, ordered per key.
    fn op_marks_seen(&self) -> Vec<Option<SeenOpMark>> {
        self.op_marks_seen.lock().expect("not poisoned").clone()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(
    clippy::doc_markdown,
    clippy::redundant_pattern_matching,
    clippy::collapsible_match
)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::{Arc, Weak};

    use crate::service::domain::predicate::value_to_rmpv;

    use metrics_exporter_prometheus::PrometheusBuilder;
    use parking_lot::Mutex;
    use topgun_core::messages::Message;
    use topgun_core::{SystemClock, Timestamp, HLC};
    use tower::ServiceExt;

    use super::*;
    use crate::network::connection::{ConnectionKind, ConnectionRegistry};
    use crate::service::domain::query::QueryRegistry;
    use crate::service::domain::schema::SchemaService;
    use crate::service::operation::{service_names, OperationContext, OperationResponse};
    use crate::service::security::{SecurityConfig, WriteAdmission};
    use crate::storage::datastores::NullDataStore;
    use crate::storage::factory::RecordStoreFactory;
    use crate::storage::impls::StorageConfig;
    use crate::storage::map_data_store::{
        LeafSink, MapDataStore, ScanBatch, ScanCursor, WriteSource,
    };
    use crate::storage::mutation_observer::MutationObserver;
    use crate::storage::record_store::RecordStore;
    use crate::storage::tombstone_gauge::with_isolated_gauge;
    use crate::tombstone_frontier::{
        METRIC_PRUNE_ABSENT_TOTAL, METRIC_PRUNE_CONSIDERED_TOTAL, METRIC_PRUNE_DROPPED_TOTAL,
        METRIC_PRUNE_EMPTY_DRAINS_TOTAL, METRIC_PRUNE_EPOCHS_DRAINED_TOTAL,
        METRIC_PRUNE_MATCHED_NOTHING_TOTAL, METRIC_PRUNE_NONEMPTY_DRAINS_TOTAL,
        METRIC_PRUNE_PASSES_TOTAL, METRIC_PRUNE_RESTORED_CANCELLED_TOTAL,
        METRIC_PRUNE_RESTORED_EVICTED_TOTAL, METRIC_PRUNE_RESTORED_READ_ERROR_TOTAL,
        METRIC_PRUNE_RESTORED_WRITE_ERROR_TOTAL,
    };
    use crate::tombstone_frontier_impl::METRIC_PRUNE_TASK_ALIVE;

    // -----------------------------------------------------------------------
    // Normalized source search
    //
    // A doc-contract assertion that greps the raw file is decided by where a
    // line happens to wrap, not by what the contract says: the same phrase is
    // found or missed depending on indentation, a doc-comment break, a string
    // literal's `\` continuation, or a method call split across a line break.
    // Every one of those has already produced an assertion that was green
    // because it could not see its own subject. These four steps put the source
    // into one shape so a phrase assertion measures the contract instead.
    //
    // The steps are re-implemented here rather than shared: the equivalents in
    // `storage/wal/mod.rs` are private to that file's `mod tests`, there is no
    // test-support module in this package, and adding one is tracked separately
    // (TODO-620). That pointer is load-bearing, not provenance: the contract
    // this instrument is meant to satisfy is ONE normalizer in ONE home, this
    // copy is the third and does NOT satisfy it, and the divergence class the
    // normalizer exists to catch is exactly the class a silently-forked
    // normalizer would reintroduce. Naming the owner keeps the gap honest
    // rather than letting the duplication read as intentional.
    // -----------------------------------------------------------------------

    /// Step 1 — drop leading indentation and one `//`, `///` or `//!` marker, so
    /// a phrase reads the same whether it sits in prose or in a doc-comment.
    fn strip_comment_markers(src: &str) -> String {
        src.lines()
            .map(|line| {
                let trimmed = line.trim_start_matches([' ', '\t']);
                match trimmed.strip_prefix("//") {
                    Some(rest) => rest
                        .strip_prefix('/')
                        .or_else(|| rest.strip_prefix('!'))
                        .unwrap_or(rest)
                        .to_string(),
                    None => line.to_string(),
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Step 2 — drop Rust string-literal line continuations: a trailing `\`
    /// together with the following line's leading whitespace. Without this a
    /// phrase written inside a wrapped `reason = "…"` attribute is unfindable,
    /// because the raw text carries a backslash in the middle of the sentence.
    fn strip_line_continuations(src: &str) -> String {
        let chars: Vec<char> = src.chars().collect();
        let mut out = String::with_capacity(src.len());
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '\\' && chars.get(i + 1) == Some(&'\n') {
                i += 2;
                while chars.get(i).is_some_and(|c| c.is_whitespace()) {
                    i += 1;
                }
                out.push(' ');
                continue;
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }

    /// Step 3 — collapse every whitespace run, newlines included, to one space.
    fn collapse_whitespace(src: &str) -> String {
        src.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Step 4 — delete every space immediately before a `.`, immediately after a
    /// `.`, and immediately before a `(`.
    ///
    /// This is what makes a call expression split across a line break match its
    /// single-line spelling: step 3 turns the break into one space, so
    /// `foo\n.bar()` would otherwise read as `foo .bar()` and a needle written
    /// the way the code reads on one line measures zero.
    ///
    /// The same rule tightens prose as collateral — a sentence boundary becomes
    /// `by design.This is`, and a prose parenthetical becomes `owners(the`. A
    /// needle spanning either MUST therefore be written in the tightened form.
    fn tighten_call_expressions(src: &str) -> String {
        let chars: Vec<char> = src.chars().collect();
        let mut out = String::with_capacity(src.len());
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                ' ' if matches!(chars.get(i + 1), Some('.' | '(')) => {
                    i += 1;
                }
                '.' => {
                    out.push('.');
                    i += 1;
                    if chars.get(i) == Some(&' ') {
                        i += 1;
                    }
                }
                c => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        out
    }

    /// The one normalized view every phrase assertion in this module runs
    /// through: markers, then `\` continuations, then whitespace, then call
    /// tightening. The order is load-bearing — step 2 must run before step 3, or
    /// the continuation's backslash survives with a space glued to it.
    fn normalized(src: &str) -> String {
        tighten_call_expressions(&collapse_whitespace(&strip_line_continuations(
            &strip_comment_markers(src),
        )))
    }

    /// Markers plus whitespace only — the weakest shape in the tree, kept here
    /// solely to demonstrate what it cannot see.
    fn normalized_marker_only(src: &str) -> String {
        collapse_whitespace(&strip_comment_markers(src))
    }

    /// Steps 1-3 — everything but call tightening, kept here solely to
    /// demonstrate that step 4 is doing real work.
    fn normalized_without_call_tightening(src: &str) -> String {
        collapse_whitespace(&strip_line_continuations(&strip_comment_markers(src)))
    }

    /// The slice from the first `start` anchor to the next `end` anchor after
    /// it, so a phrase can be required of ONE contract rather than of the whole
    /// file.
    ///
    /// Panics on a missing anchor, because a moved anchor must fail loudly
    /// rather than silently widen the scope. Panics below `min_len` too: an end
    /// anchor that drifts *earlier* truncates the region without going missing,
    /// which turns a presence assertion red and an absence assertion vacuously
    /// green, and a missing-anchor panic cannot see it.
    fn region<'a>(src: &'a str, start: &str, end: &str, min_len: usize) -> &'a str {
        let from = src
            .find(start)
            .unwrap_or_else(|| panic!("region start anchor not found: {start:?}"));
        let rest = &src[from..];
        let to = rest
            .find(end)
            .unwrap_or_else(|| panic!("region end anchor not found after start: {end:?}"));
        let slice = &rest[..to + end.len()];
        assert!(
            slice.len() >= min_len,
            "region {start:?}..{end:?} is {} bytes, below the {min_len} minimum -- the end anchor \
             drifted earlier and truncated the scope",
            slice.len()
        );
        slice
    }

    /// Non-overlapping occurrence count, so an assertion pins a number rather
    /// than a boolean.
    fn count(haystack: &str, needle: &str) -> usize {
        haystack.matches(needle).count()
    }

    /// Every checked-in `.rs` under this package, as `(path, source)`.
    ///
    /// Re-implemented here rather than shared: the equivalent walkers live in
    /// `wal_harness/cases.rs` as private fns, so they are unreachable from this
    /// file. A cascade that lands in a file the walk never visits would satisfy
    /// every assertion made over the result, which is why the callers below
    /// assert the walk reached named files before reading any zero out of it.
    fn package_rust_sources() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    // Build output is not checked in, and it contains generated
                    // sources that would pollute every count.
                    if path.file_name().is_some_and(|name| name == "target") {
                        continue;
                    }
                    walk(&path, out);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    if let Ok(src) = std::fs::read_to_string(&path) {
                        out.push((path.display().to_string(), src));
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(std::path::Path::new(env!("CARGO_MANIFEST_DIR")), &mut out);
        out
    }

    /// Count a needle across the package, returning `(total, per-file hits)`.
    fn count_across_package(needle: &str) -> (usize, Vec<(String, usize)>) {
        let sources = package_rust_sources();
        assert!(
            sources
                .iter()
                .any(|(path, _)| path.ends_with("service/domain/crdt.rs")),
            "the walk must reach this file, or every count below is vacuous"
        );
        assert!(
            sources
                .iter()
                .any(|(path, _)| path.ends_with("storage/map_data_store.rs")),
            "the walk must reach the store trait, or every count below is vacuous"
        );
        let mut per_file = Vec::new();
        let mut total = 0;
        for (path, src) in &sources {
            let hits = count(&normalized(src), needle);
            if hits > 0 {
                total += hits;
                per_file.push((path.clone(), hits));
            }
        }
        (total, per_file)
    }

    /// The witness-aware methods are defaulted, and exactly ONE production store
    /// overrides them: the write-behind store, where an OR mutation becomes a
    /// delta WAL frame. Every other production store reaches the defaulted
    /// bodies unchanged.
    ///
    /// "Exactly one" is the bound that keeps the seam reviewable, so it is
    /// counted rather than argued: a second override would be a second place
    /// deciding how an OR write is framed on disk, and only a count stops one
    /// appearing unnoticed. The sanctioned overrides of the two store-side
    /// methods are that emitter and the test spy in this file; the demand
    /// predicate's one sanctioned override is the record store's delegation to
    /// its backend.
    ///
    /// Every needle is rebuilt from parts. That is load-bearing, not stylistic:
    /// this scan is hosted in the same file it counts over, so a needle written
    /// as one literal would find ITSELF — and the demand-predicate needle's
    /// allowed set excludes this file, so a self-match would fail the assertion
    /// on a correct implementation.
    #[test]
    fn the_witness_methods_reach_exactly_one_production_implementor() {
        let store_side = [
            concat!("fn ", "add_with_witness"),
            concat!("fn ", "wants_or_witness"),
        ];
        for needle in store_side {
            let (total, per_file) = count_across_package(needle);
            assert_eq!(
                total, 3,
                "{needle} must exist exactly three times -- the defaulted definition, the one \
                 PRODUCTION override, and the one test spy; anything else is an implementor \
                 cascade. Found: {per_file:?}"
            );
            assert!(
                per_file
                    .iter()
                    .any(|(path, _)| path.ends_with("storage/map_data_store.rs")),
                "{needle} must be found at its definition, or the scan matched nothing \
                 and its zero means nothing. Found: {per_file:?}"
            );
            assert!(
                per_file
                    .iter()
                    .any(|(path, _)| path.ends_with("storage/datastores/write_behind.rs")),
                "{needle}'s one sanctioned PRODUCTION override is the write-behind store, which \
                 consumes the witness by framing it. Found: {per_file:?}"
            );
            assert!(
                per_file
                    .iter()
                    .any(|(path, _)| path.ends_with("service/domain/crdt.rs")),
                "{needle}'s one sanctioned test override is the spy in this file. \
                 Found: {per_file:?}"
            );
        }

        // The demand predicate is asymmetric: its allowed set is the record
        // store's definition plus the ONE delegation, and it explicitly excludes
        // this file.
        let demand = concat!("fn ", "or_witness_wanted");
        let (total, per_file) = count_across_package(demand);
        assert_eq!(
            total, 2,
            "{demand} must exist exactly twice -- the defaulted definition and the one \
             delegation. Found: {per_file:?}"
        );
        assert!(
            per_file
                .iter()
                .any(|(path, _)| path.ends_with("storage/record_store.rs")),
            "{demand} must be found at its definition. Found: {per_file:?}"
        );
        assert!(
            per_file
                .iter()
                .any(|(path, _)| path.ends_with("impls/default_record_store.rs")),
            "{demand}'s one sanctioned delegation lives with the record store. \
             Found: {per_file:?}"
        );
        assert!(
            !per_file
                .iter()
                .any(|(path, _)| path.ends_with("service/domain/crdt.rs")),
            "{demand} must NOT appear in this file -- if it does, the needle matched \
             its own literal. Found: {per_file:?}"
        );
    }

    /// The OR doc-contracts say what the code now does, and none of them still
    /// asserts a claim this seam falsified.
    ///
    /// Three contracts went false when the witness route landed: the apply's
    /// instruction to serialize from a borrow ahead of the call, the outcome
    /// struct's instruction to serialize before handing the delta over together
    /// with the cost rationale that justified it, and the dead-code allowance on
    /// a flag the effect gate now reads. Each is asserted ABSENT, and each has a
    /// shorter sub-phrase asserted too, so the rewrite cannot be satisfied by
    /// deleting only the words the longer phrase adds and leaving the claim
    /// standing in shortened form.
    ///
    /// The prose here deliberately paraphrases rather than quotes those clauses.
    /// An earlier draft quoted one of them across a line break, and the
    /// normalized view joined it back into a match, so this test counted its own
    /// commentary and reported the contract un-rewritten.
    ///
    /// The clauses that must SURVIVE are pinned at the same time, because a
    /// rewrite that quietly dropped the purity clause or the placement rule would
    /// otherwise pass. Every needle is rebuilt from parts: these assertions are
    /// hosted in the file they count over, so a needle written as one literal
    /// would hold every required-0 row at one forever and read every required-1
    /// row as two.
    ///
    /// This assertion was RUN against the unmodified tree before the rewrite and
    /// observed red on all six absent rows; a version of it that had been written
    /// afterwards could not distinguish "the clause is gone" from "the needle
    /// never matched".
    #[test]
    fn or_doc_contracts_carry_no_falsified_clause() {
        const SOURCE: &str = include_str!("crdt.rs");
        let view = normalized(SOURCE);

        let required_absent = [
            ("P1", concat!("serializes from a borrow ", "before calling")),
            (
                "P2",
                concat!(
                    "the live OR_ADD path re-persists ",
                    "unconditionally and so reads no flag"
                ),
            ),
            (
                "P2s",
                concat!("re-persists unconditionally ", "and so reads no flag"),
            ),
            (
                "P5",
                concat!(
                    "already holds the delta and must serialize ",
                    "it BEFORE handing it over"
                ),
            ),
            (
                "P6",
                concat!("must serialize it ", "BEFORE handing it over"),
            ),
            (
                "P7",
                concat!(
                    "charge a value-sized clone ",
                    "to every accepted add on the hot path"
                ),
            ),
        ];

        let survivors: Vec<String> = required_absent
            .iter()
            .map(|(id, phrase)| (id, phrase, count(&view, phrase)))
            .filter(|(_, _, found)| *found != 0)
            .map(|(id, phrase, found)| format!("{id}: {found} x {phrase:?}"))
            .collect();
        assert!(
            survivors.is_empty(),
            "falsified doc-contract clauses still present ({} of {}):\n  {}",
            survivors.len(),
            required_absent.len(),
            survivors.join("\n  ")
        );

        // Clauses that must survive the rewrite — the first four unchanged from
        // before it, the last two the rewrite's own statement of the pinned route.
        let required_present = [
            (
                "P3",
                concat!("PURE: no gauge counters, ", "no tombstone frontier, no I/O"),
            ),
            (
                "P4",
                concat!(
                    "in particular the prune decrement ",
                    "must stay outside this function"
                ),
            ),
            (
                "P8",
                concat!("Deliberately carries ", "no copy of the delta"),
            ),
            (
                "P9",
                concat!(
                    "The flags below are the only thing ",
                    "a caller cannot derive for itself"
                ),
            ),
            (
                "P10",
                concat!("the post-image entry recovered ", "from the slot by tag"),
            ),
            (
                "P11",
                concat!("reads its own copy back out ", "of the post-image slot"),
            ),
        ];

        for (id, phrase) in required_present {
            assert_eq!(
                count(&view, phrase),
                1,
                "{id} must be present exactly once: {phrase:?}"
            );
        }
    }

    /// The unarmed OR_ADD path still MOVES its entry into the apply, and clones
    /// nothing.
    ///
    /// This is the cost claim of the whole seam, asserted structurally rather than
    /// trusted: the entry reaches the apply by move exactly as it did before, and
    /// no clone of it appears outside the demand-gated branch. Region-scoped
    /// because the absence needle is NOT zero file-wide — two unrelated sites
    /// clone an `entry` — so an unscoped assertion would be red at HEAD on code
    /// this seam never touched.
    ///
    /// The `min_len` floor guards the failure a missing-anchor panic cannot see:
    /// an end anchor that drifts EARLIER truncates the region silently, which
    /// would turn the presence needles red and the absence needle vacuously green.
    #[test]
    fn the_unarmed_add_path_moves_its_entry_and_clones_nothing() {
        const SOURCE: &str = include_str!("crdt.rs");
        let view = normalized(SOURCE);
        let scope = region(
            &view,
            concat!("let mut ", "merge_add"),
            concat!(".update_in_", "place("),
            400,
        );

        let moved = concat!("new_entry_opt", ".take()");
        let handed_to_apply = concat!("apply_or_delta(OrDelta::Add ", "{ entry }, value)");
        let cloned = concat!("entry", ".clone()");

        assert_eq!(
            count(scope, moved),
            1,
            "the entry must still leave its slot by move, not by copy"
        );
        assert_eq!(
            count(scope, handed_to_apply),
            1,
            "the entry must still reach the apply by move"
        );
        assert_eq!(
            count(scope, cloned),
            0,
            "nothing may clone the entry outside the demand-gated branch"
        );

        // The region is doing real work: the absence needle is non-zero file-wide,
        // so this would be red at HEAD without the scoping.
        assert_eq!(
            count(&view, cloned),
            2,
            "file-wide clones of an entry are unrelated sites; if this moved, \
             re-check whether the region still isolates the OR_ADD closure"
        );
    }

    /// The in-place write-through reads no pre-image, so no diff can be computed
    /// there.
    ///
    /// A witness is never derived by comparing before and after: doing so would
    /// re-introduce the read-modify-write copy the in-place seam exists to remove,
    /// and would be a second implementation of the OR algebra. The absence of a
    /// read on this path is what makes that structurally impossible.
    #[test]
    fn the_in_place_write_through_reads_no_pre_image() {
        const SOURCE: &str = include_str!("../../storage/impls/default_record_store.rs");
        let view = normalized(SOURCE);
        let scope = region(
            &view,
            concat!("async fn update_in_", "place("),
            concat!("async fn ", "remove("),
            1000,
        );

        // Non-vacuity: the write-through itself must be inside the region, or the
        // zero below is measured over the wrong slice.
        assert!(
            scope.contains(concat!("CallerProvenance", "::Client")),
            "the region must contain the write-through's provenance check"
        );
        assert_eq!(
            count(scope, concat!(".get", "(")),
            0,
            "a pre-image read on this path is what a diff would need; there is none"
        );
    }

    /// There is still exactly ONE implementation of the OR algebra.
    ///
    /// Threading a witness must not spawn a second copy of add-wins/remove-wins/
    /// prune — a recovery fold and the write path drifting apart is the failure
    /// this counts against (TG-OR-003). The long form of the needle is used
    /// deliberately: a shorter one also matches an unrelated harness symbol whose
    /// name merely contains it.
    #[test]
    fn the_or_algebra_has_exactly_one_implementation() {
        let needle = concat!("pub(crate) fn ", "apply_or_delta(");
        let (total, per_file) = count_across_package(needle);
        assert_eq!(
            total, 2,
            "expected the definition plus the one pre-existing source-scanning \
             literal, both in the CRDT service; a third means a second algebra. \
             Found: {per_file:?}"
        );
        assert!(
            per_file.len() == 1 && per_file[0].0.ends_with("service/domain/crdt.rs"),
            "both occurrences must live in the CRDT service. Found: {per_file:?}"
        );

        // And the store-side files gained only types and defaulted methods: no
        // diff or merge helper slipped in alongside them.
        let sources = package_rust_sources();
        for suffix in [
            "storage/record_store.rs",
            "storage/impls/default_record_store.rs",
            "storage/map_data_store.rs",
        ] {
            let (path, src) = sources
                .iter()
                .find(|(path, _)| path.ends_with(suffix))
                .unwrap_or_else(|| panic!("{suffix} must be reachable, or its zero is vacuous"));
            let view = normalized(src);
            for helper in [concat!("fn ", "diff"), concat!("fn ", "merge")] {
                assert_eq!(
                    count(&view, helper),
                    0,
                    "{path} must gain no {helper} helper -- the algebra stays in one place"
                );
            }
        }
    }

    /// The share of OR writes that carry NO witness, measured deterministically.
    ///
    /// This seam does not change which writes happen: an op that took no effect
    /// still re-persists its whole slot, exactly as before. Those writes are the
    /// residual a delta-framing consumer cannot shrink, so the plateau argument
    /// downstream needs the share as a number rather than as a hope. Eliminating
    /// the residual — gating the unconditional re-persist on the same flags — is
    /// tracked separately and deliberately not attempted here.
    ///
    /// Sequential and seeded, not concurrent: whether a given add is suppressed
    /// depends on interleaving, so a concurrent driver would report a different
    /// ratio per run and could not be consumed as a fixed term. The same seed must
    /// therefore reproduce the same counts, which the caller below asserts by
    /// running it twice.
    async fn measure_none_witness_share(seed: u64) -> (usize, usize) {
        const KEYS: u64 = 48;
        const EPOCH_WIDTH: u64 = 100;
        const ROUNDS: u64 = 480;

        let spy = Arc::new(WitnessSpyStore::standalone(true));
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&spy) as Arc<dyn MapDataStore>,
            Vec::new(),
        );
        frontier.set_epoch_width(EPOCH_WIDTH);

        // A pinned linear congruential generator rather than a random source, so
        // the op sequence is a function of the seed alone.
        let mut state = seed;
        let mut next = move || {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state >> 33
        };

        for round in 0..ROUNDS {
            let key = format!("ork-{}", next() % KEYS);
            let tag = format!("t-{round}");

            // The churn pair the soak drives: a unique tag added then removed.
            Arc::clone(&svc)
                .oneshot(or_add_op("m", &key, "v", &tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", &key, &tag))
                .await
                .unwrap();

            // Every fifth round also replays an op that cannot take effect: a
            // re-add of the tag just tombstoned, and a re-issue of the same
            // remove. These are the residual's two add/remove sources.
            if round % 5 == 0 {
                Arc::clone(&svc)
                    .oneshot(or_add_op("m", &key, "v", &tag))
                    .await
                    .unwrap();
                Arc::clone(&svc)
                    .oneshot(or_remove_op("m", &key, &tag))
                    .await
                    .unwrap();
            }
        }

        // Open both prune conjuncts and sweep, so effective prunes are in the mix
        // too rather than being excluded by an unreachable gate.
        let client: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 10_000);
        frontier
            .confirm_apply_ack(&client, frontier.low_water_mark() + 50, ConnectionId(1))
            .await;
        frontier.set_durable_epoch_watermark(100_000);
        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let observed = spy.observations();
        let total = observed.len();
        let none = observed.iter().filter(|o| o.witness.is_none()).count();
        (none, total)
    }

    #[tokio::test]
    async fn the_none_witness_share_is_measured_and_reproducible() {
        const SEED: u64 = 0x5EED_349C;

        let (none_a, total_a) = measure_none_witness_share(SEED).await;
        let (none_b, total_b) = measure_none_witness_share(SEED).await;

        assert!(
            total_a > 0,
            "the driver must have produced OR writes to measure"
        );
        assert_eq!(
            (none_a, total_a),
            (none_b, total_b),
            "the same seed must reproduce the same counts, or the number is not a \
             term anything downstream can consume"
        );
        // Recorded rather than bounded: this seam does not change the residual, so
        // a threshold here would be an invented contract. The number belongs in the
        // completion record.
        // Tenths of a percent in integer arithmetic: a float cast of a usize is
        // lossy on 64-bit targets, and the ratio needs no float to be exact.
        let tenths = none_a * 1000 / total_a;
        println!(
            "none-witness OR writes: {none_a}/{total_a} ({}.{}%) at seed {SEED:#x}",
            tenths / 10,
            tenths % 10
        );
    }

    /// None of the files this change touches may name the delta frame variant.
    ///
    /// A package-wide belt already scans raw file contents for that literal and
    /// admits it only in the WAL's own modules, so a single occurrence here --
    /// in code, a string literal or an assertion message -- turns that belt red,
    /// and every repair available for it is forbidden. Re-asserted locally so
    /// the trap surfaces from this file's own test run rather than from the
    /// harness. Frame-kind assertions are therefore written positively, which
    /// entails the negative: the only other inhabitants are the store frame, the
    /// remove frame, and a test-only variant.
    #[test]
    fn no_file_this_change_touches_names_the_delta_frame_variant() {
        let needle = concat!("WalOp", "::", "OrDelta");
        let touched = [
            "service/domain/crdt.rs",
            "storage/record_store.rs",
            "storage/impls/default_record_store.rs",
            "storage/map_data_store.rs",
            "storage/or_inplace_mutate_proptest.rs",
        ];
        let sources = package_rust_sources();
        for suffix in touched {
            let (path, src) = sources
                .iter()
                .find(|(path, _)| path.ends_with(suffix))
                .unwrap_or_else(|| panic!("{suffix} must be reachable, or its zero is vacuous"));
            assert_eq!(
                src.matches(needle).count(),
                0,
                "{path} names the delta frame variant; the package-wide belt scans raw \
                 contents and admits it only in the WAL's own modules"
            );
        }
    }

    /// Power (a): a phrase that spans a doc-comment line break is found by the
    /// normalized view and is NOT found by a plain `contains` on the raw source.
    ///
    /// The needle is reconstructed from parts so this file never contains its
    /// own literal needle — otherwise the scan counts itself and the number
    /// stops measuring the contract.
    #[test]
    fn normalized_view_sees_through_doc_comment_wrapping() {
        const SOURCE: &str = include_str!("crdt.rs");
        let needle = concat!(
            "in particular the prune decrement ",
            "must stay outside this function"
        );

        assert!(
            !SOURCE.contains(needle),
            "the driver must span a doc-comment line break, or this power proves nothing"
        );
        assert_eq!(
            count(&normalized(SOURCE), needle),
            1,
            "the normalized view must find a phrase the raw source cannot"
        );
    }

    /// Power (b): a phrase that spans a string-literal `\` continuation is found
    /// by the normalized view and is NOT found by the markers-plus-whitespace
    /// shape.
    ///
    /// Mutation proof: drop `strip_line_continuations` from `normalized` and the
    /// helper collapses onto the weak shape, which measures zero here.
    #[test]
    fn normalized_view_sees_through_string_literal_continuations() {
        const SOURCE: &str = include_str!("crdt.rs");
        let needle = concat!("the differential recovery test ", "is the first consumer");

        assert!(
            !SOURCE.contains(needle),
            "the driver must span a `\\` continuation, or this power proves nothing"
        );
        assert_eq!(
            count(&normalized_marker_only(SOURCE), needle),
            0,
            "markers plus whitespace cannot see through a `\\` continuation"
        );
        assert_eq!(
            count(&normalized(SOURCE), needle),
            1,
            "the continuation strip is what makes this phrase measurable"
        );
    }

    /// Power (c), part 1: a region is strictly narrower than the whole source,
    /// so a phrase can be required of one closure rather than of 5000 lines.
    #[test]
    fn region_narrows_the_scanned_scope() {
        const SOURCE: &str = include_str!("crdt.rs");
        let view = normalized(SOURCE);
        let scoped = region(
            &view,
            concat!("let mut ", "merge_add"),
            concat!(".update_in_", "place("),
            400,
        );

        assert!(
            scoped.len() < view.len(),
            "a region that is not strictly shorter than the file is not scoping anything"
        );
    }

    /// Power (c), part 2: a start anchor that has moved fails loudly instead of
    /// silently widening the scope.
    #[test]
    #[should_panic(expected = "region start anchor not found")]
    fn region_panics_on_a_missing_start_anchor() {
        const SOURCE: &str = include_str!("crdt.rs");
        region(
            &normalized(SOURCE),
            concat!("an anchor that ", "no source file carries"),
            concat!(".update_in_", "place("),
            1,
        );
    }

    /// Power (c), part 3: the same for an end anchor.
    #[test]
    #[should_panic(expected = "region end anchor not found")]
    fn region_panics_on_a_missing_end_anchor() {
        const SOURCE: &str = include_str!("crdt.rs");
        region(
            &normalized(SOURCE),
            concat!("let mut ", "merge_add"),
            concat!("an anchor that ", "no source file carries"),
            1,
        );
    }

    /// Power (c), part 4: both anchors present but the slice is too short --
    /// the failure mode a missing-anchor panic cannot detect.
    ///
    /// Mutation proof: weaken or delete the `min_len` assertion and this stops
    /// panicking.
    #[test]
    #[should_panic(expected = "below the")]
    fn region_panics_when_the_slice_is_shorter_than_min_len() {
        const SOURCE: &str = include_str!("crdt.rs");
        region(
            &normalized(SOURCE),
            concat!("let mut ", "merge_add"),
            concat!(".update_in_", "place("),
            100_000,
        );
    }

    /// Power (d): a call expression split across a line break is found in its
    /// single-line spelling, and the one-space spelling is not.
    ///
    /// This is the regression case that motivated step 4 -- an assertion
    /// requiring the entry to reach the apply by move measured zero against a
    /// tree that did exactly that, because the call spans two lines.
    ///
    /// Mutation proof: drop `tighten_call_expressions` from `normalized` and the
    /// last two assertions swap, reddening this test.
    #[test]
    fn normalized_view_sees_a_call_split_across_a_line_break() {
        const SOURCE: &str = include_str!("crdt.rs");
        let single_line = concat!("new_entry_opt", ".take()");
        let one_space = concat!("new_entry_opt ", ".take()");

        assert_eq!(count(SOURCE, single_line), 0, "raw source, tight spelling");
        assert_eq!(count(SOURCE, one_space), 0, "raw source, spaced spelling");

        let without_step_4 = normalized_without_call_tightening(SOURCE);
        assert_eq!(
            count(&without_step_4, single_line),
            0,
            "steps 1-3 leave the line break as a space, so the tight spelling is unfindable"
        );
        assert_eq!(
            count(&without_step_4, one_space),
            1,
            "steps 1-3 yield the spaced spelling nobody would write by hand"
        );

        let full = normalized(SOURCE);
        assert_eq!(
            count(&full, single_line),
            1,
            "step 4 is what makes the call match the way it reads on one line"
        );
        assert_eq!(
            count(&full, one_space),
            0,
            "step 4 must leave no spaced spelling behind"
        );
    }

    fn make_factory() -> Arc<RecordStoreFactory> {
        Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            Vec::new(),
        ))
    }

    fn make_validator() -> Arc<WriteAdmission> {
        let hlc = Arc::new(Mutex::new(HLC::new(
            "test-node".to_string(),
            Box::new(SystemClock),
        )));
        Arc::new(WriteAdmission::new(
            Arc::new(SecurityConfig::default()),
            hlc,
        ))
    }

    fn make_service() -> Arc<CrdtService> {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        Arc::new(CrdtService::new(
            factory,
            registry,
            make_validator(),
            query_registry,
            Arc::new(SchemaService::new()),
        ))
    }

    fn make_service_with_journal() -> (Arc<CrdtService>, Arc<JournalStore>) {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let journal = Arc::new(JournalStore::new(100));
        let svc = Arc::new(
            CrdtService::new(
                factory,
                registry,
                make_validator(),
                query_registry,
                Arc::new(SchemaService::new()),
            )
            .with_journal(Arc::clone(&journal)),
        );
        (svc, journal)
    }

    fn make_timestamp() -> Timestamp {
        Timestamp {
            millis: 1_700_000_000_000,
            counter: 1,
            node_id: "test-node".to_string(),
        }
    }

    #[test]
    fn or_map_semantic_view_order_independent_and_reflexive_under_nan() {
        let ts = make_timestamp();
        let entry = |tag: &str, v: Value| OrMapEntry {
            value: v,
            tag: tag.to_string(),
            timestamp: ts.clone(),
            ttl_ms: None,
        };

        // Same live set + tombstone set, opposite Vec order → equal views. This is
        // the order-independence the delta-fold path relies on (the resident slot
        // is in operation-insertion order, never canonically sorted).
        let a = RecordValue::OrMap {
            records: vec![
                entry("t1", Value::Int(1)),
                entry("t2", Value::String("x".into())),
            ],
            tombstones: vec!["z".to_string(), "a".to_string()],
        };
        let b = RecordValue::OrMap {
            records: vec![
                entry("t2", Value::String("x".into())),
                entry("t1", Value::Int(1)),
            ],
            tombstones: vec!["a".to_string(), "z".to_string()],
        };
        assert_eq!(
            or_map_semantic_view(Some(a)),
            or_map_semantic_view(Some(b)),
            "order-differing but set-equal OR-Map slots must compare equal"
        );

        // A NaN-valued slot must equal ITSELF: a derived PartialEq that delegated
        // to Value would break reflexivity (NaN != NaN) and report a slot as
        // unequal to its own recovery. Debug-string canonicalization fixes it.
        let nan = RecordValue::OrMap {
            records: vec![entry("t1", Value::Float(f64::NAN))],
            tombstones: vec![],
        };
        assert_eq!(
            or_map_semantic_view(Some(nan.clone())),
            or_map_semantic_view(Some(nan)),
            "the equivalence oracle must be reflexive even for NaN float values"
        );

        // A genuine live-value difference must still be detected (non-vacuous).
        let c = RecordValue::OrMap {
            records: vec![entry("t1", Value::Int(1))],
            tombstones: vec![],
        };
        let d = RecordValue::OrMap {
            records: vec![entry("t1", Value::Int(2))],
            tombstones: vec![],
        };
        assert_ne!(
            or_map_semantic_view(Some(c)),
            or_map_semantic_view(Some(d)),
            "distinct survivor values must produce distinct views"
        );
    }

    fn make_ctx() -> OperationContext {
        OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000)
    }

    // -- AC17: ManagedService name is "crdt" --

    #[test]
    fn managed_service_name() {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = CrdtService::new(
            factory,
            registry,
            make_validator(),
            query_registry,
            Arc::new(SchemaService::new()),
        );
        assert_eq!(svc.name(), "crdt");
    }

    // -- LWW PUT --

    #[tokio::test]
    async fn lww_put_returns_op_ack() {
        let svc = make_service();
        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("Alice".into())),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let op = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-1".to_string()),
                    map_name: "users".to_string(),
                    key: "user-1".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::OpAck(_))),
            "expected OpAck, got {resp:?}"
        );
    }

    // -- Event Journal: write path appends --

    #[tokio::test]
    async fn write_path_appends_to_journal() {
        let (svc, journal) = make_service_with_journal();
        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("Alice".into())),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let put = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-1".to_string()),
                    map_name: "users".to_string(),
                    key: "user-1".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };
        svc.clone().oneshot(put).await.unwrap();

        let remove = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-2".to_string()),
                    map_name: "users".to_string(),
                    key: "user-1".to_string(),
                    record: Some(None), // tombstone
                    ..Default::default()
                },
            },
        };
        svc.oneshot(remove).await.unwrap();

        let (events, _) = journal.read(0, 100, None, None);
        assert_eq!(events.len(), 2, "both writes recorded in the journal");
        assert_eq!(events[0].event_type, JournalEventType::PUT);
        assert_eq!(events[0].map_name, "users");
        assert_eq!(events[0].key, "user-1");
        assert_eq!(events[1].event_type, JournalEventType::DELETE);
        // Sequences are monotonic in apply order.
        assert_eq!(events[0].sequence, "1");
        assert_eq!(events[1].sequence, "2");
    }

    #[tokio::test]
    async fn write_path_without_journal_is_noop() {
        // A service built without `.with_journal` must apply writes normally and
        // never touch a journal — guards the Option<journal> no-op branch.
        let svc = make_service();
        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("Bob".into())),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let put = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-1".to_string()),
                    map_name: "users".to_string(),
                    key: "user-2".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };
        let resp = svc.oneshot(put).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::OpAck(_))),
        );
    }

    // -- LWW REMOVE (tombstone) --

    #[tokio::test]
    async fn lww_remove_via_tombstone_returns_op_ack() {
        let svc = make_service();
        let op = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-remove".to_string()),
                    map_name: "users".to_string(),
                    key: "user-1".to_string(),
                    record: Some(None), // tombstone
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::OpAck(_))),
            "expected OpAck, got {resp:?}"
        );
    }

    // TG-OR-008: the live OR census charged on the write path equals the
    // entries the key slots actually hold, through every path that changes them.
    #[derive(Debug, Clone)]
    enum CensusAction {
        OrAdd {
            key: u8,
            tag: u8,
        },
        OrRemove {
            key: u8,
            tag: u8,
        },
        Sync {
            key: u8,
            records: u8,
            tombstones: u8,
        },
        Evict {
            key: u8,
        },
        Prune,
        Remove {
            key: u8,
        },
        LwwPut {
            key: u8,
        },
    }

    const CENSUS_MAP: &str = "census";
    const CENSUS_KEYS: u8 = 3;
    const CENSUS_TAGS: u8 = 4;

    fn census_key(key: u8) -> String {
        format!("k{key}")
    }

    /// Tags of different lengths, so a byte count charged with the wrong tag
    /// cannot balance out by accident.
    fn census_tag(tag: u8) -> String {
        "t".repeat(usize::from(tag) + 1)
    }

    fn arb_census_action() -> impl Strategy<Value = CensusAction> {
        // Tiny key and tag pools, so a repeated add, an add after a remove (which
        // remove-wins suppresses), a remove of an absent or already-removed tag,
        // and a sync over the same tags all occur in most sequences.
        prop_oneof![
            4 => (0..CENSUS_KEYS, 0..CENSUS_TAGS)
                .prop_map(|(key, tag)| CensusAction::OrAdd { key, tag }),
            3 => (0..CENSUS_KEYS, 0..CENSUS_TAGS)
                .prop_map(|(key, tag)| CensusAction::OrRemove { key, tag }),
            2 => (0..CENSUS_KEYS, 0u8..16, 0u8..16).prop_map(|(key, records, tombstones)| {
                CensusAction::Sync { key, records, tombstones }
            }),
            2 => (0..CENSUS_KEYS).prop_map(|key| CensusAction::Evict { key }),
            1 => Just(CensusAction::Prune),
            1 => (0..CENSUS_KEYS).prop_map(|key| CensusAction::Remove { key }),
            1 => (0..CENSUS_KEYS).prop_map(|key| CensusAction::LwwPut { key }),
        ]
    }

    fn census_client_op(
        key: &str,
        op_type: Option<&str>,
        record: Option<topgun_core::LWWRecord<rmpv::Value>>,
    ) -> Operation {
        Operation::ClientOp {
            ctx: make_ctx_for_key(key),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some(format!("census-{key}")),
                    map_name: CENSUS_MAP.to_string(),
                    key: key.to_string(),
                    op_type: op_type.map(str::to_string),
                    record: record.map(Some),
                    ..Default::default()
                },
            },
        }
    }

    /// The oracle: entries and tag bytes of the `OrMap` values the keys hold,
    /// read from memory when resident and from the durable store otherwise,
    /// without loading anything back.
    async fn census_oracle(
        factory: &Arc<RecordStoreFactory>,
        ds: &Arc<dyn MapDataStore>,
    ) -> (u64, u64) {
        let (mut entries, mut tag_bytes) = (0u64, 0u64);
        for key in (0..CENSUS_KEYS).map(census_key) {
            let store = factory.get_or_create(CENSUS_MAP, hash_to_partition(&key));
            let value = if store.exists_in_memory(&key) {
                store.get(&key, false).await.unwrap().map(|r| r.value)
            } else {
                ds.load(CENSUS_MAP, &key).await.unwrap()
            };
            if let Some(RecordValue::OrMap { records, .. }) = value {
                entries += records.len() as u64;
                tag_bytes += records.iter().map(|e| e.tag.len() as u64).sum::<u64>();
            }
        }
        (entries, tag_bytes)
    }

    #[allow(clippy::too_many_lines)]
    async fn census_apply(
        action: &CensusAction,
        svc: &Arc<CrdtService>,
        sync: &Arc<crate::service::domain::sync::SyncService>,
        factory: &Arc<RecordStoreFactory>,
        frontier: &Arc<TombstoneFrontier>,
    ) {
        use topgun_core::messages::{ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload};

        let store_of = |key: &str| factory.get_or_create(CENSUS_MAP, hash_to_partition(key));
        match action {
            CensusAction::OrAdd { key, tag } => {
                let tag = census_tag(*tag);
                svc.clone()
                    .oneshot(or_add_op(CENSUS_MAP, &census_key(*key), "v", &tag))
                    .await
                    .unwrap();
            }
            CensusAction::OrRemove { key, tag } => {
                svc.clone()
                    .oneshot(or_remove_op(
                        CENSUS_MAP,
                        &census_key(*key),
                        &census_tag(*tag),
                    ))
                    .await
                    .unwrap();
            }
            CensusAction::Sync {
                key,
                records,
                tombstones,
            } => {
                let pick = |mask: u8| -> Vec<String> {
                    (0..CENSUS_TAGS)
                        .filter(|t| mask & (1 << t) != 0)
                        .map(census_tag)
                        .collect()
                };
                let entry = ORMapEntry {
                    key: census_key(*key),
                    records: pick(*records)
                        .into_iter()
                        .map(|tag| topgun_core::ORMapRecord {
                            value: rmpv::Value::String("synced".into()),
                            timestamp: make_timestamp(),
                            tag,
                            ttl_ms: None,
                        })
                        .collect(),
                    tombstones: pick(*tombstones),
                };
                sync.clone()
                    .oneshot(Operation::ORMapPushDiff {
                        ctx: make_ctx_sync(),
                        payload: ORMapPushDiff {
                            payload: ORMapPushDiffPayload {
                                map_name: CENSUS_MAP.to_string(),
                                entries: vec![entry],
                            },
                        },
                    })
                    .await
                    .unwrap();
            }
            CensusAction::Evict { key } => {
                let key = census_key(*key);
                store_of(&key).evict(&key, false);
            }
            CensusAction::Prune => {
                let client: String = "a5:alice|dev-1".into();
                frontier.set_delivered(ConnectionId(1), u64::MAX);
                let _ = frontier
                    .confirm_apply_ack(&client, frontier.current_epoch(), ConnectionId(1))
                    .await;
                frontier.set_durable_epoch_watermark(u64::MAX);
                prune_epoch_tombstones(frontier, factory, &svc.key_writer).await;
            }
            CensusAction::Remove { key } | CensusAction::LwwPut { key } => {
                let key = census_key(*key);
                // A REMOVE or PUT over a non-resident OR slot is the known gap
                // of TG-OR-008 (TODO-874), so the key is loaded back first.
                store_of(&key).get(&key, false).await.unwrap();
                let op = if matches!(action, CensusAction::Remove { .. }) {
                    census_client_op(&key, Some("REMOVE"), None)
                } else {
                    census_client_op(
                        &key,
                        None,
                        Some(topgun_core::LWWRecord {
                            value: Some(rmpv::Value::String("lww".into())),
                            timestamp: make_timestamp(),
                            ttl_ms: None,
                        }),
                    )
                };
                svc.clone().oneshot(op).await.unwrap();
            }
        }
    }

    #[test]
    fn proptest_live_or_census_matches_the_materialized_or_slots() {
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::merkle_sync::MerkleSyncManager;
        use crate::storage::tombstone_gauge::{with_gauge_sink, IsolatedGauge, TombstoneGaugeSink};

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            cases: 256,
            ..proptest::test_runner::Config::default()
        });

        runner
            .run(
                &proptest::collection::vec(arb_census_action(), 1..32),
                |actions| {
                    runtime.block_on(async {
                        // A store that keeps an evicted slot: over a null store an
                        // eviction loses the slot and the census could not match.
                        // In memory, so 256 cases pay no file syncs.
                        let ds: Arc<dyn MapDataStore> = Arc::new(
                            RedbDataStore::with_backend(redb::backends::InMemoryBackend::new())
                                .unwrap(),
                        );
                        let (svc, factory, frontier) =
                            make_service_with_frontier_and_store(Arc::clone(&ds), Vec::new());
                        let sync = Arc::new(crate::service::domain::sync::SyncService::new(
                            Arc::new(MerkleSyncManager::default()),
                            Arc::clone(&factory),
                            Arc::new(ConnectionRegistry::new()),
                            Arc::new(QueryRegistry::new()),
                        ));
                        let sink = Arc::new(IsolatedGauge::new());
                        let observer = Arc::clone(&sink);
                        with_gauge_sink(sink, async {
                            for (step, action) in actions.iter().enumerate() {
                                census_apply(action, &svc, &sync, &factory, &frontier).await;
                                let live = observer.read_live();
                                let oracle = census_oracle(&factory, &ds).await;
                                prop_assert_eq!(
                                    (live.entries, live.tag_bytes),
                                    oracle,
                                    "live census drifted from the slots at step {} ({:?})",
                                    step,
                                    action
                                );
                            }
                            Ok(())
                        })
                        .await
                    })
                },
            )
            .unwrap();
    }

    // -- LWW REMOVE (op_type) --

    #[tokio::test]
    async fn lww_remove_via_op_type_returns_op_ack() {
        let svc = make_service();
        let op = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-remove-2".to_string()),
                    map_name: "users".to_string(),
                    key: "user-2".to_string(),
                    op_type: Some("REMOVE".to_string()),
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::OpAck(_))),
            "expected OpAck, got {resp:?}"
        );
    }

    // -- OR_ADD --

    #[tokio::test]
    async fn or_add_returns_op_ack() {
        let svc = make_service();
        let or_rec = topgun_core::ORMapRecord {
            value: rmpv::Value::String("important".into()),
            timestamp: make_timestamp(),
            tag: "1700000000000:1:test-node".to_string(),
            ttl_ms: None,
        };
        let op = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-or-add".to_string()),
                    map_name: "tags".to_string(),
                    key: "item-1".to_string(),
                    or_record: Some(Some(or_rec)),
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::OpAck(_))),
            "expected OpAck, got {resp:?}"
        );
    }

    // -- OR_REMOVE --

    #[tokio::test]
    async fn or_remove_returns_op_ack() {
        let svc = make_service();
        let op = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-or-remove".to_string()),
                    map_name: "tags".to_string(),
                    key: "item-1".to_string(),
                    or_tag: Some(Some("1700000000000:1:test-node".to_string())),
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        assert!(
            matches!(resp, OperationResponse::Message(ref msg) if matches!(**msg, Message::OpAck(_))),
            "expected OpAck, got {resp:?}"
        );
    }

    // -- OpBatch with multiple ops --

    #[tokio::test]
    async fn op_batch_processes_all_ops_and_returns_single_ack() {
        let svc = make_service();
        let ops = vec![
            topgun_core::messages::base::ClientOp {
                id: Some("op-1".to_string()),
                map_name: "users".to_string(),
                key: "user-1".to_string(),
                ..Default::default()
            },
            topgun_core::messages::base::ClientOp {
                id: Some("op-2".to_string()),
                map_name: "users".to_string(),
                key: "user-2".to_string(),
                ..Default::default()
            },
            topgun_core::messages::base::ClientOp {
                id: Some("op-3".to_string()),
                map_name: "users".to_string(),
                key: "user-3".to_string(),
                ..Default::default()
            },
        ];

        let op = Operation::OpBatch {
            ctx: make_ctx(),
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops,
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => match *msg {
                Message::OpAck(ack) => {
                    assert_eq!(ack.payload.last_id, "op-3", "last_id should be op-3");
                }
                other => panic!("expected OpAck, got {other:?}"),
            },
            other => panic!("expected Message, got {other:?}"),
        }
    }

    // -- Wrong service returns WrongService error --

    #[tokio::test]
    async fn wrong_service_returns_error() {
        let svc = make_service();
        let op = Operation::GarbageCollect { ctx: make_ctx() };

        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Err(OperationError::WrongService)),
            "expected WrongService, got {result:?}"
        );
    }

    // -- OpBatch with empty ops produces no frame --

    #[tokio::test]
    async fn op_batch_empty_answers_with_no_frame() {
        let svc = make_service();
        let mut ctx = make_ctx();
        ctx.call_id = 42;
        let op = Operation::OpBatch {
            ctx,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops: vec![],
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        // A batch with no operations has nothing to acknowledge, and the only id
        // available here is the server's own call id, which is not an op id.
        assert!(
            matches!(resp, OperationResponse::Empty),
            "an empty op batch must be answered with no frame, got {resp:?}"
        );
    }

    // ---------------------------------------------------------------------------
    // Security integration tests (AC1, AC2, AC3, AC8, AC18, AC19, AC20)
    // ---------------------------------------------------------------------------

    fn make_strict_validator() -> Arc<WriteAdmission> {
        let hlc = Arc::new(Mutex::new(HLC::new(
            "server-node".to_string(),
            Box::new(SystemClock),
        )));
        let config = SecurityConfig {
            require_auth: true,
            max_value_bytes: 0,
        };
        Arc::new(WriteAdmission::new(Arc::new(config), hlc))
    }

    fn make_strict_service() -> (Arc<CrdtService>, Arc<ConnectionRegistry>) {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let validator = make_strict_validator();
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            factory,
            Arc::clone(&registry),
            validator,
            query_registry,
            Arc::new(SchemaService::new()),
        ));
        (svc, registry)
    }

    fn make_ctx_with_conn(conn_id: ConnectionId) -> OperationContext {
        let mut ctx = make_ctx();
        ctx.connection_id = Some(conn_id);
        ctx
    }

    fn make_lww_put_op(ctx: OperationContext, map_name: &str) -> Operation {
        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("value".into())),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-1".to_string()),
                    map_name: map_name.to_string(),
                    key: "key-1".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        }
    }

    // -- AC18: existing tests still pass with default (permissive) SecurityConfig --
    // (All tests above using `make_service()` use SecurityConfig::default() which is permissive)

    // -- AC19: connection_id = Some(id) but connection not found => Unauthorized --

    #[tokio::test]
    async fn missing_connection_returns_unauthorized() {
        let (svc, _registry) = make_strict_service();
        // Use a connection_id that was never registered
        let ctx = make_ctx_with_conn(ConnectionId(9999));
        let op = make_lww_put_op(ctx, "my-map");
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Err(OperationError::Unauthorized)),
            "expected Unauthorized for missing connection, got {result:?}"
        );
    }

    // -- AC1: unauthenticated connection + require_auth => Unauthorized --

    #[tokio::test]
    async fn unauthenticated_write_rejected_when_require_auth() {
        let (svc, registry) = make_strict_service();
        let config = crate::network::config::ConnectionConfig::default();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);
        // Connection defaults to authenticated=false

        let ctx = make_ctx_with_conn(handle.id);
        let op = make_lww_put_op(ctx, "my-map");
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Err(OperationError::Unauthorized)),
            "expected Unauthorized for unauthenticated write, got {result:?}"
        );
    }

    // -- AC3: authenticated + write perm => Ok --

    #[tokio::test]
    async fn authenticated_write_succeeds() {
        let (svc, registry) = make_strict_service();
        let config = crate::network::config::ConnectionConfig::default();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);
        // Mark connection as authenticated
        handle.metadata.write().await.authenticated = true;

        let ctx = make_ctx_with_conn(handle.id);
        let op = make_lww_put_op(ctx, "my-map");
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Ok(OperationResponse::Message(_))),
            "expected OpAck for authenticated write, got {result:?}"
        );
    }

    // -- AC8: batch atomic rejection: if 2nd op fails, 1st op's data not written --
    // (Verified via the validate-all-then-apply-all logic in handle_op_batch)

    #[tokio::test]
    async fn op_batch_atomic_rejection_when_second_op_fails() {
        // Atomicity is driven by a surviving admission check (value-size limit):
        // op-1 is a tombstone REMOVE (size 0, admitted) while op-2 carries an
        // oversized value that trips `max_value_bytes`. If admission were applied
        // per-op-then-write instead of validate-all-then-apply-all, op-1's data
        // would already be persisted when op-2 fails — this test fails the batch
        // and (below) asserts op-1 left no record behind.
        let hlc = Arc::new(Mutex::new(HLC::new(
            "server-node".to_string(),
            Box::new(SystemClock),
        )));
        let config = SecurityConfig {
            require_auth: false,
            max_value_bytes: 8,
        };
        let validator = Arc::new(WriteAdmission::new(Arc::new(config), hlc));
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&registry),
            Arc::clone(&validator),
            query_registry,
            Arc::new(SchemaService::new()),
        ));

        let conn_config = crate::network::config::ConnectionConfig::default();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &conn_config);

        let ctx = {
            let mut ctx = make_ctx();
            ctx.connection_id = Some(handle.id);
            ctx
        };

        // op-2 carries a value that serializes well beyond the 8-byte limit.
        let oversized_record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String(
                "this-value-is-far-larger-than-eight-bytes".into(),
            )),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };

        let ops = vec![
            // op-1 is a tombstone REMOVE on "open-map" — size 0, admitted alone.
            topgun_core::messages::base::ClientOp {
                id: Some("op-1".to_string()),
                map_name: "open-map".to_string(),
                key: "key-1".to_string(),
                record: Some(None),
                ..Default::default()
            },
            // op-2 targets "open-map" with an oversized value — fails admission.
            topgun_core::messages::base::ClientOp {
                id: Some("op-2".to_string()),
                map_name: "open-map".to_string(),
                key: "key-2".to_string(),
                record: Some(Some(oversized_record)),
                ..Default::default()
            },
        ];

        let op = Operation::OpBatch {
            ctx,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops,
                    ..Default::default()
                },
            },
        };

        // The batch must fail due to op-2's oversized value.
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Err(OperationError::ValueTooLarge { .. })),
            "expected ValueTooLarge for batch with oversized op, got {result:?}"
        );

        // Atomicity: op-1's tombstone must NOT have been applied. Because the batch
        // is validated-all-then-applied-all, a rejection leaves no store touched for
        // the target map (no record for key-1 in any partition).
        for store in factory.get_all_for_map("open-map") {
            assert!(
                store.get("key-1", false).await.unwrap().is_none(),
                "op-1 must not be persisted when the batch is rejected"
            );
        }
    }

    // -- AC20: REMOVE ops are never rejected due to value size --

    #[tokio::test]
    async fn remove_op_not_rejected_by_size_limit() {
        let hlc = Arc::new(Mutex::new(HLC::new(
            "server-node".to_string(),
            Box::new(SystemClock),
        )));
        let config = SecurityConfig {
            require_auth: false,
            max_value_bytes: 1, // very small limit
        };
        let validator = Arc::new(WriteAdmission::new(Arc::new(config), hlc));
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            factory,
            Arc::clone(&registry),
            validator,
            query_registry,
            Arc::new(SchemaService::new()),
        ));

        let conn_config = crate::network::config::ConnectionConfig::default();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &conn_config);

        let ctx = make_ctx_with_conn(handle.id);
        // REMOVE via tombstone
        let op = Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-remove".to_string()),
                    map_name: "my-map".to_string(),
                    key: "key-1".to_string(),
                    record: Some(None), // tombstone = REMOVE
                    ..Default::default()
                },
            },
        };
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Ok(_)),
            "expected Ok for REMOVE op regardless of size limit, got {result:?}"
        );
    }

    // -- rmpv_to_value conversion tests --

    #[test]
    fn rmpv_to_value_nil_is_null() {
        assert_eq!(rmpv_to_value(&rmpv::Value::Nil), Value::Null);
    }

    #[test]
    fn rmpv_to_value_bool() {
        assert_eq!(
            rmpv_to_value(&rmpv::Value::Boolean(true)),
            Value::Bool(true)
        );
        assert_eq!(
            rmpv_to_value(&rmpv::Value::Boolean(false)),
            Value::Bool(false)
        );
    }

    #[test]
    fn rmpv_to_value_integer_signed() {
        assert_eq!(
            rmpv_to_value(&rmpv::Value::Integer((-42i64).into())),
            Value::Int(-42)
        );
    }

    #[test]
    fn rmpv_to_value_integer_unsigned_large() {
        // Value larger than i64::MAX should fall back to as_u64() -> cast to i64.
        let large: u64 = u64::MAX;
        let v = rmpv::Value::Integer(large.into());
        // as_i64() returns None for u64::MAX; as_u64() as i64 = -1.
        assert_eq!(rmpv_to_value(&v), Value::Int(-1i64));
    }

    #[test]
    fn rmpv_to_value_string() {
        let v = rmpv::Value::String("hello".into());
        assert_eq!(rmpv_to_value(&v), Value::String("hello".to_string()));
    }

    #[test]
    fn rmpv_to_value_array() {
        let v = rmpv::Value::Array(vec![
            rmpv::Value::Integer(1i64.into()),
            rmpv::Value::Boolean(true),
        ]);
        assert_eq!(
            rmpv_to_value(&v),
            Value::Array(vec![Value::Int(1), Value::Bool(true)])
        );
    }

    // ---------------------------------------------------------------------------
    // Subscription-aware broadcast tests (AC5, AC6, AC7)
    // ---------------------------------------------------------------------------

    use crate::query::delta_buffer::DeltaBuffer;
    use crate::service::domain::query::QuerySubscription;
    use topgun_core::messages::base::Query;

    /// Helper: build a CrdtService with shared registries for broadcast testing.
    fn make_broadcast_test_setup() -> (
        Arc<CrdtService>,
        Arc<ConnectionRegistry>,
        Arc<QueryRegistry>,
    ) {
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            factory,
            Arc::clone(&conn_registry),
            make_validator(),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));
        (svc, conn_registry, query_registry)
    }

    /// AC5+AC6: subscriber receives event, writer does not.
    #[tokio::test]
    async fn broadcast_sends_only_to_subscribers_and_excludes_writer() {
        let (svc, conn_registry, query_registry) = make_broadcast_test_setup();
        let config = crate::network::config::ConnectionConfig::default();

        // Register two client connections
        let (conn1_handle, mut conn1_rx) = conn_registry.register(ConnectionKind::Client, &config);
        let (conn2_handle, mut conn2_rx) = conn_registry.register(ConnectionKind::Client, &config);

        // Subscribe conn1 to "users" via QueryRegistry
        query_registry.register(QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: conn1_handle.id,
            map_name: "users".to_string(),
            query: Query {
                predicate: None,
                r#where: None,
                sort: None,
                limit: None,
                cursor: None,
                group_by: None,
                aggregations: None,
            },
            live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(64)),
        });

        // conn2 writes to "users" — conn1 should receive, conn2 should NOT
        let mut ctx = make_ctx();
        ctx.connection_id = Some(conn2_handle.id);
        let op = make_lww_put_op(ctx, "users");

        let _resp = svc.oneshot(op).await.unwrap();
        query_registry.fence_lanes().await;

        // conn1 subscribed to "users" => should receive the ServerEvent
        let msg1 = conn1_rx.try_recv();
        assert!(
            msg1.is_ok(),
            "subscriber conn1 should have received the event"
        );

        // conn2 is the writer => excluded from broadcast
        let msg2 = conn2_rx.try_recv();
        assert!(
            msg2.is_err(),
            "writer conn2 should NOT have received its own event"
        );
    }

    /// An OR-Map `SERVER_EVENT` goes straight into the target's channel and is
    /// owed there (TG-LIVE-003); an LWW one goes into the target's stage
    /// (TG-LIVE-004).
    #[test]
    fn an_or_event_goes_to_the_channel_and_an_lww_event_to_the_stage() {
        let conn_registry = ConnectionRegistry::new();
        let query_registry = QueryRegistry::new();
        let config = crate::network::config::ConnectionConfig {
            outbound_channel_capacity: 4,
            ..crate::network::config::ConnectionConfig::default()
        };
        let (handle, _rx) = conn_registry.register(ConnectionKind::Client, &config);
        query_registry.register(QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: handle.id,
            map_name: "users".to_string(),
            query: Query::default(),
            live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(64)),
        });
        // Three quarters full: the stage pumps nothing more.
        for _ in 0..3 {
            assert!(handle.try_send(crate::network::connection::OutboundMessage::Close(None)));
        }
        let event = |event_type: ServerEventType| ServerEventPayload {
            map_name: "users".to_string(),
            event_type,
            key: "k".to_string(),
            record: None,
            or_record: None,
            or_tag: Some("tag".to_string()),
        };
        broadcast_server_event(
            &query_registry,
            &conn_registry,
            &event(ServerEventType::OR_ADD),
            None,
        )
        .expect("encodes");
        assert_eq!(handle.tx.capacity(), 0, "the OR event took the last slot");
        assert_eq!(handle.stage.entries(), 0, "no OR event enters the stage");
        broadcast_server_event(
            &query_registry,
            &conn_registry,
            &event(ServerEventType::REMOVE),
            None,
        )
        .expect("encodes");
        assert_eq!(handle.stage.entries(), 1, "the LWW event is staged");
        assert!(!handle.is_cancelled());
        broadcast_server_event(
            &query_registry,
            &conn_registry,
            &event(ServerEventType::OR_REMOVE),
            None,
        )
        .expect("encodes");
        assert!(
            handle.is_cancelled(),
            "an OR event lost on a full queue disconnects"
        );
    }

    /// The stage folds a key's LWW events by arrival (TG-LIVE-004), which is
    /// sound because a client write is stamped by the server under its key's
    /// writer: one key's events reach a subscriber with rising stamps, also
    /// when the client sent them with falling ones.
    #[tokio::test]
    async fn client_writes_of_one_key_are_broadcast_with_rising_stamps() {
        let (svc, conn_registry, query_registry) = make_broadcast_test_setup();
        let config = crate::network::config::ConnectionConfig::default();
        let (subscriber, mut subscriber_rx) =
            conn_registry.register(ConnectionKind::Client, &config);
        let (writer, _writer_rx) = conn_registry.register(ConnectionKind::Client, &config);
        query_registry.register(QuerySubscription {
            query_id: "q-1".to_string(),
            connection_id: subscriber.id,
            map_name: "users".to_string(),
            query: Query::default(),
            live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(64)),
        });
        for (n, millis) in [(1, 5_000), (2, 1_000)] {
            let mut ctx = make_ctx();
            ctx.connection_id = Some(writer.id);
            let Operation::ClientOp { ctx, mut payload } = make_lww_put_op(ctx, "users") else {
                unreachable!("a client op");
            };
            if let Some(Some(record)) = payload.payload.record.as_mut() {
                record.timestamp.millis = millis;
                record.value = Some(rmpv::Value::from(n));
            }
            Arc::clone(&svc)
                .oneshot(Operation::ClientOp { ctx, payload })
                .await
                .expect("applies");
        }
        query_registry.fence_lanes().await;
        let mut stamps = Vec::new();
        while let Ok(frame) = subscriber_rx.try_recv() {
            let Some(bytes) = frame.payload() else {
                continue;
            };
            if let Ok(Message::ServerEvent { payload }) = rmp_serde::from_slice(bytes) {
                let ts = payload.record.expect("a PUT's record").timestamp;
                stamps.push((ts.millis, ts.counter));
            }
        }
        assert_eq!(stamps.len(), 2, "both events: {stamps:?}");
        assert!(stamps[0] < stamps[1], "rising stamps: {stamps:?}");
    }

    /// A client's LWW write is acknowledged with the stamp minted for it under
    /// the key's writer: a PUT that carries a record with the stamp it was
    /// stored under, a REMOVE with a stamp above the key's earlier writes
    /// (TG-KEY-001). A PUT without a record stores nothing and has no entry, in
    /// a single op and in a batch alike.
    #[tokio::test]
    async fn the_ack_of_an_lww_write_names_its_minted_stamp() {
        let (svc, conn_registry, _query_registry) = make_broadcast_test_setup();
        let config = crate::network::config::ConnectionConfig::default();
        let (writer, _writer_rx) = conn_registry.register(ConnectionKind::Client, &config);
        let ctx = || {
            let mut ctx = make_ctx();
            ctx.connection_id = Some(writer.id);
            ctx
        };
        let op = |id: &str, key: &str, record: Option<Option<LWWRecord<rmpv::Value>>>| ClientOp {
            id: Some(id.to_string()),
            map_name: "users".to_string(),
            key: key.to_string(),
            record,
            ..Default::default()
        };
        let put = |id: &str, key: &str| {
            op(
                id,
                key,
                Some(Some(LWWRecord {
                    value: Some(rmpv::Value::String("v".into())),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                })),
            )
        };
        let stamps = |resp: OperationResponse| match resp {
            OperationResponse::Message(msg) => match *msg {
                Message::OpAck(ack) => ack.payload.stamps,
                other => panic!("expected OpAck, got {other:?}"),
            },
            other => panic!("expected OpAck, got {other:?}"),
        };
        // A transport routes a single op to its key's partition.
        let single = |op: ClientOp| {
            let mut ctx = ctx();
            ctx.partition_id = Some(hash_to_partition(&op.key));
            Arc::clone(&svc).oneshot(Operation::ClientOp {
                ctx,
                payload: ClientOpMessage { payload: op },
            })
        };
        let stored = |key: &str| {
            let store = svc
                .record_store_factory
                .get_or_create("users", hash_to_partition(key));
            let key = key.to_string();
            async move {
                match store.get(&key, false).await.unwrap().map(|r| r.value) {
                    Some(RecordValue::Lww { timestamp, .. }) => timestamp,
                    other => panic!("expected a stored LWW record, got {other:?}"),
                }
            }
        };
        let at = |entry: &OpStamp| (entry.millis, entry.counter, entry.node_id.clone());

        let put_ack = stamps(single(put("1", "k")).await.unwrap()).expect("a PUT's stamp");
        let ts = stored("k").await;
        assert_eq!(put_ack.len(), 1);
        assert_eq!(put_ack[0].op_id, "1");
        assert_eq!(at(&put_ack[0]), (ts.millis, ts.counter, ts.node_id));

        let remove_ack =
            stamps(single(op("2", "k", Some(None))).await.unwrap()).expect("a REMOVE's stamp");
        assert_eq!(remove_ack.len(), 1);
        assert_eq!(remove_ack[0].op_id, "2");
        assert!(
            (remove_ack[0].millis, remove_ack[0].counter) > (put_ack[0].millis, put_ack[0].counter),
            "the REMOVE is after the PUT in the key's server order: {remove_ack:?} {put_ack:?}"
        );

        assert_eq!(
            stamps(single(op("3", "k2", None)).await.unwrap()),
            None,
            "a PUT without a record has no entry"
        );

        let batch = Operation::OpBatch {
            ctx: ctx(),
            payload: OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops: vec![
                        put("4", "k3"),
                        op("5", "k4", None),
                        op("6", "k3", Some(None)),
                    ],
                    ..Default::default()
                },
            },
        };
        let batch_ack =
            stamps(Arc::clone(&svc).oneshot(batch).await.unwrap()).expect("the batch's stamps");
        let ids: Vec<&str> = batch_ack.iter().map(|e| e.op_id.as_str()).collect();
        assert_eq!(ids, ["4", "6"], "the PUT and the REMOVE, not the empty PUT");
        assert!(
            (batch_ack[1].millis, batch_ack[1].counter)
                > (batch_ack[0].millis, batch_ack[0].counter),
            "the batch's REMOVE is after its PUT: {batch_ack:?}"
        );
    }

    /// AC7: zero subscribers => no serialization, no bytes sent.
    #[tokio::test]
    async fn broadcast_skips_serialization_when_no_subscribers() {
        let (svc, conn_registry, query_registry) = make_broadcast_test_setup();
        let config = crate::network::config::ConnectionConfig::default();

        // Register a connection but do NOT subscribe it to any map
        let (_conn_handle, mut conn_rx) = conn_registry.register(ConnectionKind::Client, &config);

        // Write to "orders" with zero subscribers
        let ctx = make_ctx();
        let op = make_lww_put_op(ctx, "orders");
        let _resp = svc.oneshot(op).await.unwrap();
        query_registry.fence_lanes().await;

        // No connection should receive anything
        let msg = conn_rx.try_recv();
        assert!(
            msg.is_err(),
            "no bytes should be sent when zero subscribers exist"
        );
    }

    /// AC5: non-subscriber for a different map does not receive events.
    #[tokio::test]
    async fn broadcast_does_not_leak_to_other_map_subscribers() {
        let (svc, conn_registry, query_registry) = make_broadcast_test_setup();
        let config = crate::network::config::ConnectionConfig::default();

        let (conn1_handle, mut conn1_rx) = conn_registry.register(ConnectionKind::Client, &config);

        // Subscribe conn1 to "products" (NOT "users")
        query_registry.register(QuerySubscription {
            query_id: "q-products".to_string(),
            connection_id: conn1_handle.id,
            map_name: "products".to_string(),
            query: Query {
                predicate: None,
                r#where: None,
                sort: None,
                limit: None,
                cursor: None,
                group_by: None,
                aggregations: None,
            },
            live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(64)),
        });

        // Write to "users" — conn1 is subscribed to "products", not "users"
        let ctx = make_ctx();
        let op = make_lww_put_op(ctx, "users");
        let _resp = svc.oneshot(op).await.unwrap();
        query_registry.fence_lanes().await;

        let msg = conn1_rx.try_recv();
        assert!(
            msg.is_err(),
            "conn1 subscribed to 'products' should not receive 'users' event"
        );
    }

    // ---------------------------------------------------------------------------
    // Schema validation tests (AC3, AC4, AC5, AC6, AC7, AC8)
    // ---------------------------------------------------------------------------

    use topgun_core::{FieldDef, FieldType, MapSchema};

    fn make_required_string_schema() -> MapSchema {
        MapSchema {
            version: 1,
            fields: vec![FieldDef {
                name: "name".to_string(),
                required: true,
                field_type: FieldType::String,
                constraints: None,
            }],
            strict: false,
        }
    }

    /// Builds a CrdtService with a SchemaService that has a schema registered for "typed-map".
    /// Also registers a client connection and returns its ID so tests can set connection_id
    /// to trigger schema validation (internal calls with no connection_id bypass it).
    async fn make_schema_service() -> (Arc<CrdtService>, Arc<ConnectionRegistry>, ConnectionId) {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let schema_svc = Arc::new(SchemaService::new());
        schema_svc
            .register_schema("typed-map", make_required_string_schema())
            .await
            .unwrap();
        let svc = Arc::new(CrdtService::new(
            factory,
            Arc::clone(&registry),
            make_validator(),
            query_registry,
            schema_svc,
        ));
        // Register a client connection so tests can use its ID as connection_id.
        let config = crate::network::config::ConnectionConfig::default();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &config);
        let conn_id = handle.id;
        (svc, registry, conn_id)
    }

    fn make_ctx_with_connection(conn_id: ConnectionId) -> OperationContext {
        let mut ctx = make_ctx();
        ctx.connection_id = Some(conn_id);
        ctx
    }

    fn make_lww_put_with_value(
        ctx: OperationContext,
        map_name: &str,
        value: rmpv::Value,
    ) -> Operation {
        let record = topgun_core::LWWRecord {
            value: Some(value),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("schema-op".to_string()),
                    map_name: map_name.to_string(),
                    key: "key-1".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        }
    }

    /// AC3: PUT with valid data to schema-registered map succeeds.
    #[tokio::test]
    async fn schema_valid_put_succeeds() {
        let (svc, _registry, conn_id) = make_schema_service().await;
        // Map with required "name" field — provide it as a Map value.
        let value = rmpv::Value::Map(vec![(
            rmpv::Value::String("name".into()),
            rmpv::Value::String("Alice".into()),
        )]);
        let op = make_lww_put_with_value(make_ctx_with_connection(conn_id), "typed-map", value);
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Ok(OperationResponse::Message(_))),
            "expected OpAck for valid data, got {result:?}"
        );
    }

    /// AC3: PUT with invalid data (missing required field) returns SchemaInvalid.
    #[tokio::test]
    async fn schema_invalid_put_rejected() {
        let (svc, _registry, conn_id) = make_schema_service().await;
        // Send an empty map — missing required "name" field.
        let value = rmpv::Value::Map(vec![]);
        let op = make_lww_put_with_value(make_ctx_with_connection(conn_id), "typed-map", value);
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Err(OperationError::SchemaInvalid { .. })),
            "expected SchemaInvalid for missing required field, got {result:?}"
        );
    }

    /// AC5: PUT to map with no registered schema passes through (optional mode).
    #[tokio::test]
    async fn schema_no_schema_registered_passes_through() {
        let (svc, _registry, conn_id) = make_schema_service().await;
        // "untyped-map" has no registered schema — any value is valid.
        let value = rmpv::Value::String("anything".into());
        let op = make_lww_put_with_value(make_ctx_with_connection(conn_id), "untyped-map", value);
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Ok(OperationResponse::Message(_))),
            "expected OpAck for unschema'd map, got {result:?}"
        );
    }

    /// AC7: REMOVE (tombstone) bypasses schema validation.
    #[tokio::test]
    async fn schema_remove_tombstone_bypasses_validation() {
        let (svc, _registry, conn_id) = make_schema_service().await;
        let op = Operation::ClientOp {
            ctx: make_ctx_with_connection(conn_id),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("remove-op".to_string()),
                    map_name: "typed-map".to_string(),
                    key: "key-1".to_string(),
                    record: Some(None), // tombstone REMOVE
                    ..Default::default()
                },
            },
        };
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Ok(_)),
            "expected Ok for REMOVE op bypassing schema, got {result:?}"
        );
    }

    /// AC7: REMOVE via op_type bypasses schema validation.
    #[tokio::test]
    async fn schema_remove_via_op_type_bypasses_validation() {
        let (svc, _registry, conn_id) = make_schema_service().await;
        let op = Operation::ClientOp {
            ctx: make_ctx_with_connection(conn_id),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("remove-op-2".to_string()),
                    map_name: "typed-map".to_string(),
                    key: "key-1".to_string(),
                    op_type: Some("REMOVE".to_string()),
                    ..Default::default()
                },
            },
        };
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Ok(_)),
            "expected Ok for op_type=REMOVE bypassing schema, got {result:?}"
        );
    }

    /// AC8: internal call (no connection_id) bypasses schema validation.
    #[tokio::test]
    async fn schema_internal_call_bypasses_validation() {
        let (svc, _registry, _conn_id) = make_schema_service().await;
        // No connection_id = internal/system call — validation is skipped.
        let ctx = make_ctx(); // connection_id is None
        let value = rmpv::Value::Map(vec![]); // would fail schema (missing "name")
        let op = make_lww_put_with_value(ctx, "typed-map", value);
        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Ok(_)),
            "expected Ok for internal call bypassing schema, got {result:?}"
        );
    }

    /// AC6: OpBatch with one invalid op rejects the entire batch atomically.
    #[tokio::test]
    async fn schema_op_batch_atomic_rejection_on_schema_failure() {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let schema_svc = Arc::new(SchemaService::new());
        schema_svc
            .register_schema("typed-map", make_required_string_schema())
            .await
            .unwrap();
        let hlc = Arc::new(Mutex::new(HLC::new(
            "server-node".to_string(),
            Box::new(SystemClock),
        )));
        let config = SecurityConfig {
            require_auth: false,
            ..SecurityConfig::default()
        };
        let validator = Arc::new(WriteAdmission::new(Arc::new(config), hlc));
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&registry),
            validator,
            query_registry,
            Arc::clone(&schema_svc) as Arc<dyn crate::traits::SchemaProvider>,
        ));

        let conn_config = crate::network::config::ConnectionConfig::default();
        let (handle, _rx) = registry.register(ConnectionKind::Client, &conn_config);
        let mut ctx = make_ctx();
        ctx.connection_id = Some(handle.id);

        // valid map with schema-conforming data.
        let valid_value = rmpv::Value::Map(vec![(
            rmpv::Value::String("name".into()),
            rmpv::Value::String("Alice".into()),
        )]);
        // invalid: missing required "name" field.
        let invalid_value = rmpv::Value::Map(vec![]);

        let ops = vec![
            topgun_core::messages::base::ClientOp {
                id: Some("op-1".to_string()),
                map_name: "typed-map".to_string(),
                key: "key-1".to_string(),
                record: Some(Some(topgun_core::LWWRecord {
                    value: Some(valid_value),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                })),
                ..Default::default()
            },
            topgun_core::messages::base::ClientOp {
                id: Some("op-2".to_string()),
                map_name: "typed-map".to_string(),
                key: "key-2".to_string(),
                record: Some(Some(topgun_core::LWWRecord {
                    value: Some(invalid_value),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                })),
                ..Default::default()
            },
        ];

        let op = Operation::OpBatch {
            ctx,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops,
                    ..Default::default()
                },
            },
        };

        let result = svc.oneshot(op).await;
        assert!(
            matches!(result, Err(OperationError::SchemaInvalid { .. })),
            "expected SchemaInvalid for batch with one invalid op, got {result:?}"
        );
    }

    /// AC3: SchemaInvalid error has correct map_name and non-empty errors.
    #[tokio::test]
    async fn schema_invalid_error_contains_field_details() {
        let (svc, _registry, conn_id) = make_schema_service().await;
        let value = rmpv::Value::Map(vec![]);
        let op = make_lww_put_with_value(make_ctx_with_connection(conn_id), "typed-map", value);
        let result = svc.oneshot(op).await;
        match result {
            Err(OperationError::SchemaInvalid { map_name, errors }) => {
                assert_eq!(map_name, "typed-map");
                assert!(!errors.is_empty(), "expected at least one error message");
            }
            other => panic!("expected SchemaInvalid, got {other:?}"),
        }
    }

    fn make_lww_put_with_map_value(
        ctx: OperationContext,
        map_name: &str,
        key: &str,
        value: rmpv::Value,
    ) -> Operation {
        let record = topgun_core::LWWRecord {
            value: Some(value),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-1".to_string()),
                    map_name: map_name.to_string(),
                    key: key.to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        }
    }

    fn make_rmpv_map(pairs: Vec<(&str, rmpv::Value)>) -> rmpv::Value {
        rmpv::Value::Map(
            pairs
                .into_iter()
                .map(|(k, v)| (rmpv::Value::String(k.into()), v))
                .collect(),
        )
    }

    // ---------------------------------------------------------------------------
    // Live-query delivery: the writer's own echo and projection
    // ---------------------------------------------------------------------------

    /// Helper: the decoded frames on a connection receiver, once the fan-out
    /// lanes have delivered every write applied before.
    async fn drain_frames(
        query_registry: &QueryRegistry,
        rx: &mut tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
    ) -> Vec<topgun_core::messages::Message> {
        query_registry.fence_lanes().await;
        let mut frames = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Some(bytes) = msg.payload() {
                frames.push(rmp_serde::from_slice(bytes).expect("a frame decodes"));
            }
        }
        frames
    }

    /// The `(change_type, key, value)` of each `QUERY_UPDATE` among `frames`.
    fn query_updates(
        frames: &[topgun_core::messages::Message],
    ) -> Vec<(
        topgun_core::messages::base::ChangeEventType,
        String,
        rmpv::Value,
    )> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                topgun_core::messages::Message::QueryUpdate { payload } => Some((
                    payload.change_type.clone(),
                    payload.key.clone(),
                    payload.value.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    fn server_events(frames: &[topgun_core::messages::Message]) -> usize {
        frames
            .iter()
            .filter(|frame| matches!(frame, topgun_core::messages::Message::ServerEvent { .. }))
            .count()
    }

    /// A subscribed writer is sent the `QUERY_UPDATE` of its own write, under
    /// its own projection, and no `SERVER_EVENT` of it; another subscriber
    /// gets both, under its projection (TG-LIVE-001).
    #[tokio::test]
    async fn deliver_mutation_echoes_the_writer_and_projects() {
        let (svc, conn_registry, query_registry) = make_broadcast_test_setup();
        let config = crate::network::config::ConnectionConfig::default();

        let (writer_handle, mut writer_rx) =
            conn_registry.register(ConnectionKind::Client, &config);
        let (sub_handle, mut sub_rx) = conn_registry.register(ConnectionKind::Client, &config);

        for (query_id, connection_id, field) in [
            ("q-writer", writer_handle.id, "age"),
            ("q-proj", sub_handle.id, "name"),
        ] {
            query_registry.register(QuerySubscription {
                query_id: query_id.to_string(),
                connection_id,
                map_name: "users".to_string(),
                query: Query {
                    predicate: None,
                    r#where: None,
                    sort: None,
                    limit: None,
                    cursor: None,
                    group_by: None,
                    aggregations: None,
                },
                live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
                fields: Some(vec![field.to_string()]),
                delta_buffer: Arc::new(DeltaBuffer::new(64)),
            });
        }

        let value = make_rmpv_map(vec![
            ("name", rmpv::Value::String("Alice".into())),
            ("age", rmpv::Value::Integer(30.into())),
        ]);
        let mut ctx = make_ctx();
        ctx.connection_id = Some(writer_handle.id);
        ctx.partition_id = Some(0);
        let op = make_lww_put_with_map_value(ctx, "users", "user-1", value);
        let OperationResponse::Message(ack) = svc.oneshot(op).await.unwrap() else {
            panic!("a client op answers with its OP_ACK");
        };
        let topgun_core::messages::Message::OpAck(ack) = *ack else {
            panic!("an OP_ACK");
        };
        let acked = ack.payload.stamps.expect("a minted stamp").remove(0);
        // The delta's stamp is the record's minted timestamp, the one the ack
        // carries (TG-LWW-002).
        let stamps = |frames: &[topgun_core::messages::Message]| -> Vec<_> {
            frames
                .iter()
                .filter_map(|frame| match frame {
                    topgun_core::messages::Message::QueryUpdate { payload } => Some(
                        payload
                            .stamp
                            .as_ref()
                            .map(|ts| (ts.millis, ts.counter, ts.node_id.clone())),
                    ),
                    _ => None,
                })
                .collect()
        };
        let stamped = [Some((acked.millis, acked.counter, acked.node_id.clone()))];

        let enter = topgun_core::messages::base::ChangeEventType::ENTER;
        let writer_frames = drain_frames(&query_registry, &mut writer_rx).await;
        assert_eq!(
            query_updates(&writer_frames),
            [(
                enter.clone(),
                "user-1".to_string(),
                make_rmpv_map(vec![("age", rmpv::Value::Integer(30.into()))]),
            )],
            "the writer gets its own projected QUERY_UPDATE: {writer_frames:?}"
        );
        assert_eq!(
            server_events(&writer_frames),
            0,
            "the writer gets no SERVER_EVENT of its own write: {writer_frames:?}"
        );
        assert_eq!(
            stamps(&writer_frames),
            stamped,
            "the writer's delta is stamped"
        );

        let sub_frames = drain_frames(&query_registry, &mut sub_rx).await;
        assert_eq!(
            query_updates(&sub_frames),
            [(
                enter,
                "user-1".to_string(),
                make_rmpv_map(vec![("name", rmpv::Value::String("Alice".into()))]),
            )],
            "the other subscriber gets its projected QUERY_UPDATE: {sub_frames:?}"
        );
        assert_eq!(
            server_events(&sub_frames),
            1,
            "the other subscriber gets the SERVER_EVENT: {sub_frames:?}"
        );
        assert_eq!(
            stamps(&sub_frames),
            stamped,
            "the other subscriber's delta is stamped"
        );
    }

    // -- achieved_level reporting --

    #[tokio::test]
    async fn single_op_ack_reports_applied_level() {
        let svc = make_service();
        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("Alice".into())),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let op = Operation::ClientOp {
            ctx: make_ctx(),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("op-ack-level".to_string()),
                    map_name: "users".to_string(),
                    key: "user-1".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => match *msg {
                Message::OpAck(ack) => {
                    assert_eq!(
                        ack.payload.achieved_level,
                        Some(WriteConcern::APPLIED),
                        "single-op ack must report APPLIED after successful CRDT merge"
                    );
                }
                other => panic!("expected OpAck, got {other:?}"),
            },
            other => panic!("expected Message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn op_batch_ack_reports_applied_level() {
        let svc = make_service();
        let ops = vec![
            topgun_core::messages::base::ClientOp {
                id: Some("batch-op-1".to_string()),
                map_name: "items".to_string(),
                key: "item-1".to_string(),
                ..Default::default()
            },
            topgun_core::messages::base::ClientOp {
                id: Some("batch-op-2".to_string()),
                map_name: "items".to_string(),
                key: "item-2".to_string(),
                ..Default::default()
            },
        ];

        let op = Operation::OpBatch {
            ctx: make_ctx(),
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops,
                    ..Default::default()
                },
            },
        };

        let resp = svc.oneshot(op).await.unwrap();
        match resp {
            OperationResponse::Message(msg) => match *msg {
                Message::OpAck(ack) => {
                    assert_eq!(
                        ack.payload.achieved_level,
                        Some(WriteConcern::APPLIED),
                        "batch ack must report APPLIED after all ops merged successfully"
                    );
                }
                other => panic!("expected OpAck, got {other:?}"),
            },
            other => panic!("expected Message, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // OR-Map data-loss regression (add-wins / remove-wins / convergence).
    //
    // These assert the FIXED behaviour at the SERVER boundary: ops flow through
    // CrdtService::apply_single_op (via oneshot) and the inbound
    // SyncService::handle_ormap_push_diff ingest path, and the stored
    // RecordValue::OrMap { records, tombstones } is read back and compared.
    // The earlier audit repro demonstrated OR_REMOVE of one tag destroying every
    // concurrent value under the key; the inverted forms below lock in survival.
    // -----------------------------------------------------------------------

    use topgun_core::hash_to_partition;

    /// Builds a CRDT op context routed to the key's hash partition so the single
    /// ClientOp path (which honours `ctx.partition_id`) and the SyncService
    /// push-diff path (which uses `hash_to_partition(key)`) land on the same store.
    fn make_ctx_for_key(key: &str) -> OperationContext {
        let mut ctx = make_ctx();
        ctx.partition_id = Some(hash_to_partition(key));
        ctx
    }

    fn or_add_op(map: &str, key: &str, value: &str, tag: &str) -> Operation {
        let or_rec = topgun_core::ORMapRecord {
            value: rmpv::Value::String(value.into()),
            timestamp: make_timestamp(),
            tag: tag.to_string(),
            ttl_ms: None,
        };
        Operation::ClientOp {
            // connection_id = None -> tags used as-is, no sanitize/regeneration.
            ctx: make_ctx_for_key(key),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some(format!("add-{tag}")),
                    map_name: map.to_string(),
                    key: key.to_string(),
                    or_record: Some(Some(or_rec)),
                    ..Default::default()
                },
            },
        }
    }

    fn or_remove_op(map: &str, key: &str, tag: &str) -> Operation {
        Operation::ClientOp {
            ctx: make_ctx_for_key(key),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some(format!("rm-{tag}")),
                    map_name: map.to_string(),
                    key: key.to_string(),
                    or_tag: Some(Some(tag.to_string())),
                    ..Default::default()
                },
            },
        }
    }

    fn make_service_with_factory() -> (Arc<CrdtService>, Arc<RecordStoreFactory>) {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            registry,
            make_validator(),
            query_registry,
            Arc::new(SchemaService::new()),
        ));
        (svc, factory)
    }

    fn make_service_with_frontier() -> (
        Arc<CrdtService>,
        Arc<RecordStoreFactory>,
        Arc<TombstoneFrontier>,
    ) {
        make_service_with_frontier_and_store(Arc::new(NullDataStore), Vec::new())
    }

    /// Same wiring as [`make_service_with_frontier`], with the backing datastore
    /// and the store observers supplied by the caller.
    ///
    /// A separate constructor rather than a changed signature on the existing
    /// fixtures: the `NullDataStore`-backed tests must keep running against
    /// byte-identical wiring, so a test that needs a real (failable, retaining)
    /// backend cannot perturb them.
    fn make_service_with_frontier_and_store(
        data_store: Arc<dyn MapDataStore>,
        observers: Vec<Arc<dyn MutationObserver>>,
    ) -> (
        Arc<CrdtService>,
        Arc<RecordStoreFactory>,
        Arc<TombstoneFrontier>,
    ) {
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            data_store,
            observers,
        ));
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1); // one epoch per stamped tombstone
        let svc = Arc::new(
            CrdtService::new(
                Arc::clone(&factory),
                registry,
                make_validator(),
                query_registry,
                Arc::new(SchemaService::new()),
            )
            .with_frontier(Arc::clone(&frontier)),
        );
        (svc, factory, frontier)
    }

    /// AC4 (OR write path): the `OR_REMOVE` write path is wired to the wholesale
    /// epoch-drop prune as a TRIGGER — the op wakes the prune task and drains
    /// nothing on its own timeline. With an injected durability watermark and the
    /// low-water-mark STRICTLY past the epoch, the pass the trigger asks for then
    /// drops that epoch's tombstone from storage; a not-strictly-past epoch
    /// survives. This frontier has no store, so its durability watermark stays 0 until
    /// the test sets it.
    #[tokio::test]
    async fn ac4_prune_wired_into_or_write_path() {
        let (svc, factory, frontier) = make_service_with_frontier();

        // Add + remove T1 on k1 -> epoch 1; T2 on k2 -> epoch 2. Both stored.
        for (key, val, tag) in [("k1", "v1", "T1"), ("k2", "v2", "T2")] {
            Arc::clone(&svc)
                .oneshot(or_add_op("m", key, val, tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", key, tag))
                .await
                .unwrap();
        }
        let (_, tombs) = read_or_map(&factory, "m", "k1").await;
        assert!(
            tombs.contains(&"T1".to_string()),
            "tombstone stored after OR_REMOVE (watermark 0 -> no prune yet)"
        );
        assert_eq!(frontier.current_epoch(), 2, "epochs 1..=2 stamped");

        // Raise the LWM strictly past epoch 1 (cursor 2 > 1) and open the
        // durability watermark.
        let c: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 100);
        assert!(frontier.confirm_apply_ack(&c, 2, ConnectionId(1)).await);
        assert_eq!(frontier.low_water_mark(), 2);
        frontier.set_durable_epoch_watermark(1000);

        // Trigger via an OR_REMOVE on a THIRD key. Its own new tombstone lands in
        // epoch 3 (pinned); epoch 2 is pinned too (LWM 2 not strictly past 2);
        // epoch 1's T1 is what the pass is licensed to drop.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k3", "v3", "T3"))
            .await
            .unwrap();
        Arc::clone(&svc)
            .oneshot(or_remove_op("m", "k3", "T3"))
            .await
            .unwrap();

        // The op triggered, it did not drain: T1 is still stored on the op's own
        // timeline, and a wake permit is waiting for the task.
        let (_, untouched) = read_or_map(&factory, "m", "k1").await;
        assert!(
            untouched.contains(&"T1".to_string()),
            "the OR_REMOVE wakes the prune task and drains nothing itself"
        );
        let wake = frontier.prune_wake();
        tokio::time::timeout(std::time::Duration::from_millis(1), wake.notified())
            .await
            .expect("the OR_REMOVE must leave a wake permit pending for the prune task");

        // The pass the trigger asked for, run explicitly: this fixture spawns no
        // task, so nothing else would ever consume the permit.
        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let (_, tombs_k1) = read_or_map(&factory, "m", "k1").await;
        assert!(
            !tombs_k1.contains(&"T1".to_string()),
            "epoch-1 tombstone pruned from storage via the OR write path"
        );
        let (_, tombs_k2) = read_or_map(&factory, "m", "k2").await;
        assert!(
            tombs_k2.contains(&"T2".to_string()),
            "epoch-2 tombstone still pinned (LWM 2 not strictly past epoch 2)"
        );
    }

    /// The tombstone-bytes gauge is decremented by the REAL epoch-prune path.
    ///
    /// Reuses `ac4_prune_wired_into_or_write_path`'s eligibility recipe, but
    /// asserts on the gauge rather than on stored contents: the production
    /// `sub_tombstone_bytes` in the prune drain is otherwise reachable only
    /// through a test-local mirror, which cannot detect its removal. Running
    /// inside a private sink makes the net delta exact — three OR_REMOVE adds
    /// minus the one tag the sweep drops — so a missing decrement cannot be
    /// absorbed by ambient traffic.
    #[tokio::test]
    async fn or_prune_decrements_gauge_on_real_prune_path() {
        let (svc, factory, frontier) = make_service_with_frontier();
        let (t1, t2, t3) = ("T1", "T2", "T3");

        let ((), net_delta) = crate::storage::tombstone_gauge::with_isolated_gauge(async {
            // Add + remove T1 on k1 -> epoch 1; T2 on k2 -> epoch 2. Both stored.
            for (key, val, tag) in [("k1", "v1", t1), ("k2", "v2", t2)] {
                Arc::clone(&svc)
                    .oneshot(or_add_op("m", key, val, tag))
                    .await
                    .unwrap();
                Arc::clone(&svc)
                    .oneshot(or_remove_op("m", key, tag))
                    .await
                    .unwrap();
            }
            assert_eq!(frontier.current_epoch(), 2, "epochs 1..=2 stamped");

            // Raise the LWM strictly past epoch 1 (cursor 2 > 1) and open the
            // durability watermark. Both are injected, so exactly which epoch is
            // eligible is deterministic — no wall clock, no background sweeper.
            let c: String = "a5:alice|dev-1".into();
            frontier.set_delivered(ConnectionId(1), 100);
            assert!(frontier.confirm_apply_ack(&c, 2, ConnectionId(1)).await);
            assert_eq!(frontier.low_water_mark(), 2);
            frontier.set_durable_epoch_watermark(1000);

            // Trigger via an OR_REMOVE on a THIRD key: epoch 3 (its own) and
            // epoch 2 stay pinned, epoch 1's T1 is what the pass may drop.
            Arc::clone(&svc)
                .oneshot(or_add_op("m", "k3", "v3", t3))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", "k3", t3))
                .await
                .unwrap();

            // The pass the trigger asked for, run explicitly inside the isolated
            // gauge scope so its decrement lands in the measured delta. This is
            // the same function the spawned task runs, which is what keeps this a
            // `TG-OR-004` enforcing test of the real prune path.
            prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

            // Pin the drop the decrement accounts for. Without this, a gauge
            // delta alone could also be produced by a prune that never ran plus
            // miscounted adds; pairing the two makes a failure attributable.
            let (_, tombs_k1) = read_or_map(&factory, "m", "k1").await;
            assert!(
                !tombs_k1.contains(&t1.to_string()),
                "epoch-1 tombstone pruned from storage via the OR write path"
            );
            let (_, tombs_k2) = read_or_map(&factory, "m", "k2").await;
            assert!(
                tombs_k2.contains(&t2.to_string()),
                "epoch-2 tombstone still pinned (LWM 2 not strictly past epoch 2)"
            );
        })
        .await;

        // Derived from the tag lengths rather than hard-coded, so renaming a tag
        // cannot silently invalidate the expectation.
        let expected = (t1.len() + t2.len() + t3.len() - t1.len()) as u64;
        assert_eq!(
            net_delta, expected,
            "three OR_REMOVE charges minus the single epoch-1 tag the prune drops"
        );
    }

    // -----------------------------------------------------------------------
    // The residency ledger's independent per-epoch byte oracle — the
    // service-composition arm: a real `OR_REMOVE` through the full write path
    // threads `tag.len()` into the frontier's own conservation counters,
    // independently of the pre-existing tombstone-bytes gauge at `:696`.
    // -----------------------------------------------------------------------

    /// A real `OR_REMOVE`, applied through the full service composition, feeds
    /// `stamped_bytes_total` with EXACTLY `tag.len()` — computed independently of
    /// `add_tombstone_bytes(tag.len() as u64)` (the pre-existing, unrelated
    /// tombstone-bytes gauge this contract must not touch, R2.4(b)). O-0's
    /// conservation identity holds over the resulting snapshot.
    #[tokio::test]
    async fn or_remove_threads_the_independent_byte_oracle_through_the_service_composition() {
        let (svc, _factory, frontier) = make_service_with_frontier();
        let (t1, t2) = ("TAG-ONE", "TAG-TWO-LONGER");

        for (key, val, tag) in [("k1", "v1", t1), ("k2", "v2", t2)] {
            Arc::clone(&svc)
                .oneshot(or_add_op("m", key, val, tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", key, tag))
                .await
                .unwrap();
        }

        let snapshot = frontier.index_conservation_snapshot();
        let expected_bytes = (t1.len() + t2.len()) as u64;
        assert_eq!(
            snapshot.stamped_bytes_total, expected_bytes,
            "the per-epoch byte oracle must equal the tag lengths exactly, independent \
             of the tombstone-bytes gauge's own tag.len() computation at the OR_REMOVE site"
        );
        assert_eq!(
            snapshot.stamped_refs_total, 2,
            "one stamped ref per OR_REMOVE"
        );
        // O-0's identity: nothing has drained or rebuilt yet, so the whole stamped
        // total is still resident.
        assert_eq!(
            snapshot.stamped_refs_total + snapshot.restored_refs_total
                - snapshot.drained_refs_total
                - snapshot.rebuild_cleared_refs_total,
            snapshot.indexed_refs,
            "O-0 must hold over the service-composition path too, got {snapshot:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Tier-1 deterministic discrimination -- the service-composition arm
    // (R7.1/R7.1a): `prune_epoch_tombstones`, driven through the FULL
    // `CrdtService` + `RecordStoreFactory` + `KeyWriterRegistry` write path,
    // reaches the same frozen-walk class the `FrontierState` arm reaches
    // synthetically in `tombstone_frontier_impl.rs` -- class (d)
    // DRAINED-HEALTHY -- but here every conjunct (`entered_index`, licensing,
    // fencing, the actual storage drop) is produced by real writes through the
    // real service, not constructed by hand at the frontier boundary.
    // -----------------------------------------------------------------------

    /// A real `OR_ADD` + `OR_REMOVE` through the full service composition,
    /// followed by the real `prune_epoch_tombstones` entry point (not
    /// `FrontierState::drain_prunable` called directly): the epoch is
    /// licensed and fenced, THEN actually taken by the real prune sweep, and
    /// the tag is durably gone from storage afterward -- exactly class (d)
    /// DRAINED-HEALTHY's definition (R3.3), reached here through the real
    /// write path the `FrontierState` arm's dry-run leg cannot exercise.
    #[tokio::test]
    async fn service_composition_arm_reaches_drained_healthy_through_the_real_write_path() {
        let (svc, factory, frontier) = make_service_with_frontier();

        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k1", "v1", "TAGSC1"))
            .await
            .unwrap();
        Arc::clone(&svc)
            .oneshot(or_remove_op("m", "k1", "TAGSC1"))
            .await
            .unwrap();
        // A second stamp rolls the clock past epoch 1 and fires its entry row
        // (R2.3a) -- the same rollover mechanism the `FrontierState` arm
        // exercises, reached here through the real write path instead.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k2", "v2", "TAGSC2"))
            .await
            .unwrap();
        Arc::clone(&svc)
            .oneshot(or_remove_op("m", "k2", "TAGSC2"))
            .await
            .unwrap();

        open_prune_gates_past_epoch_one(&frontier).await;
        // One more stamp advances op_seq strictly past the licensing instant
        // (the residency interval is half-open, `[entered_at_op_seq,
        // exited_at_op_seq)`, R3.2), so the triple-overlap window is a
        // genuinely non-empty interval rather than a zero-width boundary case.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k3", "v3", "TAGSC3"))
            .await
            .unwrap();

        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let snapshot = frontier.index_conservation_snapshot();
        assert_eq!(
            snapshot.drained_refs_total, 1,
            "epoch 1 (TAGSC1) is the only licensed-and-fenced epoch"
        );
        assert_eq!(
            snapshot.stamped_refs_total + snapshot.restored_refs_total
                - snapshot.drained_refs_total
                - snapshot.rebuild_cleared_refs_total,
            snapshot.indexed_refs,
            "O-0 must hold over the service-composition drain path too, got {snapshot:?}"
        );

        // The DrainedByPrune disposition is not just a counter: the tag is
        // durably gone from storage, which is what distinguishes a real
        // class-(d) drain from a synthetic one asserted only at the frontier.
        let (_, tombs) = read_or_map(&factory, "m", "k1").await;
        assert!(
            !tombs.contains(&"TAGSC1".to_string()),
            "the real write path must have durably dropped the drained tag"
        );
    }

    // -----------------------------------------------------------------------
    // Where the tombstone-byte counters fire, and what the prune does with the
    // two dispositions a bare `Ok(false)` conflates
    // -----------------------------------------------------------------------

    /// A retaining `MapDataStore` whose writes can be ARMED to fail for named
    /// keys AFTER a test has already seeded through it.
    ///
    /// Arm-ability — not retention — is what makes the counter-position tests
    /// reachable at all. An `OR_REMOVE` propagates its write error before the
    /// tombstone is epoch-stamped, so a store that failed from the start would
    /// leave the frontier index empty and the prune sweep with nothing to drain:
    /// there would be no tombstone in existence to assert anything about. Seeding
    /// un-armed lands the resident record, its durable counterpart and the
    /// frontier ref; arming then fails exactly the write under test.
    ///
    /// Retention is defensive rather than load-bearing: it lets a test compare
    /// what stayed DURABLE against what the byte gauge claims, which is the whole
    /// reason the prune decrement sits behind a successful write (TG-OR-004).
    #[derive(Default)]
    struct ArmableStore {
        data: Mutex<HashMap<(String, String), RecordValue>>,
        reject_keys: Mutex<HashSet<String>>,
        reject_read_keys: Mutex<HashSet<String>>,
        /// Keys whose durable row `load` serves ONCE and then answers absent for,
        /// with the value still present in the backing map. `true` once served.
        absent_after_one_load: Mutex<HashMap<String, bool>>,
        /// Every `load` / `load_all` call, so a test can assert a path never
        /// reached the backend.
        loads: std::sync::atomic::AtomicUsize,
        /// Evicts an armed key during its next `load` (see [`EvictOnRehydrate`]).
        evictor: EvictOnRehydrate,
    }

    impl ArmableStore {
        /// Serve `key`'s durable row to the next `load` only, and answer absent
        /// to every later one while the row stays in the backing map: a store
        /// whose rows the record store's in-place write cannot materialize.
        fn answer_absent_after_one_load(&self, key: &str) {
            self.absent_after_one_load
                .lock()
                .insert(key.to_string(), false);
        }

        /// Fail every subsequent write to `key`. Reads keep working, so a test can
        /// still inspect what survived durably.
        fn reject_writes_to(&self, key: &str) {
            self.reject_keys.lock().insert(key.to_string());
        }

        /// Fail every subsequent rehydrating LOAD of `key`.
        ///
        /// Separate from the write arming because the prune's read failure is a
        /// different exit from its write failure, and the two must be drivable
        /// independently — arming one key for both would collapse two counters
        /// into one observation. [`ArmableStore::durable`] reads the backing map
        /// directly rather than through `load`, so a test can still inspect what
        /// survived on a read-armed key.
        fn reject_reads_to(&self, key: &str) {
            self.reject_read_keys.lock().insert(key.to_string());
        }

        fn durable(&self, map: &str, key: &str) -> Option<RecordValue> {
            self.data
                .lock()
                .get(&(map.to_string(), key.to_string()))
                .cloned()
        }

        /// Place a durable record no resident slot mirrors, so the next read of
        /// that key goes through the rehydration path.
        fn seed_durable(&self, map: &str, key: &str, value: RecordValue) {
            self.data
                .lock()
                .insert((map.to_string(), key.to_string()), value);
        }
    }

    #[async_trait]
    impl MapDataStore for ArmableStore {
        async fn add(
            &self,
            map: &str,
            key: &str,
            value: &RecordValue,
            _now: i64,
        ) -> anyhow::Result<()> {
            if self.reject_keys.lock().contains(key) {
                return Err(anyhow::anyhow!("armed write rejection for {key}"));
            }
            self.data
                .lock()
                .insert((map.to_string(), key.to_string()), value.clone());
            Ok(())
        }

        async fn add_backup(
            &self,
            _: &str,
            _: &str,
            _: &RecordValue,
            _: i64,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn remove(&self, map: &str, key: &str, _now: i64) -> anyhow::Result<()> {
            // An armed key rejects every durable write, not just `add` — otherwise a
            // path that deletes instead of writing would silently succeed against a
            // store the test believes is failing, and the assertion would pass for
            // the wrong reason.
            if self.reject_keys.lock().contains(key) {
                return Err(anyhow::anyhow!("armed write rejection for {key}"));
            }
            self.data.lock().remove(&(map.to_string(), key.to_string()));
            Ok(())
        }

        async fn remove_backup(&self, _: &str, _: &str, _: i64) -> anyhow::Result<()> {
            Ok(())
        }

        async fn load(&self, map: &str, key: &str) -> anyhow::Result<Option<RecordValue>> {
            self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.reject_read_keys.lock().contains(key) {
                return Err(anyhow::anyhow!("armed read rejection for {key}"));
            }
            self.evictor.on_load(key);
            if let Some(served) = self.absent_after_one_load.lock().get_mut(key) {
                if *served {
                    return Ok(None);
                }
                *served = true;
            }
            Ok(self
                .data
                .lock()
                .get(&(map.to_string(), key.to_string()))
                .cloned())
        }

        async fn load_all(
            &self,
            map: &str,
            keys: &[String],
        ) -> anyhow::Result<Vec<(String, RecordValue)>> {
            self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // A read-armed key fails on every read path, not just the single-key
            // one — otherwise a batched rehydration would silently succeed
            // against a store the test believes is failing.
            {
                let rejected = self.reject_read_keys.lock();
                if let Some(key) = keys.iter().find(|key| rejected.contains(*key)) {
                    return Err(anyhow::anyhow!("armed read rejection for {key}"));
                }
            }
            let guard = self.data.lock();
            Ok(keys
                .iter()
                .filter_map(|key| {
                    guard
                        .get(&(map.to_string(), key.clone()))
                        .map(|value| (key.clone(), value.clone()))
                })
                .collect())
        }

        async fn remove_all(&self, map: &str, keys: &[String]) -> anyhow::Result<()> {
            let mut guard = self.data.lock();
            for key in keys {
                guard.remove(&(map.to_string(), key.clone()));
            }
            Ok(())
        }

        async fn enumerate_leaves(
            &self,
            _: &str,
            _: bool,
            _: &mut dyn LeafSink,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn scan_values(&self, _: &str, _: bool, _: u64) -> anyhow::Result<ScanBatch> {
            Ok(ScanBatch::default())
        }

        async fn scan_values_batched(
            &self,
            _: &str,
            _: bool,
            _: ScanCursor,
            _: u64,
        ) -> anyhow::Result<ScanBatch> {
            Ok(ScanBatch::default())
        }

        fn is_loadable(&self, _: &str) -> bool {
            true
        }

        fn pending_operation_count(&self) -> u64 {
            0
        }

        async fn soft_flush(&self) -> anyhow::Result<u64> {
            Ok(0)
        }

        async fn hard_flush(&self) -> anyhow::Result<()> {
            Ok(())
        }

        /// A real (non-null) backend, so the full write-through path runs and a
        /// non-resident key is rehydrated from durable state on read.
        fn is_null(&self) -> bool {
            false
        }
    }

    /// One write as the store boundary saw it, with whatever witness rode along.
    #[derive(Debug, Clone)]
    struct WitnessObservation {
        map: String,
        key: String,
        value: RecordValue,
        witness: Option<OrDelta>,
    }

    /// Observes what actually crosses the store boundary, and can answer the
    /// demand signal either way.
    ///
    /// This is deliberately ONE type covering every configuration the assertions
    /// need — armed and unarmed, standalone and delegating. A second data-store
    /// implementation in this file would keep the file-level allow-list green
    /// while inflating the per-file site count the cascade assertion reads, so
    /// the count would stop meaning "nobody overrode this".
    ///
    /// When `inner` is set every call is forwarded to it, so the spy can sit in
    /// front of a real WAL-backed store and observe without displacing it; when
    /// it is `None` the spy is itself the backend, holding its own map.
    struct WitnessSpyStore {
        inner: Option<Arc<dyn MapDataStore>>,
        armed: bool,
        observed: Mutex<Vec<WitnessObservation>>,
        data: Mutex<HashMap<(String, String), RecordValue>>,
        /// Set, the next `add_with_witness` fails before it reaches the
        /// backend, the way a write-through refused after the engine mutation
        /// does; it is cleared by that failure.
        fail_next_write: std::sync::atomic::AtomicBool,
    }

    impl WitnessSpyStore {
        /// Standalone backend. `armed` decides the answer to the demand signal,
        /// which is the whole point of the unarmed configuration: it proves the
        /// demand gate suppresses a witness the effect gate would have produced.
        fn standalone(armed: bool) -> Self {
            Self {
                inner: None,
                armed,
                observed: Mutex::new(Vec::new()),
                data: Mutex::new(HashMap::new()),
                fail_next_write: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// In front of `inner`, forwarding every call to it.
        fn over(inner: Arc<dyn MapDataStore>, armed: bool) -> Self {
            Self {
                inner: Some(inner),
                ..Self::standalone(armed)
            }
        }

        fn observations(&self) -> Vec<WitnessObservation> {
            self.observed.lock().clone()
        }

        /// Every witness the boundary received, in arrival order.
        fn witnesses(&self) -> Vec<Option<OrDelta>> {
            self.observed
                .lock()
                .iter()
                .map(|seen| seen.witness.clone())
                .collect()
        }
    }

    #[async_trait]
    impl MapDataStore for WitnessSpyStore {
        async fn add(
            &self,
            map: &str,
            key: &str,
            value: &RecordValue,
            now: i64,
        ) -> anyhow::Result<()> {
            if let Some(inner) = &self.inner {
                return inner.add(map, key, value, now).await;
            }
            self.data
                .lock()
                .insert((map.to_string(), key.to_string()), value.clone());
            Ok(())
        }

        /// Records the pair, then persists exactly as the defaulted body would.
        ///
        /// Recording BOTH the value and the witness is what lets a caller check
        /// they describe the same mutation: a witness folded onto the pre-image
        /// has to reproduce the value that was written beside it.
        async fn add_with_witness(
            &self,
            map: &str,
            key: &str,
            src: WriteSource<'_>,
            now: i64,
            witness: Option<&OrDelta>,
        ) -> anyhow::Result<()> {
            if self
                .fail_next_write
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(anyhow::anyhow!("injected write-through failure"));
            }
            let value = src.to_value();
            self.observed.lock().push(WitnessObservation {
                map: map.to_string(),
                key: key.to_string(),
                value: value.clone(),
                witness: witness.cloned(),
            });
            if let Some(inner) = &self.inner {
                return inner.add_with_witness(map, key, src, now, witness).await;
            }
            self.add(map, key, &value, now).await
        }

        fn wants_or_witness(&self) -> bool {
            self.armed
        }

        async fn add_backup(
            &self,
            _: &str,
            _: &str,
            _: &RecordValue,
            _: i64,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn remove(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()> {
            if let Some(inner) = &self.inner {
                return inner.remove(map, key, now).await;
            }
            self.data.lock().remove(&(map.to_string(), key.to_string()));
            Ok(())
        }

        async fn remove_backup(&self, _: &str, _: &str, _: i64) -> anyhow::Result<()> {
            Ok(())
        }

        async fn load(&self, map: &str, key: &str) -> anyhow::Result<Option<RecordValue>> {
            if let Some(inner) = &self.inner {
                return inner.load(map, key).await;
            }
            Ok(self
                .data
                .lock()
                .get(&(map.to_string(), key.to_string()))
                .cloned())
        }

        async fn load_all(
            &self,
            map: &str,
            keys: &[String],
        ) -> anyhow::Result<Vec<(String, RecordValue)>> {
            if let Some(inner) = &self.inner {
                return inner.load_all(map, keys).await;
            }
            let guard = self.data.lock();
            Ok(keys
                .iter()
                .filter_map(|key| {
                    guard
                        .get(&(map.to_string(), key.clone()))
                        .map(|value| (key.clone(), value.clone()))
                })
                .collect())
        }

        async fn remove_all(&self, map: &str, keys: &[String]) -> anyhow::Result<()> {
            if let Some(inner) = &self.inner {
                return inner.remove_all(map, keys).await;
            }
            let mut guard = self.data.lock();
            for key in keys {
                guard.remove(&(map.to_string(), key.clone()));
            }
            Ok(())
        }

        async fn enumerate_leaves(
            &self,
            _: &str,
            _: bool,
            _: &mut dyn LeafSink,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn scan_values(&self, _: &str, _: bool, _: u64) -> anyhow::Result<ScanBatch> {
            Ok(ScanBatch::default())
        }

        async fn scan_values_batched(
            &self,
            _: &str,
            _: bool,
            _: ScanCursor,
            _: u64,
        ) -> anyhow::Result<ScanBatch> {
            Ok(ScanBatch::default())
        }

        fn is_loadable(&self, _: &str) -> bool {
            true
        }

        fn pending_operation_count(&self) -> u64 {
            self.inner
                .as_ref()
                .map_or(0, |inner| inner.pending_operation_count())
        }

        async fn soft_flush(&self) -> anyhow::Result<u64> {
            match &self.inner {
                Some(inner) => inner.soft_flush().await,
                None => Ok(0),
            }
        }

        async fn hard_flush(&self) -> anyhow::Result<()> {
            match &self.inner {
                Some(inner) => inner.hard_flush().await,
                None => Ok(()),
            }
        }

        /// A real (non-null) backend, so the full write-through path runs.
        fn is_null(&self) -> bool {
            false
        }
    }

    /// An order-insensitive view of an OR slot, for comparing a folded witness
    /// against the value that was written beside it.
    ///
    /// Deliberately local rather than reusing the delta-fold equivalence oracle
    /// defined earlier in this file: that oracle's own contract states the
    /// differential recovery test is its first consumer, so consuming it here
    /// would make that contract false.
    fn canonical_or_slot(value: &RecordValue) -> (Vec<(String, String)>, Vec<String>) {
        match value {
            RecordValue::OrMap {
                records,
                tombstones,
            } => {
                let mut live: Vec<(String, String)> = records
                    .iter()
                    .map(|entry| (entry.tag.clone(), format!("{:?}", entry.value)))
                    .collect();
                live.sort();
                let mut dead = tombstones.clone();
                dead.sort();
                (live, dead)
            }
            other => (vec![(String::new(), format!("{other:?}"))], Vec::new()),
        }
    }

    fn empty_or_slot() -> RecordValue {
        RecordValue::OrMap {
            records: Vec::new(),
            tombstones: Vec::new(),
        }
    }

    /// Drive at least one EFFECTIVE mutation of each kind — an accepted add, a
    /// genuinely-new tombstone, and a prune that drops a tag — through the real
    /// service over the given spy, and confirm each really took effect.
    ///
    /// Two keys rather than one because the epoch gate only opens once the
    /// low-water mark has moved past the first epoch, and this fixture stamps one
    /// epoch per tombstone.
    ///
    /// Shared so both callers below assert over the SAME effect cases: one proves
    /// the demand gate suppresses every one of them, the other proves the
    /// witnesses they produce describe the writes they rode with.
    async fn drive_effective_or_mutations_of_every_kind(spy: &Arc<WitnessSpyStore>) {
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(spy) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        for (key, value, tag) in [("k1", "v1", "T1"), ("k2", "v2", "T2")] {
            Arc::clone(&svc)
                .oneshot(or_add_op("m", key, value, tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", key, tag))
                .await
                .unwrap();

            // The add was accepted and the remove stamped a NEW tombstone, or
            // two of the three effect kinds never happened here.
            let mid = spy.load("m", key).await.unwrap();
            assert!(
                matches!(&mid, Some(RecordValue::OrMap { tombstones, .. })
                         if tombstones.contains(&tag.to_string())),
                "precondition: the remove must have stamped a new tombstone, got {mid:?}"
            );
        }

        open_prune_gates_past_epoch_one(&frontier).await;
        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        // At least one prune dropped a tag, or the third effect kind is a
        // no-effect op wearing an effective op's name.
        let mut pruned_any = false;
        for (key, tag) in [("k1", "T1"), ("k2", "T2")] {
            let after = spy.load("m", key).await.unwrap();
            if matches!(&after, Some(RecordValue::OrMap { tombstones, .. })
                        if !tombstones.contains(&tag.to_string()))
            {
                pruned_any = true;
            }
        }
        assert!(
            pruned_any,
            "precondition: the sweep must have dropped at least one tombstone"
        );
    }

    /// With no consumer armed, the boundary receives NO witness -- not even for
    /// the three mutations that did take effect.
    ///
    /// This is what separates the demand gate from the effect gate
    /// behaviourally: on these three inputs the effect gate alone would have
    /// produced a witness every time, so neither gate can be deleted while the
    /// other silently absorbs its job.
    #[tokio::test]
    async fn an_unarmed_consumer_receives_no_witness_even_for_effective_mutations() {
        let spy = Arc::new(WitnessSpyStore::standalone(false));
        drive_effective_or_mutations_of_every_kind(&spy).await;

        let witnesses = spy.witnesses();
        assert!(
            witnesses.len() >= 3,
            "the boundary must have seen at least the effective writes, saw {}",
            witnesses.len()
        );
        assert!(
            witnesses.iter().all(Option::is_none),
            "an unarmed consumer must receive no witness at all, got {witnesses:?}"
        );
    }

    /// The witness and the value handed to the boundary describe the SAME
    /// mutation.
    ///
    /// Asserted by folding each witness onto the previous value written for that
    /// key and requiring the result to equal the value it arrived with. A witness
    /// that described a different op -- or the same op on a different value --
    /// would not reproduce it.
    #[tokio::test]
    async fn a_witness_folds_onto_the_pre_image_to_give_the_value_it_rode_with() {
        let spy = Arc::new(WitnessSpyStore::standalone(true));
        drive_effective_or_mutations_of_every_kind(&spy).await;

        let seen = spy.observations();
        let mut pre_image: HashMap<(String, String), RecordValue> = HashMap::new();
        let (mut adds, mut removes, mut prunes) = (0usize, 0usize, 0usize);
        for observation in &seen {
            let slot = (observation.map.clone(), observation.key.clone());
            if let Some(delta) = observation.witness.clone() {
                match &delta {
                    OrDelta::Add { .. } => adds += 1,
                    OrDelta::Remove { .. } => removes += 1,
                    OrDelta::Prune { .. } => prunes += 1,
                }
                let mut base = pre_image.get(&slot).cloned().unwrap_or_else(empty_or_slot);
                apply_or_delta(delta, &mut base);
                assert_eq!(
                    canonical_or_slot(&base),
                    canonical_or_slot(&observation.value),
                    "the witness for {slot:?} did not reproduce the value it rode with"
                );
            }
            pre_image.insert(slot, observation.value.clone());
        }
        // All three kinds must be represented, or a kind whose witness is never
        // produced would pass this vacuously.
        assert!(
            adds > 0 && removes > 0 && prunes > 0,
            "every effect kind must have produced a witness to fold; \
             adds={adds} removes={removes} prunes={prunes}"
        );
    }

    /// A witness exists if and only if the mutation actually took effect.
    ///
    /// The two no-effect rows here are the ones that matter: both still owe a
    /// durable write — the closures re-persist the slot unconditionally, exactly
    /// as they did before this seam — so both DO reach the store boundary. What
    /// they must not carry is a witness. Recording a mutation that did not happen
    /// is how a replay would resurrect a suppressed add.
    #[tokio::test]
    async fn only_an_effective_add_or_remove_carries_a_witness() {
        let spy = Arc::new(WitnessSpyStore::standalone(true));
        let (svc, _factory, _frontier) = make_service_with_frontier_and_store(
            Arc::clone(&spy) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        for op in [
            or_add_op("m", "k1", "v1", "T1"), // effect: inserted
            or_remove_op("m", "k1", "T1"),    // effect: new tombstone
            or_add_op("m", "k1", "v1", "T1"), // NO effect: remove-wins suppressed
            or_remove_op("m", "k1", "T1"),    // NO effect: duplicate remove
        ] {
            Arc::clone(&svc).oneshot(op).await.unwrap();
        }

        let seen: Vec<Option<OrDelta>> = spy
            .observations()
            .into_iter()
            .filter(|obs| obs.map == "m" && obs.key == "k1")
            .map(|obs| obs.witness)
            .collect();
        assert_eq!(
            seen.len(),
            4,
            "all four ops owe a durable write, so all four must reach the boundary; saw {seen:?}"
        );

        assert!(
            matches!(&seen[0], Some(OrDelta::Add { entry }) if entry.tag == "T1"),
            "an accepted add carries its entry, got {:?}",
            seen[0]
        );
        assert!(
            matches!(&seen[1], Some(OrDelta::Remove { tag }) if tag == "T1"),
            "a genuinely-new tombstone carries its tag, got {:?}",
            seen[1]
        );
        assert!(
            seen[2].is_none(),
            "a remove-wins-suppressed add changed nothing and must carry no witness, got {:?}",
            seen[2]
        );
        assert!(
            seen[3].is_none(),
            "a duplicate remove changed nothing and must carry no witness, got {:?}",
            seen[3]
        );
    }

    /// A mutation that took no effect writes a FULL RECORD to the log, never a
    /// per-op mutation frame — and its replay therefore cannot resurrect it.
    ///
    /// Driven end to end against a REAL write-ahead log under an armed store,
    /// because the effect gate lives at the mutation point and the framing arm
    /// lives at the store boundary: only a run that crosses both can show that
    /// deleting the gate changes what reaches the disk.
    ///
    /// The frame-kind claim is written POSITIVELY, which entails the negative:
    /// the only other inhabitants of the op enum are a remove frame, the per-op
    /// mutation frame, and a test-only variant. Writing it as "is not a mutation
    /// frame" would put that variant's name in this file, and a package-wide belt
    /// admits that string only in the log's own modules and in the emitter.
    ///
    /// The resurrection question is MOOT rather than answered: a suppressed add
    /// leaves no per-op frame for a replay to fold, so replaying the window over
    /// a base that does NOT carry the suppressing tombstone still reproduces the
    /// live semantic set — asserted here as the equality of the last frame's
    /// absolute payload with the value the live path holds.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn a_no_effect_or_write_frames_a_full_record_that_cannot_resurrect_it() {
        use crate::storage::datastores::{WalBootstrap, WriteBehindConfig, WriteBehindDataStore};
        use crate::storage::wal::segment::inspect;
        use crate::storage::wal::{Wal, WalEntry, WalFsyncPolicy, WalOp, WalWriter};

        fn frames(dir: &std::path::Path) -> Vec<WalEntry> {
            let mut out: Vec<WalEntry> = inspect::frames_on_disk(dir)
                .unwrap()
                .into_iter()
                .map(|frame| frame.entry)
                .collect();
            out.sort_by_key(|e| e.sequence);
            out
        }

        let wal_dir = tempfile::tempdir().unwrap();
        // Every frame is fsynced before its write acks, so a read-back cannot
        // pass by observing an empty segment. The long delays keep the frames
        // un-applied, so watermark-driven segment reclamation cannot remove the
        // very frames under assertion.
        let inner: Arc<dyn MapDataStore> = Arc::new(
            crate::storage::map_data_store::WatermarkKeeping::new(NullDataStore),
        );
        let wal = WalWriter::open_over_store(
            wal_dir.path().to_path_buf(),
            WalFsyncPolicy::PerOp,
            Arc::clone(&inner),
        )
        .unwrap();
        let store = WriteBehindDataStore::new_with_wal(
            inner,
            WriteBehindConfig {
                write_delay_ms: 60_000,
                flush_interval_ms: 60_000,
                shutdown_timeout_ms: 5_000,
                or_delta_wal: true,
                ..WriteBehindConfig::default()
            },
            Some(WalBootstrap {
                wal: Arc::clone(&wal) as Arc<dyn Wal>,
                sequence_start: 1,
            }),
        );
        let (svc, _factory, _frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        for op in [
            or_add_op("m", "k1", "v1", "T1"), // effect: inserted
            or_remove_op("m", "k1", "T1"),    // effect: new tombstone
        ] {
            Arc::clone(&svc).oneshot(op).await.unwrap();
        }
        let effective = frames(wal_dir.path()).len();
        // Non-vacuity, both halves: the effective ops must have reached the log
        // (or the "new frames" set below is not the no-effect ops' frames), and
        // they must NOT have framed a full record — a path that stopped
        // delivering a witness would frame snapshots throughout and satisfy
        // every assertion below. Names the variant the frame must NOT be, never
        // the one it must be, so the belts still hold over this file.
        assert!(
            effective >= 2
                && frames(wal_dir.path())
                    .iter()
                    .all(|f| !matches!(f.op, WalOp::Store { .. })),
            "the two effective writes must have framed something, and never a full record; \
             saw {effective} frames"
        );

        for op in [
            or_add_op("m", "k1", "v1", "T1"), // NO effect: remove-wins suppressed
            or_remove_op("m", "k1", "T1"),    // NO effect: duplicate remove
        ] {
            Arc::clone(&svc).oneshot(op).await.unwrap();
        }

        let all = frames(wal_dir.path());
        let appended = &all[effective..];
        assert!(
            !appended.is_empty(),
            "both no-effect ops still owe a durable write, so both must have framed one"
        );
        for frame in appended {
            assert!(
                matches!(frame.op, WalOp::Store { .. }),
                "a no-effect OR write must re-persist its whole slot as a full record, \
                 got a different frame kind at sequence {}",
                frame.sequence
            );
        }

        // Replay semantics: the newest frame is an ABSOLUTE set, so folding the
        // window over a base that never saw the suppressing tombstone still lands
        // on the live value. A per-op frame for the suppressed add is what would
        // have made this untrue, and there is none to fold.
        let live = store.load("m", "k1").await.unwrap().expect("a live value");
        let replayed = match &all.last().expect("at least one frame").op {
            WalOp::Store { value, .. } => value.clone(),
            other => panic!("the newest frame must be a full record, got {other:?}"),
        };
        assert_eq!(
            format!("{replayed:?}"),
            format!("{:?}", crate::storage::wal::WalStorePayload::Record(live)),
            "replaying the window over an empty base must reproduce the live semantic \
             set -- a resurrected suppressed add would differ here"
        );
    }

    /// A replay that finds its add's entry live with an equal value changes no
    /// entry, yet re-persists the slot: when the first apply's write-through
    /// failed after the engine mutation, the entry is only in memory, and the
    /// replay is the one write certain to follow. Its full-slot frame is what
    /// recovery finds the entry in (TG-OR-009, TG-OR-003).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one scenario: a WAL-backed store, a failed first apply, the replay, recovery
    async fn a_replay_rewrites_the_slot_it_left_unchanged() {
        use crate::storage::datastores::{WalBootstrap, WriteBehindConfig, WriteBehindDataStore};
        use crate::storage::wal::segment::inspect;
        use crate::storage::wal::{Wal, WalFsyncPolicy, WalOp, WalStorePayload, WalWriter};

        const TAG: &str = "1700000000000:0:client-a";

        fn replayable_add() -> Operation {
            let mut ctx = make_ctx_for_key("k");
            ctx.caller_origin = CallerOrigin::Anonymous;
            Operation::ClientOp {
                ctx,
                payload: ClientOpMessage {
                    payload: ClientOp {
                        id: Some("add-k".to_string()),
                        map_name: "m".to_string(),
                        key: "k".to_string(),
                        or_record: Some(Some(topgun_core::ORMapRecord {
                            value: rmpv::Value::String("v".into()),
                            timestamp: make_timestamp(),
                            tag: TAG.to_string(),
                            ttl_ms: None,
                        })),
                        ..Default::default()
                    },
                },
            }
        }

        let wal_dir = tempfile::tempdir().unwrap();
        let inner: Arc<dyn MapDataStore> = Arc::new(
            crate::storage::map_data_store::WatermarkKeeping::new(NullDataStore),
        );
        let wal = WalWriter::open_over_store(
            wal_dir.path().to_path_buf(),
            WalFsyncPolicy::PerOp,
            Arc::clone(&inner),
        )
        .unwrap();
        let store = WriteBehindDataStore::new_with_wal(
            inner,
            WriteBehindConfig {
                write_delay_ms: 60_000,
                flush_interval_ms: 60_000,
                shutdown_timeout_ms: 5_000,
                or_delta_wal: true,
                ..WriteBehindConfig::default()
            },
            Some(WalBootstrap {
                wal: Arc::clone(&wal) as Arc<dyn Wal>,
                sequence_start: 1,
            }),
        );
        let spy = Arc::new(WitnessSpyStore::over(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            true,
        ));
        let (svc, factory, _frontier) = make_service_with_frontier_and_store(
            Arc::clone(&spy) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        spy.fail_next_write
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let first = Arc::clone(&svc).oneshot(replayable_add()).await;
        let in_memory_after_first = read_or_map(&factory, "m", "k").await;
        assert!(
            first.is_err() && in_memory_after_first.0 == [TAG],
            "precondition: the first apply mutates the engine and its write-through fails, so \
             it is not acknowledged; got {first:?} with the slot {in_memory_after_first:?}"
        );

        let replay = Arc::clone(&svc).oneshot(replayable_add()).await;
        assert!(replay.is_ok(), "the replay is acknowledged: {replay:?}");

        let in_memory = factory
            .get_or_create("m", hash_to_partition("k"))
            .get("k", false)
            .await
            .unwrap()
            .expect("the slot is resident")
            .value;
        let writes = spy.observations();
        assert!(
            matches!(
                writes.as_slice(),
                [write] if write.witness.is_none()
                    && canonical_or_slot(&write.value) == canonical_or_slot(&in_memory)
            ),
            "the replay must make one write-through of the slot as memory holds it, carrying \
             no witness; got {writes:?}"
        );

        let mut frames: Vec<_> = inspect::frames_on_disk(wal_dir.path())
            .unwrap()
            .into_iter()
            .map(|frame| frame.entry)
            .filter(|entry| entry.map == "m" && entry.key == "k")
            .collect();
        frames.sort_by_key(|entry| entry.sequence);
        // Every frame of the key is a whole slot (the failed first apply wrote
        // none), so recovery's view is the newest one.
        let mut recovered: Option<RecordValue> = None;
        for frame in frames {
            recovered = match frame.op {
                WalOp::Store {
                    value: WalStorePayload::Record(value),
                } => Some(value),
                WalOp::Remove => None,
                other => panic!("the replay must frame the whole slot, got {other:?}"),
            };
        }
        let recovered_tags: Vec<String> = match &recovered {
            Some(RecordValue::OrMap { records, .. }) => {
                records.iter().map(|entry| entry.tag.clone()).collect()
            }
            _ => Vec::new(),
        };
        assert_eq!(
            recovered_tags,
            [TAG],
            "recovery from the WAL frames written must find the entry the acknowledged replay \
             left in memory; recovered {recovered:?}"
        );
    }

    /// A sweep whose tag was already gone reaches the store boundary NOT AT ALL.
    ///
    /// The write-owed answer for this row is `false` — nothing was pruned and no
    /// shape changed — so the in-place seam reports "unchanged" and never performs
    /// a write-through. There is therefore no witness to inspect, and that is the
    /// contract: the absence of a witness here is the absence of a whole write.
    ///
    /// Stated as a boundary-write count rather than as "every witness is None",
    /// because over an empty observation set that phrasing is vacuously true. An
    /// earlier draft asserted exactly that and passed while proving nothing.
    #[tokio::test]
    async fn a_sweep_whose_tag_was_already_gone_writes_nothing_at_all() {
        let spy = Arc::new(WitnessSpyStore::standalone(true));
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&spy) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        // A resident record whose tombstone set does NOT hold the tag the sweep
        // will look for, so the prune closure runs and matches nothing.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k1", "v1", "T1"))
            .await
            .unwrap();
        let ghost = "GHOST";
        assert_eq!(
            frontier.stamp_tombstone("m", "k1", ghost),
            1,
            "the ghost ref sits in epoch 1"
        );
        // Advances the epoch counter so the low-water mark can sit strictly past
        // the ghost's epoch without making this one eligible too.
        assert_eq!(
            frontier.stamp_tombstone("m", "k2", "FILLER"),
            2,
            "the filler pins epoch 2"
        );
        open_prune_gates_past_epoch_one(&frontier).await;

        let before = spy.observations().len();
        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        // Non-vacuity: the sweep must actually have consumed the ghost ref, i.e.
        // the closure RAN and reported "already gone". Without this, a sweep that
        // never fired would satisfy the zero below.
        let retryable = frontier.drain_prunable_tombstones();
        assert!(
            !retryable.iter().any(|(_, r)| r.tag == ghost),
            "the sweep must have run and consumed the ghost ref, got {retryable:?}"
        );
        assert_eq!(
            spy.observations().len(),
            before,
            "a sweep that pruned nothing and changed no shape owes no durable write, \
             so it must not reach the store boundary at all"
        );
    }

    /// A shape upgrade that drops no tag DOES write, and carries no witness.
    ///
    /// This is the `pruned == 0` row where the gate is actually observable: a
    /// legacy-shaped slot is upgraded, so the write is owed and performed, and the
    /// boundary sees a real write whose witness must still be absent because
    /// nothing was pruned. The already-gone row above cannot prove this — it
    /// performs no write, so it has no witness to be wrong about.
    #[tokio::test]
    async fn a_shape_upgrade_that_prunes_nothing_writes_without_a_witness() {
        let spy = Arc::new(WitnessSpyStore::standalone(true));
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&spy) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        // Durable-only, in the pre-OrMap shape an older server wrote, holding a
        // tombstone the sweep is NOT asked to drop. Rehydrating it makes the prune
        // closure normalize the shape while pruning nothing.
        spy.add(
            "m",
            "k1",
            &RecordValue::OrTombstones {
                tags: vec!["OLD".to_string()],
            },
            0,
        )
        .await
        .unwrap();
        let ghost = "GHOST";
        assert_eq!(frontier.stamp_tombstone("m", "k1", ghost), 1);
        assert_eq!(frontier.stamp_tombstone("m", "k2", "FILLER"), 2);
        open_prune_gates_past_epoch_one(&frontier).await;

        let before = spy.observations().len();
        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let after: Vec<Option<OrDelta>> = spy
            .observations()
            .into_iter()
            .skip(before)
            .map(|obs| obs.witness)
            .collect();
        // Non-vacuity: the upgrade must have owed and performed a real write, or
        // there is no witness to be absent.
        assert!(
            !after.is_empty(),
            "the shape upgrade owes a durable write, so the boundary must have seen one"
        );
        assert!(
            after.iter().all(Option::is_none),
            "nothing was pruned, so the write must carry no witness, got {after:?}"
        );
    }

    /// A prune pass that is cancelled mid-flight must hand every ref it drained
    /// but never settled back to the index.
    ///
    /// `TG-OR-004`: the drain removes a ref from the RAM index BEFORE the pass
    /// tries to drop its tag from storage, so a pass that stops early leaves
    /// those refs named by nobody — no later sweep can retry a tag whose index
    /// entry is gone, and the tombstone bytes it names are stranded in storage
    /// for the life of the process. A held per-key writer makes the stop
    /// deterministic rather than a race: the pass can never get past `K_HELD`.
    #[allow(clippy::too_many_lines)]
    #[tokio::test]
    async fn cancelled_prune_pass_restores_every_unsettled_ref() {
        const N: usize = 4;
        const K_HELD: &str = "kheld";

        let (svc, factory, frontier) = make_service_with_frontier();

        // Epoch width is 1, so each OR_REMOVE lands its own ref in its own
        // epoch and which epochs are eligible is decided by the injected gates
        // below rather than by a clock. The gates are still shut here, so the
        // inline prune every seeding OR_REMOVE runs drains nothing.
        let mut seeded: Vec<(String, String)> = Vec::new();
        for i in 0..N {
            let key = if i == 0 {
                K_HELD.to_string()
            } else {
                format!("k{i}")
            };
            let tag = format!("T{i}");
            Arc::clone(&svc)
                .oneshot(or_add_op("m", &key, "v", &tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", &key, &tag))
                .await
                .unwrap();
            seeded.push((key, tag));
        }
        assert_eq!(
            frontier.current_epoch(),
            N as u64,
            "one stamped tombstone per seeded pair, one epoch each"
        );

        // Pins the epoch counter one past the seeded refs, so the cursor can sit
        // strictly past every seeded epoch without making a further one eligible.
        frontier.stamp_tombstone("m", "kfiller", "FILLER");

        // Both conjuncts open past the seeded epochs only: eligibility is STRICT,
        // so a cursor at N+1 licenses epochs 1..=N and leaves the filler out.
        let client: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 10_000);
        assert!(
            frontier
                .confirm_apply_ack(&client, (N + 1) as u64, ConnectionId(1))
                .await
        );
        assert_eq!(frontier.low_water_mark(), (N + 1) as u64);
        frontier.set_durable_epoch_watermark(1000);

        // The pass takes this same per-key writer per dropped tag, so holding it
        // blocks the pass forever on K_HELD and the budget below always elapses.
        let held = svc.key_writer.acquire("m", K_HELD).await;

        let (guard, sink) = capture_tracing_rows();
        let cancelled = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            prune_epoch_tombstones(&frontier, &factory, &svc.key_writer),
        )
        .await;
        assert!(
            cancelled.is_err(),
            "the pass cannot pass the held writer, so it must be cancelled"
        );
        drop(held);
        // The capture is thread-local and the rows are read off it only once the
        // guard is gone; the index assertion's own drain runs after that, since
        // the drain mutates the very index it inspects.
        drop(guard);
        let rows = sink.lock().unwrap().clone();

        // Conservation is read HERE, ahead of the inspection drain below, because that
        // drain is a measurement artifact rather than part of the property: the drain
        // decrements `indexed_refs` once per REF, while `drained_refs_total` is credited
        // once per epoch SLOT, and a ref handed back into an already-exited epoch has no
        // slot to credit. Re-draining what the cancelled pass restored therefore subtracts
        // from one side of the identity and not the other. Read after it, this would
        // measure that asymmetry instead of whether the cancelled pass conserved the index.
        let snapshot = frontier.index_conservation_snapshot();
        assert_eq!(
            snapshot.stamped_refs_total + snapshot.restored_refs_total
                - snapshot.drained_refs_total
                - snapshot.rebuild_cleared_refs_total,
            snapshot.indexed_refs,
            "O-0 must hold across a cancelled pass too, got {snapshot:?}"
        );

        let retryable = frontier.drain_prunable_tombstones();
        let mut durably_gone = 0usize;
        for (key, tag) in &seeded {
            let (_, tombs) = read_or_map(&factory, "m", key).await;
            if !tombs.contains(tag) {
                durably_gone += 1;
            }
        }

        assert!(
            retryable.iter().any(|(_, r)| r.key == K_HELD),
            "the ref the cancelled pass was blocked on must be back in the index, \
             got {retryable:?}"
        );
        // Order-independent: the drain visits epochs in hash order, so which refs
        // settled before the block is not assumed — only that every seeded ref is
        // either settled durably or still retryable.
        assert_eq!(
            retryable.len() + durably_gone,
            N,
            "every seeded ref must be accounted for, either durably dropped or \
             handed back; got {} retryable and {durably_gone} durably gone",
            retryable.len()
        );

        let pass_rows: Vec<&str> = rows
            .iter()
            .map(String::as_str)
            .filter(|l| {
                is_row(
                    l,
                    "topgun_server::tombstone_frontier::residency",
                    "prune_pass",
                )
            })
            .collect();
        assert_eq!(
            pass_rows.len(),
            1,
            "a cancelled pass still owes exactly one pass row; capture was:\n{rows:#?}"
        );

        // The settlement row carries no `kind` field, so filter on target alone.
        let settlement_rows: Vec<&str> = rows
            .iter()
            .map(String::as_str)
            .filter(|l| l.contains(" target=topgun_server::tombstone_frontier::settlement "))
            .collect();
        let mut considered_sum = 0u64;
        let mut restored_cancelled_sum = 0u64;
        for row in &settlement_rows {
            let considered = row_u64(row, "considered");
            let dropped = row_u64(row, "dropped");
            let matched_nothing = row_u64(row, "matched_nothing");
            let absent = row_u64(row, "absent");
            let restored_read_error = row_u64(row, "restored_read_error");
            let restored_evicted = row_u64(row, "restored_evicted");
            let restored_write_error = row_u64(row, "restored_write_error");
            let restored_cancelled = row_u64(row, "restored_cancelled");
            assert_eq!(
                considered,
                dropped
                    + matched_nothing
                    + absent
                    + restored_read_error
                    + restored_evicted
                    + restored_write_error
                    + restored_cancelled,
                "the per-epoch exit identity must hold on this settlement row: {row:?}"
            );
            considered_sum += considered;
            restored_cancelled_sum += restored_cancelled;
        }
        assert_eq!(
            considered_sum, N as u64,
            "every eligible ref must be considered by the cancelled pass"
        );
        assert_eq!(
            restored_cancelled_sum,
            (N - durably_gone) as u64,
            "every ref the pass did not settle must leave through the cancelled exit"
        );
        assert!(
            restored_cancelled_sum >= 1,
            "the blocked ref alone makes this exit nonempty"
        );
    }

    /// An `OR_REMOVE` carried through the PRODUCTION `TimeoutLayer` must not lose
    /// the refs a prune drained.
    ///
    /// `TG-OR-006`: a pass run on the caller's own timeline sits inside that
    /// request's timeout budget, so a per-key writer held anywhere in the drained
    /// set makes the budget elapse and the layer cancel the call mid-pass. The
    /// op's own remove is applied regardless, so the caller is told the write
    /// timed out while the server kept it — and the drained refs are gone from
    /// the index. Asking for the pass instead of running it is what keeps the op
    /// inside its budget. This is the behavioural proof on the production
    /// mechanism, not on a synthetic pass.
    #[tokio::test]
    async fn or_remove_under_the_timeout_layer_never_loses_drained_refs() {
        const K_HELD: &str = "kheld";
        const K_OP: &str = "kop";
        const BUDGET_MS: u64 = 500;
        // The op of K_OP must complete while K_HELD's writer is held, which it
        // can only do from another stripe.
        assert_ne!(
            crate::service::domain::key_writer::stripe_of("m", K_HELD),
            crate::service::domain::key_writer::stripe_of("m", K_OP),
            "precondition: K_HELD and K_OP must not share a key-writer stripe"
        );

        let (svc, factory, frontier) = make_service_with_frontier();

        // Two eligible refs, on two distinct keys, one of them the key whose
        // writer the test holds.
        for (key, tag) in [(K_HELD, "THELD"), ("kother", "TOTHER")] {
            Arc::clone(&svc)
                .oneshot(or_add_op("m", key, "v", tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", key, tag))
                .await
                .unwrap();
        }
        // The record the op under test removes from.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", K_OP, "v", "TOP"))
            .await
            .unwrap();

        // Pins the epoch counter one past the seeded refs: the low-water mark
        // cannot advance beyond the epochs that exist, so without this stamp a
        // cursor past epoch 2 would clamp back to 2 and license only epoch 1.
        frontier.stamp_tombstone("m", "kfiller", "FILLER");

        // Past the two seeded epochs only. The filler holds epoch 3 and the op's
        // own stamp lands in epoch 4, neither of which a cursor at 3 licenses, so
        // the drain sees exactly the two seeded refs.
        let client: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 10_000);
        assert!(
            frontier
                .confirm_apply_ack(&client, 3, ConnectionId(1))
                .await
        );
        assert_eq!(frontier.low_water_mark(), 3);
        frontier.set_durable_epoch_watermark(1000);

        // Built here rather than via `or_remove_op`: the budget has to be set on
        // the context BEFORE the op is constructed, and there is no `ctx_mut`.
        let mut ctx = make_ctx_for_key(K_OP);
        ctx.call_timeout_ms = BUDGET_MS;
        let op = Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("rm-TOP".to_string()),
                    map_name: "m".to_string(),
                    key: K_OP.to_string(),
                    or_tag: Some(Some("TOP".to_string())),
                    ..Default::default()
                },
            },
        };

        let held = svc.key_writer.acquire("m", K_HELD).await;
        let layered = tower::ServiceBuilder::new()
            .layer(crate::service::middleware::TimeoutLayer)
            .service(Arc::clone(&svc));
        let outcome = layered.oneshot(op).await;
        drop(held);

        // Both halves of the witness are printed BEFORE the first assertion, so
        // the applied-then-timed-out pair is readable in the failure output even
        // though the assertion that fails is the one about the returned value.
        let (_, tombs) = read_or_map(&factory, "m", K_OP).await;
        println!("witness: stored tombstones on {K_OP} = {tombs:?}");
        println!("witness: returned = {outcome:?}");

        assert!(
            outcome.is_ok(),
            "an OR_REMOVE must complete within its own budget, got {outcome:?}"
        );
        // What the op did instead of pruning: it left a wake permit. This fixture
        // spawns no task, so the permit is still pending for the assertion to
        // consume.
        let wake = frontier.prune_wake();
        tokio::time::timeout(std::time::Duration::from_millis(1), wake.notified())
            .await
            .expect("the OR_REMOVE must leave a wake permit pending for the prune task");
        let retryable = frontier.drain_prunable_tombstones();
        assert!(
            retryable.iter().any(|(_, r)| r.key == K_HELD),
            "the blocked key's ref must still be indexed after the call, got {retryable:?}"
        );
    }

    /// An `OR_REMOVE` asks for a prune pass; it never runs one.
    ///
    /// The trigger has to stay O(1) whatever the backlog, so with a large
    /// eligible set indexed and both gates open the op must drain NONE of it,
    /// leave a wake permit behind, and grow the index by exactly its own stamp.
    /// The drain counter is re-read after a yield as well: a regression that
    /// spawned a per-op pass would satisfy a single immediate read, because the
    /// spawned pass has not been polled yet. The structural limb closes the same
    /// gap from the other side — the arm names no spawn at all — and the pair is
    /// what makes "O(1)" a property of the code rather than of the wall clock.
    #[tokio::test]
    async fn or_remove_only_wakes_the_prune_task_and_drains_nothing() {
        const BACKLOG: u64 = 1_000;
        const SOURCE: &str = include_str!("crdt.rs");
        let (svc, _factory, frontier) = make_service_with_frontier();

        // The record the op under test removes from, added before the backlog so
        // its own slot is never one of the eligible refs.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "kop", "v", "TOP"))
            .await
            .unwrap();

        // Epoch width is 1, so each stamp owns an epoch: the backlog fills epochs
        // 1..=BACKLOG and the pin takes the next one, letting the cursor sit
        // strictly past every backlog epoch without exceeding the epochs that
        // exist.
        for i in 1..=BACKLOG {
            frontier.stamp_tombstone("m", &format!("kbacklog{i}"), &format!("TB{i}"));
        }
        assert_eq!(
            frontier.stamp_tombstone("m", "kpin", "TPIN"),
            BACKLOG + 1,
            "the pin owns the epoch past the backlog"
        );
        let client: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 10_000);
        assert!(
            frontier
                .confirm_apply_ack(&client, BACKLOG + 1, ConnectionId(1))
                .await
        );
        assert_eq!(frontier.low_water_mark(), BACKLOG + 1);
        frontier.set_durable_epoch_watermark(1_000_000);

        let before = frontier.index_conservation_snapshot();
        assert!(
            before.indexed_refs >= BACKLOG,
            "precondition: the op runs against a real backlog, got {before:?}"
        );

        Arc::clone(&svc)
            .oneshot(or_remove_op("m", "kop", "TOP"))
            .await
            .expect("the OR_REMOVE must return Ok");

        let after = frontier.index_conservation_snapshot();
        assert_eq!(
            after.drained_refs_total, before.drained_refs_total,
            "the op must drain nothing: reclamation is the task's work, not the \
             caller's, got {after:?}"
        );
        assert_eq!(
            after.indexed_refs,
            before.indexed_refs + 1,
            "the index grows by exactly the op's own stamp, got {after:?}"
        );

        // What the op did instead: it left a wake permit. Nothing consumes it
        // here — the fixture spawns no task — so it is still pending.
        let wake = frontier.prune_wake();
        tokio::time::timeout(std::time::Duration::from_millis(1), wake.notified())
            .await
            .expect("the OR_REMOVE must leave a wake permit pending for the prune task");

        // Re-read after a yield: a spawned per-op pass would be invisible to the
        // read above simply because it had not been polled yet.
        tokio::task::yield_now().await;
        assert_eq!(
            frontier.index_conservation_snapshot().drained_refs_total,
            before.drained_refs_total,
            "still nothing drained once other tasks have had a chance to run"
        );

        // The same claim structurally: no arm of the write path may hand the pass
        // to a task of its own. A per-op task is a per-op pass with a thread hop
        // in front of it, which is the unbounded work this trigger exists to
        // avoid, and it would also put a second writer over the one index.
        let arm = SOURCE
            .split_once("} else if is_or_remove {")
            .expect("the OR_REMOVE arm is in this file")
            .1;
        let arm = arm
            .split_once("\n        } else {")
            .expect("the OR_REMOVE arm closes into the LWW PUT branch")
            .0;
        assert!(
            !arm.contains("spawn"),
            "the OR_REMOVE arm must name no spawn; arm was:\n{arm}"
        );
    }

    /// The prune runs on ONE long-lived task per frontier.
    ///
    /// Single-flight limb: a second `spawn_prune_task` over the same frontier
    /// spawns nothing and hands back `None`. Two loops over one index would each
    /// drain refs the other never sees settle, so the claim is what keeps the
    /// pass a single writer no matter how many wiring sites call this.
    ///
    /// The reclaim and never-blocks-the-op limbs of this contract arrive with the
    /// move of the trigger sites off the request path. They are deliberately not
    /// asserted yet: while the `OR_REMOVE` arm still runs a pass inline, a reclaim
    /// assertion here would be satisfied on the caller's own timeline and would
    /// keep passing even if the spawned task were never polled at all.
    #[tokio::test]
    async fn spawned_prune_task_reclaims_after_an_or_remove_and_never_blocks_the_op() {
        let (svc, factory, frontier) = make_service_with_frontier();

        let first = spawn_prune_task(
            Arc::clone(&frontier),
            Arc::clone(&factory),
            Arc::clone(&svc.key_writer),
        );
        assert!(
            first.is_some(),
            "the first spawn over a fresh frontier must claim the task"
        );

        let second = spawn_prune_task(
            Arc::clone(&frontier),
            Arc::clone(&factory),
            Arc::clone(&svc.key_writer),
        );
        assert!(
            second.is_none(),
            "a second spawn over the same frontier must claim nothing: one index \
             admits exactly one prune loop"
        );

        // Nothing here calls `request_prune`, so the task parks forever on its
        // first wake; aborting it keeps the runtime's shutdown free of a live
        // task holding the fixture's `Arc`s.
        if let Some(task) = first {
            task.abort();
        }
    }

    /// A `MapDataStore` that PANICS — rather than returning `Err` — on a durable
    /// write to an ARMED key.
    ///
    /// Arm-ability, and arming only AFTER seeding, is load-bearing for the same
    /// reason [`ArmableStore`] documents: a store that panicked from the start
    /// would never let a tombstone reach the index, so the pass under test would
    /// have nothing to drain and nothing to panic over. Delegating to an inner
    /// `ArmableStore` keeps retention — and therefore the rehydration path —
    /// identical to the store the other write-path tests here run against; only
    /// the arming verdict differs.
    ///
    /// Arming `add` alone covers BOTH durable write entry points, and that is
    /// why the witness-aware one is deliberately left defaulted: the in-place
    /// write path the prune takes reaches this store through
    /// `add_with_witness`, whose defaulted body drops the witness and calls
    /// `add` on this very type. A second override here would buy nothing and
    /// would put a second witness-aware implementor in the package, which the
    /// implementor-cascade guard above counts.
    ///
    /// That write-through is reached only AFTER the engine has already applied
    /// the prune to the resident slot, so the panic fires inside
    /// `update_in_place`, on the pass's own future — exactly the unwind the
    /// supervision under test has to survive — and it is a post-mutation panic,
    /// so the ref restored behind it settles as a match against nothing on the
    /// next pass rather than panicking again. The message names the key, so the
    /// captured panic row identifies it.
    #[derive(Default)]
    struct PanicOnWriteStore {
        inner: Arc<ArmableStore>,
        panic_keys: Mutex<HashSet<String>>,
    }

    impl PanicOnWriteStore {
        /// Panic on every subsequent durable write to `key`.
        fn arm_panic(&self, key: &str) {
            self.panic_keys.lock().insert(key.to_string());
        }

        /// Let writes to `key` through again.
        fn disarm_panic(&self, key: &str) {
            self.panic_keys.lock().remove(key);
        }

        fn panic_if_armed(&self, key: &str) {
            assert!(
                !self.panic_keys.lock().contains(key),
                "armed panic on the datastore write for {key}"
            );
        }
    }

    #[async_trait]
    impl MapDataStore for PanicOnWriteStore {
        async fn add(
            &self,
            map: &str,
            key: &str,
            value: &RecordValue,
            now: i64,
        ) -> anyhow::Result<()> {
            self.panic_if_armed(key);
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
            self.inner.load(map, key).await
        }

        async fn load_all(
            &self,
            map: &str,
            keys: &[String],
        ) -> anyhow::Result<Vec<(String, RecordValue)>> {
            self.inner.load_all(map, keys).await
        }

        async fn remove_all(&self, map: &str, keys: &[String]) -> anyhow::Result<()> {
            self.inner.remove_all(map, keys).await
        }

        async fn enumerate_leaves(
            &self,
            map: &str,
            backup: bool,
            sink: &mut dyn LeafSink,
        ) -> anyhow::Result<()> {
            self.inner.enumerate_leaves(map, backup, sink).await
        }

        async fn scan_values(
            &self,
            map: &str,
            backup: bool,
            limit: u64,
        ) -> anyhow::Result<ScanBatch> {
            self.inner.scan_values(map, backup, limit).await
        }

        async fn scan_values_batched(
            &self,
            map: &str,
            backup: bool,
            cursor: ScanCursor,
            limit: u64,
        ) -> anyhow::Result<ScanBatch> {
            self.inner
                .scan_values_batched(map, backup, cursor, limit)
                .await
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

        fn is_null(&self) -> bool {
            self.inner.is_null()
        }
    }

    /// Add then remove one OR tag through the real write path, which stamps its
    /// tombstone into a fresh epoch of its own (the fixtures set width 1).
    async fn seed_or_tombstone(svc: &Arc<CrdtService>, key: &str, val: &str, tag: &str) {
        Arc::clone(svc)
            .oneshot(or_add_op("m", key, val, tag))
            .await
            .unwrap();
        Arc::clone(svc)
            .oneshot(or_remove_op("m", key, tag))
            .await
            .unwrap();
    }

    /// Wait, bounded, until `tag` is gone from `key`'s STORED tombstones.
    ///
    /// Bounded rather than a fixed sleep because the pass runs on a task this
    /// test does not drive: a sleep long enough to be reliable would also be
    /// long enough to hide a task that only starts late.
    async fn await_tombstone_gone(
        factory: &Arc<RecordStoreFactory>,
        key: &str,
        tag: &str,
        why: &str,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let (_, tombs) = read_or_map(factory, "m", key).await;
            if !tombs.contains(&tag.to_string()) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{why}");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// A pass panic must not end the prune task: the SAME task consumes the next
    /// permit and reclaims the next eligible epoch.
    ///
    /// RED at the pin. The pass panic in step 3 unwinds out of the spawned
    /// future and ends the task, so nothing is alive to consume the step-4
    /// permit and the step-5 wait times out. The guard's restore in step 3 is
    /// the one limb that already holds at the pin.
    ///
    /// The fixture panics in the datastore write-through, i.e. AFTER the engine
    /// has applied the prune to the resident slot. On the step-5 pass the
    /// restored `kpanic` ref therefore matches no tag, the store returns early
    /// before any write-through, and the ref settles without panicking a second
    /// time — which is why step 6 can require EXACTLY one panic row. Nothing is
    /// asserted about the `kpanic` ref beyond step 3.
    ///
    /// Runs on the default current-thread flavour: the `tracing` capture is
    /// thread-local, so a multi-thread runtime would observe an empty capture
    /// instead of the row this asserts on.
    #[tokio::test]
    async fn prune_pass_panic_is_caught_and_the_task_consumes_the_next_permit() {
        let (tracing_guard, sink) = capture_tracing_rows();
        let store = Arc::new(PanicOnWriteStore::default());
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        // Bind the recorder BEFORE the frontier resolves a single handle: one
        // resolved first would bind to a no-op for its whole lifetime.
        let (svc, factory, frontier) = metrics::with_local_recorder(&recorder, || {
            let data_store: Arc<dyn MapDataStore> = store.clone();
            make_service_with_frontier_and_store(data_store, Vec::new())
        });

        let task = spawn_prune_task(
            Arc::clone(&frontier),
            Arc::clone(&factory),
            Arc::clone(&svc.key_writer),
        )
        .expect("the first spawn over a fresh frontier must claim the task");

        // Step 2 — seed `kpanic`'s tombstone into epoch 1 and a pin into epoch 2,
        // then open the two gates exactly as `ac4_prune_wired_into_or_write_path`
        // does: LWM 2 is strictly past epoch 1, so epoch 1 alone is eligible.
        seed_or_tombstone(&svc, "kpanic", "v1", "TP").await;
        seed_or_tombstone(&svc, "kpin", "v2", "TPIN").await;
        assert_eq!(frontier.current_epoch(), 2, "epochs 1..=2 stamped");
        let c: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 100);
        assert!(frontier.confirm_apply_ack(&c, 2, ConnectionId(1)).await);
        assert_eq!(frontier.low_water_mark(), 2);
        // THE LAST SEEDING STEP, and no `.await` may sit between it and the
        // arming below. The fixture frontier is built with no store, so this
        // synchronous injection is the instant `kpanic` becomes eligible; a
        // yield here would let an earlier OR_REMOVE's own permit prune `kpanic`
        // through an UN-armed store, no panic would fire, and the wait below
        // would time out at the pin AND at the fix.
        frontier.set_durable_epoch_watermark(1000);

        // Step 3 — the pass that panics.
        store.arm_panic("kpanic");
        let before = frontier.index_conservation_snapshot();
        frontier.request_prune();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let after = loop {
            let now = frontier.index_conservation_snapshot();
            if now.restored_refs_total > before.restored_refs_total {
                break now;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the panicking pass must re-index the refs it never settled"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(
            after.indexed_refs, before.indexed_refs,
            "the drained ref is back in the index: drained, then re-indexed by \
             the guard as the pass unwound"
        );

        // Step 4 — a second eligible epoch, with the permit issued only once it
        // IS eligible, so the pass under test cannot be one an earlier
        // OR_REMOVE happened to trigger.
        store.disarm_panic("kpanic");
        seed_or_tombstone(&svc, "kok", "v3", "TOK").await;
        seed_or_tombstone(&svc, "kpin2", "v4", "TPIN2").await;
        assert_eq!(frontier.current_epoch(), 4, "epochs 3..=4 stamped");
        assert!(frontier.confirm_apply_ack(&c, 4, ConnectionId(1)).await);
        assert_eq!(frontier.low_water_mark(), 4);
        frontier.request_prune();

        // Step 5 — the red limb.
        await_tombstone_gone(
            &factory,
            "kok",
            "TOK",
            "the task must survive a pass panic and consume the next permit: \
             the epoch-3 tombstone is still stored",
        )
        .await;

        // Step 6 — the panic is attributed exactly once.
        drop(tracing_guard);
        let rows = sink.lock().unwrap().clone();
        let needle = concat!("prune pass ", "panicked;");
        let panic_rows: Vec<&str> = rows
            .iter()
            .map(String::as_str)
            .filter(|line| line.contains(needle))
            .collect();
        assert_eq!(
            panic_rows.len(),
            1,
            "a caught pass panic must emit exactly one attribution row; capture \
             was:\n{rows:#?}"
        );
        let row = panic_rows[0];
        assert!(
            row_u64(row, "restored") >= 1,
            "the panic row must carry the count of refs this pass re-indexed: {row:?}"
        );
        assert!(
            row.contains(concat!("armed panic on the datastore ", "write for kpanic")),
            "the panic row must carry the panic payload's own message: {row:?}"
        );

        // Step 7 — a CAUGHT pass panic does not move liveness: the task is
        // alive, and the row above is what makes the panic visible.
        let rendered = render.render();
        assert_eq!(
            rendered_series(&rendered, METRIC_PRUNE_TASK_ALIVE),
            Some("1"),
            "the task that survived the panic still holds the claim; render \
             was:\n{rendered}"
        );

        // Step 8.
        task.abort();
        let _ = task.await;
    }

    /// A prune task that EXITS releases its single-flight claim, so a later
    /// spawn can put a live task back over the same frontier.
    ///
    /// RED at the pin: nothing ever stores `false` back into the claim, so the
    /// second spawn returns `None` and reclamation is stopped for the life of
    /// the process. Awaiting the aborted handle is what makes the respawn
    /// assertion non-racy — tokio drops a cancelled task's future before the
    /// join resolves, so the exit lease has already run.
    #[tokio::test]
    async fn prune_task_claim_is_released_when_the_task_exits() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let render = recorder.handle();
        let (svc, factory, frontier) =
            metrics::with_local_recorder(&recorder, make_service_with_frontier);

        // Step 0 — the series is PRESENT, at 0, before any spawn. Absent and
        // zero are the same picture to a human and different facts to a
        // sampler, which is why this reads the option rather than a number.
        let rendered = render.render();
        assert_eq!(
            rendered_series(&rendered, METRIC_PRUNE_TASK_ALIVE),
            Some("0"),
            "a frontier with no prune task must RENDER the absence, not omit \
             it; render was:\n{rendered}"
        );

        let first = spawn_prune_task(
            Arc::clone(&frontier),
            Arc::clone(&factory),
            Arc::clone(&svc.key_writer),
        )
        .expect("the first spawn over a fresh frontier must claim the task");
        let rendered = render.render();
        assert_eq!(
            rendered_series(&rendered, METRIC_PRUNE_TASK_ALIVE),
            Some("1"),
            "the spawn publishes liveness; render was:\n{rendered}"
        );

        first.abort();
        let joined = first.await;
        assert!(
            joined
                .expect_err("an aborted task never returns a value")
                .is_cancelled(),
            "the abort must resolve as a cancellation, which is what guarantees \
             the task's future has already been dropped"
        );
        let rendered = render.render();
        assert_eq!(
            rendered_series(&rendered, METRIC_PRUNE_TASK_ALIVE),
            Some("0"),
            "the exit publishes the absence BEFORE any respawn; render \
             was:\n{rendered}"
        );

        let second = spawn_prune_task(
            Arc::clone(&frontier),
            Arc::clone(&factory),
            Arc::clone(&svc.key_writer),
        );
        assert!(
            second.is_some(),
            "a task that has exited must have released its claim: otherwise the \
             frontier is claimed by nothing forever and reclamation stops \
             process-wide, silently"
        );
        let rendered = render.render();
        assert_eq!(
            rendered_series(&rendered, METRIC_PRUNE_TASK_ALIVE),
            Some("1"),
            "the respawn publishes liveness again; render was:\n{rendered}"
        );

        if let Some(task) = second {
            task.abort();
            let _ = task.await;
        }
    }

    /// No Cargo profile in this workspace sets a panic strategy, so the
    /// per-pass catch the prune task relies on is live in EVERY build.
    ///
    /// Under `panic = "abort"` a `catch_unwind` never runs its handler: the
    /// process dies at the panic instead. The supervision would then be
    /// silently inert — every test that exercises it runs under `test`, which
    /// always unwinds, so no behavioural test in this suite could notice. That
    /// is what makes this a structural pin rather than a redundancy.
    ///
    /// Comment lines are ignored: the release profile's own comment forbids the
    /// strategy in prose, and reading that as a setting would make the check
    /// permanently red.
    ///
    /// The manifest is only one of the routes to an aborting build; `RUSTFLAGS`
    /// and a cargo config's `[build] rustflags` never appear in it. The
    /// `compile_error!` below covers those routes, and it fires while building
    /// rather than while running, because a test binary that aborts on the
    /// first panic cannot report anything about itself.
    ///
    /// Its reach is this module: it lives under `#[cfg(test)]`, so it guards
    /// TEST compilations of this crate and says nothing about a production
    /// build configured to abort. Catching that is a policy-level guard on the
    /// build itself, not something a test can assert.
    #[cfg(panic = "abort")]
    compile_error!(
        "this crate is being compiled with an aborting panic strategy, under which \
         the catch at the prune pass boundary is inert"
    );

    #[test]
    fn no_cargo_profile_sets_panic_abort() {
        const MANIFEST: &str = include_str!("../../../../../Cargo.toml");

        for (index, line) in MANIFEST.lines().enumerate() {
            let code: String = line
                .split('#')
                .next()
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            assert!(
                !code.starts_with(concat!("panic", "=")),
                "line {} of the workspace manifest sets a panic strategy ({line:?}); \
                 a catch at the pass boundary is inert under an aborting profile",
                index + 1
            );
        }
    }

    /// Everything above the first column-0 `#[cfg(test)]` attribute — the half
    /// of a scanned file the compiler builds into a NON-test binary.
    ///
    /// The cut is what lets the needles below be counted exactly: this module
    /// sits under it, so a scan that spells the thing it counts cannot count
    /// itself.
    fn production_half(source: &str) -> &str {
        let cut = concat!("\n#[cfg(", "test)]\n");
        source.find(cut).map_or(source, |at| &source[..at])
    }

    /// One item's body, delimited by its own closing brace.
    ///
    /// The delimiter is the caller's, not a constant: a column-0 item closes at
    /// `\n}\n`, while a method inside an `impl` block closes at a column-4
    /// brace. Using the column-0 form on a method would swallow the rest of the
    /// impl block — thousands of lines — and turn every absence limb below
    /// spuriously red. The slice starts at the `impl`/`fn` line, so the item's
    /// own doc comment is deliberately OUTSIDE it.
    fn item_body<'a>(source: &'a str, anchor: &str, close: &str) -> &'a str {
        assert_eq!(
            source.matches(anchor).count(),
            1,
            "the anchor {anchor:?} must occur exactly once in the scanned source"
        );
        let from = source.find(anchor).expect("the anchor was just counted");
        let tail = &source[from..];
        let to = tail
            .find(close)
            .unwrap_or_else(|| panic!("{anchor:?} does not close at {close:?}"));
        &tail[..to]
    }

    /// Every body on the exit path names no construct that can panic: the exit
    /// lease's `Drop`, the release it calls, and the pass guard's own `Drop`.
    ///
    /// The guard's `Drop` belongs here because it runs during the very unwind
    /// the pass catch exists to survive — a fallible construct added there
    /// later would abort the process before the catch could see the panic.
    ///
    /// Each slice is first checked to carry the statement it is about, so a
    /// delimiter that drifted earlier cannot make these absence limbs vacuously
    /// green. Indexing is checked as the absence of any `[`, which is
    /// satisfiable because none of the three bodies indexes, slices or writes
    /// an array literal.
    fn assert_exit_path_is_panic_free(
        crdt_production: &str,
        impl_production: &str,
        lease_drop: &str,
    ) {
        let release_body = item_body(
            impl_production,
            concat!("fn release_prune", "_task("),
            "\n    }\n",
        );
        let guard_drop = item_body(
            crdt_production,
            concat!("impl Drop for ", "PrunePassGuard"),
            "\n}\n",
        );
        for (what, body, present) in [
            (
                "the lease's Drop",
                lease_drop,
                concat!("tracing::", "warn!"),
            ),
            (
                "the release",
                release_body,
                concat!("prune_task_", "claimed"),
            ),
            (
                "the pass guard's Drop",
                guard_drop,
                concat!("restore_tombstone", "_ref("),
            ),
        ] {
            assert!(
                body.contains(present),
                "the sliced body for {what} must contain {present:?}: {body:?}"
            );
            for needle in ["unwrap(", "expect(", "panic!", "debug_assert", "["] {
                assert!(
                    !body.contains(needle),
                    "{what} must name no `{needle}`: it runs on a drop path, \
                     where a panic during an unwind aborts the process"
                );
            }
        }
    }

    /// The supervision is WIRED, asserted over the sources rather than over a
    /// run: two of its six limbs cover properties no behavioural test in this
    /// suite can observe.
    ///
    /// (a)/(b) There is exactly ONE release site, and it is the exit lease's
    /// `Drop`. A second one — anywhere — could free the claim under a live task
    /// and let a second prune loop start beside the first, which is the state
    /// the claim exists to make unrepresentable.
    ///
    /// (c) The doc no longer says supervision is out of scope, and no longer
    /// says the claim is never released. A doc asserting a property the code
    /// does not have is the same defect in the other direction.
    ///
    /// (d) The spawn site reports a swallowed `None`. A `let _` binding there
    /// is how the only failure this call can report became invisible.
    ///
    /// (e) The exit path names no fallible-unwrap construct — the lease's
    /// `Drop`, the release it calls, and the pass guard's own `Drop`. Each runs
    /// inside a `Drop` that may itself be running during an unwind, where a
    /// panic aborts the process — "it happens not to panic today" is not the
    /// property worth having.
    ///
    /// (f) The spawn body neither requests a prune nor notifies the wake. A
    /// caught panic that re-triggered itself would turn a deterministically
    /// panicking pass into a hot loop. T-A cannot see this: with a
    /// post-mutation panic a re-triggered pass matches nothing and emits no
    /// second row, so this limb is the only mechanical check on it.
    #[test]
    fn prune_task_supervision_is_wired() {
        const SOURCE: &str = include_str!("crdt.rs");
        const IMPL_SOURCE: &str = include_str!("../../tombstone_frontier_impl.rs");
        const WIRING_SOURCE: &str = include_str!("../../bootstrap.rs");

        let release = concat!("release_prune", "_task(");
        let lease_impl = concat!("impl Drop for ", "PruneTaskLease");
        let spawn_fn = concat!("pub fn spawn_prune", "_task(");

        // (a) — one release call in this file's production half, inside the
        // lease's Drop.
        let crdt_production = production_half(SOURCE);
        assert_eq!(
            normalized(crdt_production).matches(release).count(),
            1,
            "exactly one release call belongs in this file: the exit lease's Drop"
        );
        let lease_drop = item_body(crdt_production, lease_impl, "\n}\n");
        assert!(
            lease_drop.contains(release),
            "the one release call must be the lease's Drop: {lease_drop:?}"
        );

        // (b) — and none at all on the frontier's own side beyond the
        // definition, which the `fn` prefix distinguishes.
        let impl_production = production_half(IMPL_SOURCE);
        assert_eq!(
            normalized(impl_production).matches(release).count(),
            1,
            "the frontier must define the release and never call it itself: a \
             release taken without the task exiting frees the claim under a \
             live pass"
        );

        // (c) — the retired claims are gone from the doc.
        let crdt_normalized = normalized(crdt_production);
        for retired in [
            concat!("Supervision is out ", "of scope"),
            concat!("The claim is never ", "released"),
        ] {
            assert!(
                !crdt_normalized.contains(retired),
                "the spawn doc still claims {retired:?}, which the supervision \
                 above makes false"
            );
        }

        // (d) — the spawn site checks its result and warns.
        let wiring = normalized(production_half(WIRING_SOURCE));
        assert!(
            !wiring.contains(concat!("let _prune", "_task")),
            "a discarding binding is how the only failure this call can report \
             became invisible"
        );
        let call = concat!("spawn_prune", "_task(");
        assert_eq!(
            wiring.matches(call).count(),
            1,
            "the server's shared wiring spawns the prune task exactly once"
        );
        let after_call = &wiring[wiring.find(call).expect("the call was just counted")..];
        let window = &after_call[..after_call.find("let ").unwrap_or(after_call.len())];
        let none_at = window
            .find(".is_none()")
            .expect("the spawn result must be tested for `None` at the call site");
        let warn_at = window
            .find(concat!("tracing::", "warn!"))
            .expect("a swallowed `None` must be reported");
        assert!(
            none_at < warn_at,
            "the warning must be what the `None` test leads to: {window:?}"
        );

        // (e) — the exit path is panic-free, across all three of its bodies.
        assert_exit_path_is_panic_free(crdt_production, impl_production, lease_drop);

        // (f) — no self re-trigger after a caught panic.
        let spawn_body = item_body(crdt_production, spawn_fn, "\n}\n");
        assert!(
            spawn_body.contains(concat!("catch_", "unwind")),
            "the sliced spawn body must contain the pass catch: {spawn_body:?}"
        );
        for needle in [concat!("request_", "prune"), concat!("notify_", "one")] {
            assert!(
                !spawn_body.contains(needle),
                "the spawn body must not name `{needle}`: a pass that panics \
                 deterministically would become a hot loop"
            );
        }
    }

    /// Evicts one named key from its record store during the next rehydrating
    /// `load` of that key, once.
    ///
    /// This is the in-process lever that manufactures the "evicted between the
    /// rehydrating read and the in-place write" race. The eviction lands after
    /// the reader took its vacancy generation and before its insert, so the
    /// read is answered but never cached (TG-OR-007), and the caller's next
    /// in-place write finds no resident slot. With the default store that write
    /// materializes the key again and reclaims the tag; paired with a data store
    /// that cannot serve the second load, the closure never runs — the state the
    /// prune has to tell apart from "the tag was already gone".
    ///
    /// It runs from the data store, not from a mutation observer: observers may
    /// not call back into the store (see `MutationObserver`), and on the
    /// in-place write path they run under the key's cell lock, where an
    /// eviction of the same key would wait on the lock its own caller holds.
    /// The eviction happens outside every engine lock, and only once, so the
    /// write's own materializing load is served normally.
    #[derive(Default)]
    struct EvictOnRehydrate {
        armed: Mutex<Option<(Weak<dyn RecordStore>, String)>>,
    }

    impl EvictOnRehydrate {
        /// Held as a `Weak` so the data store, which the record store owns, does
        /// not keep that store alive through a cycle.
        fn arm(&self, store: &Arc<dyn RecordStore>, key: &str) {
            *self.armed.lock() = Some((Arc::downgrade(store), key.to_string()));
        }

        /// Evicts the armed key if `key` is it, then disarms. The guard is
        /// released before the eviction, which re-enters the observer chain.
        fn on_load(&self, key: &str) {
            let armed = {
                let mut armed = self.armed.lock();
                if armed.as_ref().is_some_and(|(_, k)| k == key) {
                    armed.take()
                } else {
                    None
                }
            };
            if let Some(store) = armed.and_then(|(weak, _)| weak.upgrade()) {
                store.evict(key, false);
            }
        }
    }

    /// Open both prune gates past epoch 1 only: the low-water mark STRICTLY past
    /// epoch 1 (cursor 2) and the byte-durability fence wide open. Both are
    /// injected, so which epoch drains is deterministic — no wall clock, no
    /// background sweeper.
    async fn open_prune_gates_past_epoch_one(frontier: &TombstoneFrontier) {
        let client: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 100);
        assert!(
            frontier
                .confirm_apply_ack(&client, 2, ConnectionId(1))
                .await
        );
        assert_eq!(frontier.low_water_mark(), 2);
        frontier.set_durable_epoch_watermark(1000);
    }

    /// The apply is PURE: no arm of it moves the tombstone-byte gauge, however
    /// many tombstones it appends or drops.
    ///
    /// This is the property a delta-fold recovery caller depends on — folding a
    /// durable delta must reconstruct state without perturbing a gauge whose
    /// post-recovery truth comes from the boot re-baseline instead.
    #[tokio::test]
    async fn or_apply_moves_no_tombstone_bytes_on_any_arm() {
        let tag = "T1";
        let entry = OrMapEntry {
            value: Value::Int(1),
            tag: tag.to_string(),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };

        let ((), delta) = with_isolated_gauge(async {
            let mut value = RecordValue::OrMap {
                records: Vec::new(),
                tombstones: Vec::new(),
            };
            // Every arm, in both its effective and its no-op disposition, so a
            // counter hidden on any one of them would show up here.
            assert!(
                apply_or_delta(
                    OrDelta::Add {
                        entry: entry.clone()
                    },
                    &mut value
                )
                .added,
                "a fresh add lands"
            );
            assert!(
                apply_or_delta(
                    OrDelta::Remove {
                        tag: tag.to_string()
                    },
                    &mut value
                )
                .new_tombstone,
                "the first remove appends a genuinely-new tombstone"
            );
            assert!(
                !apply_or_delta(
                    OrDelta::Remove {
                        tag: tag.to_string()
                    },
                    &mut value
                )
                .new_tombstone,
                "a re-issued remove appends nothing"
            );
            assert!(
                !apply_or_delta(OrDelta::Add { entry }, &mut value).added,
                "remove-wins suppresses the re-add"
            );
            assert_eq!(
                apply_or_delta(
                    OrDelta::Prune {
                        tags: vec![tag.to_string()]
                    },
                    &mut value
                )
                .pruned,
                1,
                "the prune drops the tombstone"
            );
            assert_eq!(
                apply_or_delta(
                    OrDelta::Prune {
                        tags: vec!["absent".to_string()]
                    },
                    &mut value
                )
                .pruned,
                0,
                "pruning an unknown tag drops nothing"
            );
        })
        .await;

        assert_eq!(
            delta, 0,
            "the apply is pure: appending and dropping tombstones must move no \
             gauge bytes, because every counter belongs to the caller at the \
             position that knows whether the durable write succeeded"
        );
    }

    /// Structural companion to `or_apply_moves_no_tombstone_bytes_on_any_arm`:
    /// the apply's own body does not so much as NAME a byte counter, so the
    /// purity contract cannot be re-broken by a counter on a path the behavioural
    /// test happens not to drive.
    #[test]
    fn or_apply_body_names_no_tombstone_byte_counter() {
        const SOURCE: &str = include_str!("crdt.rs");

        let start = SOURCE
            .find("pub(crate) fn apply_or_delta(")
            .expect("the apply seam is defined in this file");
        let tail = &SOURCE[start..];
        let end = tail
            .find("\n}\n")
            .expect("the apply's body closes at a column-0 brace");
        let body = &tail[..end];

        // Match the suffix rather than the three current counter names, so a
        // future `*_tombstone_bytes` counter cannot be added to the apply without
        // tripping this. Name-matching still cannot see a counter reached through
        // a differently-named local helper — the behavioural sibling
        // (`or_apply_moves_no_tombstone_bytes_on_any_arm`) is the primary guard
        // and catches that for every arm it drives; this one is the cheap
        // structural backstop.
        assert!(
            !body.contains("_tombstone_bytes"),
            "the apply must stay counter-free, found a `*_tombstone_bytes` call in its body"
        );
        // The live OR census is charged by the callers from `live_removed`, and
        // the apply also replays WAL frames before the boot seed: a charge in
        // here would count replayed entries the seed then counts again.
        for needle in ["live_census", "with_sink("] {
            assert!(
                !body.contains(needle),
                "the apply must stay counter-free, found `{needle}` in its body"
            );
        }
    }

    /// A genuinely-new tombstone is charged to the gauge even when the durable
    /// write that follows FAILS.
    ///
    /// The charge is atomic with the resident push, under the engine's per-key
    /// lock, so a failed write plus a client retry counts the tag exactly once:
    /// the retry finds the tag already resident and adds nothing. A charge moved
    /// after the write would be skipped here, and then skipped again on the
    /// retry, leaving the gauge short of a tombstone that IS resident — which
    /// later underflows on prune.
    #[tokio::test]
    async fn or_remove_charges_tombstone_bytes_when_the_durable_write_fails() {
        let store = Arc::new(ArmableStore::default());
        let (svc, factory, _frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );
        let tag = "T1";

        // Seed UN-ARMED, so the failure lands on the remove under test and not on
        // the record-creating write before it.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k1", "v1", tag))
            .await
            .unwrap();
        store.reject_writes_to("k1");

        let (result, delta) = with_isolated_gauge(async {
            Arc::clone(&svc).oneshot(or_remove_op("m", "k1", tag)).await
        })
        .await;

        assert!(
            result.is_err(),
            "the armed store must fail the OR_REMOVE write-through"
        );
        assert_eq!(
            delta,
            tag.len() as u64,
            "the tombstone is charged inside the mutate closure, before the \
             durable write, so a failed write cannot skip the charge"
        );

        // The tag is resident-but-not-durable: the gauge counts it because the
        // retry will find it resident, not because it reached the backend.
        let (_, resident) = read_or_map(&factory, "m", "k1").await;
        assert!(
            resident.contains(&tag.to_string()),
            "the resident slot keeps the tombstone the closure appended"
        );
        let durable = store.durable("m", "k1");
        assert!(
            matches!(&durable, Some(RecordValue::OrMap { tombstones, .. }) if tombstones.is_empty()),
            "the rejected write must leave the durable copy without the \
             tombstone, got {durable:?}"
        );
    }

    /// A re-issued OR_REMOVE of the same tag charges the gauge ONCE.
    ///
    /// The charge is gated on the apply's "this tombstone is genuinely new"
    /// report; charging per remove instead would inflate the gauge without bound
    /// under client retries, and the tombstone byte-slope hard gate (TG-OR-004)
    /// reads that number.
    #[tokio::test]
    async fn duplicate_or_remove_charges_tombstone_bytes_once() {
        let store = Arc::new(ArmableStore::default());
        let (svc, factory, _frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );
        let tag = "T1";

        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k1", "v1", tag))
            .await
            .unwrap();

        let ((), delta) = with_isolated_gauge(async {
            for _ in 0..2 {
                Arc::clone(&svc)
                    .oneshot(or_remove_op("m", "k1", tag))
                    .await
                    .unwrap();
            }
        })
        .await;

        assert_eq!(
            delta,
            tag.len() as u64,
            "two removes of the same tag are one tombstone, so they are one charge"
        );
        // Pins the charge to the tombstone set, so a gauge delta cannot be
        // explained by a second tombstone having really been appended.
        let (_, resident) = read_or_map(&factory, "m", "k1").await;
        assert_eq!(
            resident,
            vec![tag.to_string()],
            "the duplicate remove must not duplicate the tombstone"
        );
    }

    /// A prune whose durable write FAILS leaves the gauge exactly where it was.
    ///
    /// The decrement fires only in the post-write arm: the gauge tracks bytes
    /// that are actually still out there, not bytes removed from an in-memory
    /// copy. Decrementing inside the mutate closure would credit back a tag that
    /// is still durable, and the frontier ref is re-indexed for retry precisely
    /// because the reclaim has NOT happened yet.
    #[tokio::test]
    async fn prune_leaves_tombstone_bytes_unmoved_when_the_durable_write_fails() {
        let store = Arc::new(ArmableStore::default());
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );
        let (t1, t2) = ("T1", "T2");

        let ((), delta) = with_isolated_gauge(async {
            // Seed un-armed: k1's tombstone lands in epoch 1 and its frontier ref
            // is indexed, which is what gives the sweep something to drain.
            for (key, val, tag) in [("k1", "v1", t1), ("k2", "v2", t2)] {
                Arc::clone(&svc)
                    .oneshot(or_add_op("m", key, val, tag))
                    .await
                    .unwrap();
                Arc::clone(&svc)
                    .oneshot(or_remove_op("m", key, tag))
                    .await
                    .unwrap();
            }
            assert_eq!(frontier.current_epoch(), 2, "epochs 1..=2 stamped");
            open_prune_gates_past_epoch_one(&frontier).await;

            // Only NOW arm the rejection, so the drain finds epoch 1's ref and the
            // prune's own write is the one that fails.
            store.reject_writes_to("k1");
            prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

            // Attribution: the closure ran and the in-memory copy lost the tag,
            // while the durable copy still holds it. That divergence is exactly
            // why the decrement may not fire from inside the closure.
            let (_, resident) = read_or_map(&factory, "m", "k1").await;
            assert!(
                !resident.contains(&t1.to_string()),
                "the prune closure ran and dropped the tag from the resident slot"
            );
            let durable = store.durable("m", "k1");
            assert!(
                matches!(&durable, Some(RecordValue::OrMap { tombstones, .. }) if tombstones.contains(&t1.to_string())),
                "the rejected write must leave the tag durable, got {durable:?}"
            );
        })
        .await;

        assert_eq!(
            delta,
            (t1.len() + t2.len()) as u64,
            "both OR_REMOVE charges stand and the failed prune returns nothing: \
             a decrement from inside the mutate closure would credit back bytes \
             that are still durable"
        );
    }

    /// Evicted between the rehydrating read and the in-place write: the write
    /// materializes the key from the data store and reclaims the tag durably at
    /// once (TG-OR-007), so the ref is consumed and nothing is re-indexed.
    #[tokio::test]
    async fn prune_reclaims_a_key_evicted_between_its_read_and_its_write() {
        let store = Arc::new(ArmableStore::default());
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );
        let (t1, t2) = ("T1", "T2");

        for (key, val, tag) in [("k1", "v1", t1), ("k2", "v2", t2)] {
            Arc::clone(&svc)
                .oneshot(or_add_op("m", key, val, tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", key, tag))
                .await
                .unwrap();
        }
        open_prune_gates_past_epoch_one(&frontier).await;

        // Model the race: drop k1 from memory (its durable tombstone survives),
        // then evict it again during the sweep's rehydrating read, so the read
        // is answered but not cached and the in-place write finds no resident
        // slot.
        let k1_store = factory.get_or_create("m", hash_to_partition("k1"));
        assert!(
            k1_store.evict("k1", false).is_some(),
            "precondition: k1 is resident before the modelled eviction"
        );
        store.evictor.arm(&k1_store, "k1");

        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let durable = store.durable("m", "k1");
        assert!(
            matches!(&durable, Some(RecordValue::OrMap { tombstones, .. }) if !tombstones.contains(&t1.to_string())),
            "the materializing write must reclaim the tag durably, got {durable:?}"
        );
        let retryable = frontier.drain_prunable_tombstones();
        assert!(
            !retryable.iter().any(|(_, r)| r.key == "k1"),
            "a reclaimed tombstone must not be re-indexed, got {retryable:?}"
        );
    }

    /// `RestoredEvicted` is reachable only through a store whose in-place write
    /// cannot materialize the key: here the data store serves the prune's
    /// rehydrating read and then answers absent, so after the eviction the
    /// closure never runs while the tombstone is still durable. The ref is
    /// re-indexed for a later sweep, and the pass still settles through exactly
    /// one of its seven exits.
    #[test]
    fn prune_restores_the_ref_when_the_store_cannot_materialize_the_evicted_key() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let t1 = "T1";

        // Built inside the recorder binding, so the prune record emits.
        let (store, frontier) = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let store = Arc::new(ArmableStore::default());
                let (svc, factory, frontier) = make_service_with_frontier_and_store(
                    Arc::clone(&store) as Arc<dyn MapDataStore>,
                    Vec::new(),
                );
                // k2 owns epoch 2, which the gates below keep pinned, so only
                // k1's epoch drains.
                for (key, val, tag) in [("k1", "v1", t1), ("k2", "v2", "T2")] {
                    Arc::clone(&svc)
                        .oneshot(or_add_op("m", key, val, tag))
                        .await
                        .unwrap();
                    Arc::clone(&svc)
                        .oneshot(or_remove_op("m", key, tag))
                        .await
                        .unwrap();
                }
                open_prune_gates_past_epoch_one(&frontier).await;

                let k1_store = factory.get_or_create("m", hash_to_partition("k1"));
                assert!(
                    k1_store.evict("k1", false).is_some(),
                    "precondition: k1 is resident before the modelled eviction"
                );
                store.evictor.arm(&k1_store, "k1");
                store.answer_absent_after_one_load("k1");

                prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;
                (store, frontier)
            })
        });
        let rendered = handle.render();

        let durable = store.durable("m", "k1");
        assert!(
            matches!(&durable, Some(RecordValue::OrMap { tombstones, .. }) if tombstones.contains(&t1.to_string())),
            "nothing was reclaimed: the tag is still durable, got {durable:?}"
        );
        let retryable = frontier.drain_prunable_tombstones();
        assert!(
            retryable
                .iter()
                .any(|(epoch, r)| *epoch == 1 && r.key == "k1" && r.tag == t1),
            "an un-reclaimed tombstone must be re-indexed for a later sweep, got {retryable:?}"
        );

        let considered = rendered_counter(&rendered, METRIC_PRUNE_CONSIDERED_TOTAL);
        let restored_evicted = rendered_counter(&rendered, METRIC_PRUNE_RESTORED_EVICTED_TOTAL);
        assert_eq!(
            restored_evicted, 1,
            "the ref leaves through RestoredEvicted; render was:\n{rendered}"
        );
        assert_eq!(
            considered,
            rendered_counter(&rendered, METRIC_PRUNE_DROPPED_TOTAL)
                + rendered_counter(&rendered, METRIC_PRUNE_MATCHED_NOTHING_TOTAL)
                + rendered_counter(&rendered, METRIC_PRUNE_ABSENT_TOTAL)
                + rendered_counter(&rendered, METRIC_PRUNE_RESTORED_READ_ERROR_TOTAL)
                + restored_evicted
                + rendered_counter(&rendered, METRIC_PRUNE_RESTORED_WRITE_ERROR_TOTAL)
                + rendered_counter(&rendered, METRIC_PRUNE_RESTORED_CANCELLED_TOTAL),
            "every considered ref must leave through exactly one counted exit; \
             render was:\n{rendered}"
        );
        assert_eq!(considered, 1, "one ref considered; render was:\n{rendered}");
    }

    /// The tag was genuinely already gone: the closure RAN and removed nothing,
    /// so the frontier ref must NOT come back.
    ///
    /// There is nothing left to reclaim, and re-indexing a ref no write will ever
    /// satisfy livelocks the sweep on it forever. This is the disposition a bare
    /// `Ok(false)` cannot distinguish from the eviction race above, which is why
    /// the decision is keyed off a flag the closure itself sets.
    #[tokio::test]
    async fn prune_does_not_restore_the_tombstone_ref_when_the_tag_is_already_gone() {
        let store = Arc::new(ArmableStore::default());
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        // A resident record whose tombstone set does NOT hold the tag the sweep
        // is about to look for.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "k1", "v1", "T1"))
            .await
            .unwrap();
        let ghost = "GHOST";
        assert_eq!(
            frontier.stamp_tombstone("m", "k1", ghost),
            1,
            "the ghost ref sits in epoch 1"
        );
        // A second stamp advances the epoch counter so the low-water mark can sit
        // strictly past the ghost's epoch without making this one eligible too.
        assert_eq!(
            frontier.stamp_tombstone("m", "k2", "FILLER"),
            2,
            "the filler pins epoch 2"
        );
        open_prune_gates_past_epoch_one(&frontier).await;

        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let retryable = frontier.drain_prunable_tombstones();
        assert!(
            !retryable.iter().any(|(_, r)| r.tag == ghost),
            "a tag that is already gone must not be re-indexed, or the sweep \
             livelocks on it, got {retryable:?}"
        );
    }

    /// A prune that upgrades a legacy-shaped slot but drops no tag still owes —
    /// and performs — a durable write.
    ///
    /// A shape change IS a value change. Reporting "unchanged" would leave the
    /// resident slot upgraded with a stale cost while the durable record kept the
    /// legacy shape until some unrelated later write happened to re-persist it.
    /// The gauge stays put, because nothing was pruned.
    #[tokio::test]
    async fn prune_persists_a_legacy_shape_upgrade_with_nothing_pruned() {
        let store = Arc::new(ArmableStore::default());
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );

        // Durable-only, in the pre-OrMap shape an older server wrote, holding a
        // tombstone the sweep is NOT asked to drop.
        store.seed_durable(
            "m",
            "k1",
            RecordValue::OrTombstones {
                tags: vec!["OLD".to_string()],
            },
        );
        let ghost = "GHOST";
        assert_eq!(
            frontier.stamp_tombstone("m", "k1", ghost),
            1,
            "the ghost ref sits in epoch 1"
        );
        assert_eq!(
            frontier.stamp_tombstone("m", "k2", "FILLER"),
            2,
            "the filler pins epoch 2"
        );
        open_prune_gates_past_epoch_one(&frontier).await;

        let ((), delta) = with_isolated_gauge(async {
            prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;
        })
        .await;

        let durable = store.durable("m", "k1");
        assert!(
            matches!(
                &durable,
                Some(RecordValue::OrMap { records, tombstones })
                    if records.is_empty() && tombstones == &vec!["OLD".to_string()]
            ),
            "the shape upgrade must reach the durable record, got {durable:?}"
        );
        let (_, resident) = read_or_map(&factory, "m", "k1").await;
        assert_eq!(
            resident,
            vec!["OLD".to_string()],
            "the upgrade preserves the legacy tombstone set"
        );
        assert_eq!(
            delta, 0,
            "no tag was pruned, so a normalize-only write moves no gauge bytes"
        );
    }

    // -----------------------------------------------------------------------
    // The prune exit ledger: exhaustiveness (TG-OR-006) and instrument
    // neutrality
    // -----------------------------------------------------------------------

    /// The fixture the six-exit workload runs against.
    ///
    /// Kept as a value the caller constructs separately from the workload
    /// because WHERE the frontier is built relative to a bound metrics recorder
    /// is what decides whether its prune record can emit at all: the recorder
    /// resolves every handle once, at construction, and a handle resolved before
    /// a recorder is bound stays a no-op for its whole lifetime.
    struct SixExitFixture {
        store: Arc<ArmableStore>,
        svc: Arc<CrdtService>,
        factory: Arc<RecordStoreFactory>,
        frontier: Arc<TombstoneFrontier>,
    }

    /// What one six-exit prune pass leaves behind, in terms only the prune's own
    /// behaviour can move.
    ///
    /// This is the armed-vs-disarmed comparison's payload: it has to be readable
    /// without any metrics surface at all, because the disarmed arm has none.
    #[derive(Debug, PartialEq, Eq)]
    struct PruneWorkloadOutcome {
        /// Durable tombstone set per workload key, in a fixed order.
        durable_tombstones: Vec<(String, Option<Vec<String>>)>,
        /// Seeded tags the pass actually reclaimed from durable storage.
        dropped_observed: u64,
        /// Refs the pass handed back to the frontier for a later sweep.
        restored_refs: Vec<(Epoch, String, String)>,
    }

    /// The handles the ledger test needs once the workload has returned.
    ///
    /// A struct SEPARATE from [`PruneWorkloadOutcome`], and one that derives
    /// NOTHING. It exists because the ledger test has to keep driving the same
    /// frontier after the shared workload is done — stamping a further pin and
    /// running a second, cancelled pass — and the workload consumes its fixture.
    ///
    /// Keeping the handles out of the outcome is what preserves the
    /// armed-vs-disarmed equality: that comparison is over reclaim behaviour,
    /// and a struct carrying `Arc`s would drag pointer identity into it. A
    /// future reader must not re-add `Debug` here either — `#[derive(Debug)]`
    /// over an `Arc<T>` requires `T: Debug`, and neither [`CrdtService`] nor the
    /// test-local [`ArmableStore`] has one, so the derive would not compile.
    struct SixExitHandles {
        svc: Arc<CrdtService>,
        factory: Arc<RecordStoreFactory>,
        frontier: Arc<TombstoneFrontier>,
        store: Arc<ArmableStore>,
    }

    fn build_six_exit_fixture() -> SixExitFixture {
        let store = Arc::new(ArmableStore::default());
        let (svc, factory, frontier) = make_service_with_frontier_and_store(
            Arc::clone(&store) as Arc<dyn MapDataStore>,
            Vec::new(),
        );
        SixExitFixture {
            store,
            svc,
            factory,
            frontier,
        }
    }

    /// One fixed synthetic prune workload that drives the exits of
    /// `prune_epoch_tombstones` in a single non-empty pass: `Dropped` twice
    /// (`kdrop`, and `kevict`, whose eviction between the read and the write
    /// the in-place write now repairs by materializing the key), then
    /// matched-nothing, absent, read error and write error. `RestoredEvicted`
    /// is reachable only through a store that cannot materialize and is driven
    /// by `prune_restores_the_ref_when_the_store_cannot_materialize_the_evicted_key`;
    /// `RestoredCancelled` by the ledger test's second pass.
    ///
    /// Every exit has to actually fire. An exit nothing reaches contributes zero
    /// to both sides of the exhaustiveness identity, so its increment could be
    /// deleted and the identity would stay green — the identity would then be
    /// asserting nothing about that exit, which is exactly the failure mode a
    /// demonstrated RED is supposed to rule out.
    ///
    /// Epoch width is 1, so each stamp lands its ref in its own epoch and which
    /// epoch drains is decided by the injected low-water mark rather than by a
    /// clock. The failure modes are armed only after seeding, so every setup
    /// write succeeds and the prune's own read/write is the one that fails.
    #[allow(clippy::too_many_lines)]
    async fn run_six_exit_prune_workload(
        fixture: SixExitFixture,
    ) -> (PruneWorkloadOutcome, SixExitHandles) {
        let SixExitFixture {
            store,
            svc,
            factory,
            frontier,
        } = fixture;

        // Four keys that reach the prune holding a real durable tombstone.
        for (epoch, key, tag) in [
            (1, "kdrop", "TDROP"),
            (2, "kwrite", "TWRITE"),
            (3, "kevict", "TEVICT"),
            (4, "kread", "TREAD"),
        ] {
            Arc::clone(&svc)
                .oneshot(or_add_op("m", key, "v", tag))
                .await
                .unwrap();
            Arc::clone(&svc)
                .oneshot(or_remove_op("m", key, tag))
                .await
                .unwrap();
            assert_eq!(
                frontier.current_epoch(),
                epoch,
                "{key}'s tombstone must own epoch {epoch}"
            );
        }
        // A resident record whose tombstone set never held the tag the sweep is
        // about to look for: the mutate closure RUNS and matches nothing.
        Arc::clone(&svc)
            .oneshot(or_add_op("m", "kmatch", "v", "TLIVE"))
            .await
            .unwrap();
        assert_eq!(
            frontier.stamp_tombstone("m", "kmatch", "GHOST"),
            5,
            "the ghost ref sits in epoch 5"
        );
        // Neither resident nor durable: the read comes back `Ok(None)` and the
        // ref is consumed with no byte decrement.
        assert_eq!(
            frontier.stamp_tombstone("m", "kabsent", "TABSENT"),
            6,
            "the absent ref sits in epoch 6"
        );
        // Pins an epoch the drain must NOT take, so the low-water mark can sit
        // strictly past all six workload epochs without the fixture needing an
        // ack cursor beyond the epochs that exist.
        assert_eq!(
            frontier.stamp_tombstone("m", "kpinned", "TPINNED"),
            7,
            "the pin sits in epoch 7"
        );

        // One EXPLICIT pass while both gates are still shut, so the workload
        // owns an empty drain of its own. The empty-drain regime has to be
        // reachable from the workload itself rather than from whatever sweeps
        // happen to run as a side effect of the seeding writes: those sweeps are
        // a property of where the prune is TRIGGERED from, so a test that reads
        // its empty pass off them is pinning the trigger's shape instead of the
        // pass record's. Nothing is eligible here — no cursor has been
        // confirmed, so the low-water mark is still 0 — which is exactly what
        // makes this an empty drain.
        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let client: String = "a5:alice|dev-1".into();
        frontier.set_delivered(ConnectionId(1), 100);
        assert!(
            frontier
                .confirm_apply_ack(&client, 7, ConnectionId(1))
                .await
        );
        assert_eq!(
            frontier.low_water_mark(),
            7,
            "epochs 1..=6 are eligible, epoch 7 is pinned"
        );
        frontier.set_durable_epoch_watermark(1000);

        // The prune's durable write fails.
        store.reject_writes_to("kwrite");
        // Evicted between the rehydrating read and the in-place write: the write
        // materializes the key from the data store and reclaims the tag.
        let kevict_store = factory.get_or_create("m", hash_to_partition("kevict"));
        assert!(
            kevict_store.evict("kevict", false).is_some(),
            "precondition: kevict is resident before the modelled eviction"
        );
        store.evictor.arm(&kevict_store, "kevict");
        // Non-resident with a failing backend read, so the rehydrating read is
        // the call that errors.
        let kread_store = factory.get_or_create("m", hash_to_partition("kread"));
        assert!(
            kread_store.evict("kread", false).is_some(),
            "precondition: kread is resident before it is dropped from memory"
        );
        store.reject_reads_to("kread");

        prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;

        let seeded = [
            ("kdrop", "TDROP"),
            ("kwrite", "TWRITE"),
            ("kevict", "TEVICT"),
            ("kread", "TREAD"),
        ];
        let durable_tombstones = ["kdrop", "kwrite", "kevict", "kread", "kmatch", "kabsent"]
            .into_iter()
            .map(|key| {
                let tombstones = match store.durable("m", key) {
                    Some(RecordValue::OrMap { tombstones, .. }) => Some(tombstones),
                    Some(RecordValue::OrTombstones { tags }) => Some(tags),
                    Some(_) => Some(Vec::new()),
                    None => None,
                };
                (key.to_string(), tombstones)
            })
            .collect();
        let dropped_observed = seeded
            .into_iter()
            .filter(|(key, tag)| match store.durable("m", key) {
                Some(RecordValue::OrMap { tombstones, .. }) => {
                    !tombstones.contains(&(*tag).to_string())
                }
                _ => false,
            })
            .count() as u64;
        let mut restored_refs: Vec<(Epoch, String, String)> = frontier
            .drain_prunable_tombstones()
            .into_iter()
            .map(|(epoch, r)| (epoch, r.key, r.tag))
            .collect();
        restored_refs.sort();

        (
            PruneWorkloadOutcome {
                durable_tombstones,
                dropped_observed,
                restored_refs,
            },
            SixExitHandles {
                svc,
                factory,
                frontier,
                store,
            },
        )
    }

    /// Run the six-exit workload once and return its outcome, its isolated
    /// tombstone-gauge delta and the Prometheus render taken afterwards.
    ///
    /// `record_armed` decides only ONE thing: whether the fixture — and with it
    /// the frontier's prune-record handles — is constructed inside the recorder
    /// binding. Constructed inside, the record writes its series; constructed
    /// outside, every handle is a permanent no-op and the render carries no
    /// prune-record series at all, which is the observable surface of the
    /// disarmed `NullPruneRecorder`. Reproducing the disarmed surface this way
    /// rather than by flipping `TOPGUN_PRUNE_RECORD` is forced: the kill-switch
    /// is read from the process environment and this crate's
    /// `env_isolation_guard` forbids a test mutating it. That the env word
    /// selects `NullPruneRecorder`, and that `NullPruneRecorder` registers no
    /// series, are proven in `tombstone_frontier_impl.rs`; what is proven HERE
    /// is that the prune path's gauge movement and reclaim outcome do not depend
    /// on whether the record emits.
    ///
    /// `metrics::with_local_recorder` binds a THREAD-local recorder and takes a
    /// synchronous closure, so the workload is driven from a current-thread
    /// runtime inside the binding rather than from a `#[tokio::test]` body.
    fn six_exit_run(record_armed: bool) -> (PruneWorkloadOutcome, u64, String) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let prebuilt = if record_armed {
            None
        } else {
            Some(rt.block_on(async { build_six_exit_fixture() }))
        };
        let ((outcome, _handles), gauge_delta) = metrics::with_local_recorder(&recorder, || {
            let fixture =
                prebuilt.unwrap_or_else(|| rt.block_on(async { build_six_exit_fixture() }));
            rt.block_on(with_isolated_gauge(run_six_exit_prune_workload(fixture)))
        });
        (outcome, gauge_delta, handle.render())
    }

    /// The rendered value of the bare series `name`, if the render carries that
    /// line at all.
    ///
    /// `None` and `Some("0")` are different facts about a gauge — an
    /// unregistered series versus a registered one reading zero — so this
    /// returns the distinction rather than collapsing it into a number.
    fn rendered_series<'a>(rendered: &'a str, name: &str) -> Option<&'a str> {
        rendered
            .lines()
            .find_map(|line| Some(line.strip_prefix(name)?.strip_prefix(' ')?.trim()))
    }

    /// Read one counter's value out of a Prometheus render.
    fn rendered_counter(rendered: &str, name: &str) -> u64 {
        rendered
            .lines()
            // The space is the exposition format's name/value separator, so
            // requiring it stops a shorter name matching a longer one's prefix.
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("counter {name} is absent from the render:\n{rendered}"))
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("counter {name} did not render an integer: {e}"))
    }

    /// The prune ledger is exit-path EXHAUSTIVE over all SEVEN exits, and a pass
    /// is counted once per invocation rather than once per ref.
    ///
    /// Two identities, one test, because they share a workload and because the
    /// second is the premise the first's usefulness rests on:
    ///
    /// The exit identity, `considered == dropped + matched_nothing + absent +
    /// restored_read_error + restored_evicted + restored_write_error +
    /// restored_cancelled`. Every ref the loop examines leaves through exactly
    /// one counted exit, so a ref that quietly stops being accounted for — the
    /// mechanism behind a reclaim fraction that falls with no instrument able to
    /// say why — cannot hide.
    ///
    /// The pass identity, `passes == empty_drains + nonempty_drains`, pinned
    /// alongside `nonempty_drains == 2` and `empty_drains >= 1`: the pass
    /// observation is sited at the invocation and outside the loop body. Sited
    /// inside the loop it would read zero in a total stall — precisely the
    /// regime the record exists to describe — and would here count seven passes
    /// for two drains; made conditional on work, it would drop every empty pass.
    ///
    /// The SEVENTH exit is driven here and in none of the tests that share this
    /// workload, because a cancelled pass is not a property of the workload: it
    /// is a second pass this test alone runs, and a shared one would inject an
    /// injected-failure ref into every sibling's counts. The sequence is forced,
    /// and each step is what keeps the next one honest:
    ///
    /// 1. the shared one-pass workload runs unchanged, driving six exits;
    /// 2. its own outcome drain CONSUMES the two refs that pass restored, so
    ///    they cannot re-enter the second pass still carrying their injected
    ///    read / write failures, settle through the wrong exit, and break both
    ///    counts below;
    /// 3. a fresh pin is stamped at epoch 8 and acked, which makes `kpinned`'s
    ///    epoch 7 eligible while the new pin holds the frontier open — leaving
    ///    the index holding exactly ONE drainable ref;
    /// 4. that ref's per-key writer is held and a second pass runs under a short
    ///    timeout, so the pass drains its one ref, blocks on a writer it can
    ///    never take, and is cancelled on it: exactly one `RestoredCancelled`.
    ///
    /// `with_isolated_gauge` wraps the workload AND steps 3–4 rather than the
    /// workload alone. The cancelled pass is where the cancellation happens, so
    /// its tombstone-byte writes have to land in the same task-local sink
    /// instead of on the process gauge. The fixture is built INSIDE the recorder
    /// binding for the reason `six_exit_run` documents: a frontier constructed
    /// before the recorder is bound leaves every prune-record handle a permanent
    /// no-op, and the pins below are read by `rendered_counter`, which PANICS on
    /// an absent counter rather than reading a zero.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn prune_exit_ledger_sums_to_considered() {
        const K_PINNED: &str = "kpinned";

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        let ((outcome, _handles), _gauge_delta) = metrics::with_local_recorder(&recorder, || {
            let fixture = rt.block_on(async { build_six_exit_fixture() });
            rt.block_on(with_isolated_gauge(async {
                let (outcome, handles) = run_six_exit_prune_workload(fixture).await;

                // Step 3. The fresh pin takes epoch 8, so a cursor at 8 licenses
                // epoch 7 — eligibility is STRICT — without licensing the pin
                // itself.
                assert_eq!(
                    handles.frontier.stamp_tombstone("m", "knew", "TNEW"),
                    8,
                    "the fresh pin sits in epoch 8"
                );
                let client: String = "a5:alice|dev-1".into();
                assert!(
                    handles
                        .frontier
                        .confirm_apply_ack(&client, 8, ConnectionId(1))
                        .await
                );
                assert_eq!(
                    handles.frontier.low_water_mark(),
                    8,
                    "epoch 7 is eligible now and epoch 8 is pinned"
                );

                // Step 4. The pass takes the per-key writer for every ref it
                // works on, so holding this one blocks it on its only ref and
                // the budget always elapses — a deterministic stop, not a race.
                let held = handles.svc.key_writer.acquire("m", K_PINNED).await;
                let cancelled = tokio::time::timeout(
                    std::time::Duration::from_millis(50),
                    prune_epoch_tombstones(
                        &handles.frontier,
                        &handles.factory,
                        &handles.svc.key_writer,
                    ),
                )
                .await;
                assert!(
                    cancelled.is_err(),
                    "the second pass cannot pass the held writer, so it must be \
                     cancelled"
                );
                drop(held);

                // WHERE the pass stopped is what decides which exit its one ref
                // takes, and this is the witness for it: the pinned ref names no
                // durable record at all, so a pass that had got as far as the
                // rehydrating read would have settled it through `AbsentKey` and
                // the seventh exit would never have fired. Blocked at the writer,
                // strictly ahead of that read, the cancelled exit is the only one
                // it can take.
                assert!(
                    handles.store.durable("m", K_PINNED).is_none(),
                    "the pinned ref names no durable record, so the exit it takes \
                     is decided by where the pass stopped"
                );

                (outcome, handles)
            }))
        });
        let rendered = handle.render();

        assert_eq!(
            outcome.dropped_observed, 2,
            "two seeded tags are reclaimed durably (kdrop, and kevict through the \
             materializing write); the read- and write-failure exits leave theirs"
        );

        let considered = rendered_counter(&rendered, METRIC_PRUNE_CONSIDERED_TOTAL);
        let dropped = rendered_counter(&rendered, METRIC_PRUNE_DROPPED_TOTAL);
        let matched_nothing = rendered_counter(&rendered, METRIC_PRUNE_MATCHED_NOTHING_TOTAL);
        let absent = rendered_counter(&rendered, METRIC_PRUNE_ABSENT_TOTAL);
        let restored_read_error =
            rendered_counter(&rendered, METRIC_PRUNE_RESTORED_READ_ERROR_TOTAL);
        let restored_evicted = rendered_counter(&rendered, METRIC_PRUNE_RESTORED_EVICTED_TOTAL);
        let restored_write_error =
            rendered_counter(&rendered, METRIC_PRUNE_RESTORED_WRITE_ERROR_TOTAL);
        let restored_cancelled = rendered_counter(&rendered, METRIC_PRUNE_RESTORED_CANCELLED_TOTAL);

        // Each exit fired the pinned number of times. Asserted before the sum so
        // a workload that stopped reaching an exit fails HERE, loudly, instead of
        // leaving the identity below vacuously true for that exit. `Dropped`
        // fires twice (the evicted key is reclaimed by the materializing write);
        // `RestoredEvicted` fires nowhere in this workload — it is driven by
        // `prune_restores_the_ref_when_the_store_cannot_materialize_the_evicted_key`,
        // which checks the same identity over its own pass.
        for (name, observed, expected) in [
            (METRIC_PRUNE_DROPPED_TOTAL, dropped, 2),
            (METRIC_PRUNE_MATCHED_NOTHING_TOTAL, matched_nothing, 1),
            (METRIC_PRUNE_ABSENT_TOTAL, absent, 1),
            (
                METRIC_PRUNE_RESTORED_READ_ERROR_TOTAL,
                restored_read_error,
                1,
            ),
            (METRIC_PRUNE_RESTORED_EVICTED_TOTAL, restored_evicted, 0),
            (
                METRIC_PRUNE_RESTORED_WRITE_ERROR_TOTAL,
                restored_write_error,
                1,
            ),
            (METRIC_PRUNE_RESTORED_CANCELLED_TOTAL, restored_cancelled, 1),
        ] {
            assert_eq!(
                observed, expected,
                "the workload must drive {name} exactly {expected} time(s), or the \
                 exhaustiveness identity asserts nothing about that exit; \
                 render was:\n{rendered}"
            );
        }

        assert_eq!(
            considered,
            dropped
                + matched_nothing
                + absent
                + restored_read_error
                + restored_evicted
                + restored_write_error
                + restored_cancelled,
            "every considered ref must leave through exactly one counted exit; \
             render was:\n{rendered}"
        );
        assert_eq!(considered, 7, "seven refs considered across the two passes");

        let passes = rendered_counter(&rendered, METRIC_PRUNE_PASSES_TOTAL);
        let empty_drains = rendered_counter(&rendered, METRIC_PRUNE_EMPTY_DRAINS_TOTAL);
        let nonempty_drains = rendered_counter(&rendered, METRIC_PRUNE_NONEMPTY_DRAINS_TOTAL);
        assert_eq!(
            passes,
            empty_drains + nonempty_drains,
            "every pass is counted exactly once and lands in exactly one of the \
             two drain buckets; render was:\n{rendered}"
        );
        assert_eq!(
            nonempty_drains, 2,
            "the pass observation is sited at the invocation, so each drain that \
             took work counts ONCE — seven here would mean it had been moved \
             into the per-ref loop; render was:\n{rendered}"
        );
        assert!(
            empty_drains >= 1,
            "the workload runs an explicit pass while its gates are shut, and \
             such empty passes must be counted too — a pass increment inside the \
             loop body would count none of them; render was:\n{rendered}"
        );
        assert_eq!(
            rendered_counter(&rendered, METRIC_PRUNE_EPOCHS_DRAINED_TOTAL),
            7,
            "one epoch per ref at epoch width 1; render was:\n{rendered}"
        );
    }

    /// The guard's `Drop` — the one emission site a cancelled pass ever reaches
    /// — is panic-free and moves no tombstone bytes.
    ///
    /// `TG-OR-004`: this `Drop` runs on a path a caller reaches by GIVING UP on
    /// the pass, and a panic inside a `drop` during an unwind aborts the
    /// process. "It happens not to panic today" is therefore not the property
    /// worth having — the body must name no fallible-unwrap construct at all.
    /// It must equally move no bytes: a restored ref freed nothing, and the
    /// gauge decrement belongs behind a durable write that succeeded.
    ///
    /// The single `restore_tombstone_ref` and single `observe_pass` call sites
    /// are the structural half. One restore path rather than two is what stops a
    /// second, divergent one being added later, and it is satisfiable only
    /// because the in-flight ref and the remainder are handed back in ONE
    /// chained iteration rather than in two loops.
    ///
    /// The slice is delimited exactly as this file's sibling structural tests
    /// delimit theirs — the anchor, then the first column-0 closing brace after
    /// it. Without a fixed delimiter "the body" is undefined: a scan running to
    /// the end of the file would read this very test and make the no-`unwrap(`
    /// and no-`panic!` limbs spuriously RED, while one stopping too early would
    /// make them vacuous.
    #[test]
    fn prune_guard_drop_is_panic_free_and_gauge_neutral() {
        const SOURCE: &str = include_str!("crdt.rs");

        let start = SOURCE
            .find("impl Drop for PrunePassGuard")
            .expect("the guard's Drop is implemented in this file");
        let tail = &SOURCE[start..];
        let end = tail
            .find("\n}\n")
            .expect("the Drop impl closes at a column-0 brace");
        let body = &tail[..end];

        for needle in ["unwrap(", "expect(", "panic!"] {
            assert!(
                !body.contains(needle),
                "the guard's Drop must name no `{needle}`: it runs on the \
                 cancellation path, where a panic during an unwind aborts the \
                 process"
            );
        }
        assert!(
            !body.contains("_tombstone_bytes"),
            "the guard's Drop must move no tombstone bytes: a ref handed back \
             freed nothing, and the decrement belongs behind a successful \
             durable write"
        );
        assert_eq!(
            body.matches("observe_pass").count(),
            1,
            "the pass is observed exactly once per invocation, from the guard's \
             single emission site"
        );
        assert_eq!(
            body.matches("restore_tombstone_ref").count(),
            1,
            "exactly one restore call site: two would be two restore paths, and \
             a second path is how a divergent one gets added later"
        );
    }

    // -----------------------------------------------------------------------
    // A thread-local `tracing` capture: the settlement and pass rows have no
    // Prometheus mirror, so this is the only transport that can read them.
    // -----------------------------------------------------------------------

    /// Renders every field of a captured event as `name=value ` pairs, of the
    /// `network/device_identity.rs:397-429` shape. The visitor overrides no
    /// `record_u64` / `record_bool`, so a `u64` or `bool` field reaches
    /// `record_debug` exactly like every other non-`&str` field — Debug and
    /// Display agree for both, so the rendered digits/`true`/`false` are the
    /// same either way.
    struct RowFieldVisitor(String);

    impl tracing::field::Visit for RowFieldVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{}={value} ", field.name());
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write as _;
            let _ = write!(self.0, "{}={value:?} ", field.name());
        }
    }

    /// Sink for [`RowFieldVisitor`]: one rendered line PER CAPTURED EVENT, each
    /// prefixed with the emitting event's `target` (metadata, not a `Visit`
    /// field, so it is written directly rather than collected by the visitor) —
    /// a `Vec<String>`, never a single concatenated `String`. Every test below
    /// reads a SPECIFIC row's own fields off the capture, and a concatenated
    /// blob can only individuate rows by inventing a newline convention that
    /// any future field rendering a newline would silently break.
    #[derive(Clone)]
    struct RowCapture(Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RowCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut v = RowFieldVisitor(format!(" target={} ", event.metadata().target()));
            event.record(&mut v);
            self.0.lock().unwrap().push(v.0);
        }
    }

    /// Bind a thread-local capture for the guard's lifetime. Every drive that
    /// reads rows off it must run on a current-thread runtime with the emission
    /// on the test's own thread: `metrics::with_local_recorder` and
    /// `tracing::subscriber::set_default` are both thread-local (the doc at
    /// `:6129` makes the same point for the metrics recorder), so a
    /// multi-thread runtime observes an empty capture instead of a violation.
    fn capture_tracing_rows() -> (
        tracing::subscriber::DefaultGuard,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use tracing_subscriber::layer::SubscriberExt;
        let sink: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(RowCapture(Arc::clone(&sink)));
        let guard = tracing::subscriber::set_default(subscriber);
        (guard, sink)
    }

    /// Whether `line` is a row on `target` carrying `kind = "kind"`.
    fn is_row(line: &str, target: &str, kind: &str) -> bool {
        line.contains(&format!(" target={target} ")) && line.contains(&format!(" kind={kind} "))
    }

    /// Read one `u64`-rendered field out of a captured row.
    fn row_u64(line: &str, name: &str) -> u64 {
        row_field(line, name)
            .parse()
            .unwrap_or_else(|e| panic!("field {name} did not render a u64 in {line:?}: {e}"))
    }

    /// Read one `bool`-rendered field out of a captured row.
    fn row_bool(line: &str, name: &str) -> bool {
        row_field(line, name)
            .parse()
            .unwrap_or_else(|e| panic!("field {name} did not render a bool in {line:?}: {e}"))
    }

    fn row_field<'a>(line: &'a str, name: &str) -> &'a str {
        let needle = format!(" {name}=");
        let start = line
            .find(&needle)
            .unwrap_or_else(|| panic!("field {name} is absent from row {line:?}"))
            + needle.len();
        line[start..].split(' ').next().unwrap_or("")
    }

    /// Split a capture into successive passes: every row strictly after the
    /// previous pass row up to and including its own pass row (Step 1's frozen
    /// "Pass individuation" rule — the pass row is always emitted last).
    fn split_into_passes(rows: &[String]) -> Vec<Vec<&str>> {
        let mut passes = Vec::new();
        let mut current = Vec::new();
        for line in rows {
            current.push(line.as_str());
            if is_row(
                line,
                "topgun_server::tombstone_frontier::residency",
                "prune_pass",
            ) {
                passes.push(std::mem::take(&mut current));
            }
        }
        passes
    }

    /// R2.1/R2.2/AC3: the seven-exit identity holds **per epoch**, exactly as it
    /// already holds per pass — read off the settlement row, the only transport
    /// `PruneEpochRecord` has (it carries no Prometheus series of its own).
    ///
    /// The six-exit fixture drains six epochs of width 1, one ref each, so
    /// every epoch's settlement row has `considered == 1` and exactly one of
    /// the exit terms `== 1` — a per-epoch identity that would read exactly
    /// as "true" on a settlement row wired to the wrong per-epoch counter (all
    /// zero on one side), which is why each epoch's OWN nonzero exit is also
    /// checked below rather than only the sum.
    ///
    /// The cancelled term is summed here too and reads 0 on every row: this
    /// workload's one pass runs to completion, so no ref leaves through it.
    /// Reading it anyway is what keeps the identity a SEVEN-term one — a term
    /// omitted from the sum is a term the identity stops being able to see, and
    /// the exit it names is exactly the one a cancelled pass depends on.
    #[tokio::test]
    async fn per_epoch_seven_exit_identity_holds_on_the_settlement_row() {
        let (guard, sink) = capture_tracing_rows();
        let fixture = build_six_exit_fixture();
        let (_outcome, _handles) = run_six_exit_prune_workload(fixture).await;
        drop(guard);
        let rows = sink.lock().unwrap().clone();

        // The settlement row carries no `kind` field, so filter on target alone
        // (`is_row` requires both target and kind).
        let settlement_rows: Vec<&str> = rows
            .iter()
            .map(String::as_str)
            .filter(|l| l.contains(" target=topgun_server::tombstone_frontier::settlement "))
            .collect();

        assert_eq!(
            settlement_rows.len(),
            6,
            "one settlement row per drained epoch, six epochs drained; \
             capture was:\n{rows:#?}"
        );

        let mut considered_sum = 0u64;
        let mut dropped_sum = 0u64;
        let mut restored_evicted_sum = 0u64;
        for row in &settlement_rows {
            let considered = row_u64(row, "considered");
            let dropped = row_u64(row, "dropped");
            let matched_nothing = row_u64(row, "matched_nothing");
            let absent = row_u64(row, "absent");
            let restored_read_error = row_u64(row, "restored_read_error");
            let restored_evicted = row_u64(row, "restored_evicted");
            let restored_write_error = row_u64(row, "restored_write_error");
            let restored_cancelled = row_u64(row, "restored_cancelled");
            assert_eq!(
                considered,
                dropped
                    + matched_nothing
                    + absent
                    + restored_read_error
                    + restored_evicted
                    + restored_write_error
                    + restored_cancelled,
                "the per-epoch seven-exit identity must hold on this settlement \
                 row: {row:?}"
            );
            assert_eq!(considered, 1, "one ref per epoch at epoch width 1: {row:?}");
            considered_sum += considered;
            dropped_sum += dropped;
            restored_evicted_sum += restored_evicted;
        }
        assert_eq!(considered_sum, 6, "six epochs, one ref each");
        assert_eq!(
            dropped_sum, 2,
            "two of the six epochs reclaim durably (kdrop, and kevict through the \
             materializing write); the other four leave their tag in place"
        );
        assert_eq!(
            restored_evicted_sum, 0,
            "the evicted key is reclaimed, not restored, with the default store"
        );
    }

    /// AC4a: the pass row fires on **every** `prune_epoch_tombstones`
    /// invocation, empty drains included, on the same residency target the
    /// entry/exit rows use, with `kind = "prune_pass"` and the right
    /// `considered` / `empty_drain` values (R2.5, R2.5a, R2.5b).
    ///
    /// The six-exit workload runs an explicit `prune_epoch_tombstones` pass
    /// while its prune gates are still shut, ahead of the draining call at the
    /// end (the same pass `prune_exit_ledger_sums_to_considered` pins with
    /// `empty_drains >= 1`), so a single run of it already exercises both an
    /// empty-drain pass and a draining one — no hand-rolled second invocation
    /// needed, and no exact pass-row count assumed.
    #[tokio::test]
    async fn pass_row_fires_on_every_invocation_including_an_empty_drain() {
        let (guard, sink) = capture_tracing_rows();
        let fixture = build_six_exit_fixture();
        let (_outcome, _handles) = run_six_exit_prune_workload(fixture).await;
        drop(guard);
        let rows = sink.lock().unwrap().clone();

        let pass_rows: Vec<&str> = rows
            .iter()
            .map(String::as_str)
            .filter(|l| {
                is_row(
                    l,
                    "topgun_server::tombstone_frontier::residency",
                    "prune_pass",
                )
            })
            .collect();

        assert!(
            pass_rows.len() >= 2,
            "the workload runs an explicit pass while its prune gates are shut, \
             so at least one pass row is expected on top of its own draining \
             call; capture was:\n{rows:#?}"
        );
        assert!(
            pass_rows
                .iter()
                .any(|r| row_u64(r, "considered") == 0 && row_bool(r, "empty_drain")),
            "at least one pass row must report an empty drain (considered=0, \
             empty_drain=true); capture was:\n{rows:#?}"
        );
        // The workload's own DRAINING `prune_epoch_tombstones` call is the LAST
        // invocation of the run — its shut-gate pass runs strictly before the
        // gates open — so it is deterministically the capture's last pass row.
        // Cited by name, not by line: a same-file line number is falsified by
        // any insertion above it without anything failing.
        let last = pass_rows.last().expect("at least one pass row exists");
        assert_eq!(
            row_u64(last, "considered"),
            6,
            "the workload's draining call is the last invocation and \
             drains all six seeded refs: {last:?}"
        );
        assert!(
            !row_bool(last, "empty_drain"),
            "the workload's draining call is a non-empty drain: {last:?}"
        );
    }

    /// Exactly one `::residency` emit site names this target in this file
    /// (AC4a's mechanical check, `rg -n 'target: "topgun_server::tombstone_\
    /// frontier::residency"' … crdt.rs`) — asserted here too, over this file's
    /// own source, so a second emit site fails the lib suite and not only the
    /// grep the human checklist runs separately.
    #[test]
    fn exactly_one_residency_emit_site_in_this_file() {
        const SOURCE: &str = include_str!("crdt.rs");
        let count = SOURCE
            .matches("target: \"topgun_server::tombstone_frontier::residency\"")
            .count();
        assert_eq!(
            count, 1,
            "AC4a requires exactly one ::residency emit site in this file, \
             beside the existing observe_pass call"
        );
    }

    /// Step 1's bridge identities, evaluated over a driven pass in this file's
    /// own fixture (the full D-T evaluation over `D5` is `sim/tombstone_gc_\
    /// proof.rs`'s job; this is the local confirmation that both terms are
    /// actually reachable together on the ONE `tracing` transport, which is
    /// what makes that later evaluation possible at all):
    ///
    /// - **I1**: `Σ_e R_obs(e) == K_p`, `R_obs` read off each pass's `epoch_\
    ///   exit` rows (`removed_refs_observed`), `K_p` off that SAME pass's pass
    ///   row (`considered`).
    /// - **I2**: `E_p == (Σ_e R_obs(e) == 0)`, `E_p` read off the same pass
    ///   row's `empty_drain`.
    ///
    /// Evaluated over EVERY pass the six-exit workload's run individuates —
    /// split by [`split_into_passes`]'s frozen rule, so each pass's own rows
    /// are summed separately rather than pooled across the whole capture. The
    /// workload runs an explicit `prune_epoch_tombstones` pass while its gates
    /// are shut, ahead of its draining call (see the pass-row test above), so a
    /// single run already produces both an empty-drain pass and a draining pass
    /// without a hand-rolled second invocation or an assumed exact pass count.
    #[tokio::test]
    async fn i1_i2_pass_identity_holds_on_an_empty_and_a_draining_pass() {
        let (guard, sink) = capture_tracing_rows();
        let fixture = build_six_exit_fixture();
        let (_outcome, _handles) = run_six_exit_prune_workload(fixture).await;
        drop(guard);
        let rows = sink.lock().unwrap().clone();

        let passes = split_into_passes(&rows);
        assert!(
            passes.len() >= 2,
            "the workload's explicit shut-gate pass must individuate a pass on \
             top of its own draining call; capture was:\n{rows:#?}"
        );

        let mut saw_empty = false;
        let mut saw_draining = false;
        for pass_rows in &passes {
            let pass_row = pass_rows
                .last()
                .expect("a pass's own rows always end with its pass row");
            assert!(
                is_row(
                    pass_row,
                    "topgun_server::tombstone_frontier::residency",
                    "prune_pass"
                ),
                "a pass's last row must be its own pass row: {pass_row:?}"
            );
            let k_p = row_u64(pass_row, "considered");
            let e_p = row_bool(pass_row, "empty_drain");

            let r_obs_sum: u64 = pass_rows
                .iter()
                .filter(|l| {
                    is_row(
                        l,
                        "topgun_server::tombstone_frontier::residency",
                        "epoch_exit",
                    )
                })
                .map(|l| row_u64(l, "removed_refs_observed"))
                .sum();

            assert_eq!(
                r_obs_sum, k_p,
                "I1: the sum of a pass's own epoch_exit removed_refs_observed \
                 must equal that SAME pass's considered; pass rows were:\n{pass_rows:?}"
            );
            assert_eq!(
                e_p,
                r_obs_sum == 0,
                "I2: empty_drain must equal (Σ removed_refs_observed == 0) for \
                 the same pass; pass rows were:\n{pass_rows:?}"
            );

            if e_p {
                saw_empty = true;
            } else {
                saw_draining = true;
            }
        }

        // Both regimes must actually appear, or I1/I2 above would hold
        // vacuously over only one of them.
        assert!(
            saw_empty,
            "at least one pass in the capture must be an empty drain; \
             capture was:\n{rows:#?}"
        );
        assert!(
            saw_draining,
            "at least one pass in the capture must be a draining pass; \
             capture was:\n{rows:#?}"
        );
        // The workload's own DRAINING `prune_epoch_tombstones` call is the last
        // invocation of the run, so it is deterministically the capture's last
        // pass. Cited by name, not by line, for the reason given at the sibling
        // assertion above.
        assert_eq!(
            row_u64(passes.last().unwrap().last().unwrap(), "considered"),
            6,
            "the last pass in the capture must be the workload's own draining \
             call over all six seeded refs"
        );
    }

    /// The prune record is INSTRUMENT-NEUTRAL: arming it moves no tombstone
    /// bytes and reclaims no differently.
    ///
    /// Behavioural limb: one fixed workload run twice, once with the record
    /// emitting and once with it inert, produces identical isolated gauge deltas
    /// and an identical reclaim outcome — same durable tombstone sets, same
    /// dropped count, same restored refs.
    ///
    /// Structural limb: the gauge decrement is where it was before the record
    /// existed. `prune_epoch_tombstones` still names exactly ONE
    /// `sub_tombstone_bytes` call, still in the post-write `Ok(_)` arm behind
    /// `dropped`; the recorder body names no tombstone-byte counter at all; and
    /// `apply_or_delta` stays counter-free. The behavioural limb cannot see a
    /// counter on a path it happens not to drive, which is what the structural
    /// one is for.
    #[test]
    fn prune_record_armed_disarmed_gauge_neutral() {
        const SOURCE: &str = include_str!("crdt.rs");
        const RECORDER_SOURCE: &str = include_str!("../../tombstone_frontier_impl.rs");

        let (armed_outcome, armed_delta, armed_render) = six_exit_run(true);
        let (disarmed_outcome, disarmed_delta, disarmed_render) = six_exit_run(false);

        // Arming witness: the two runs really did differ in whether the record
        // emitted, so the equalities below are not comparing a run against
        // itself.
        assert_eq!(
            rendered_counter(&armed_render, METRIC_PRUNE_CONSIDERED_TOTAL),
            6,
            "the armed run must write its prune-record series, populated; \
             render was:\n{armed_render}"
        );
        assert!(
            !disarmed_render.contains("topgun_or_prune_"),
            "the disarmed run must write no prune-record series at all; render \
             was:\n{disarmed_render}"
        );
        // The gauge comparison is made over the isolated SINK's delta, not over
        // either render: the sink deliberately replaces the process gauge for
        // the scope's duration, so `topgun_ormap_tombstone_bytes` is absent from
        // both renders by construction. That is what makes the delta exact
        // rather than a reading of whatever else the test binary was doing.
        assert_eq!(
            armed_delta, disarmed_delta,
            "arming the prune record must move no tombstone-gauge bytes"
        );
        assert_eq!(
            armed_outcome, disarmed_outcome,
            "arming the prune record must reclaim exactly what the disarmed run \
             reclaims, ref for ref"
        );
        assert_eq!(
            armed_outcome.dropped_observed, 2,
            "the comparison is over a run that actually reclaimed something"
        );

        let start = SOURCE
            .find("pub(crate) async fn prune_epoch_tombstones(")
            .expect("the prune loop is defined in this file");
        let tail = &SOURCE[start..];
        let end = tail
            .find("\n}\n")
            .expect("the prune body closes at a column-0 brace");
        let body = &tail[..end];

        assert_eq!(
            body.matches("sub_tombstone_bytes").count(),
            1,
            "the prune must name exactly one tombstone-byte decrement; a second \
             one double-counts a reclaim and a zeroth one strands the gauge"
        );
        let after_match = body
            .split_once("match result {")
            .expect("the prune dispatches on the write result")
            .1;
        let ok_arm = after_match
            .find("Ok(_) => {")
            .expect("the write result has a success arm");
        let err_arm = after_match
            .find("Err(e) => {")
            .expect("the write result has a failure arm");
        let call = after_match
            .find("sub_tombstone_bytes")
            .expect("the decrement is inside the result dispatch");
        assert!(
            ok_arm < call && call < err_arm,
            "the decrement must sit in the post-write success arm: the gauge \
             tracks bytes actually gone from storage, not bytes removed from an \
             in-memory copy"
        );
        let guard_to_call = after_match[ok_arm..call]
            .rsplit_once("if dropped {")
            .expect("the decrement sits behind the `dropped` guard")
            .1;
        assert!(
            !guard_to_call.contains(['{', '}', ';']),
            "the decrement must be the first statement of the `if dropped` \
             block, found intervening code: {guard_to_call:?}"
        );

        for anchor in [
            "impl MetricsPruneRecorder {",
            "impl PruneRecordObserver for MetricsPruneRecorder {",
        ] {
            let start = RECORDER_SOURCE
                .find(anchor)
                .unwrap_or_else(|| panic!("`{anchor}` is defined in tombstone_frontier_impl.rs"));
            let recorder_tail = &RECORDER_SOURCE[start..];
            let recorder_end = recorder_tail
                .find("\n}\n")
                .expect("the block closes at a column-0 brace");
            assert!(
                !recorder_tail[..recorder_end].contains("_tombstone_bytes"),
                "the prune recorder must name no tombstone-byte counter, found \
                 one in `{anchor}`"
            );
        }

        // Split needle: `the_or_algebra_has_exactly_one_implementation` counts
        // this literal package-wide to catch a second copy of the OR algebra, and
        // a scanning literal is not an implementation — writing it whole would
        // grow that guard's carve-out instead of leaving its baseline alone.
        let apply_start = SOURCE
            .find(concat!("pub(crate) fn ", "apply_or_delta("))
            .expect("the apply seam is defined in this file");
        let apply_tail = &SOURCE[apply_start..];
        let apply_end = apply_tail
            .find("\n}\n")
            .expect("the apply's body closes at a column-0 brace");
        assert!(
            !apply_tail[..apply_end].contains("_tombstone_bytes"),
            "the apply must stay counter-free: a delta-fold recovery caller \
             reconstructs state through it and must not perturb a gauge whose \
             post-recovery truth comes from the boot re-baseline"
        );
    }

    /// Op-path data-loss guard: the OR write path has NO forgotten-client gate,
    /// so a NOT-yet-ACKed (untracked) device's `CLIENT_OP` / `OP_BATCH` OR writes
    /// are APPLIED and acked even with tombstone protection active — never
    /// silently acked-and-dropped. This pins a regression class: `OP_ACK` clears
    /// the client oplog, so any future op-path gate keyed on unknown==forgotten
    /// would turn an ack into permanent client-side data loss.
    /// Build a frontier-gated `CrdtService` with protection ARMED and an
    /// IDENTIFIABLE-but-untracked device connection bound (device_id set, no
    /// frontier cursor → reads as forgotten). A future op-path gate keyed on
    /// connection → resolve_client_id → is_forgotten would consult the frontier
    /// for this writer and (wrongly) reject — the guard below asserts it must not.
    async fn armed_service_with_untracked_device(
    ) -> (Arc<CrdtService>, Arc<RecordStoreFactory>, ConnectionId) {
        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let frontier = Arc::new(TombstoneFrontier::new(None));
        frontier.set_epoch_width(1);
        let svc = Arc::new(
            CrdtService::new(
                Arc::clone(&factory),
                Arc::clone(&registry),
                make_validator(),
                query_registry,
                Arc::new(SchemaService::new()),
            )
            .with_frontier(Arc::clone(&frontier)),
        );
        let (handle, _rx) = registry.register(
            ConnectionKind::Client,
            &crate::network::config::ConnectionConfig::default(),
        );
        handle.metadata.write().await.device_id = Some("dev-untracked".to_string());
        let conn = handle.id;
        frontier.stamp_tombstone("m", "seed", "seed-tag"); // current_epoch = 1
        frontier.set_durable_epoch_watermark(1000); // protection active
        assert!(frontier.is_protection_active());
        assert!(
            frontier.is_forgotten(&frontier_client_id(None, "dev-untracked")),
            "the writer is untracked (forgotten) from the frontier's view"
        );
        (svc, factory, conn)
    }

    /// The device behind an admitted OR add is waited for by the prune before the add changes
    /// its slot (`TG-OR-010`); nobody else gets a claim here.
    #[tokio::test]
    async fn a_device_that_adds_is_waited_for() {
        use crate::reclamation_registry::{ClaimScope, ReclamationBoundary as _};
        use topgun_core::messages::base::ClientOp;
        let or_add = |key: &str| ClientOp {
            id: Some(format!("add-{key}")),
            map_name: "m".to_string(),
            key: key.to_string(),
            or_record: Some(Some(topgun_core::ORMapRecord {
                value: rmpv::Value::from(1),
                timestamp: make_timestamp(),
                tag: "R".to_string(),
                ttl_ms: None,
            })),
            ..Default::default()
        };
        let or_remove = |key: &str, tag: &str| ClientOp {
            or_record: None,
            or_tag: Some(Some(tag.to_string())),
            ..or_add(key)
        };
        let frame = |ctx: OperationContext, ops: &[ClientOp], batch: bool| {
            if batch {
                Operation::OpBatch {
                    ctx,
                    payload: OpBatchMessage {
                        payload: topgun_core::messages::OpBatchPayload {
                            ops: ops.to_vec(),
                            ..Default::default()
                        },
                    },
                }
            } else {
                Operation::ClientOp {
                    ctx,
                    payload: ClientOpMessage {
                        payload: ops[0].clone(),
                    },
                }
            }
        };
        let device = frontier_client_id(None, "dev-untracked");
        let over = |conn: Option<ConnectionId>| {
            let mut ctx = make_ctx_for_key("k1");
            ctx.connection_id = conn;
            ctx
        };

        for batch in [false, true] {
            let (svc, factory, conn) = armed_service_with_untracked_device().await;
            let frontier = Arc::clone(svc.frontier.as_ref().expect("wired"));
            let ceiling = || frontier.reclamation().prune_ceiling(ClaimScope::Global);
            assert_eq!(ceiling(), 0, "fixture: nobody is waited for");
            let mut parked = svc.test_park_before_acquire("m", "k1");
            let op = frame(over(Some(conn)), &[or_add("k1")], batch);
            let adding = tokio::spawn(Arc::clone(&svc).oneshot(op));
            parked.wait_parked().await;
            assert_eq!(ceiling(), 1, "batch {batch}: before the slot changes");
            assert!(read_or_map(&factory, "m", "k1").await.0.is_empty());
            // Whoever removes the value now does so at the epoch of the claim or a later one.
            frontier.stamp_tombstone("m", "k1", "R");
            assert_eq!(ceiling(), 1);
            parked.release();
            adding.await.expect("join").expect("accepted");
            assert!(!frontier.is_tracked(&device), "waited for, not admitted");
        }

        for (case, ops) in [
            ("no OR add", vec![or_remove("k1", "R")]),
            (
                "a refused frame",
                vec![or_add("k1"), or_remove("k1", "a|b")],
            ),
        ] {
            let (svc, _, conn) = armed_service_with_untracked_device().await;
            let answer = Arc::clone(&svc)
                .oneshot(frame(over(Some(conn)), &ops, true))
                .await;
            assert_eq!(answer.is_err(), ops.len() > 1, "fixture: {case}");
            let frontier = svc.frontier.as_ref().expect("wired");
            assert_eq!(frontier.reclamation().claim(&device), None, "{case}");
        }

        // A connection without a device identity, and HTTP.
        let (svc, _, conn) = armed_service_with_untracked_device().await;
        let handle = svc.connection_registry.get(conn).expect("connected");
        handle.metadata.write().await.device_id = None;
        let mut http = over(None);
        http.caller_origin = CallerOrigin::HttpClient;
        http.principal = Some(topgun_core::Principal {
            id: "user".to_string(),
            roles: Vec::new(),
            tenant: None,
            kind: topgun_core::types::PrincipalKind::User,
        });
        for ctx in [over(Some(conn)), http] {
            for batch in [false, true] {
                Arc::clone(&svc)
                    .oneshot(frame(ctx.clone(), &[or_add("k1")], batch))
                    .await
                    .expect("accepted");
            }
        }
        let frontier = svc.frontier.as_ref().expect("wired");
        assert_eq!(frontier.reclamation().live_claims(ClaimScope::Global), 0);
    }

    /// The first add of a device nobody waited for asks for a prune pass, but only once it is
    /// applied: the add may be one the server had applied and seen removed, and then the
    /// tombstone that this pass will take is what tells.
    #[tokio::test]
    async fn a_new_pin_wakes_the_prune_after_its_add_is_applied() {
        for batch in [false, true] {
            let (svc, factory, conn) = armed_service_with_untracked_device().await;
            let frontier = Arc::clone(svc.frontier.as_ref().expect("wired"));
            seed_or_tombstone(&svc, "k1", "X", "R").await;
            seed_or_tombstone(&svc, "k2", "other", "S").await;
            let wake = frontier.prune_wake();
            let requested = || async {
                tokio::time::timeout(std::time::Duration::from_millis(1), wake.notified())
                    .await
                    .is_ok()
            };
            assert!(requested().await, "fixture: by the removes");

            let mut op = or_add_op("m", "k1", "X", "R");
            if let Operation::ClientOp { ctx, payload } = op {
                let mut ctx = ctx;
                ctx.connection_id = Some(conn);
                op = if batch {
                    Operation::OpBatch {
                        ctx,
                        payload: OpBatchMessage {
                            payload: topgun_core::messages::OpBatchPayload {
                                ops: vec![payload.payload],
                                ..Default::default()
                            },
                        },
                    }
                } else {
                    Operation::ClientOp { ctx, payload }
                };
            } else {
                panic!("fixture: a client op");
            }
            let mut parked = svc.test_park_before_acquire("m", "k1");
            let resend = tokio::spawn(Arc::clone(&svc).oneshot(op));
            parked.wait_parked().await;
            if requested().await {
                prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;
            }
            parked.release();
            resend.await.expect("join").expect("accepted");
            let (live, removed) = read_or_map(&factory, "m", "k1").await;
            assert!(live.is_empty(), "batch {batch}: the removed value is back");
            assert_eq!(removed, vec!["R".to_string()], "batch {batch}");

            assert!(requested().await, "batch {batch}: by the pin");
            prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;
            assert!(read_or_map(&factory, "m", "k1").await.1.is_empty());
        }
    }

    #[tokio::test]
    async fn oppath_or_writes_from_untracked_device_are_applied_not_dropped() {
        let (svc, factory, conn) = armed_service_with_untracked_device().await;

        // CLIENT_OP OR_ADD from the untracked, identified device → applied + acked
        // (never a silent drop; `.expect` fails on any error/reject).
        let or_rec1 = topgun_core::ORMapRecord {
            value: rmpv::Value::String("v1".into()),
            timestamp: make_timestamp(),
            tag: "R1".to_string(),
            ttl_ms: None,
        };
        let mut ctx1 = make_ctx_for_key("k1");
        ctx1.connection_id = Some(conn);
        Arc::clone(&svc)
            .oneshot(Operation::ClientOp {
                ctx: ctx1,
                payload: topgun_core::messages::ClientOpMessage {
                    payload: topgun_core::messages::base::ClientOp {
                        id: Some("add-R1".to_string()),
                        map_name: "m".to_string(),
                        key: "k1".to_string(),
                        or_record: Some(Some(or_rec1)),
                        ..Default::default()
                    },
                },
            })
            .await
            .expect("client_op must not error");
        // The write lands (a live record exists), under the client's "R1"
        // (TG-OR-009) — what matters for the data-loss guard is that the write is
        // applied, never silently acked-and-dropped.
        assert_eq!(
            read_or_map(&factory, "m", "k1").await.0.len(),
            1,
            "untracked device's CLIENT_OP OR_ADD is applied even under active protection"
        );

        // OP_BATCH OR_ADD from the same untracked device → OpAck + applied.
        let or_rec2 = topgun_core::ORMapRecord {
            value: rmpv::Value::String("v2".into()),
            timestamp: make_timestamp(),
            tag: "R2".to_string(),
            ttl_ms: None,
        };
        let mut ctx2 = make_ctx_for_key("k2");
        ctx2.connection_id = Some(conn);
        let batch = Operation::OpBatch {
            ctx: ctx2,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops: vec![topgun_core::messages::base::ClientOp {
                        id: Some("batch-R2".to_string()),
                        map_name: "m".to_string(),
                        key: "k2".to_string(),
                        or_record: Some(Some(or_rec2)),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            },
        };
        let resp = Arc::clone(&svc)
            .oneshot(batch)
            .await
            .expect("op_batch must not error");
        assert!(
            matches!(resp, OperationResponse::Message(ref m) if matches!(**m, Message::OpAck(_))),
            "op_batch is acked (the ack that clears the client oplog)"
        );
        assert_eq!(
            read_or_map(&factory, "m", "k2").await.0.len(),
            1,
            "untracked device's OP_BATCH OR_ADD is applied — the acked write is durable, not dropped"
        );
    }

    /// Reads back the stored OR-Map for a key at its hash partition.
    async fn read_or_map(
        factory: &Arc<RecordStoreFactory>,
        map: &str,
        key: &str,
    ) -> (Vec<String>, Vec<String>) {
        let store = factory.get_or_create(map, hash_to_partition(key));
        let value = store.get(key, false).await.unwrap().map(|r| r.value);
        match value {
            Some(RecordValue::OrMap {
                records,
                tombstones,
            }) => {
                let mut tags: Vec<String> = records.into_iter().map(|e| e.tag).collect();
                tags.sort();
                let mut tombs = tombstones;
                tombs.sort();
                (tags, tombs)
            }
            Some(RecordValue::OrTombstones { tags }) => {
                let mut tombs = tags;
                tombs.sort();
                (Vec::new(), tombs)
            }
            Some(RecordValue::Lww { .. }) | None => (Vec::new(), Vec::new()),
        }
    }

    /// Like `read_or_map` but pairs each surviving tag with its record value
    /// (debug-formatted), so convergence assertions catch value divergence and
    /// not merely tag/tombstone-set divergence. The reused-tag proptest pool makes
    /// this matter: two stores could agree on the surviving tag set yet disagree on
    /// which value won for a given tag.
    async fn read_or_map_full(
        factory: &Arc<RecordStoreFactory>,
        map: &str,
        key: &str,
    ) -> (Vec<(String, String)>, Vec<String>) {
        let store = factory.get_or_create(map, hash_to_partition(key));
        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap {
                records,
                tombstones,
            }) => {
                let mut pairs: Vec<(String, String)> = records
                    .into_iter()
                    .map(|e| (e.tag, format!("{:?}", e.value)))
                    .collect();
                pairs.sort();
                let mut tombs = tombstones;
                tombs.sort();
                (pairs, tombs)
            }
            Some(RecordValue::OrTombstones { tags }) => {
                let mut tombs = tags;
                tombs.sort();
                (Vec::new(), tombs)
            }
            Some(RecordValue::Lww { .. }) | None => (Vec::new(), Vec::new()),
        }
    }

    /// Returns the survivor values (not tags) for a key, for human-readable
    /// assertions like "play survives".
    async fn read_or_map_values(
        factory: &Arc<RecordStoreFactory>,
        map: &str,
        key: &str,
    ) -> Vec<String> {
        let store = factory.get_or_create(map, hash_to_partition(key));
        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap { records, .. }) => records
                .into_iter()
                .map(|e| format!("{:?}", e.value))
                .collect(),
            _ => Vec::new(),
        }
    }

    // -- What a policy condition is asked about --

    /// What a value says: names sorted, floats of one width. Two values that say the
    /// same are one to a condition.
    fn content(value: &rmpv::Value) -> String {
        match value {
            rmpv::Value::Map(fields) => {
                let mut fields: Vec<String> = (fields.iter())
                    .map(|(name, value)| format!("{name:?}: {}", content(value)))
                    .collect();
                fields.sort();
                format!("{{{}}}", fields.join(", "))
            }
            rmpv::Value::Array(items) => {
                let items: Vec<String> = items.iter().map(content).collect();
                format!("[{}]", items.join(", "))
            }
            rmpv::Value::F32(n) => format!("{:?}", rmpv::Value::F64(f64::from(*n))),
            other => format!("{other:?}"),
        }
    }

    /// TG-AUTHZ-003: the layer allows an op exactly if what the service stores of it,
    /// read back after the same op ran without the layer, says what was sent, and the
    /// condition allows it.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn what_a_condition_judges_is_what_the_service_stores() {
        use crate::service::domain::predicate::{evaluate_policy_condition_on, EvalContext};
        use crate::service::middleware::authorization::AuthorizationLayer;
        use crate::service::policy::{
            InMemoryPolicyStore, PermissionAction, PermissionPolicy, PolicyEffect, PolicyEvaluator,
            PolicyStore,
        };
        use rand::rngs::StdRng;
        use rand::{Rng, SeedableRng};
        use rmpv::Value as V;
        use topgun_core::messages::base::{PredicateNode, PredicateOp as Op};
        use tower::Layer;

        fn scalar(rng: &mut StdRng) -> V {
            match rng.random_range(0..10) {
                0..=2 => V::from(1),
                3 => V::from("bad"),
                4 => V::Nil,
                5 => V::from(u64::MAX - rng.random_range(0..2)),
                6 => V::Ext(-1, vec![0, 0, 0, 1]),
                7 => V::F32(1.5),
                8 => V::from(-3),
                _ => V::Binary(b"bad".to_vec()),
            }
        }

        /// A few names only, so that two of them often name one stored field.
        fn object(rng: &mut StdRng, depth: u32) -> V {
            let fields = (0..rng.random_range(0..5)).map(|_| {
                let name = match rng.random_range(0..12) {
                    0..=4 => V::from("x"),
                    5 => V::from("o"),
                    6 => V::from("5"),
                    7 => V::from(5),
                    8 => V::from("true"),
                    9 => V::from(true),
                    10 => V::Nil,
                    _ => V::Binary(b"x".to_vec()),
                };
                (name, value(rng, depth + 1))
            });
            V::Map(fields.collect())
        }

        fn value(rng: &mut StdRng, depth: u32) -> V {
            match rng.random_range(0..10) {
                0..=1 if depth < 3 => object(rng, depth),
                2 if depth < 3 => V::Array(vec![scalar(rng), scalar(rng)]),
                _ => scalar(rng),
            }
        }

        fn condition(rng: &mut StdRng) -> PredicateNode {
            let attribute = ["x", "x", "x", "x.x", "o", "5", "true", "nil"][rng.random_range(0..8)];
            let (op, given) = match rng.random_range(0..9) {
                0 | 1 => (Op::Eq, V::from(1)),
                2 => (Op::Eq, V::from("bad")),
                3 => (Op::Lt, V::from(0)),
                4 => (Op::Gt, V::from(1000)),
                5 => (Op::In, V::Array(vec![V::from(1), V::from(1.5)])),
                6 => (Op::Eq, V::Map(vec![("x".into(), V::from(1.5))])),
                7 => (Op::IsNull, V::Nil),
                _ => (Op::IsNotNull, V::Nil),
            };
            let node = PredicateNode {
                op,
                attribute: Some(attribute.to_string()),
                value: Some(given),
                ..Default::default()
            };
            if rng.random_bool(0.5) {
                return node;
            }
            PredicateNode {
                op: Op::Not,
                children: Some(vec![node]),
                ..Default::default()
            }
        }

        const TAG: &str = "1:0:c";
        let mut rng = StdRng::seed_from_u64(478);
        let (mut altered, mut refused, mut allowed) = (0, 0, 0);
        let (mut unseen, mut null_adds) = (0, 0);
        for case in 0..6_000 {
            // Mostly puts; else any mix of what decides the class of an op.
            let plain_put = rng.random_bool(0.7);
            let mut some = |chance: f64| !plain_put && rng.random_bool(chance);
            let (typed, tombstone, with_add, null_add, with_tag) =
                (some(0.3), some(0.1), some(0.4), some(0.6), some(0.4));
            let no_record = some(0.4);
            let sent = if rng.random_bool(0.9) {
                object(&mut rng, 0)
            } else {
                value(&mut rng, 0)
            };
            let record = topgun_core::LWWRecord {
                value: rng.random_bool(0.95).then(|| sent.clone()),
                timestamp: make_timestamp(),
                ttl_ms: None,
            };
            let add = topgun_core::ORMapRecord {
                value: object(&mut rng, 0),
                timestamp: make_timestamp(),
                tag: TAG.to_string(),
                ttl_ms: None,
            };
            let op = ClientOp {
                id: Some(format!("op-{case}")),
                map_name: "m".to_string(),
                key: "k".to_string(),
                op_type: typed.then(|| "REMOVE".to_string()),
                record: match (tombstone, no_record) {
                    (true, _) => Some(None),
                    (false, true) => None,
                    (false, false) => Some(Some(record.clone())),
                },
                or_record: match (with_add, null_add) {
                    (true, _) => Some(Some(add)),
                    (false, true) => Some(None),
                    (false, false) => None,
                },
                or_tag: with_tag.then(|| Some(TAG.to_string())),
                ..Default::default()
            };
            let operation = || Operation::ClientOp {
                ctx: make_ctx_for_key("k"),
                payload: topgun_core::messages::ClientOpMessage {
                    payload: op.clone(),
                },
            };

            let (service, factory) = make_service_with_factory();
            service.oneshot(operation()).await.unwrap();
            let read = |factory: Arc<RecordStoreFactory>| async move {
                let store = factory.get_or_create("m", hash_to_partition("k"));
                store.get("k", false).await.unwrap().map(|r| r.value)
            };
            let without_fields = |value: V| {
                if value.is_nil() {
                    V::Map(Vec::new())
                } else {
                    value
                }
            };
            let applied = read(factory).await;
            let (as_sent, as_stored) = match &applied {
                // An add: its value is not shown.
                Some(RecordValue::OrMap { records, .. }) if !records.is_empty() => (V::Nil, V::Nil),
                Some(RecordValue::Lww { value, .. }) => (
                    without_fields(record.value.clone().unwrap_or(V::Nil)),
                    without_fields(value_to_rmpv(value)),
                ),
                // A remove.
                _ => (V::Map(Vec::new()), V::Map(Vec::new())),
            };

            let condition = condition(&mut rng);
            let effect = if rng.random_bool(0.5) {
                PolicyEffect::Allow
            } else {
                PolicyEffect::Deny
            };
            let deny = effect == PolicyEffect::Deny;
            let resource = V::Map(vec![("map".into(), "m".into()), ("key".into(), "k".into())]);
            let allows = |data: &V| {
                let ctx = EvalContext { auth: None, data };
                evaluate_policy_condition_on(&condition, &ctx, deny, &resource) != deny
            };
            let unaltered = content(&as_sent) == content(&as_stored);
            let expected = unaltered && allows(&as_stored);

            let policies = Arc::new(InMemoryPolicyStore::new());
            let rule = |id: &str, effect, condition| PermissionPolicy {
                id: id.to_string(),
                map_pattern: "*".to_string(),
                key_pattern: None,
                action: PermissionAction::Write,
                effect,
                condition,
            };
            if deny {
                let everything = rule("everything", PolicyEffect::Allow, None);
                policies.upsert_policy(everything).await.unwrap();
            }
            let conditional = rule("generated", effect, Some(condition.clone()));
            policies.upsert_policy(conditional).await.unwrap();
            let (service, factory) = make_service_with_factory();
            let layered =
                AuthorizationLayer::new(Arc::new(PolicyEvaluator::new(policies))).layer(service);
            let result = layered.oneshot(operation()).await;

            let label = format!("case {case}: {effect:?} if {condition:?} on {op:?}");
            let stored = read(factory).await;
            if unaltered {
                assert_eq!(allows(&as_sent), allows(&as_stored), "{label}");
            }
            if expected {
                assert!(result.is_ok(), "{label}: {result:?}");
                assert_eq!(format!("{stored:?}"), format!("{applied:?}"), "{label}");
                allowed += 1;
            } else {
                assert!(
                    matches!(result, Err(OperationError::Forbidden { .. })),
                    "{label}: {result:?}"
                );
                assert!(stored.is_none(), "{label}: {stored:?}");
                refused += 1;
            }
            altered += u32::from(!unaltered);
            unseen += u32::from(as_sent.is_nil());
            let put_of_a_value =
                matches!(&applied, Some(RecordValue::Lww { value, .. }) if *value != Value::Null);
            null_adds += u32::from(op.or_record == Some(None) && with_tag && put_of_a_value);
        }
        eprintln!(
            "stored as another value {altered}, refused {refused}, allowed {allowed}, \
             not shown {unseen}, puts beside a null add {null_adds}"
        );
        assert!(altered >= 500 && refused >= 500 && allowed >= 500);
        assert!(unseen >= 100 && null_adds >= 50);
    }

    // -- Tombstone-bytes gauge is residency-independent --
    //
    // Drives the REAL evict -> rehydrate path via `RecordStore::evict_lru` (the
    // same primitive `EvictionOrchestrator` calls in production) rather than the
    // documented read-path surrogate, since the existing store/factory test
    // infrastructure (a real `RedbDataStore` + `evict_lru`/`get`) makes it
    // practical here — this exercises the actual eviction blind-spot the gauge
    // exists to defend against, not a stand-in for it.
    #[tokio::test]
    async fn or_remove_tombstone_gauge_survives_real_eviction_and_rehydration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let redb_path = dir.path().join("gauge_residency.redb");
        let data_store: Arc<dyn crate::storage::MapDataStore> = Arc::new(
            crate::storage::datastores::RedbDataStore::new(&redb_path).expect("redb open"),
        );
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            data_store,
            Vec::new(),
        ));
        let registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            registry,
            make_validator(),
            query_registry,
            Arc::new(SchemaService::new()),
        ));

        // The whole body runs against a private, zero-based gauge sink, so every
        // snapshot below is this test's own contribution and nothing else's. No
        // ambient OR_REMOVE traffic from parallel tests can reach it, which is
        // what lets the three measurement points be exact equalities.
        let map_name = "gauge_residency_map";
        let key = "item-1";
        let tag = "tag-gauge-residency";

        let ((), net_delta) = crate::storage::tombstone_gauge::with_isolated_gauge(async {
            svc.clone()
                .oneshot(or_add_op(map_name, key, "payload", tag))
                .await
                .expect("or_add must succeed");
            svc.clone()
                .oneshot(or_remove_op(map_name, key, tag))
                .await
                .expect("or_remove must succeed");

            let after_write = crate::storage::record::tombstone_bytes();
            assert_eq!(
                after_write,
                tag.len() as u64,
                "OR_REMOVE must charge the gauge exactly the tag's byte length"
            );

            // Force the record non-resident via the real eviction primitive. The
            // OR_REMOVE above wrote through with `CallerProvenance::CrdtMerge` over a
            // real (non-null) data store, which marks the record clean and therefore
            // evictable.
            let store = factory.get_or_create(map_name, hash_to_partition(key));
            let evicted = store.evict_lru(u32::MAX, false);
            assert!(evicted > 0, "the clean record must be evicted");
            assert!(
                !store.exists_in_memory(key),
                "record must be non-resident after eviction"
            );

            let after_eviction = crate::storage::record::tombstone_bytes();
            assert_eq!(
                after_eviction, after_write,
                "evicting the record must not move the gauge — the accounting is \
                 residency-independent"
            );

            // Rehydrate: `get()` transparently reloads the non-resident record from
            // the datastore. Confirm the tombstone survived the round trip and the
            // gauge did not move.
            let (_, tombstones) = read_or_map(&factory, map_name, key).await;
            assert_eq!(
                tombstones,
                vec![tag.to_string()],
                "tombstone must still be present after rehydration"
            );

            let after_rehydration = crate::storage::record::tombstone_bytes();
            assert_eq!(
                after_rehydration, after_write,
                "rehydrating the record must not re-charge the gauge — a second \
                 charge here is the double-count regression this test pins"
            );
        })
        .await;

        assert_eq!(
            net_delta,
            tag.len() as u64,
            "net scoped delta across the write/evict/rehydrate cycle is one tag"
        );
    }

    // AC1: add-wins — OR_REMOVE of one tag preserves concurrent survivors.
    #[tokio::test]
    async fn or_remove_preserves_concurrent_value_add_wins() {
        let (svc, factory) = make_service_with_factory();

        svc.clone()
            .oneshot(or_add_op("tags", "item-1", "work", "t1"))
            .await
            .unwrap();
        svc.clone()
            .oneshot(or_add_op("tags", "item-1", "play", "t2"))
            .await
            .unwrap();

        let (tags_before, _) = read_or_map(&factory, "tags", "item-1").await;
        assert_eq!(
            tags_before,
            vec!["t1", "t2"],
            "both adds present before remove"
        );

        svc.clone()
            .oneshot(or_remove_op("tags", "item-1", "t1"))
            .await
            .unwrap();

        let (records, tombstones) = read_or_map(&factory, "tags", "item-1").await;
        assert_eq!(
            records,
            vec!["t2"],
            "removing t1 must NOT destroy t2 (add-wins); stored records={records:?}"
        );
        assert_eq!(tombstones, vec!["t1"], "t1 must be tombstoned");

        let survivors = read_or_map_values(&factory, "tags", "item-1").await;
        assert!(
            survivors.iter().any(|v| v.contains("play")),
            "\"play\" (t2) must survive the remove of t1; survivors={survivors:?}"
        );
    }

    // AC2: remove-wins — a tombstoned tag is never resurrected by a later OR_ADD.
    #[tokio::test]
    async fn or_add_after_remove_does_not_resurrect_remove_wins() {
        let (svc, factory) = make_service_with_factory();

        svc.clone()
            .oneshot(or_add_op("tags", "item-2", "hello", "tag-x"))
            .await
            .unwrap();
        svc.clone()
            .oneshot(or_remove_op("tags", "item-2", "tag-x"))
            .await
            .unwrap();
        // Re-add the SAME tag after it was removed — observed-remove forbids resurrection.
        svc.clone()
            .oneshot(or_add_op("tags", "item-2", "hello", "tag-x"))
            .await
            .unwrap();

        let (records, tombstones) = read_or_map(&factory, "tags", "item-2").await;
        assert!(
            !records.contains(&"tag-x".to_string()),
            "tag-x must NOT reappear in visible records after remove (remove-wins); records={records:?}"
        );
        assert_eq!(
            tombstones,
            vec!["tag-x"],
            "tag-x must remain tombstoned; tombstones={tombstones:?}"
        );
    }

    // N concurrent OR_ADDs on the SAME key must
    // all survive — the per-key writer lock now serializes the
    // `store.get` -> merge -> `store.put` RMW inside `apply_single_op`'s
    // OR_ADD branch, so no concurrent add can read stale pre-mutation state
    // and clobber another add's merge on `put`. This proves OR_ADD-vs-OR_ADD
    // ONLY — it does NOT prove OR_ADD-vs-OR_REMOVE interleaving is race-free
    // (that remains 342b's responsibility, see module Context).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_or_adds_on_same_key_lose_no_update() {
        for _ in 0..10 {
            let (svc, factory) = make_service_with_factory();
            let key = "concurrent-or-add-key";
            let n = 20usize;

            let mut handles = Vec::new();
            for i in 0..n {
                let svc = Arc::clone(&svc);
                let tag = format!("t{i}");
                let value = format!("v{i}");
                handles.push(tokio::spawn(async move {
                    svc.oneshot(or_add_op("tags", key, &value, &tag))
                        .await
                        .unwrap();
                }));
            }

            futures_util::future::join_all(handles)
                .await
                .into_iter()
                .for_each(|r| r.expect("task panicked"));

            let (tags, tombstones) = read_or_map(&factory, "tags", key).await;
            assert_eq!(
                tags.len(),
                n,
                "all {n} concurrent OR_ADDs on the same key must survive with no lost update, \
                 got {} survivors: {tags:?}",
                tags.len()
            );
            assert!(
                tombstones.is_empty(),
                "no removes issued; tombstones must stay empty"
            );
        }
    }

    // AC3 (i): apply_single_op convergence — same op set delivered in DIFFERENT
    // orders to two independent stores yields byte-identical OrMap state.
    #[tokio::test]
    async fn convergence_apply_single_op_order_independent() {
        let (svc_a, factory_a) = make_service_with_factory();
        let (svc_b, factory_b) = make_service_with_factory();

        // An interleaved op set with duplicate tags and an add-after-remove.
        let key = "conv-1";
        let ops_order_a: Vec<Operation> = vec![
            or_add_op("tags", key, "a", "ta"),
            or_add_op("tags", key, "b", "tb"),
            or_remove_op("tags", key, "ta"),
            or_add_op("tags", key, "a-dup", "ta"), // resurrection attempt
            or_add_op("tags", key, "c", "tc"),
            or_remove_op("tags", key, "tc"),
        ];
        // Different delivery order to store B (removes before some adds, dup tags).
        let ops_order_b: Vec<Operation> = vec![
            or_add_op("tags", key, "c", "tc"),
            or_add_op("tags", key, "b", "tb"),
            or_remove_op("tags", key, "tc"),
            or_add_op("tags", key, "a", "ta"),
            or_remove_op("tags", key, "ta"),
            or_add_op("tags", key, "a-dup", "ta"),
        ];

        for op in ops_order_a {
            svc_a.clone().oneshot(op).await.unwrap();
        }
        for op in ops_order_b {
            svc_b.clone().oneshot(op).await.unwrap();
        }

        let state_a = read_or_map(&factory_a, "tags", key).await;
        let state_b = read_or_map(&factory_b, "tags", key).await;
        assert_eq!(
            state_a, state_b,
            "apply_single_op convergence: stores must agree on (records, tombstones)"
        );

        // Byte-identical after canonical (sorted) ordering: serialize the sorted
        // unified OrMap and compare bytes, not merely the visible state.
        let canonical = |s: &(Vec<String>, Vec<String>)| rmp_serde::to_vec_named(s).unwrap();
        assert_eq!(
            canonical(&state_a),
            canonical(&state_b),
            "serialized OrMap bytes must be identical after canonical ordering"
        );
        // Sanity: the convergent state is ta-removed, tc-removed, tb survives.
        assert_eq!(state_a.0, vec!["tb"], "only tb survives");
        assert_eq!(state_a.1, vec!["ta", "tc"], "ta and tc tombstoned");

        // Values (not just tags) must converge too: a tag winning with a different
        // value on each store would pass the tag-set check but is still divergence.
        let full_a = read_or_map_full(&factory_a, "tags", key).await;
        let full_b = read_or_map_full(&factory_b, "tags", key).await;
        assert_eq!(
            full_a, full_b,
            "apply_single_op convergence: records (tag→value) AND tombstones must agree"
        );
    }

    // AC3 (ii) + AC4: inbound handle_ormap_push_diff convergence — one store emits
    // an ORMapEntry diff, the other ingests it (and vice-versa); both converge to
    // byte-identical state, tombstones are not discarded, concurrent records are
    // not clobbered.
    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn convergence_handle_ormap_push_diff_both_directions() {
        use crate::service::domain::sync::SyncService;
        use crate::storage::merkle_sync::MerkleSyncManager;
        use topgun_core::messages::{ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload};

        let (svc_a, factory_a) = make_service_with_factory();
        let (svc_b, factory_b) = make_service_with_factory();

        let sync_a = Arc::new(SyncService::new(
            Arc::new(MerkleSyncManager::default()),
            Arc::clone(&factory_a),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));
        let sync_b = Arc::new(SyncService::new(
            Arc::new(MerkleSyncManager::default()),
            Arc::clone(&factory_b),
            Arc::new(ConnectionRegistry::new()),
            Arc::new(QueryRegistry::new()),
        ));

        let key = "conv-diff";
        // Store A: add t1, add t2, remove t1  -> records {t2}, tombstones {t1}
        svc_a
            .clone()
            .oneshot(or_add_op("tags", key, "work", "t1"))
            .await
            .unwrap();
        svc_a
            .clone()
            .oneshot(or_add_op("tags", key, "play", "t2"))
            .await
            .unwrap();
        svc_a
            .clone()
            .oneshot(or_remove_op("tags", key, "t1"))
            .await
            .unwrap();

        // Store B: concurrent add t3 (a survivor that must NOT be clobbered on ingest).
        svc_b
            .clone()
            .oneshot(or_add_op("tags", key, "concurrent", "t3"))
            .await
            .unwrap();

        // Build A's diff entry from its stored OR-Map.
        let store_a = factory_a.get_or_create("tags", hash_to_partition(key));
        let (a_records, a_tombs) = match store_a.get(key, false).await.unwrap().unwrap().value {
            RecordValue::OrMap {
                records,
                tombstones,
            } => (records, tombstones),
            other => panic!("expected OrMap, got {other:?}"),
        };
        let a_entry = ORMapEntry {
            key: key.to_string(),
            records: a_records
                .iter()
                .map(|e| topgun_core::ORMapRecord {
                    value: value_to_rmpv(&e.value),
                    timestamp: e.timestamp.clone(),
                    tag: e.tag.clone(),
                    ttl_ms: None,
                })
                .collect(),
            tombstones: a_tombs.clone(),
        };
        // AC4: the emitted entry carries BOTH surviving records AND tombstones.
        assert!(
            !a_entry.records.is_empty(),
            "emitted ORMapEntry must carry surviving records (t2)"
        );
        assert_eq!(
            a_entry.tombstones,
            vec!["t1".to_string()],
            "emitted ORMapEntry must carry the tombstone set (t1)"
        );

        // Ingest A's diff into B via handle_ormap_push_diff (the inbound path).
        sync_b
            .clone()
            .oneshot(Operation::ORMapPushDiff {
                ctx: make_ctx_sync(),
                payload: ORMapPushDiff {
                    payload: ORMapPushDiffPayload {
                        map_name: "tags".to_string(),
                        entries: vec![a_entry],
                    },
                },
            })
            .await
            .unwrap();

        // Build B's diff (now t2 + t3 survive, t1 tombstoned) and ingest into A.
        let store_b = factory_b.get_or_create("tags", hash_to_partition(key));
        let (b_records, b_tombs) = match store_b.get(key, false).await.unwrap().unwrap().value {
            RecordValue::OrMap {
                records,
                tombstones,
            } => (records, tombstones),
            other => panic!("expected OrMap, got {other:?}"),
        };
        // AC4: a client joining after the remove does NOT see t1 and DOES see survivors.
        let b_tags: Vec<&str> = b_records.iter().map(|e| e.tag.as_str()).collect();
        assert!(
            !b_tags.contains(&"t1"),
            "ingest must NOT resurrect removed t1; tags={b_tags:?}"
        );
        assert!(
            b_tags.contains(&"t2") && b_tags.contains(&"t3"),
            "ingest must preserve survivor t2 AND concurrent local t3; tags={b_tags:?}"
        );
        assert!(b_tombs.contains(&"t1".to_string()), "t1 tombstone retained");

        let b_entry = ORMapEntry {
            key: key.to_string(),
            records: b_records
                .iter()
                .map(|e| topgun_core::ORMapRecord {
                    value: value_to_rmpv(&e.value),
                    timestamp: e.timestamp.clone(),
                    tag: e.tag.clone(),
                    ttl_ms: None,
                })
                .collect(),
            tombstones: b_tombs.clone(),
        };
        sync_a
            .clone()
            .oneshot(Operation::ORMapPushDiff {
                ctx: make_ctx_sync(),
                payload: ORMapPushDiff {
                    payload: ORMapPushDiffPayload {
                        map_name: "tags".to_string(),
                        entries: vec![b_entry],
                    },
                },
            })
            .await
            .unwrap();

        // Both stores must now be byte-identical: records {t2,t3}, tombstones {t1}.
        let state_a = read_or_map(&factory_a, "tags", key).await;
        let state_b = read_or_map(&factory_b, "tags", key).await;
        assert_eq!(
            state_a, state_b,
            "handle_ormap_push_diff convergence: stores must agree after bidirectional ingest"
        );
        assert_eq!(
            rmp_serde::to_vec_named(&state_a).unwrap(),
            rmp_serde::to_vec_named(&state_b).unwrap(),
            "serialized OrMap bytes must be identical after bidirectional diff ingest"
        );
        assert_eq!(state_a.0, vec!["t2", "t3"], "t2 and t3 survive");
        assert_eq!(state_a.1, vec!["t1"], "t1 tombstoned");

        // Values (not just tags) must converge after bidirectional ingest.
        let full_a = read_or_map_full(&factory_a, "tags", key).await;
        let full_b = read_or_map_full(&factory_b, "tags", key).await;
        assert_eq!(
            full_a, full_b,
            "handle_ormap_push_diff convergence: records (tag→value) AND tombstones must agree"
        );
    }

    // AC6: tombstoning a tag CHANGES the OR-Map merkle hash, and a key reduced to
    // tombstones-only is NOT dropped from peer-visible suppression state.
    #[tokio::test]
    async fn merkle_hash_changes_on_tombstone_and_retains_tombstone_only_key() {
        use crate::storage::merkle_sync::{MerkleMutationObserver, MerkleSyncManager};

        let key = "merkle-1";
        let partition = hash_to_partition(key);
        let merkle = Arc::new(MerkleSyncManager::default());
        let observer = Arc::new(MerkleMutationObserver::new(
            Arc::clone(&merkle),
            "tags".to_string(),
            partition,
        ));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            vec![observer as Arc<dyn crate::storage::mutation_observer::MutationObserver>],
        ));
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            registry,
            make_validator(),
            Arc::new(QueryRegistry::new()),
            Arc::new(SchemaService::new()),
        ));

        svc.clone()
            .oneshot(or_add_op("tags", key, "v", "m1"))
            .await
            .unwrap();
        let hash_after_add = merkle.with_ormap_tree("tags", partition, |t| t.get_root_hash());
        assert_ne!(hash_after_add, 0, "add must produce a non-zero merkle hash");

        svc.clone()
            .oneshot(or_remove_op("tags", key, "m1"))
            .await
            .unwrap();
        let hash_after_remove = merkle.with_ormap_tree("tags", partition, |t| t.get_root_hash());

        assert_ne!(
            hash_after_remove, hash_after_add,
            "tombstoning a tag must CHANGE the OR-Map merkle hash"
        );
        // Key reduced to tombstones-only must still be peer-visible (non-zero hash),
        // not silently dropped — otherwise remove-wins suppression cannot replicate.
        assert_ne!(
            hash_after_remove, 0,
            "tombstone-only key must NOT be dropped from suppression state"
        );

        // Confirm the stored value really is tombstones-only.
        let (records, tombstones) = read_or_map(&factory, "tags", key).await;
        assert!(records.is_empty(), "no active records after remove");
        assert_eq!(tombstones, vec!["m1"], "m1 tombstoned");
    }

    fn make_ctx_sync() -> OperationContext {
        OperationContext::new(1, service_names::SYNC, make_timestamp(), 5000)
    }

    // AC9: concurrent-OR_REMOVE convergence proptest.
    //
    // The SimCluster harness only expresses LWW writes (no OR_ADD/OR_REMOVE) and
    // adding an or_remove helper to it is out of scope, so the concurrent-OR_REMOVE
    // scenario cannot be reached through the sim proptests. Instead this proptest
    // mirrors the two-store convergence oracle: it generates random interleaved
    // OR_ADD/OR_REMOVE sequences with a small reused tag pool (so concurrent adds,
    // removes, and resurrection attempts collide), delivers the SAME multiset of ops
    // in two DIFFERENT orders to two independent CrdtService/RecordStore pairs, and
    // asserts the stored OrMap (records + tombstones) converges byte-identically AND
    // that the OR-Map merkle hash agrees. This is the proptest that would have caught
    // the concurrent-OR_REMOVE add-wins/remove-wins data-loss regression.
    use crate::storage::merkle_sync::{MerkleMutationObserver, MerkleSyncManager};
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    enum OrAction {
        Add { tag: u8, value: u8 },
        Remove { tag: u8 },
    }

    fn arb_or_action() -> impl Strategy<Value = OrAction> {
        // Tag pool deliberately tiny (0..4) so adds/removes of the SAME tag
        // interleave, exercising add-wins, remove-wins, and resurrection paths.
        prop_oneof![
            (0u8..4, 0u8..16).prop_map(|(tag, value)| OrAction::Add { tag, value }),
            (0u8..4).prop_map(|tag| OrAction::Remove { tag }),
        ]
    }

    fn action_to_op(action: &OrAction, map: &str, key: &str) -> Operation {
        match action {
            OrAction::Add { tag, value } => {
                or_add_op(map, key, &format!("v{value}"), &format!("tag-{tag}"))
            }
            OrAction::Remove { tag } => or_remove_op(map, key, &format!("tag-{tag}")),
        }
    }

    /// Builds a CrdtService whose RecordStore feeds a MerkleSyncManager, so the
    /// OR-Map merkle hash can be read back for the key's partition.
    fn make_service_with_merkle(
        map: &str,
        partition: u32,
    ) -> (
        Arc<CrdtService>,
        Arc<RecordStoreFactory>,
        Arc<MerkleSyncManager>,
    ) {
        let merkle = Arc::new(MerkleSyncManager::default());
        let observer = Arc::new(MerkleMutationObserver::new(
            Arc::clone(&merkle),
            map.to_string(),
            partition,
        ));
        let factory = Arc::new(RecordStoreFactory::new(
            StorageConfig::default(),
            Arc::new(NullDataStore),
            vec![observer as Arc<dyn crate::storage::mutation_observer::MutationObserver>],
        ));
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::new(ConnectionRegistry::new()),
            make_validator(),
            Arc::new(QueryRegistry::new()),
            Arc::new(SchemaService::new()),
        ));
        (svc, factory, merkle)
    }

    #[test]
    fn proptest_concurrent_or_remove_convergence() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        let mut runner = proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            cases: 64,
            ..proptest::test_runner::Config::default()
        });

        let map = "tags";
        let key = "conv-prop";
        let partition = hash_to_partition(key);

        runner
            .run(
                &(
                    proptest::collection::vec(arb_or_action(), 1..24),
                    any::<u64>(),
                ),
                |(actions, shuffle_seed)| {
                    runtime.block_on(async {
                        let (svc_a, factory_a, merkle_a) = make_service_with_merkle(map, partition);
                        let (svc_b, factory_b, merkle_b) = make_service_with_merkle(map, partition);

                        // Deliver to A in generated order.
                        for action in &actions {
                            svc_a
                                .clone()
                                .oneshot(action_to_op(action, map, key))
                                .await
                                .unwrap();
                        }

                        // Deliver the SAME multiset to B in a different order: a
                        // deterministic rotation derived from the case seed.
                        let mut reordered = actions.clone();
                        if !reordered.is_empty() {
                            // Modulo by the (usize) length bounds the result below
                            // reordered.len(), so the narrowing back to usize cannot
                            // truncate.
                            let rot = usize::try_from(shuffle_seed).unwrap_or(usize::MAX)
                                % reordered.len();
                            reordered.rotate_left(rot);
                        }
                        for action in &reordered {
                            svc_b
                                .clone()
                                .oneshot(action_to_op(action, map, key))
                                .await
                                .unwrap();
                        }

                        let state_a = read_or_map(&factory_a, map, key).await;
                        let state_b = read_or_map(&factory_b, map, key).await;

                        prop_assert_eq!(
                            &state_a,
                            &state_b,
                            "OrMap (records, tombstones) must converge across orders"
                        );
                        prop_assert_eq!(
                            rmp_serde::to_vec_named(&state_a).unwrap(),
                            rmp_serde::to_vec_named(&state_b).unwrap(),
                            "serialized OrMap bytes must be identical after convergence"
                        );

                        // Convergence here is asserted on the (tag, tombstone) sets,
                        // NOT on per-tag values. The pool deliberately re-adds the
                        // SAME tag with DIFFERENT values, and OR_ADD has no value
                        // tiebreak (first-arrival wins), so a reused tag's value is
                        // order-dependent across the two delivery orders. This is not
                        // a production concern: real OR_ADD tags are globally unique
                        // (HLC-based), so a tag never carries two values. Per-tag
                        // value convergence IS asserted in the deterministic
                        // convergence_* tests above, which use unique tags.

                        // Merkle consistency: convergent stores must hash identically.
                        let hash_a =
                            merkle_a.with_ormap_tree(map, partition, |t| t.get_root_hash());
                        let hash_b =
                            merkle_b.with_ormap_tree(map, partition, |t| t.get_root_hash());
                        prop_assert_eq!(
                            hash_a,
                            hash_b,
                            "OR-Map merkle hashes must agree after convergence"
                        );

                        // Remove-wins invariant: no surviving record may be tombstoned.
                        for tag in &state_a.0 {
                            prop_assert!(
                                !state_a.1.contains(tag),
                                "a tombstoned tag must never appear in the visible record set"
                            );
                        }

                        Ok(())
                    })
                },
            )
            .unwrap();
    }

    // -----------------------------------------------------------------------
    // HTTP /sync HLC timestamp-forgery re-stamp.
    //
    // A malicious HTTP client can send a forged HLC (millis = u64::MAX) that
    // would win Last-Write-Wins forever. The HttpClient-only middle arm in
    // handle_client_op / handle_op_batch must re-stamp the timestamp with a
    // fresh server-side HLC (server node_id, plausible millis), while the OR_ADD
    // keeps the client's tag (TG-OR-009). These tests assert on BOTH the stored
    // RecordStore state and the broadcast ServerEventPayload.
    // -----------------------------------------------------------------------

    const FORGED_MILLIS: u64 = u64::MAX;
    const FORGED_NODE_ID: &str = "forged-client";
    const SERVER_NODE_ID: &str = "test-node";

    fn make_principal() -> topgun_core::Principal {
        topgun_core::Principal {
            id: "user-http".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: topgun_core::types::PrincipalKind::User,
        }
    }

    /// Builds an HTTP-origin context (caller_origin = HttpClient, connection_id =
    /// None, principal present) routed to the key's hash partition.
    fn make_http_ctx_for_key(key: &str) -> OperationContext {
        let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::HttpClient;
        ctx.connection_id = None;
        ctx.principal = Some(make_principal());
        ctx.partition_id = Some(hash_to_partition(key));
        ctx
    }

    fn forged_timestamp() -> Timestamp {
        Timestamp {
            millis: FORGED_MILLIS,
            counter: 7,
            node_id: FORGED_NODE_ID.to_string(),
        }
    }

    /// Drains the broadcast ServerEvent messages from a connection receiver,
    /// once the fan-out lanes have delivered every write applied before,
    /// returning the decoded payloads.
    async fn drain_server_events(
        query_registry: &QueryRegistry,
        rx: &mut tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
    ) -> Vec<ServerEventPayload> {
        query_registry.fence_lanes().await;
        let mut events = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let Some(bytes) = msg.payload() {
                if let Ok(Message::ServerEvent { payload }) =
                    rmp_serde::from_slice::<Message>(bytes)
                {
                    events.push(payload);
                }
            }
        }
        events
    }

    /// Subscribes a fresh connection to `map_name` so broadcast_event fires, and
    /// returns the connection's receiver for ServerEvent capture.
    fn subscribe_listener(
        conn_registry: &Arc<ConnectionRegistry>,
        query_registry: &Arc<QueryRegistry>,
        map_name: &str,
    ) -> tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage> {
        let config = crate::network::config::ConnectionConfig::default();
        let (handle, rx) = conn_registry.register(ConnectionKind::Client, &config);
        query_registry.register(QuerySubscription {
            query_id: format!("q-{map_name}"),
            connection_id: handle.id,
            map_name: map_name.to_string(),
            query: Query {
                predicate: None,
                r#where: None,
                sort: None,
                limit: None,
                cursor: None,
                group_by: None,
                aggregations: None,
            },
            live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
            fields: None,
            delta_buffer: Arc::new(DeltaBuffer::new(64)),
        });
        rx
    }

    /// Reads back the stored LWW timestamp for a key at its hash partition.
    async fn read_lww_timestamp(
        factory: &Arc<RecordStoreFactory>,
        map: &str,
        key: &str,
    ) -> Option<Timestamp> {
        let store = factory.get_or_create(map, hash_to_partition(key));
        match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::Lww { timestamp, .. }) => Some(timestamp),
            _ => None,
        }
    }

    // AC1: HTTP-origin LWW PUT with a forged timestamp is re-stamped in both the
    // stored record and the broadcast ServerEventPayload.
    #[tokio::test]
    async fn http_lww_put_restamps_forged_timestamp() {
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&conn_registry),
            make_validator(),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));

        let key = "user-http-1";
        let mut listener = subscribe_listener(&conn_registry, &query_registry, "users");

        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("Alice".into())),
            timestamp: forged_timestamp(),
            ttl_ms: None,
        };
        let op = Operation::ClientOp {
            ctx: make_http_ctx_for_key(key),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("http-put".to_string()),
                    map_name: "users".to_string(),
                    key: key.to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };

        svc.clone().oneshot(op).await.unwrap();

        // Stored record carries the server-re-stamped timestamp, not the forgery.
        let stored = read_lww_timestamp(&factory, "users", key)
            .await
            .expect("LWW record must be stored");
        assert_eq!(
            stored.node_id, SERVER_NODE_ID,
            "stored timestamp must carry the server node_id, not the forged one"
        );
        assert_ne!(
            stored.millis, FORGED_MILLIS,
            "stored timestamp must NOT keep the forged u64::MAX millis"
        );

        // Broadcast ServerEventPayload carries the same re-stamped timestamp.
        let events = drain_server_events(&query_registry, &mut listener).await;
        let put_event = events
            .iter()
            .find(|e| e.event_type == ServerEventType::PUT)
            .expect("a PUT ServerEvent must be broadcast");
        let broadcast_ts = &put_event
            .record
            .as_ref()
            .expect("PUT event must carry the record")
            .timestamp;
        assert_eq!(
            broadcast_ts.node_id, SERVER_NODE_ID,
            "broadcast timestamp must carry the server node_id"
        );
        assert_ne!(
            broadcast_ts.millis, FORGED_MILLIS,
            "broadcast timestamp must NOT keep the forged u64::MAX millis"
        );
    }

    // HTTP-origin OR_ADD with a forged timestamp is re-stamped, and the client's
    // OR tag is kept (TG-OR-009).
    #[tokio::test]
    async fn http_or_add_restamps_forged_timestamp_and_keeps_its_tag() {
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&conn_registry),
            make_validator(),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));

        let key = "item-http-1";
        let mut listener = subscribe_listener(&conn_registry, &query_registry, "tags");

        // The client's tag, built from the forged timestamp: the tag is the OR
        // identity the client holds, so it is kept; the timestamp is not.
        let forged_tag = format!("{FORGED_MILLIS}:7:{FORGED_NODE_ID}");
        let or_rec = topgun_core::ORMapRecord {
            value: rmpv::Value::String("important".into()),
            timestamp: forged_timestamp(),
            tag: forged_tag.clone(),
            ttl_ms: None,
        };
        let op = Operation::ClientOp {
            ctx: make_http_ctx_for_key(key),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("http-or-add".to_string()),
                    map_name: "tags".to_string(),
                    key: key.to_string(),
                    or_record: Some(Some(or_rec)),
                    ..Default::default()
                },
            },
        };

        svc.clone().oneshot(op).await.unwrap();

        // Stored OR-Map: one entry, under the client's tag, with a server stamp.
        let store = factory.get_or_create("tags", hash_to_partition(key));
        let stored_entry = match store.get(key, false).await.unwrap().map(|r| r.value) {
            Some(RecordValue::OrMap { mut records, .. }) => {
                assert_eq!(records.len(), 1, "exactly one OR entry must be stored");
                records.pop().unwrap()
            }
            other => panic!("expected OrMap, got {other:?}"),
        };
        assert_eq!(
            stored_entry.tag, forged_tag,
            "stored tag must be the client's tag"
        );
        assert_eq!(
            stored_entry.timestamp.node_id, SERVER_NODE_ID,
            "stored OR timestamp must carry the server node_id"
        );
        assert_ne!(
            stored_entry.timestamp.millis, FORGED_MILLIS,
            "stored OR timestamp must NOT keep the forged u64::MAX millis"
        );
        let expected_tag = forged_tag;

        // Broadcast ServerEventPayload carries the client's tag and the server stamp.
        let events = drain_server_events(&query_registry, &mut listener).await;
        let add_event = events
            .iter()
            .find(|e| e.event_type == ServerEventType::OR_ADD)
            .expect("an OR_ADD ServerEvent must be broadcast");
        assert_eq!(
            add_event.or_tag.as_deref(),
            Some(expected_tag.as_str()),
            "broadcast or_tag must be the client's tag"
        );
        let broadcast_or = add_event
            .or_record
            .as_ref()
            .expect("OR_ADD event must carry the or_record");
        assert_eq!(
            broadcast_or.tag, expected_tag,
            "broadcast or_record.tag must be the client's tag"
        );
        assert_eq!(
            broadcast_or.timestamp.node_id, SERVER_NODE_ID,
            "broadcast OR timestamp must carry the server node_id"
        );
        assert_ne!(
            broadcast_or.timestamp.millis, FORGED_MILLIS,
            "broadcast OR timestamp must NOT keep the forged u64::MAX millis"
        );
    }

    // AC3: HTTP-origin OR_REMOVE is tag-based and applies with no timestamp
    // sanitization — identical behavior to today (drop the matched tag, append
    // tombstone, preserving concurrent survivors).
    #[tokio::test]
    async fn http_or_remove_is_tag_based_and_preserves_survivors() {
        let (svc, factory) = make_service_with_factory();
        let key = "item-http-rm";

        // Seed two concurrent adds via the non-HTTP path (tags used verbatim).
        svc.clone()
            .oneshot(or_add_op("tags", key, "work", "keep-a"))
            .await
            .unwrap();
        svc.clone()
            .oneshot(or_add_op("tags", key, "play", "drop-b"))
            .await
            .unwrap();

        // HTTP-origin OR_REMOVE of one tag.
        let op = Operation::ClientOp {
            ctx: make_http_ctx_for_key(key),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("http-or-remove".to_string()),
                    map_name: "tags".to_string(),
                    key: key.to_string(),
                    or_tag: Some(Some("drop-b".to_string())),
                    ..Default::default()
                },
            },
        };
        svc.clone().oneshot(op).await.unwrap();

        let (records, tombstones) = read_or_map(&factory, "tags", key).await;
        assert_eq!(
            records,
            vec!["keep-a"],
            "HTTP OR_REMOVE of drop-b must preserve the concurrent survivor keep-a"
        );
        assert_eq!(
            tombstones,
            vec!["drop-b"],
            "the removed tag must be tombstoned verbatim (no sanitization)"
        );
    }

    // -----------------------------------------------------------------------
    // Anonymous HTTP /sync HLC re-stamp (audit F3 / TODO-485).
    //
    // Under the default no-auth posture, an anonymous HTTP write reaches the
    // CRDT service with caller_origin = Anonymous, connection_id = None, and no
    // principal. Before the fix this landed in the trusted "internal/system"
    // branch and the client HLC was stored verbatim — a forged millis:u64::MAX
    // would win Last-Write-Wins forever. The anonymous arm must re-stamp the HLC
    // exactly like the authenticated HttpClient arm, while genuine internal
    // (System/Forwarded) origins must still preserve their timestamp.
    // -----------------------------------------------------------------------

    /// Builds an anonymous-HTTP-origin context (caller_origin = Anonymous,
    /// connection_id = None, no principal) routed to the key's hash partition.
    fn make_anon_http_ctx_for_key(key: &str) -> OperationContext {
        let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Anonymous;
        ctx.connection_id = None;
        ctx.principal = None;
        ctx.partition_id = Some(hash_to_partition(key));
        ctx
    }

    // F3: anonymous HTTP LWW PUT with a forged timestamp is re-stamped in both the
    // stored record and the broadcast event — closing the no-auth LWW-poison hole.
    #[tokio::test]
    async fn anon_http_lww_put_restamps_forged_timestamp() {
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&conn_registry),
            make_validator(),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));

        let key = "anon-1";
        let mut listener = subscribe_listener(&conn_registry, &query_registry, "users");

        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("Mallory".into())),
            timestamp: forged_timestamp(),
            ttl_ms: None,
        };
        let op = Operation::ClientOp {
            ctx: make_anon_http_ctx_for_key(key),
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("anon-put".to_string()),
                    map_name: "users".to_string(),
                    key: key.to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };

        svc.clone().oneshot(op).await.unwrap();

        let stored = read_lww_timestamp(&factory, "users", key)
            .await
            .expect("LWW record must be stored");
        assert_eq!(
            stored.node_id, SERVER_NODE_ID,
            "stored timestamp must carry the server node_id, not the forged one"
        );
        assert_ne!(
            stored.millis, FORGED_MILLIS,
            "anonymous HTTP write must NOT keep the forged u64::MAX millis"
        );

        let events = drain_server_events(&query_registry, &mut listener).await;
        let put_event = events
            .iter()
            .find(|e| e.event_type == ServerEventType::PUT)
            .expect("a PUT ServerEvent must be broadcast");
        let broadcast_ts = &put_event
            .record
            .as_ref()
            .expect("PUT event must carry the record")
            .timestamp;
        assert_ne!(
            broadcast_ts.millis, FORGED_MILLIS,
            "broadcast timestamp must NOT keep the forged millis"
        );
    }

    // F3: same protection on the batch path (anonymous OpBatch re-stamps each op).
    #[tokio::test]
    async fn anon_http_op_batch_restamps_forged_timestamp() {
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&conn_registry),
            make_validator(),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));

        let key = "anon-batch-1";
        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("Trudy".into())),
            timestamp: forged_timestamp(),
            ttl_ms: None,
        };
        let mut ctx = make_anon_http_ctx_for_key(key);
        // OpBatch ctx carries no single partition_id (keys span partitions).
        ctx.partition_id = None;
        let op = Operation::OpBatch {
            ctx,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops: vec![topgun_core::messages::base::ClientOp {
                        id: Some("anon-batch-put".to_string()),
                        map_name: "users".to_string(),
                        key: key.to_string(),
                        record: Some(Some(record)),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            },
        };

        svc.clone().oneshot(op).await.unwrap();

        let stored = read_lww_timestamp(&factory, "users", key)
            .await
            .expect("LWW record must be stored");
        assert_ne!(
            stored.millis, FORGED_MILLIS,
            "anonymous batch write must NOT keep the forged u64::MAX millis"
        );
        assert_eq!(stored.node_id, SERVER_NODE_ID);
    }

    // F3 negative control: a GENUINE internal/system origin (System) still has its
    // client-supplied timestamp preserved verbatim — the re-stamp is gated on the
    // untrusted client/http transports, not on every connection-less call. This
    // guards the cross-node convergence path that broke in earlier re-stamp work.
    #[tokio::test]
    async fn internal_system_origin_preserves_timestamp() {
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&conn_registry),
            make_validator(),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));

        let key = "system-1";
        let mut ctx = OperationContext::new(1, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::System;
        ctx.connection_id = None;
        ctx.principal = None;
        ctx.partition_id = Some(hash_to_partition(key));

        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::String("from-peer".into())),
            timestamp: forged_timestamp(),
            ttl_ms: None,
        };
        let op = Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some("system-put".to_string()),
                    map_name: "users".to_string(),
                    key: key.to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };

        svc.clone().oneshot(op).await.unwrap();

        let stored = read_lww_timestamp(&factory, "users", key)
            .await
            .expect("LWW record must be stored");
        assert_eq!(
            stored.millis, FORGED_MILLIS,
            "genuine internal/system origin must preserve the caller-supplied HLC \
             (convergence path), not re-stamp it"
        );
        assert_eq!(stored.node_id, FORGED_NODE_ID);
    }

    /// Bytes allocated by exactly the future `f` runs to completion.
    #[cfg(feature = "count-alloc")]
    async fn bytes_allocated_by<F: Future>(f: F) -> (F::Output, usize) {
        let before = stats_alloc::INSTRUMENTED_SYSTEM.stats().bytes_allocated;
        let out = f.await;
        let after = stats_alloc::INSTRUMENTED_SYSTEM.stats().bytes_allocated;
        (out, after - before)
    }

    /// Seeds `key` as a RESIDENT OR slot of `n` records (29-char distinct tags) plus
    /// one tombstone `tomb`, and stamps the tombstone's frontier ref. Returns the
    /// ref's epoch (the fixture runs one epoch per stamp).
    #[cfg(feature = "count-alloc")]
    async fn seed_prunable_slot(
        factory: &Arc<RecordStoreFactory>,
        frontier: &TombstoneFrontier,
        key: &str,
        n: usize,
        tomb: &str,
    ) -> Epoch {
        let ts = Timestamp {
            millis: 1_700_000_000_000,
            counter: 0,
            node_id: "node-a".to_string(),
        };
        let records: Vec<OrMapEntry> = (0..n)
            .map(|i| OrMapEntry {
                value: Value::Null,
                tag: format!("{i:020}:0:node-a"),
                timestamp: ts.clone(),
                ttl_ms: None,
            })
            .collect();
        let store = factory.get_or_create("m", hash_to_partition(key));
        store
            .put(
                &KeyWriteToken::for_test(store.name(), key),
                key,
                RecordValue::OrMap {
                    records,
                    tombstones: vec![tomb.to_string()],
                },
                CallerProvenance::CrdtMerge,
            )
            .await
            .unwrap();
        assert!(store.exists_in_memory(key), "the seeded slot is resident");
        frontier.stamp_tombstone("m", key, tomb)
    }

    /// Raises the low-water mark strictly past `epoch` and no further, so the next
    /// pass has exactly that epoch's ref to drain. The LWM is bounded by the
    /// current epoch, so a later epoch must already be stamped.
    async fn license_epoch(frontier: &TombstoneFrontier, epoch: Epoch) {
        let client: String = "a5:alice|dev-1".into();
        assert!(
            frontier
                .confirm_apply_ack(&client, epoch + 1, ConnectionId(1))
                .await
        );
        assert_eq!(frontier.low_water_mark(), epoch + 1);
    }

    /// One prune pass over a RESIDENT key allocates about one whole-record copy of
    /// its slot (the in-place write's returned record), not two: the residency
    /// probe must not clone the slot it only needs to know is present.
    ///
    /// Per slot size N, `P(N)` is the bytes one pass allocates and `C(N)` the bytes
    /// one engine `get` of the same slot allocates (one whole-record clone). The
    /// slopes `p` and `c` over N ∈ {1 000, 10 000} cancel every O(1) allocation of
    /// the pass (guard, ledger emission, metrics, boxes), so `p ≈ k·c` counts the
    /// whole-record copies the pass makes. Asserted: `p ≤ 1.2 c + 32` (one copy).
    /// Each measured pass must settle its ref `Dropped` and remove the tombstone, so
    /// an emptied drain cannot pass the bound vacuously.
    ///
    /// Every ref is stamped up front, followed by one record-less pin ref that is
    /// never licensed and never drained, and the low-water mark is raised exactly
    /// one epoch before each pass. The pin ref is load-bearing: the LWM cannot pass
    /// the current epoch, so without a later stamp the last measured ref could
    /// never be licensed; stepping one epoch per pass keeps each pass to its own
    /// single ref instead of letting the warm-up drain them all.
    ///
    /// Built on the `NullDataStore` fixture with no observers, so neither a
    /// write-behind copy nor a Merkle leaf hash enters the reading. The fixture is
    /// built inside the local recorder for the reason `six_exit_run` documents.
    ///
    /// A local allocation proof, not a CI guard: CI never enables `count-alloc`,
    /// and the counters are process-global, so it is meaningful only when run
    /// alone and single-threaded:
    /// `cargo test --release -p topgun-server --lib --features count-alloc -- --ignored --test-threads=1 count_alloc_`
    #[cfg(feature = "count-alloc")]
    #[test]
    #[ignore = "local allocation proof: run single-threaded under count-alloc"]
    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
    fn count_alloc_prune_probe_resident() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        let readings: Vec<(usize, usize, usize)> = metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let (readings, _gauge) = with_isolated_gauge(async {
                    let (svc, factory, frontier) = make_service_with_frontier();
                    frontier.set_delivered(ConnectionId(1), 1_000_000);
                    frontier.set_durable_epoch_watermark(1_000_000);

                    let restored = |rendered: &str| {
                        [
                            METRIC_PRUNE_RESTORED_READ_ERROR_TOTAL,
                            METRIC_PRUNE_RESTORED_EVICTED_TOTAL,
                            METRIC_PRUNE_RESTORED_WRITE_ERROR_TOTAL,
                            METRIC_PRUNE_RESTORED_CANCELLED_TOTAL,
                        ]
                        .iter()
                        .map(|name| rendered_counter(rendered, name))
                        .sum::<u64>()
                    };

                    // One ref per pass, each in its own epoch, stamped up front;
                    // the trailing pin (no record behind it) keeps the last
                    // measured epoch licensable and is itself never drained.
                    let warm_epoch =
                        seed_prunable_slot(&factory, &frontier, "kwarm", 1_000, "TWARM").await;
                    let mut measured = Vec::new();
                    for n in [1_000_usize, 10_000] {
                        let key = format!("k{n}");
                        let tomb = format!("TOMB{n}");
                        let epoch = seed_prunable_slot(&factory, &frontier, &key, n, &tomb).await;
                        measured.push((n, key, tomb, epoch));
                    }
                    frontier.stamp_tombstone("m", "kpin", "TPIN");

                    // Un-measured warm-up on its own key: one-time lazy
                    // initialisation (metric handles, registry entries) lands here
                    // and not in the first measured pass only.
                    license_epoch(&frontier, warm_epoch).await;
                    prune_epoch_tombstones(&frontier, &factory, &svc.key_writer).await;
                    let (_, warm_tombs) = read_or_map(&factory, "m", "kwarm").await;
                    assert!(
                        warm_tombs.is_empty(),
                        "the warm-up pass drops its tombstone"
                    );

                    let mut readings = Vec::new();
                    for (n, key, tomb, epoch) in measured {
                        license_epoch(&frontier, epoch).await;
                        let store = factory.get_or_create("m", hash_to_partition(&key));

                        let (clone, c_bytes) =
                            bytes_allocated_by(async { store.storage().get(&key) }).await;
                        assert!(clone.is_some(), "the slot is resident in the engine");
                        drop(clone);

                        // Let anything the setup woke run to idle before the
                        // measured call, so only the pass allocates inside it.
                        for _ in 0..8 {
                            tokio::task::yield_now().await;
                        }
                        let before = handle.render();
                        let ((), p_bytes) = bytes_allocated_by(prune_epoch_tombstones(
                            &frontier,
                            &factory,
                            &svc.key_writer,
                        ))
                        .await;
                        let after = handle.render();

                        assert_eq!(
                            rendered_counter(&after, METRIC_PRUNE_DROPPED_TOTAL)
                                - rendered_counter(&before, METRIC_PRUNE_DROPPED_TOTAL),
                            1,
                            "N={n}: the measured pass settles exactly one ref Dropped"
                        );
                        assert_eq!(
                            restored(&after),
                            restored(&before),
                            "N={n}: the measured pass restores no ref"
                        );
                        let (tags, tombs) = read_or_map(&factory, "m", &key).await;
                        assert!(!tombs.contains(&tomb), "N={n}: the tombstone is gone");
                        assert_eq!(tags.len(), n, "N={n}: the live records are untouched");

                        readings.push((n, p_bytes, c_bytes));
                    }
                    readings
                })
                .await;
                readings
            })
        });

        for (n, p_bytes, c_bytes) in &readings {
            println!("count_alloc_prune_probe_resident N={n} P={p_bytes} C={c_bytes}");
        }
        let slope = |pick: fn(&(usize, usize, usize)) -> usize| {
            (pick(&readings[1]) as f64 - pick(&readings[0]) as f64) / 9_000.0
        };
        let p = slope(|r| r.1);
        let c = slope(|r| r.2);
        let before_predicate = p >= 1.8 * c;
        let after_predicate = p <= 1.2 * c + 32.0;
        println!(
            "count_alloc_prune_probe_resident p={p:.3} c={c:.3} p/c={:.3} \
             BEFORE(p>=1.8c)={before_predicate} AFTER(p<=1.2c+32)={after_predicate}",
            p / c
        );
        assert!(
            after_predicate,
            "one prune pass over a resident key makes more than one slot copy: \
             p={p:.3} c={c:.3} (bound 1.2c+32 = {:.3})",
            1.2 * c + 32.0
        );
    }

    /// The prune reaches the backend only for a key that is NOT resident.
    ///
    /// A resident key is dropped in place with zero `load` calls: its residency
    /// check replaces a read that could only clone the slot (the allocation side
    /// of that is proved by `count_alloc_prune_probe_resident`, which CI does not
    /// run; this is the CI-visible guard). The controls keep the read where it is
    /// still needed: a durable-only key IS loaded and its tombstone reclaimed,
    /// and a key gone everywhere settles `AbsentKey` rather than being re-indexed
    /// as `RestoredEvicted` on every pass (TG-OR-006).
    ///
    /// Refs are stamped up front with a trailing, never-drained pin ref and the
    /// low-water mark is raised one epoch per pass, for the reason
    /// `count_alloc_prune_probe_resident` documents.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn prune_loads_only_non_resident_keys() {
        use std::sync::atomic::Ordering;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                let store = Arc::new(ArmableStore::default());
                let (svc, factory, frontier) = make_service_with_frontier_and_store(
                    Arc::clone(&store) as Arc<dyn MapDataStore>,
                    Vec::new(),
                );
                frontier.set_delivered(ConnectionId(1), 1_000);
                frontier.set_durable_epoch_watermark(1_000);

                // Resident: written through the service, so the slot is in memory.
                Arc::clone(&svc)
                    .oneshot(or_add_op("m", "kres", "v", "TRES"))
                    .await
                    .unwrap();
                Arc::clone(&svc)
                    .oneshot(or_remove_op("m", "kres", "TRES"))
                    .await
                    .unwrap();
                assert_eq!(frontier.current_epoch(), 1);
                // Durable only: no resident slot mirrors it.
                store.seed_durable(
                    "m",
                    "kdur",
                    RecordValue::OrMap {
                        records: Vec::new(),
                        tombstones: vec!["TDUR".to_string()],
                    },
                );
                assert_eq!(frontier.stamp_tombstone("m", "kdur", "TDUR"), 2);
                // Gone everywhere: a ref with no record behind it.
                assert_eq!(frontier.stamp_tombstone("m", "kabs", "TABS"), 3);
                // Pin: keeps epoch 3 licensable, never drained itself.
                assert_eq!(frontier.stamp_tombstone("m", "kpin", "TPIN"), 4);

                let pass = |epoch: Epoch| {
                    let (store, factory, frontier, svc, handle) =
                        (&store, &factory, &frontier, &svc, &handle);
                    async move {
                        license_epoch(frontier, epoch).await;
                        let loads_before = store.loads.load(Ordering::SeqCst);
                        let before = handle.render();
                        prune_epoch_tombstones(frontier, factory, &svc.key_writer).await;
                        let after = handle.render();
                        let delta = |name: &str| {
                            rendered_counter(&after, name) - rendered_counter(&before, name)
                        };
                        (
                            store.loads.load(Ordering::SeqCst) - loads_before,
                            delta(METRIC_PRUNE_DROPPED_TOTAL),
                            delta(METRIC_PRUNE_ABSENT_TOTAL),
                            delta(METRIC_PRUNE_RESTORED_EVICTED_TOTAL),
                        )
                    }
                };

                let kres_store = factory.get_or_create("m", hash_to_partition("kres"));
                assert!(kres_store.exists_in_memory("kres"), "precondition: resident");
                let (loads, dropped, absent, evicted) = pass(1).await;
                assert_eq!(loads, 0, "a resident key must not reach the backend");
                assert_eq!((dropped, absent, evicted), (1, 0, 0), "resident: Dropped");
                let (_, tombs) = read_or_map(&factory, "m", "kres").await;
                assert!(tombs.is_empty(), "resident: tombstone reclaimed in memory");
                assert!(
                    matches!(store.durable("m", "kres"), Some(RecordValue::OrMap { tombstones, .. }) if tombstones.is_empty()),
                    "resident: tombstone reclaimed durably"
                );

                let kdur_store = factory.get_or_create("m", hash_to_partition("kdur"));
                assert!(!kdur_store.exists_in_memory("kdur"), "precondition: not resident");
                let (loads, dropped, absent, evicted) = pass(2).await;
                assert!(loads >= 1, "a durable-only key is read from the backend");
                assert_eq!((dropped, absent, evicted), (1, 0, 0), "durable-only: Dropped");
                assert!(
                    matches!(store.durable("m", "kdur"), Some(RecordValue::OrMap { tombstones, .. }) if tombstones.is_empty()),
                    "durable-only: tombstone reclaimed durably"
                );

                let (loads, dropped, absent, evicted) = pass(3).await;
                assert!(loads >= 1, "an absent key is looked up in the backend");
                assert_eq!(
                    (dropped, absent, evicted),
                    (0, 1, 0),
                    "gone everywhere: AbsentKey, not RestoredEvicted"
                );
                assert!(
                    frontier
                        .drain_prunable_tombstones()
                        .iter()
                        .all(|(_, r)| r.key != "kabs"),
                    "the absent key's ref is consumed, not re-indexed"
                );
            });
        });
    }

    // -- Writes on a durable-but-non-resident key --
    //
    // A key can be durable without being resident: after a restart nothing
    // re-hydrates the engine, and eviction drops clean records. An op that lands
    // on such a key must be absorbed into the key's durable state, never replace
    // it with a slot rebuilt from nothing.
    mod non_resident_writes {
        use super::*;
        use crate::storage::datastores::{RedbDataStore, WriteBehindConfig, WriteBehindDataStore};
        use crate::storage::map_data_store::WatermarkKeeping;

        const MAP: &str = "nonres_map";
        const KEY: &str = "doc";

        fn redb_stack(
            dir: &tempfile::TempDir,
        ) -> (
            Arc<CrdtService>,
            Arc<RecordStoreFactory>,
            Arc<dyn MapDataStore>,
        ) {
            let data_store: Arc<dyn MapDataStore> =
                Arc::new(RedbDataStore::new(dir.path().join("nonres.redb")).expect("redb open"));
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::clone(&data_store),
                Vec::new(),
            ));
            let svc = Arc::new(CrdtService::new(
                Arc::clone(&factory),
                Arc::new(ConnectionRegistry::new()),
                make_validator(),
                Arc::new(QueryRegistry::new()),
                Arc::new(SchemaService::new()),
            ));
            (svc, factory, data_store)
        }

        fn entry(tag: &str) -> OrMapEntry {
            OrMapEntry {
                value: rmpv_to_value(&rmpv::Value::String(format!("v-{tag}").into())),
                tag: tag.to_string(),
                timestamp: make_timestamp(),
                ttl_ms: None,
            }
        }

        /// Three live entries and one tombstone, written straight to the durable
        /// store so the engine never sees the key.
        async fn seed_durable_or(ds: &Arc<dyn MapDataStore>) {
            let seeded = RecordValue::OrMap {
                records: vec![entry("t-old-1"), entry("t-old-2"), entry("t-old-3")],
                tombstones: vec!["t-gone".to_string()],
            };
            ds.add(MAP, KEY, &seeded, 0)
                .await
                .expect("seed durable row");
        }

        async fn durable_or(ds: &Arc<dyn MapDataStore>) -> (Vec<String>, Vec<String>) {
            match ds.load(MAP, KEY).await.expect("load durable row") {
                Some(RecordValue::OrMap {
                    records,
                    tombstones,
                }) => {
                    let mut tags: Vec<String> = records.into_iter().map(|e| e.tag).collect();
                    tags.sort();
                    let mut tombs = tombstones;
                    tombs.sort();
                    (tags, tombs)
                }
                other => panic!("durable row is not an OrMap: {other:?}"),
            }
        }

        fn assert_not_resident(factory: &Arc<RecordStoreFactory>) {
            let store = factory.get_or_create(MAP, hash_to_partition(KEY));
            assert!(
                !store.exists_in_memory(KEY),
                "precondition: the key must be durable but NOT resident"
            );
        }

        fn strings(v: &[&str]) -> Vec<String> {
            v.iter().map(|s| (*s).to_string()).collect()
        }

        // (a) OR_ADD on a non-resident key keeps every durable entry and tombstone.
        #[tokio::test]
        async fn or_add_on_non_resident_key_keeps_the_durable_entries() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, ds) = redb_stack(&dir);
            seed_durable_or(&ds).await;
            assert_not_resident(&factory);

            svc.clone()
                .oneshot(or_add_op(MAP, KEY, "new", "t-new"))
                .await
                .expect("or_add must succeed");

            assert_eq!(
                durable_or(&ds).await,
                (
                    strings(&["t-new", "t-old-1", "t-old-2", "t-old-3"]),
                    strings(&["t-gone"])
                ),
                "durable row after OR_ADD on a non-resident key must be old ∪ new"
            );
        }

        // (b) OR_REMOVE on a non-resident key removes one tag and keeps the rest.
        #[tokio::test]
        async fn or_remove_on_non_resident_key_keeps_the_other_durable_entries() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, ds) = redb_stack(&dir);
            seed_durable_or(&ds).await;
            assert_not_resident(&factory);

            svc.clone()
                .oneshot(or_remove_op(MAP, KEY, "t-old-1"))
                .await
                .expect("or_remove must succeed");

            assert_eq!(
                durable_or(&ds).await,
                (
                    strings(&["t-old-2", "t-old-3"]),
                    strings(&["t-gone", "t-old-1"])
                ),
                "durable row after OR_REMOVE on a non-resident key must keep the untouched \
                 entries and the earlier tombstone"
            );
        }

        // (d) The same through the real eviction primitive instead of a seeded row.
        #[tokio::test]
        async fn or_add_after_eviction_keeps_the_durable_entries() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, ds) = redb_stack(&dir);
            for tag in ["t-1", "t-2", "t-3"] {
                svc.clone()
                    .oneshot(or_add_op(MAP, KEY, tag, tag))
                    .await
                    .expect("or_add must succeed");
            }
            assert_eq!(
                durable_or(&ds).await.0,
                strings(&["t-1", "t-2", "t-3"]),
                "precondition: the three adds are durable"
            );

            let store = factory.get_or_create(MAP, hash_to_partition(KEY));
            assert!(
                store.evict_lru(u32::MAX, false) > 0,
                "the clean record must be evicted"
            );
            assert_not_resident(&factory);

            svc.clone()
                .oneshot(or_add_op(MAP, KEY, "t-4", "t-4"))
                .await
                .expect("or_add must succeed");

            assert_eq!(
                durable_or(&ds).await.0,
                strings(&["t-1", "t-2", "t-3", "t-4"]),
                "durable row after eviction + OR_ADD must be old ∪ new"
            );
        }

        // (a) control: hydrate first, then OR_ADD. Separates "the write never
        // materializes the durable row" from any other cause.
        #[tokio::test]
        async fn or_add_on_resident_key_keeps_the_durable_entries_control() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, ds) = redb_stack(&dir);
            seed_durable_or(&ds).await;
            let store = factory.get_or_create(MAP, hash_to_partition(KEY));
            store.get(KEY, false).await.expect("hydrate");

            svc.clone()
                .oneshot(or_add_op(MAP, KEY, "new", "t-new"))
                .await
                .expect("or_add must succeed");

            assert_eq!(
                durable_or(&ds).await,
                (
                    strings(&["t-new", "t-old-1", "t-old-2", "t-old-3"]),
                    strings(&["t-gone"])
                ),
                "resident control: durable row must be old ∪ new"
            );
        }

        // AC-4 (gauge): materializing a key charges the tombstone gauge exactly
        // what the same op charges on a resident key — the loaded tombstones are
        // not charged again.
        #[tokio::test]
        async fn or_remove_on_non_resident_key_charges_the_gauge_like_a_resident_key() {
            use crate::storage::tombstone_gauge::with_isolated_gauge;

            let dir_resident = tempfile::tempdir().expect("tempdir");
            let (svc_resident, factory_resident, ds_resident) = redb_stack(&dir_resident);
            seed_durable_or(&ds_resident).await;
            factory_resident
                .get_or_create(MAP, hash_to_partition(KEY))
                .get(KEY, false)
                .await
                .expect("hydrate");
            let (result, resident_delta) = with_isolated_gauge(
                svc_resident
                    .clone()
                    .oneshot(or_remove_op(MAP, KEY, "t-old-1")),
            )
            .await;
            result.expect("or_remove must succeed");

            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, ds) = redb_stack(&dir);
            seed_durable_or(&ds).await;
            assert_not_resident(&factory);
            let (result, non_resident_delta) =
                with_isolated_gauge(svc.clone().oneshot(or_remove_op(MAP, KEY, "t-old-1"))).await;
            result.expect("or_remove must succeed");

            assert!(resident_delta > 0, "the new tombstone must be charged");
            assert_eq!(
                non_resident_delta, resident_delta,
                "a materializing OR_REMOVE must charge the gauge exactly as a resident one"
            );
        }

        /// How long a test waits for the double to park before it declares
        /// that the setup never reached the park point.
        const PARK_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

        type Gate = (
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        );

        /// The test's side of a one-shot park. Dropping it releases the caller.
        struct ParkHandle {
            parked: Option<tokio::sync::oneshot::Receiver<()>>,
            release: Option<tokio::sync::oneshot::Sender<()>>,
        }

        impl ParkHandle {
            async fn wait_parked(&mut self) {
                let parked = self.parked.take().expect("wait_parked called once");
                tokio::time::timeout(PARK_BOUND, parked)
                    .await
                    .expect("the double never parked: the setup did not reach the park point")
                    .expect("park dropped before parking");
            }

            fn release(&mut self) {
                if let Some(release) = self.release.take() {
                    let _ = release.send(());
                }
            }
        }

        /// Forwards to `inner` and parks ONE call, armed just before the
        /// targeted caller runs: on RETURN from `load` (holding the loaded
        /// value), on RETURN from `remove` (the delete applied) or on ENTRY to
        /// `add` (the caller's in-memory mutation done, its write-through not
        /// yet staged). The first matching call consumes the park; later calls
        /// pass unparked. It can also fail ONE `load` without reading `inner`.
        struct ParkingStore {
            inner: Arc<dyn MapDataStore>,
            after_load: std::sync::Mutex<Option<Gate>>,
            after_remove: std::sync::Mutex<Option<Gate>>,
            before_add: std::sync::Mutex<Option<Gate>>,
            fail_next_load: std::sync::atomic::AtomicBool,
        }

        impl ParkingStore {
            fn new(inner: Arc<dyn MapDataStore>) -> Self {
                Self {
                    inner,
                    after_load: std::sync::Mutex::new(None),
                    after_remove: std::sync::Mutex::new(None),
                    before_add: std::sync::Mutex::new(None),
                    fail_next_load: std::sync::atomic::AtomicBool::new(false),
                }
            }

            fn arm(slot: &std::sync::Mutex<Option<Gate>>) -> ParkHandle {
                let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                *slot.lock().unwrap() = Some((parked_tx, release_rx));
                ParkHandle {
                    parked: Some(parked_rx),
                    release: Some(release_tx),
                }
            }

            fn park_after_load(&self) -> ParkHandle {
                Self::arm(&self.after_load)
            }

            fn park_after_remove(&self) -> ParkHandle {
                Self::arm(&self.after_remove)
            }

            fn park_before_add(&self) -> ParkHandle {
                Self::arm(&self.before_add)
            }

            /// The next `load` returns `Err` without reading `inner`.
            fn fail_next_load(&self) {
                self.fail_next_load
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }

            async fn pass(slot: &std::sync::Mutex<Option<Gate>>) {
                let gate = slot.lock().unwrap().take();
                if let Some((parked, release)) = gate {
                    let _ = parked.send(());
                    let _ = release.await;
                }
            }
        }

        #[async_trait]
        impl MapDataStore for ParkingStore {
            async fn add(
                &self,
                map: &str,
                key: &str,
                value: &RecordValue,
                now: i64,
            ) -> anyhow::Result<()> {
                Self::pass(&self.before_add).await;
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
                let result = self.inner.remove(map, key, now).await;
                Self::pass(&self.after_remove).await;
                result
            }

            async fn remove_backup(&self, map: &str, key: &str, now: i64) -> anyhow::Result<()> {
                self.inner.remove_backup(map, key, now).await
            }

            async fn load(&self, map: &str, key: &str) -> anyhow::Result<Option<RecordValue>> {
                if self
                    .fail_next_load
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(anyhow::anyhow!("injected load failure"));
                }
                let loaded = self.inner.load(map, key).await;
                Self::pass(&self.after_load).await;
                loaded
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
                sink: &mut dyn LeafSink,
            ) -> anyhow::Result<()> {
                self.inner.enumerate_leaves(map, is_backup, sink).await
            }

            async fn scan_values(
                &self,
                map: &str,
                is_backup: bool,
                max_batch_cost: u64,
            ) -> anyhow::Result<ScanBatch> {
                self.inner.scan_values(map, is_backup, max_batch_cost).await
            }

            async fn scan_values_batched(
                &self,
                map: &str,
                is_backup: bool,
                cursor: ScanCursor,
                max_batch_cost: u64,
            ) -> anyhow::Result<ScanBatch> {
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

        fn remove_op(map: &str, key: &str) -> Operation {
            Operation::ClientOp {
                ctx: make_ctx_for_key(key),
                payload: topgun_core::messages::ClientOpMessage {
                    payload: topgun_core::messages::base::ClientOp {
                        id: Some(format!("remove-{key}")),
                        map_name: map.to_string(),
                        key: key.to_string(),
                        op_type: Some("REMOVE".to_string()),
                        ..Default::default()
                    },
                },
            }
        }

        /// The redb stack of [`redb_stack`] with a [`ParkingStore`] between the
        /// record stores and redb. Returns the service, the factory, redb
        /// itself (for seeding and reading the durable row) and the double.
        fn parking_stack(
            dir: &tempfile::TempDir,
        ) -> (
            Arc<CrdtService>,
            Arc<RecordStoreFactory>,
            Arc<dyn MapDataStore>,
            Arc<ParkingStore>,
        ) {
            let redb: Arc<dyn MapDataStore> =
                Arc::new(RedbDataStore::new(dir.path().join("nonres.redb")).expect("redb open"));
            let parking = Arc::new(ParkingStore::new(Arc::clone(&redb)));
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                parking.clone() as Arc<dyn MapDataStore>,
                Vec::new(),
            ));
            let svc = Arc::new(CrdtService::new(
                Arc::clone(&factory),
                Arc::new(ConnectionRegistry::new()),
                make_validator(),
                Arc::new(QueryRegistry::new()),
                Arc::new(SchemaService::new()),
            ));
            (svc, factory, redb, parking)
        }

        /// The durable tag set, or `None` when the row is gone.
        async fn durable_tags_or_none(ds: &Arc<dyn MapDataStore>) -> Option<Vec<String>> {
            ds.load(MAP, KEY)
                .await
                .expect("load durable row")
                .map(|value| match value {
                    RecordValue::OrMap { records, .. } => {
                        let mut tags: Vec<String> = records.into_iter().map(|e| e.tag).collect();
                        tags.sort();
                        tags
                    }
                    other => panic!("durable row is not an OrMap: {other:?}"),
                })
        }

        // AC-6b: a REMOVE that lands while an OR_ADD is materializing (parked
        // holding the loaded `D`) must not be undone by that OR_ADD (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn remove_during_a_materializing_or_add_is_not_undone() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            seed_durable_or(&redb).await;
            assert_not_resident(&factory);

            let mut writer_park = parking.park_after_load();
            let writer = tokio::spawn(svc.clone().oneshot(or_add_op(MAP, KEY, "new", "t-new")));
            writer_park.wait_parked().await;

            // Spawned, not awaited first: once REMOVE takes the key's writer it
            // waits for the parked OR_ADD, so the park is released on REMOVE's
            // completion or after the bound, whichever comes first.
            let mut remover = tokio::spawn(svc.clone().oneshot(remove_op(MAP, KEY)));
            let remover_done = tokio::time::timeout(PARK_BOUND, &mut remover).await;
            writer_park.release();
            writer
                .await
                .expect("writer task")
                .expect("or_add must succeed");
            match remover_done {
                Ok(done) => {
                    done.expect("remover task").expect("remove must succeed");
                }
                Err(_) => {
                    remover
                        .await
                        .expect("remover task")
                        .expect("remove must succeed");
                }
            }

            let durable = durable_tags_or_none(&redb).await;
            assert!(
                durable == Some(strings(&["t-new"])) || durable.is_none(),
                "durable row must be {{op}} or gone, never the removed entries plus op; got {durable:?}"
            );
        }

        // AC-6d: an OR_ADD on a resident key must not re-stage the key over a
        // REMOVE's pending delete; REMOVE and in-place writes share the key's
        // writer (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn or_add_between_the_steps_of_a_remove_does_not_resurrect_it() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            seed_durable_or(&redb).await;
            factory
                .get_or_create(MAP, hash_to_partition(KEY))
                .get(KEY, false)
                .await
                .expect("hydrate");

            let mut remove_park = parking.park_after_remove();
            let remover = tokio::spawn(svc.clone().oneshot(remove_op(MAP, KEY)));
            remove_park.wait_parked().await;

            // Spawned, not awaited first: once REMOVE holds the key's writer the
            // OR_ADD waits for it, so the park is released on the OR_ADD's
            // completion or after the bound, whichever comes first.
            let mut writer = tokio::spawn(svc.clone().oneshot(or_add_op(MAP, KEY, "new", "t-new")));
            let writer_done = tokio::time::timeout(PARK_BOUND, &mut writer).await;
            remove_park.release();
            remover
                .await
                .expect("remover task")
                .expect("remove must succeed");
            match writer_done {
                Ok(done) => {
                    done.expect("writer task").expect("or_add must succeed");
                }
                Err(_) => {
                    writer
                        .await
                        .expect("writer task")
                        .expect("or_add must succeed");
                }
            }

            let durable = durable_tags_or_none(&redb).await;
            assert!(
                durable == Some(strings(&["t-new"])) || durable.is_none(),
                "durable row must be {{op}} or gone, never the removed entries plus op; got {durable:?}"
            );
        }

        /// The redb stack of [`redb_stack`] with a write-behind store directly
        /// between the record stores and redb, flushed only on request, so an
        /// in-place write stays queued and staged as a cell. No wrapper sits in
        /// between: one would answer `load_slot` and `add_with_witness` through
        /// the value-path defaults.
        fn write_behind_stack(
            dir: &tempfile::TempDir,
        ) -> (
            Arc<CrdtService>,
            Arc<RecordStoreFactory>,
            Arc<dyn MapDataStore>,
            Arc<WriteBehindDataStore>,
        ) {
            let redb: Arc<dyn MapDataStore> =
                Arc::new(RedbDataStore::new(dir.path().join("nonres.redb")).expect("redb open"));
            let write_behind = WriteBehindDataStore::new(
                Arc::clone(&redb),
                WriteBehindConfig {
                    write_delay_ms: 600_000,
                    flush_interval_ms: 600_000,
                    ..WriteBehindConfig::default()
                },
            );
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::clone(&write_behind) as Arc<dyn MapDataStore>,
                Vec::new(),
            ));
            let svc = Arc::new(CrdtService::new(
                Arc::clone(&factory),
                Arc::new(ConnectionRegistry::new()),
                make_validator(),
                Arc::new(QueryRegistry::new()),
                Arc::new(SchemaService::new()),
            ));
            (svc, factory, redb, write_behind)
        }

        /// Seeds the durable row, then leaves an OR_ADD of `t-pend` pending: its
        /// write is staged as a cell and the key is evicted from the engine.
        async fn evict_a_staged_cell(
            svc: &Arc<CrdtService>,
            factory: &Arc<RecordStoreFactory>,
            redb: &Arc<dyn MapDataStore>,
            write_behind: &WriteBehindDataStore,
        ) {
            seed_durable_or(redb).await;
            svc.clone()
                .oneshot(or_add_op(MAP, KEY, "pend", "t-pend"))
                .await
                .expect("or_add must succeed");
            assert!(
                write_behind.test_staged_cell(MAP, KEY).is_some(),
                "precondition: the OR_ADD is staged as a cell"
            );
            let store = factory.get_or_create(MAP, hash_to_partition(KEY));
            assert!(
                store.evict_lru(u32::MAX, false) > 0,
                "precondition: the marked-clean pending key is evicted"
            );
            assert_not_resident(factory);
        }

        // Path (i) × REMOVE on a cell: a REMOVE that lands while an OR_ADD is
        // materializing the staged cell must not be undone by that OR_ADD
        // (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn remove_during_a_materializing_or_add_is_not_undone_on_a_staged_cell() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, write_behind) = write_behind_stack(&dir);
            evict_a_staged_cell(&svc, &factory, &redb, &write_behind).await;

            let mut writer_park = write_behind.test_park_load_slot(MAP, KEY);
            let writer = tokio::spawn(svc.clone().oneshot(or_add_op(MAP, KEY, "new", "t-new")));
            writer_park.wait_parked().await;

            // Spawned, not awaited first: once REMOVE takes the key's writer it
            // waits for the parked OR_ADD, so the park is released on REMOVE's
            // completion or after the bound, whichever comes first.
            let mut remover = tokio::spawn(svc.clone().oneshot(remove_op(MAP, KEY)));
            let remover_done = tokio::time::timeout(PARK_BOUND, &mut remover).await;
            writer_park.release();
            writer
                .await
                .expect("writer task")
                .expect("or_add must succeed");
            match remover_done {
                Ok(done) => {
                    done.expect("remover task").expect("remove must succeed");
                }
                Err(_) => {
                    remover
                        .await
                        .expect("remover task")
                        .expect("remove must succeed");
                }
            }

            assert_eq!(
                write_behind.test_load_slot_park_hits(),
                1,
                "the OR_ADD must have materialized the staged cell"
            );
            write_behind.hard_flush().await.expect("hard_flush");
            let durable = durable_tags_or_none(&redb).await;
            assert!(
                durable == Some(strings(&["t-new"])) || durable.is_none(),
                "durable row must be {{op}} or gone, never the removed entries plus op; got {durable:?}"
            );
        }

        // Path (iv) on a cell: an OR_ADD on a key resident as its adopted cell
        // must not re-stage the cell over a REMOVE's pending delete (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn or_add_between_the_steps_of_a_remove_does_not_resurrect_it_on_a_staged_cell() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, write_behind) = write_behind_stack(&dir);
            evict_a_staged_cell(&svc, &factory, &redb, &write_behind).await;

            // Hydrate through the cell branch, so the resident slot is the cell
            // the pending entry pins.
            let mut hydrate_park = write_behind.test_park_load_slot(MAP, KEY);
            let hydrate = {
                let store = factory.get_or_create(MAP, hash_to_partition(KEY));
                tokio::spawn(async move { store.get(KEY, false).await })
            };
            hydrate_park.wait_parked().await;
            hydrate_park.release();
            hydrate.await.expect("hydrate task").expect("hydrate");
            assert_eq!(
                write_behind.test_load_slot_park_hits(),
                1,
                "the hydrate must have adopted the staged cell"
            );
            assert!(
                factory
                    .get_or_create(MAP, hash_to_partition(KEY))
                    .exists_in_memory(KEY),
                "precondition: the adopted cell is resident"
            );

            let mut remove_park = write_behind.test_park_after_remove(MAP, KEY);
            let remover = tokio::spawn(svc.clone().oneshot(remove_op(MAP, KEY)));
            remove_park.wait_parked().await;

            // Spawned, not awaited first: once REMOVE holds the key's writer the
            // OR_ADD waits for it, so the park is released on the OR_ADD's
            // completion or after the bound, whichever comes first.
            let mut writer = tokio::spawn(svc.clone().oneshot(or_add_op(MAP, KEY, "new", "t-new")));
            let writer_done = tokio::time::timeout(PARK_BOUND, &mut writer).await;
            remove_park.release();
            remover
                .await
                .expect("remover task")
                .expect("remove must succeed");
            match writer_done {
                Ok(done) => {
                    done.expect("writer task").expect("or_add must succeed");
                }
                Err(_) => {
                    writer
                        .await
                        .expect("writer task")
                        .expect("or_add must succeed");
                }
            }

            write_behind.hard_flush().await.expect("hard_flush");
            let durable = durable_tags_or_none(&redb).await;
            assert!(
                durable == Some(strings(&["t-new"])) || durable.is_none(),
                "durable row must be {{op}} or gone, never the removed entries plus op; got {durable:?}"
            );
        }

        /// A `SyncService` over `factory` that shares `svc`'s per-key writer, as
        /// production wires the two services over one record-store factory.
        fn sync_sharing_writer(
            svc: &Arc<CrdtService>,
            factory: &Arc<RecordStoreFactory>,
        ) -> Arc<crate::service::domain::sync::SyncService> {
            Arc::new(
                crate::service::domain::sync::SyncService::new(
                    Arc::new(MerkleSyncManager::default()),
                    Arc::clone(factory),
                    Arc::new(ConnectionRegistry::new()),
                    Arc::new(QueryRegistry::new()),
                )
                .with_key_writer(Arc::clone(&svc.key_writer)),
            )
        }

        /// [`sync_sharing_writer`] with the forgotten-client gate wired over a
        /// store-less frontier (watermark 0, gate off). The frontier is returned
        /// so the test can turn the gate on.
        fn gated_sync_sharing_writer(
            svc: &Arc<CrdtService>,
            factory: &Arc<RecordStoreFactory>,
        ) -> (
            Arc<crate::service::domain::sync::SyncService>,
            Arc<crate::tombstone_frontier_impl::TombstoneFrontier>,
        ) {
            let frontier = Arc::new(crate::tombstone_frontier_impl::TombstoneFrontier::new(None));
            let sync = Arc::new(
                crate::service::domain::sync::SyncService::new(
                    Arc::new(MerkleSyncManager::default()),
                    Arc::clone(factory),
                    Arc::new(ConnectionRegistry::new()),
                    Arc::new(QueryRegistry::new()),
                )
                .with_frontier(Arc::clone(&frontier), Arc::clone(&svc.key_writer)),
            );
            (sync, frontier)
        }

        /// One pushed OR-Map entry carrying live records for `tags` and no
        /// tombstones.
        fn push_entry(key: &str, tags: &[&str]) -> topgun_core::messages::ORMapEntry {
            topgun_core::messages::ORMapEntry {
                key: key.to_string(),
                records: tags
                    .iter()
                    .map(|tag| topgun_core::ORMapRecord {
                        value: rmpv::Value::String(format!("v-{tag}").into()),
                        timestamp: make_timestamp(),
                        tag: (*tag).to_string(),
                        ttl_ms: None,
                    })
                    .collect(),
                tombstones: Vec::new(),
            }
        }

        /// An `ORMapPushDiff` of `entries` on [`MAP`] from a context without a
        /// connection, so the pushing client can never be resolved.
        fn push_op(entries: Vec<topgun_core::messages::ORMapEntry>) -> Operation {
            Operation::ORMapPushDiff {
                ctx: make_ctx_sync(),
                payload: topgun_core::messages::ORMapPushDiff {
                    payload: topgun_core::messages::ORMapPushDiffPayload {
                        map_name: MAP.to_string(),
                        entries,
                    },
                },
            }
        }

        /// The durable row of `key` as sorted (tags, tombstones), or `None`
        /// when the row is gone.
        async fn durable_row(
            ds: &Arc<dyn MapDataStore>,
            key: &str,
        ) -> Option<(Vec<String>, Vec<String>)> {
            ds.load(MAP, key)
                .await
                .expect("load durable row")
                .map(|value| match value {
                    RecordValue::OrMap {
                        records,
                        tombstones,
                    } => {
                        let mut tags: Vec<String> = records.into_iter().map(|e| e.tag).collect();
                        tags.sort();
                        let mut tombs = tombstones;
                        tombs.sort();
                        (tags, tombs)
                    }
                    other => panic!("durable row is not an OrMap: {other:?}"),
                })
        }

        /// The pushed tags, disjoint from the seeded `D` of [`seed_durable_or`].
        const PUSHED: [&str; 2] = ["s-1", "s-2"];

        // AC-1: a REMOVE that lands while a push is materializing the key
        // (parked holding the loaded `D`) must not be undone by the push's
        // write-through (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn push_during_a_remove_does_not_resurrect_it() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            let sync = sync_sharing_writer(&svc, &factory);
            seed_durable_or(&redb).await;
            assert_not_resident(&factory);

            let mut push_park = parking.park_after_load();
            let pusher = tokio::spawn(
                sync.clone()
                    .oneshot(push_op(vec![push_entry(KEY, &PUSHED)])),
            );
            push_park.wait_parked().await;

            // Spawned, not awaited first: once the push holds the key's writer
            // REMOVE waits for it, so the park is released on REMOVE's
            // completion or after the bound, whichever comes first.
            let mut remover = tokio::spawn(svc.clone().oneshot(remove_op(MAP, KEY)));
            let remover_done = tokio::time::timeout(PARK_BOUND, &mut remover).await;
            push_park.release();
            pusher.await.expect("push task").expect("push must succeed");
            match remover_done {
                Ok(done) => {
                    done.expect("remover task").expect("remove must succeed");
                }
                Err(_) => {
                    remover
                        .await
                        .expect("remover task")
                        .expect("remove must succeed");
                }
            }

            let durable = durable_tags_or_none(&redb).await;
            assert!(
                durable == Some(strings(&PUSHED)) || durable.is_none(),
                "durable row must be the pushed entries or gone, never the removed entries \
                 plus the pushed ones; got {durable:?}"
            );
        }

        /// AC-2 and its resident control: a push parked holding the loaded `D`
        /// while an OR_ADD of `op` runs; with `evict`, the OR_ADD's clean result
        /// is evicted before the push resumes.
        async fn push_across_an_or_add(evict: bool) -> Option<Vec<String>> {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            let sync = sync_sharing_writer(&svc, &factory);
            seed_durable_or(&redb).await;
            assert_not_resident(&factory);

            let mut push_park = parking.park_after_load();
            let pusher = tokio::spawn(
                sync.clone()
                    .oneshot(push_op(vec![push_entry(KEY, &PUSHED)])),
            );
            push_park.wait_parked().await;

            // Spawned, not awaited first: once the push holds the key's writer
            // the OR_ADD waits for it, so the bound decides which branch runs.
            let mut writer = tokio::spawn(svc.clone().oneshot(or_add_op(MAP, KEY, "op", "t-op")));
            let writer_done = tokio::time::timeout(PARK_BOUND, &mut writer).await;
            if evict {
                let evicted = factory
                    .get_or_create(MAP, hash_to_partition(KEY))
                    .evict_lru(u32::MAX, false);
                // Only an OR_ADD that already completed has left a clean
                // resident to evict; one still waiting on the push's writer
                // has left nothing resident.
                if writer_done.is_ok() {
                    assert!(
                        evicted > 0,
                        "the OR_ADD's clean record must be evicted before the push resumes"
                    );
                }
            }
            push_park.release();
            pusher.await.expect("push task").expect("push must succeed");
            match writer_done {
                Ok(done) => {
                    done.expect("writer task").expect("or_add must succeed");
                }
                Err(_) => {
                    writer
                        .await
                        .expect("writer task")
                        .expect("or_add must succeed");
                }
            }

            durable_tags_or_none(&redb).await
        }

        // AC-2: an acked OR_ADD that materialized, persisted and was evicted
        // while a push held the stale `D` must survive the push (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn push_across_an_evicted_or_add_keeps_the_acked_add() {
            let durable = push_across_an_or_add(true).await;
            assert_eq!(
                durable,
                Some(strings(&[
                    "s-1", "s-2", "t-old-1", "t-old-2", "t-old-3", "t-op"
                ])),
                "durable tags must be D ∪ S ∪ {{op}}; the acked OR_ADD must not be lost"
            );
        }

        // AC-3 (control): the same interleaving with the OR_ADD's result still
        // resident, where the push merges into the resident value.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn push_across_a_resident_or_add_keeps_it_control() {
            let durable = push_across_an_or_add(false).await;
            assert_eq!(
                durable,
                Some(strings(&[
                    "s-1", "s-2", "t-old-1", "t-old-2", "t-old-3", "t-op"
                ])),
                "resident control: durable tags must be D ∪ S ∪ {{op}}"
            );
        }

        // AC-4: a push whose read of the durable row fails must fail, and must
        // not overwrite the durable `D` with the pushed entries alone.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn push_with_a_failed_load_keeps_the_durable_value() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            let sync = sync_sharing_writer(&svc, &factory);
            seed_durable_or(&redb).await;
            assert_not_resident(&factory);

            parking.fail_next_load();
            let result = sync
                .clone()
                .oneshot(push_op(vec![push_entry(KEY, &PUSHED)]))
                .await;

            let durable = durable_row(&redb, KEY).await;
            let seeded = Some((
                strings(&["t-old-1", "t-old-2", "t-old-3"]),
                strings(&["t-gone"]),
            ));
            assert!(
                result.is_err() && durable == seeded,
                "a push whose load failed must return Err and leave the durable row as D; \
                 got result {result:?}, durable {durable:?}"
            );
        }

        // AC-6: a push on a resident key must not re-stage the key over a
        // REMOVE's pending delete; REMOVE and the push share the key's writer
        // (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn push_between_the_steps_of_a_remove_does_not_resurrect_it() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            let sync = sync_sharing_writer(&svc, &factory);
            seed_durable_or(&redb).await;
            factory
                .get_or_create(MAP, hash_to_partition(KEY))
                .get(KEY, false)
                .await
                .expect("hydrate");

            let mut remove_park = parking.park_after_remove();
            let remover = tokio::spawn(svc.clone().oneshot(remove_op(MAP, KEY)));
            remove_park.wait_parked().await;

            // Spawned, not awaited first: once REMOVE holds the key's writer the
            // push waits for it, so the park is released on the push's
            // completion or after the bound, whichever comes first.
            let mut pusher = tokio::spawn(
                sync.clone()
                    .oneshot(push_op(vec![push_entry(KEY, &PUSHED)])),
            );
            let pusher_done = tokio::time::timeout(PARK_BOUND, &mut pusher).await;
            remove_park.release();
            remover
                .await
                .expect("remover task")
                .expect("remove must succeed");
            match pusher_done {
                Ok(done) => {
                    done.expect("push task").expect("push must succeed");
                }
                Err(_) => {
                    pusher.await.expect("push task").expect("push must succeed");
                }
            }

            let durable = durable_tags_or_none(&redb).await;
            assert!(
                durable == Some(strings(&PUSHED)) || durable.is_none(),
                "durable row must be the pushed entries or gone, never the removed entries \
                 plus the pushed ones; got {durable:?}"
            );
        }

        // AC-6b: two writers of one key must stage their write-throughs in the
        // order of their in-memory mutations, so the durable row ends equal to
        // the resident one (TG-OR-007).
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn push_and_or_add_stage_in_mutation_order() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            let sync = sync_sharing_writer(&svc, &factory);
            seed_durable_or(&redb).await;
            factory
                .get_or_create(MAP, hash_to_partition(KEY))
                .get(KEY, false)
                .await
                .expect("hydrate");

            let mut add_park = parking.park_before_add();
            let pusher = tokio::spawn(
                sync.clone()
                    .oneshot(push_op(vec![push_entry(KEY, &PUSHED)])),
            );
            add_park.wait_parked().await;

            // Spawned, not awaited first: once the push holds the key's writer
            // across its staging the OR_ADD waits for it, so the park is
            // released on the OR_ADD's completion or after the bound.
            let mut writer = tokio::spawn(svc.clone().oneshot(or_add_op(MAP, KEY, "op", "t-op")));
            let writer_done = tokio::time::timeout(PARK_BOUND, &mut writer).await;
            add_park.release();
            pusher.await.expect("push task").expect("push must succeed");
            match writer_done {
                Ok(done) => {
                    done.expect("writer task").expect("or_add must succeed");
                }
                Err(_) => {
                    writer
                        .await
                        .expect("writer task")
                        .expect("or_add must succeed");
                }
            }

            assert_eq!(
                durable_tags_or_none(&redb).await,
                Some(strings(&[
                    "s-1", "s-2", "t-old-1", "t-old-2", "t-old-3", "t-op"
                ])),
                "durable tags must be D ∪ S ∪ {{op}}, equal to the resident; a write-through \
                 staged out of mutation order loses op"
            );
        }

        // AC-8: the forgotten-client gate turning on while a batch is being
        // merged must gate the entries that have not been merged yet.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn gate_turning_on_mid_batch_gates_the_rest_of_the_batch() {
            const KEY_2: &str = "doc-2";
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            let (sync, frontier) = gated_sync_sharing_writer(&svc, &factory);
            seed_durable_or(&redb).await;
            assert_not_resident(&factory);
            assert!(
                !frontier.is_protection_active(),
                "precondition: the gate starts off"
            );

            let mut load_park = parking.park_after_load();
            let pusher = tokio::spawn(sync.clone().oneshot(push_op(vec![
                push_entry(KEY, &["s1-1"]),
                push_entry(KEY_2, &["s2-1"]),
            ])));
            load_park.wait_parked().await;
            frontier.set_durable_epoch_watermark(1000);
            assert!(
                frontier.is_protection_active(),
                "precondition: the gate is on while the first entry is parked"
            );
            load_park.release();
            pusher
                .await
                .expect("push task")
                .expect("push must return a response");

            let first = durable_row(&redb, KEY).await.map(|(tags, _)| tags);
            let second = durable_row(&redb, KEY_2).await;
            assert!(
                first == Some(strings(&["s1-1", "t-old-1", "t-old-2", "t-old-3"]))
                    && second.is_none(),
                "the entry merged before the gate turned on must be D1 ∪ S1 and the rest of the \
                 batch must be rejected; got first {first:?}, second {second:?}"
            );
        }

        // ---- Two writers of one key, each on its own route ----------------
        //
        // The tests below start two LWW writes of one key from two tasks, park
        // the first inside its write, and let the second run. No sleep orders
        // anything: every wait is either a park's own signal or the choice
        // "the second writer returned, or it is counted as waiting for the
        // key's writer", and the bound on it only detects a broken setup.

        const VX: &str = "x";
        const VY: &str = "y";

        fn lww_put(text: &str) -> topgun_core::messages::base::ClientOp {
            topgun_core::messages::base::ClientOp {
                id: Some(format!("put-{text}")),
                map_name: MAP.to_string(),
                key: KEY.to_string(),
                record: Some(Some(topgun_core::LWWRecord {
                    value: Some(rmpv::Value::String(text.into())),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                })),
                ..Default::default()
            }
        }

        /// Route X: a single op addressed to the key's partition, as the
        /// partition worker receives it. Anonymous with no connection, so the
        /// service mints the stamp.
        fn route_x(text: &str) -> Operation {
            Operation::ClientOp {
                ctx: make_anon_http_ctx_for_key(KEY),
                payload: topgun_core::messages::ClientOpMessage {
                    payload: lww_put(text),
                },
            }
        }

        /// Route Y: a batch with no partition. No production route produces one
        /// any more: every transport splits a batch by partition before it is
        /// dispatched. A batch built by hand can still carry none, so the route
        /// is kept as a defence: the per-key writer must hold whatever the route.
        fn route_y(text: &str) -> Operation {
            let mut ctx = make_anon_http_ctx_for_key(KEY);
            ctx.partition_id = None;
            Operation::OpBatch {
                ctx,
                payload: topgun_core::messages::sync::OpBatchMessage {
                    payload: topgun_core::messages::sync::OpBatchPayload {
                        ops: vec![lww_put(text)],
                        ..Default::default()
                    },
                },
            }
        }

        fn lww_text(value: Option<RecordValue>) -> Option<String> {
            match value {
                Some(RecordValue::Lww { value, .. }) => {
                    value_to_rmpv(&value).as_str().map(str::to_string)
                }
                _ => None,
            }
        }

        /// Whether the second writer had to wait for the key's writer while the
        /// first one was parked: `false` when it returned instead.
        ///
        /// A writer passing through `acquire` on a free lock is counted as
        /// waiting for an instant, so one sighting does not tell a blocked
        /// writer from one in transit. The wait counts only when it is stable:
        /// seen again, with the writer still unfinished, at each of
        /// `STABLE_WAIT_YIELDS` consecutive yields after the first sighting. A
        /// blocked writer stays blocked for as long as the first one is parked,
        /// so no outcome depends on how long the yields take; the bound only
        /// reports a setup in which the writer neither returned nor waited.
        async fn second_writer_waited<T>(
            svc: &CrdtService,
            second: &tokio::task::JoinHandle<T>,
        ) -> bool {
            const STABLE_WAIT_YIELDS: usize = 200;
            tokio::time::timeout(PARK_BOUND, async {
                let mut sightings_after_first = 0;
                loop {
                    if second.is_finished() {
                        return false;
                    }
                    if svc.key_writer.test_waiting() == 1 {
                        if sightings_after_first == STABLE_WAIT_YIELDS {
                            return true;
                        }
                        sightings_after_first += 1;
                    } else {
                        sightings_after_first = 0;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the second writer neither returned nor waited for the key's writer")
        }

        /// The stamps the journal holds for the key, in the order the writes
        /// were recorded.
        fn journal_stamps(journal: &JournalStore) -> Vec<Timestamp> {
            journal
                .read(0, 100, Some(MAP), None)
                .0
                .into_iter()
                .filter(|event| event.key == KEY)
                .map(|event| event.timestamp)
                .collect()
        }

        // A write that is parked between its in-memory put and its store write
        // must not let a later write of the same key pass it: the engine would
        // keep the later value while the store, and so every reload, keeps the
        // earlier one.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn two_routes_writing_one_key_leave_engine_and_store_on_the_later_stamp() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);

            let mut park = parking.park_before_add();
            let x = tokio::spawn(svc.clone().oneshot(route_x(VX)));
            // X has put its value into the engine and is parked on entry to
            // its store write.
            park.wait_parked().await;

            let y = tokio::spawn(svc.clone().oneshot(route_y(VY)));
            let y_waited = second_writer_waited(&svc, &y).await;
            park.release();
            x.await.expect("X task").expect("X must succeed");
            y.await.expect("Y task").expect("Y must succeed");

            let partition = hash_to_partition(KEY);
            let engine = lww_text(
                factory
                    .get_or_create(MAP, partition)
                    .get(KEY, false)
                    .await
                    .expect("engine read")
                    .map(|record| record.value),
            );
            let store = lww_text(redb.load(MAP, KEY).await.expect("store read"));
            let fresh = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::clone(&redb),
                Vec::new(),
            ));
            let reloaded = lww_text(
                fresh
                    .get_or_create(MAP, partition)
                    .get(KEY, false)
                    .await
                    .expect("reload")
                    .map(|record| record.value),
            );

            println!(
                "two_routes/store: y_waited={y_waited} engine={engine:?} store={store:?} \
                 reloaded={reloaded:?}"
            );
            assert_eq!(
                (engine.as_deref(), store.as_deref(), reloaded.as_deref()),
                (Some(VY), Some(VY), Some(VY)),
                "(engine, store, reloaded by a fresh factory): the write that started later \
                 holds the later stamp, and all three must hold its value"
            );
        }

        // The stamp of a write is minted under the key's writer. X is parked
        // in front of its acquire, holding neither the writer nor a stamp. Y then runs to completion. X enters
        // the critical section last and its value is what the engine and the
        // store keep, so it must also carry the higher stamp. A stamp minted
        // in front of the acquire would give X the lower one.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_put_that_takes_the_writer_last_carries_the_higher_stamp() {
            let dir = tempfile::tempdir().expect("tempdir");
            let redb: Arc<dyn MapDataStore> =
                Arc::new(RedbDataStore::new(dir.path().join("mint.redb")).expect("redb open"));
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::clone(&redb),
                Vec::new(),
            ));
            let journal = Arc::new(JournalStore::new(100));
            let svc = Arc::new(
                CrdtService::new(
                    Arc::clone(&factory),
                    Arc::new(ConnectionRegistry::new()),
                    make_validator(),
                    Arc::new(QueryRegistry::new()),
                    Arc::new(SchemaService::new()),
                )
                .with_journal(Arc::clone(&journal)),
            );

            let mut park = svc.test_park_before_acquire(MAP, KEY);
            let x = tokio::spawn(svc.clone().oneshot(route_x(VX)));
            park.wait_parked().await;

            // X holds no writer, so Y is not kept waiting.
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                svc.clone().oneshot(route_y(VY)),
            )
            .await
            .expect("Y must complete while X is parked in front of its acquire")
            .expect("Y must succeed");
            assert_eq!(
                journal_stamps(&journal).len(),
                1,
                "precondition: Y alone has been applied while X is parked"
            );

            park.release();
            x.await.expect("X task").expect("X must succeed");

            let journal_order = journal_stamps(&journal);
            assert_eq!(
                journal_order.len(),
                2,
                "the journal must hold both writes of the key"
            );
            let a = journal_order.iter().min().expect("two stamps").clone();
            let b = journal_order.iter().max().expect("two stamps").clone();
            assert!(a < b, "the two writes must carry distinct stamps");
            let engine_stamp = read_lww_timestamp(&factory, MAP, KEY).await;
            let engine = lww_text(
                factory
                    .get_or_create(MAP, hash_to_partition(KEY))
                    .get(KEY, false)
                    .await
                    .expect("engine read")
                    .map(|record| record.value),
            );
            let store = lww_text(redb.load(MAP, KEY).await.expect("store read"));

            println!(
                "mint_under_writer: a={a:?} b={b:?} engine_stamp={engine_stamp:?} \
                 journal={journal_order:?} engine={engine:?} store={store:?}"
            );
            assert_eq!(
                (
                    engine_stamp,
                    journal_order,
                    engine.as_deref(),
                    store.as_deref()
                ),
                (Some(b.clone()), vec![a, b], Some(VX), Some(VX)),
                "(engine stamp, journal order, engine value, store value): X took the writer \
                 last, so it must hold the higher stamp, be recorded second, and its value \
                 must be the one the engine and the store keep"
            );
        }

        // The same pair of routes over the buffered store, with the first
        // writer parked between taking its entry sequence and entering the
        // queue. What a read through the buffered store answers before the
        // flush, what the flush writes and what is recovered after a restart
        // must all be the value of the write that started later.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        #[allow(clippy::too_many_lines)]
        async fn two_routes_writing_one_key_leave_store_staging_and_restart_on_the_later_stamp() {
            use crate::storage::datastores::WalBootstrap;
            use crate::storage::wal::{Wal, WalFsyncPolicy, WalRecovery, WalWriter};

            let dir = tempfile::tempdir().expect("tempdir");
            let wal_dir = tempfile::tempdir().expect("wal tempdir");
            let redb_path = dir.path().join("two_routes.redb");
            let journal = Arc::new(JournalStore::new(100));

            let (inner, staged_read, y_waited, released) = {
                let redb: Arc<dyn MapDataStore> =
                    Arc::new(RedbDataStore::new(&redb_path).expect("redb open"));
                // Every frame is fsynced before its write returns, and the
                // delays keep the flush loop from draining by itself.
                let wal = WalWriter::open_over_store(
                    wal_dir.path().to_path_buf(),
                    WalFsyncPolicy::PerOp,
                    Arc::clone(&redb),
                )
                .expect("wal open");
                let write_behind = WriteBehindDataStore::new_with_wal(
                    Arc::clone(&redb),
                    WriteBehindConfig {
                        write_delay_ms: 600_000,
                        flush_interval_ms: 600_000,
                        ..WriteBehindConfig::default()
                    },
                    Some(WalBootstrap {
                        wal: Arc::clone(&wal) as Arc<dyn Wal>,
                        sequence_start: 1,
                    }),
                );
                let factory = Arc::new(RecordStoreFactory::new(
                    StorageConfig::default(),
                    Arc::clone(&write_behind) as Arc<dyn MapDataStore>,
                    Vec::new(),
                ));
                let svc = Arc::new(
                    CrdtService::new(
                        factory,
                        Arc::new(ConnectionRegistry::new()),
                        make_validator(),
                        Arc::new(QueryRegistry::new()),
                        Arc::new(SchemaService::new()),
                    )
                    .with_journal(Arc::clone(&journal)),
                );

                let mut park = write_behind.test_park_before_queue_insert(MAP, KEY);
                let x = tokio::spawn(svc.clone().oneshot(route_x(VX)));
                // X holds the lower entry sequence and is in no queue yet.
                park.wait_parked().await;

                let y = tokio::spawn(svc.clone().oneshot(route_y(VY)));
                let y_waited = second_writer_waited(&svc, &y).await;
                park.release();
                x.await.expect("X task").expect("X must succeed");
                y.await.expect("Y task").expect("Y must succeed");

                // Taken before the flush: the flush empties the staging slot,
                // and a read after it only repeats the inner store's answer.
                let staged_read = lww_text(write_behind.load(MAP, KEY).await.expect("staged read"));
                write_behind.hard_flush().await.expect("hard_flush");
                let inner = lww_text(redb.load(MAP, KEY).await.expect("inner read"));
                (inner, staged_read, y_waited, Arc::downgrade(&wal))
            };

            // Restart: everything above is dropped; once nothing holds the
            // WAL, the same redb file and WAL directory are reopened and
            // recovery runs over them.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while released.upgrade().is_some() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the WAL writer was never released"
                );
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
            let after_restart = {
                let redb: Arc<dyn MapDataStore> =
                    Arc::new(RedbDataStore::new(&redb_path).expect("redb reopen"));
                let wal = WalWriter::open_over_store(
                    wal_dir.path().to_path_buf(),
                    WalFsyncPolicy::PerOp,
                    Arc::clone(&redb),
                )
                .expect("wal reopen");
                WalRecovery::new(Arc::clone(&wal), Vec::new())
                    .run(Arc::clone(&redb))
                    .await
                    .expect("recovery");
                lww_text(redb.load(MAP, KEY).await.expect("read after restart"))
            };

            let stamps = journal_stamps(&journal);
            println!(
                "two_routes/write_behind: y_waited={y_waited} inner={inner:?} \
                 staged_read={staged_read:?} after_restart={after_restart:?} journal={stamps:?}"
            );
            assert_eq!(
                (
                    inner.as_deref(),
                    staged_read.as_deref(),
                    after_restart.as_deref()
                ),
                (Some(VY), Some(VY), Some(VY)),
                "(inner store, read through the buffered store before the flush, inner store \
                 after a restart): the write that started later holds the later stamp, and all \
                 three must hold its value"
            );
            assert!(
                stamps.len() == 2 && stamps[0] < stamps[1],
                "the journal must record the two writes of the key in stamp order; got {stamps:?}"
            );
            assert!(
                y_waited,
                "the second writer must have waited for the key's writer while the first was parked"
            );
        }

        // ---- Two writers of one key and a refused flush -------------------
        //
        // The buffered store hands the WAL frames of a refused entry to the
        // entry queued behind it for the same key. That is sound only when the
        // queued entry is the newer write of the key. The two tests below let
        // the inner store refuse one attempt while two writes of one key are
        // under way, and then read what a crash at that moment would leave:
        // the inner store as it stands plus whatever recovery replays from the
        // WAL. As above, no sleep orders anything.

        /// What a test decides for one parked store call.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Verdict {
            /// Record the value and return `Ok`.
            Accept,
            /// Return `Err` and record nothing.
            Refuse,
        }

        /// A store call that is waiting for its verdict.
        struct ParkedCall {
            /// The stamp of the value the call carries; `None` for a delete.
            stamp: Option<Timestamp>,
            verdict: tokio::sync::oneshot::Sender<Verdict>,
        }

        #[derive(Default)]
        struct VerdictGate {
            parked: Option<ParkedCall>,
            /// The stamp each refused call carried, in the order of refusal.
            refused: Vec<Option<Timestamp>>,
        }

        fn lww_stamp(value: Option<&RecordValue>) -> Option<Timestamp> {
            match value {
                Some(RecordValue::Lww { timestamp, .. }) => Some(timestamp.clone()),
                _ => None,
            }
        }

        /// An in-memory store that RETAINS what it is told, so that a lost
        /// write and a recovered one read differently. For one key it parks
        /// every `add` and `remove` until the test grants a verdict: a refusing
        /// store alone could not place a second write inside the flush window,
        /// because the window is open only while the flush loop holds a drained
        /// entry. An instance that gates no key is a plain store, which is
        /// what the crash image is.
        struct RefusingStore {
            /// `(map, key)` -> value, or `None` for a delete.
            data: std::sync::Mutex<HashMap<(String, String), Option<RecordValue>>>,
            /// The key whose store calls park; `None` parks nothing.
            gated: Option<(String, String)>,
            gate: std::sync::Mutex<VerdictGate>,
        }

        impl RefusingStore {
            fn with(
                data: HashMap<(String, String), Option<RecordValue>>,
                gated: Option<(String, String)>,
            ) -> Self {
                Self {
                    data: std::sync::Mutex::new(data),
                    gated,
                    gate: std::sync::Mutex::new(VerdictGate::default()),
                }
            }

            /// An empty store whose every store call of `(map, key)` parks.
            fn gating(map: &str, key: &str) -> Self {
                Self::with(HashMap::new(), Some((map.to_string(), key.to_string())))
            }

            /// What a crash would leave of `live`: its content, and no gate.
            fn image_of(live: &Self) -> Self {
                Self::with(live.data.lock().unwrap().clone(), None)
            }

            fn is_gated(&self, map: &str, key: &str) -> bool {
                self.gated
                    .as_ref()
                    .is_some_and(|(gated_map, gated_key)| gated_map == map && gated_key == key)
            }

            fn has_parked_call(&self) -> bool {
                self.gate.lock().unwrap().parked.is_some()
            }

            /// The stamp carried by the store call that is parked right now;
            /// `None` when no call is parked or the parked one is a delete.
            fn parked_stamp(&self) -> Option<Timestamp> {
                self.gate
                    .lock()
                    .unwrap()
                    .parked
                    .as_ref()
                    .and_then(|call| call.stamp.clone())
            }

            fn refused(&self) -> Vec<Option<Timestamp>> {
                self.gate.lock().unwrap().refused.clone()
            }

            /// Answers the parked call. The parked mark is cleared here rather
            /// than by the released call, so a `settle` issued right after
            /// cannot take that call for a new one.
            fn grant(&self, verdict: Verdict) {
                let call = self
                    .gate
                    .lock()
                    .unwrap()
                    .parked
                    .take()
                    .expect("a verdict was granted with no store call parked");
                let _ = call.verdict.send(verdict);
            }

            /// Parks the calling store call until the test grants its verdict.
            async fn verdict_for(&self, map: &str, key: &str, stamp: Option<Timestamp>) -> Verdict {
                if !self.is_gated(map, key) {
                    return Verdict::Accept;
                }
                let (verdict_tx, verdict_rx) = tokio::sync::oneshot::channel();
                {
                    let mut gate = self.gate.lock().unwrap();
                    assert!(
                        gate.parked.is_none(),
                        "two store calls of the key reached the inner store at once"
                    );
                    gate.parked = Some(ParkedCall {
                        stamp: stamp.clone(),
                        verdict: verdict_tx,
                    });
                }
                // The sender lives in this store, which the call borrows, so
                // the channel cannot close under it; a closed one is accepted.
                let verdict = verdict_rx.await.unwrap_or(Verdict::Accept);
                if verdict == Verdict::Refuse {
                    self.gate.lock().unwrap().refused.push(stamp);
                }
                verdict
            }

            /// Waits until a store call of the key is parked. The flush loop
            /// drains a queued entry by itself, so this is reached whenever an
            /// entry of the key is queued; the bound only reports that none was.
            async fn wait_store_call_parked(&self) {
                tokio::time::timeout(PARK_BOUND, async {
                    while !self.has_parked_call() {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("no store call of the key reached the inner store");
            }

            /// Where the buffered store stands once nothing further happens
            /// without the test: `true` when a store call is parked, `false`
            /// when the store is idle. A flush pass stays open for as long as
            /// one of its calls is parked or running, so idle cannot be
            /// reported in front of a call that is still to come; the writers
            /// must have returned.
            async fn settle(&self, write_behind: &WriteBehindDataStore) -> bool {
                tokio::time::timeout(PARK_BOUND, async {
                    loop {
                        if self.has_parked_call() {
                            return true;
                        }
                        if write_behind.test_is_idle() {
                            return false;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the buffered store neither parked a store call nor went idle")
            }

            /// Refuses the first parked store call of the key, accepts every
            /// later one, and returns once the buffered store is idle.
            async fn refuse_first_then_accept(&self, write_behind: &WriteBehindDataStore) {
                let mut verdict = Verdict::Refuse;
                while self.settle(write_behind).await {
                    self.grant(verdict);
                    verdict = Verdict::Accept;
                }
            }
        }

        #[async_trait]
        impl MapDataStore for RefusingStore {
            async fn add(
                &self,
                map: &str,
                key: &str,
                value: &RecordValue,
                _now: i64,
            ) -> anyhow::Result<()> {
                if self.verdict_for(map, key, lww_stamp(Some(value))).await == Verdict::Refuse {
                    anyhow::bail!("the inner store refused the write of key={key}");
                }
                self.data
                    .lock()
                    .unwrap()
                    .insert((map.to_string(), key.to_string()), Some(value.clone()));
                Ok(())
            }

            async fn add_backup(
                &self,
                _map: &str,
                _key: &str,
                _value: &RecordValue,
                _now: i64,
            ) -> anyhow::Result<()> {
                Ok(())
            }

            async fn remove(&self, map: &str, key: &str, _now: i64) -> anyhow::Result<()> {
                if self.verdict_for(map, key, None).await == Verdict::Refuse {
                    anyhow::bail!("the inner store refused the delete of key={key}");
                }
                self.data
                    .lock()
                    .unwrap()
                    .insert((map.to_string(), key.to_string()), None);
                Ok(())
            }

            async fn remove_backup(&self, _map: &str, _key: &str, _now: i64) -> anyhow::Result<()> {
                Ok(())
            }

            async fn load(&self, map: &str, key: &str) -> anyhow::Result<Option<RecordValue>> {
                Ok(self
                    .data
                    .lock()
                    .unwrap()
                    .get(&(map.to_string(), key.to_string()))
                    .cloned()
                    .flatten())
            }

            async fn load_all(
                &self,
                _map: &str,
                _keys: &[String],
            ) -> anyhow::Result<Vec<(String, RecordValue)>> {
                Ok(Vec::new())
            }

            async fn enumerate_leaves(
                &self,
                _map: &str,
                _is_backup: bool,
                _sink: &mut dyn LeafSink,
            ) -> anyhow::Result<()> {
                Ok(())
            }

            async fn scan_values(
                &self,
                _map: &str,
                _is_backup: bool,
                _max_batch_cost: u64,
            ) -> anyhow::Result<ScanBatch> {
                Ok(ScanBatch::default())
            }

            async fn scan_values_batched(
                &self,
                _map: &str,
                _is_backup: bool,
                _cursor: ScanCursor,
                _max_batch_cost: u64,
            ) -> anyhow::Result<ScanBatch> {
                Ok(ScanBatch::default())
            }

            async fn remove_all(&self, map: &str, keys: &[String]) -> anyhow::Result<()> {
                for key in keys {
                    self.remove(map, key, 0).await?;
                }
                Ok(())
            }

            fn is_loadable(&self, _key: &str) -> bool {
                true
            }

            fn pending_operation_count(&self) -> u64 {
                0
            }

            async fn soft_flush(&self) -> anyhow::Result<u64> {
                Ok(0)
            }

            async fn hard_flush(&self) -> anyhow::Result<()> {
                Ok(())
            }
        }

        /// What [`refusing_stack`] builds.
        struct RefusingStack {
            svc: Arc<CrdtService>,
            factory: Arc<RecordStoreFactory>,
            write_behind: Arc<WriteBehindDataStore>,
            wal: Arc<crate::storage::wal::WalWriter>,
            inner: Arc<WatermarkKeeping<RefusingStore>>,
            journal: Arc<JournalStore>,
        }

        /// The service over the buffered store with a real WAL, on a
        /// [`RefusingStore`] gating `(MAP, KEY)`, with a journal attached.
        /// Every frame is fsynced before its write returns, the flush loop
        /// drains by itself within milliseconds, and a refused entry is retried
        /// until it is accepted.
        fn refusing_stack(wal_dir: &tempfile::TempDir) -> RefusingStack {
            use crate::storage::datastores::WalBootstrap;
            use crate::storage::wal::{Wal, WalFsyncPolicy, WalWriter};

            let inner = Arc::new(WatermarkKeeping::new(RefusingStore::gating(MAP, KEY)));
            let wal = WalWriter::open_over_store(
                wal_dir.path().to_path_buf(),
                WalFsyncPolicy::PerOp,
                Arc::clone(&inner) as Arc<dyn MapDataStore>,
            )
            .expect("wal open");
            let write_behind = WriteBehindDataStore::new_with_wal(
                Arc::clone(&inner) as Arc<dyn MapDataStore>,
                WriteBehindConfig {
                    write_delay_ms: 0,
                    flush_interval_ms: 5,
                    backoff_base_ms: 1,
                    backoff_cap_ms: 2,
                    ..WriteBehindConfig::default()
                },
                Some(WalBootstrap {
                    wal: Arc::clone(&wal) as Arc<dyn Wal>,
                    sequence_start: 1,
                }),
            );
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::clone(&write_behind) as Arc<dyn MapDataStore>,
                Vec::new(),
            ));
            let conn_registry = Arc::new(ConnectionRegistry::new());
            let query_registry = Arc::new(QueryRegistry::new());
            let journal = Arc::new(JournalStore::new(100));
            let svc = Arc::new(
                CrdtService::new(
                    Arc::clone(&factory),
                    conn_registry,
                    make_validator(),
                    query_registry,
                    Arc::new(SchemaService::new()),
                )
                .with_journal(Arc::clone(&journal)),
            );
            RefusingStack {
                svc,
                factory,
                write_behind,
                wal,
                inner,
                journal,
            }
        }

        /// The key's stamp after a crash at this moment: the inner store's
        /// content is copied into a fresh image, recovery runs over the same
        /// WAL into that image, and the key is read from it.
        async fn stamp_recovered_after_a_crash(
            inner: &RefusingStore,
            wal: &Arc<crate::storage::wal::WalWriter>,
        ) -> Option<Timestamp> {
            use crate::storage::wal::WalRecovery;

            let image = Arc::new(WatermarkKeeping::new(RefusingStore::image_of(inner)));
            WalRecovery::new(Arc::clone(wal), Vec::new())
                .run(Arc::clone(&image) as Arc<dyn MapDataStore>)
                .await
                .expect("recovery");
            lww_stamp(image.load(MAP, KEY).await.expect("read the image").as_ref())
        }

        // Two routes write one key while the first writer is parked between
        // taking its entry sequence and entering the queue, and the first
        // flush attempt of the key is refused. Whichever entry the refusal
        // meets, the entry queued behind it must be the newer write: what is
        // served and what a crash recovers must both be the higher stamp.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn two_routes_and_a_refused_flush_recover_the_later_stamp_after_a_crash() {
            let wal_dir = tempfile::tempdir().expect("wal tempdir");
            let RefusingStack {
                svc,
                factory,
                write_behind,
                wal,
                inner,
                journal,
            } = refusing_stack(&wal_dir);

            let mut park = write_behind.test_park_before_queue_insert(MAP, KEY);
            let x = tokio::spawn(svc.clone().oneshot(route_x(VX)));
            // X has its stamp, its engine write and its WAL frame, holds the
            // lower entry sequence and is in no queue yet.
            park.wait_parked().await;

            let y = tokio::spawn(svc.clone().oneshot(route_y(VY)));
            let y_waited = second_writer_waited(&svc, &y).await;
            if !y_waited {
                // Y returned, so its entry is queued alone. Its flush attempt
                // must be in flight before X is let into the queue: only then
                // does X arrive as a new entry behind it.
                inner.wait_store_call_parked().await;
            }
            park.release();
            x.await.expect("X task").expect("X must succeed");
            y.await.expect("Y task").expect("Y must succeed");

            inner.refuse_first_then_accept(&write_behind).await;
            let refused = inner.refused();
            assert_eq!(
                refused.len(),
                1,
                "exactly one store call of the key must have been refused; got {refused:?}"
            );

            let served = read_lww_timestamp(&factory, MAP, KEY).await;
            let recovered = stamp_recovered_after_a_crash(&inner, &wal).await;

            let journal_order = journal_stamps(&journal);
            assert_eq!(
                journal_order.len(),
                2,
                "the journal must hold both writes of the key"
            );
            let a = journal_order.iter().min().expect("two stamps").clone();
            let b = journal_order.iter().max().expect("two stamps").clone();
            assert!(a < b, "the two writes must carry distinct stamps");

            println!(
                "two_routes/refused_flush: y_waited={y_waited} served={served:?} \
                 recovered={recovered:?} a={a:?} b={b:?} journal={journal_order:?} \
                 refused_calls={} refused={refused:?}",
                refused.len()
            );
            assert_eq!(
                (served, recovered),
                (Some(b.clone()), Some(b.clone())),
                "(stamp served by the live store, stamp recovered after a crash): both must be \
                 the higher of the two stamps"
            );
            assert!(
                journal_order == vec![a, b],
                "the journal must record the two writes of the key in stamp order"
            );
            assert!(
                y_waited,
                "the second writer must have waited for the key's writer while the first was parked"
            );
        }

        // A writer is parked in front of its writer acquire, holding neither
        // the writer nor a stamp, while a second write of the key completes
        // and its flush attempt is in flight; that attempt is then refused, with the parked writer's entry
        // queued behind it. The entry that takes over the refused one's frames
        // must not hold an older value: what is served and what a crash
        // recovers must both be the higher stamp.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_older_value_arriving_behind_a_refused_newer_one_does_not_win_after_a_crash() {
            let wal_dir = tempfile::tempdir().expect("wal tempdir");
            let RefusingStack {
                svc,
                factory,
                write_behind,
                wal,
                inner,
                journal,
            } = refusing_stack(&wal_dir);
            assert_not_resident(&factory);

            let mut park = svc.test_park_before_acquire(MAP, KEY);
            let o = tokio::spawn(svc.clone().oneshot(route_x(VX)));
            park.wait_parked().await;

            // The park is one-shot, so N passes it; N writes, queues and
            // returns.
            let n = tokio::spawn(svc.clone().oneshot(route_y(VY)));
            n.await.expect("N task").expect("N must succeed");
            let journal_after_n = journal_stamps(&journal);
            assert_eq!(
                journal_after_n.len(),
                1,
                "only N may have written while O is parked; got {journal_after_n:?}"
            );
            // N's entry is drained and its flush attempt is in flight, so O's
            // entry will be queued behind it as a new one.
            inner.wait_store_call_parked().await;
            let in_flight = inner.parked_stamp();
            assert_eq!(
                in_flight,
                Some(journal_after_n[0].clone()),
                "the store call parked before O is released must carry N's value"
            );
            park.release();
            o.await.expect("O task").expect("O must succeed");

            inner.refuse_first_then_accept(&write_behind).await;
            let refused = inner.refused();
            assert_eq!(
                refused.len(),
                1,
                "exactly one store call of the key must have been refused; got {refused:?}"
            );

            let served = read_lww_timestamp(&factory, MAP, KEY).await;
            let recovered = stamp_recovered_after_a_crash(&inner, &wal).await;

            let journal_order = journal_stamps(&journal);
            assert_eq!(
                journal_order.len(),
                2,
                "the journal must hold both writes of the key"
            );
            let a = journal_order.iter().min().expect("two stamps").clone();
            let b = journal_order.iter().max().expect("two stamps").clone();
            assert!(a < b, "the two writes must carry distinct stamps");

            println!(
                "older_behind_refused_newer: served={served:?} recovered={recovered:?} a={a:?} \
                 b={b:?} journal={journal_order:?} refused_calls={} refused={refused:?} \
                 in_flight_before_release={in_flight:?}",
                refused.len()
            );
            assert_eq!(
                (served, recovered),
                (Some(b.clone()), Some(b.clone())),
                "(stamp served by the live store, stamp recovered after a crash): both must be \
                 the higher of the two stamps"
            );
            assert!(
                journal_order == vec![a, b],
                "the journal must record the two writes of the key in stamp order"
            );
        }

        // An OR push arrives through the sync service and an LWW put through
        // the CRDT service. Parked inside its store write, the push must hold
        // the key's writer the two services share, so the put of the same key
        // waits for it and the engine and the store end on the same value.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_lww_put_waits_for_a_parked_or_push_of_the_same_key() {
            let dir = tempfile::tempdir().expect("tempdir");
            let (svc, factory, redb, parking) = parking_stack(&dir);
            let sync = sync_sharing_writer(&svc, &factory);

            let mut park = parking.park_before_add();
            let pusher = tokio::spawn(
                sync.clone()
                    .oneshot(push_op(vec![push_entry(KEY, &PUSHED)])),
            );
            // The push has merged its entries into the engine and is parked on
            // entry to its store write.
            park.wait_parked().await;

            let put = tokio::spawn(svc.clone().oneshot(route_x(VY)));
            let put_waited = second_writer_waited(&svc, &put).await;
            park.release();
            pusher.await.expect("push task").expect("push must succeed");
            put.await.expect("put task").expect("put must succeed");

            let engine = factory
                .get_or_create(MAP, hash_to_partition(KEY))
                .get(KEY, false)
                .await
                .expect("engine read")
                .map(|record| record.value);
            let store = redb.load(MAP, KEY).await.expect("store read");
            // Compared in serialised form: `RecordValue` has no `PartialEq`.
            let engine_equals_store = rmp_serde::to_vec_named(&engine).expect("encode engine")
                == rmp_serde::to_vec_named(&store).expect("encode store");
            let kind = |value: &Option<RecordValue>| match value {
                Some(RecordValue::Lww { .. }) => "lww",
                Some(RecordValue::OrMap { .. }) => "or-map",
                Some(RecordValue::OrTombstones { .. }) => "or-tombstones",
                None => "absent",
            };

            println!(
                "pair_d: put_waited={put_waited} engine_equals_store={engine_equals_store} \
                 engine_kind={} store_kind={}",
                kind(&engine),
                kind(&store)
            );
            assert_eq!(
                (put_waited, engine_equals_store),
                (true, true),
                "(the put waited for the key's writer, engine == store): the push holds the \
                 writer the two services share across its store write"
            );
        }

        // ====================================================================
        // TG-EVI-001: what a read returns for an acknowledged write the store
        // keeps refusing, before and after an eviction
        // ====================================================================
        //
        // Every state is rendered as text and each test compares one tuple, so
        // a failing run prints the whole observation rather than its first
        // differing member.

        fn evi_describe(value: Option<&RecordValue>) -> String {
            match value {
                None => "absent".to_string(),
                Some(RecordValue::Lww {
                    value: topgun_core::types::Value::Null,
                    ..
                }) => "tomb".to_string(),
                Some(RecordValue::Lww { value, .. }) => format!("{:?}", value_to_rmpv(value)),
                Some(RecordValue::OrMap {
                    records,
                    tombstones,
                }) => {
                    let mut tags: Vec<&str> = records.iter().map(|e| e.tag.as_str()).collect();
                    tags.sort_unstable();
                    let mut tombs: Vec<&str> = tombstones.iter().map(String::as_str).collect();
                    tombs.sort_unstable();
                    format!("{tags:?}+T{tombs:?}")
                }
                Some(RecordValue::OrTombstones { tags }) => format!("T{tags:?}"),
            }
        }

        fn evi_lww_tombstone_op() -> Operation {
            let mut op = lww_put("unused");
            op.id = Some("put-tombstone".to_string());
            op.record = Some(Some(topgun_core::LWWRecord {
                value: None,
                timestamp: make_timestamp(),
                ttl_ms: None,
            }));
            Operation::ClientOp {
                ctx: make_anon_http_ctx_for_key(KEY),
                payload: topgun_core::messages::ClientOpMessage { payload: op },
            }
        }

        /// Grants `verdict` to each parked store call, at most `limit` times,
        /// and returns early when the store goes idle. Says how many it
        /// granted: a store that gives up on a refused entry goes idle before
        /// the limit, so the caller ends instead of waiting for a call that
        /// never comes.
        async fn grant_up_to(
            inner: &RefusingStore,
            write_behind: &WriteBehindDataStore,
            limit: usize,
            verdict: Verdict,
        ) -> usize {
            let mut granted = 0;
            while granted < limit && inner.settle(write_behind).await {
                inner.grant(verdict);
                granted += 1;
            }
            granted
        }

        async fn evi_read(factory: &Arc<RecordStoreFactory>) -> String {
            let store = factory.get_or_create(MAP, hash_to_partition(KEY));
            let read = store.get(KEY, false).await.expect("get");
            evi_describe(read.as_ref().map(|r| &r.value))
        }

        fn evi_inner(inner: &RefusingStore) -> String {
            match inner
                .data
                .lock()
                .unwrap()
                .get(&(MAP.to_string(), KEY.to_string()))
            {
                None => "never written".to_string(),
                Some(None) => "deleted".to_string(),
                Some(Some(value)) => evi_describe(Some(value)),
            }
        }

        /// What a restart at this moment would serve for the key: recovery
        /// runs over the same WAL into a copy of the inner store.
        async fn evi_restart_image(
            inner: &RefusingStore,
            wal: &Arc<crate::storage::wal::WalWriter>,
        ) -> String {
            use crate::storage::wal::WalRecovery;

            let image = Arc::new(WatermarkKeeping::new(RefusingStore::image_of(inner)));
            WalRecovery::new(Arc::clone(wal), Vec::new())
                .run(Arc::clone(&image) as Arc<dyn MapDataStore>)
                .await
                .expect("recovery");
            evi_describe(image.load(MAP, KEY).await.expect("read the image").as_ref())
        }

        /// `(refusals granted, pending ops after them, read before eviction,
        /// evicted, read after eviction, inner store after Accept, restart
        /// image)`.
        type EviTuple = (usize, u64, String, u32, String, String, String);

        /// Seed (accepted, flushed) -> the acknowledged op -> up to ten
        /// refusals -> read -> evict -> read -> (optional follow-up op) ->
        /// accept until idle -> the inner store -> the restart image.
        async fn evi_scenario(
            seed: Vec<Operation>,
            acked: Operation,
            followup: Option<Operation>,
        ) -> EviTuple {
            let wal_dir = tempfile::tempdir().expect("wal tempdir");
            let RefusingStack {
                svc,
                factory,
                write_behind,
                wal,
                inner,
                journal: _journal,
            } = refusing_stack(&wal_dir);
            let store = factory.get_or_create(MAP, hash_to_partition(KEY));
            for op in seed {
                svc.clone().oneshot(op).await.expect("seed op must succeed");
                grant_up_to(&inner, &write_behind, usize::MAX, Verdict::Accept).await;
            }
            svc.clone()
                .oneshot(acked)
                .await
                .expect("the op under test must be acknowledged");
            let refused = grant_up_to(&inner, &write_behind, 10, Verdict::Refuse).await;
            let pending = write_behind.pending_operation_count();
            let before = evi_read(&factory).await;
            let evicted = store.evict_lru(u32::MAX, false);
            let after = evi_read(&factory).await;
            if let Some(op) = followup {
                svc.clone().oneshot(op).await.expect("the follow-up op");
            }
            grant_up_to(&inner, &write_behind, usize::MAX, Verdict::Accept).await;
            let stored = evi_inner(&inner);
            let image = evi_restart_image(&inner, &wal).await;
            (refused, pending, before, evicted, after, stored, image)
        }

        fn evi(
            refused: usize,
            pending: u64,
            before: &str,
            evicted: u32,
            after: &str,
            stored: &str,
            image: &str,
        ) -> EviTuple {
            (
                refused,
                pending,
                before.to_string(),
                evicted,
                after.to_string(),
                stored.to_string(),
                image.to_string(),
            )
        }

        const EVI_NEW: &str = "String(Utf8String { s: Ok(\"NEW\") })";

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_lww_write_refused_ten_times_and_evicted_reads_the_acked_value() {
            let seen = evi_scenario(vec![route_x("OLD")], route_x("NEW"), None).await;
            assert_eq!(seen, evi(10, 1, EVI_NEW, 1, EVI_NEW, EVI_NEW, EVI_NEW));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_first_lww_write_refused_ten_times_and_evicted_reads_the_acked_value() {
            let seen = evi_scenario(Vec::new(), route_x("NEW"), None).await;
            assert_eq!(seen, evi(10, 1, EVI_NEW, 1, EVI_NEW, EVI_NEW, EVI_NEW));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_lww_tombstone_refused_ten_times_and_evicted_stays_a_tombstone() {
            let seen = evi_scenario(vec![route_x("OLD")], evi_lww_tombstone_op(), None).await;
            assert_eq!(seen, evi(10, 1, "tomb", 1, "tomb", "tomb", "tomb"));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_remove_refused_ten_times_stays_removed() {
            let seen = evi_scenario(vec![route_x("OLD")], remove_op(MAP, KEY), None).await;
            assert_eq!(seen, evi(10, 1, "absent", 0, "absent", "deleted", "absent"));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_or_add_refused_ten_times_and_evicted_keeps_its_tag() {
            let seen = evi_scenario(
                vec![or_add_op(MAP, KEY, "v1", "t-1")],
                or_add_op(MAP, KEY, "v2", "t-2"),
                None,
            )
            .await;
            let both = "[\"t-1\", \"t-2\"]+T[]";
            assert_eq!(seen, evi(10, 1, both, 1, both, both, both));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_or_remove_refused_ten_times_and_evicted_keeps_its_tombstone() {
            let seen = evi_scenario(
                vec![
                    or_add_op(MAP, KEY, "v1", "t-1"),
                    or_add_op(MAP, KEY, "v2", "t-2"),
                ],
                or_remove_op(MAP, KEY, "t-1"),
                None,
            )
            .await;
            let left = "[\"t-2\"]+T[\"t-1\"]";
            assert_eq!(seen, evi(10, 1, left, 1, left, left, left));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_write_of_a_key_under_retry_is_stored_with_the_refused_one() {
            let seen = evi_scenario(
                vec![or_add_op(MAP, KEY, "v1", "t-1")],
                or_add_op(MAP, KEY, "v2", "t-2"),
                Some(or_add_op(MAP, KEY, "v3", "t-3")),
            )
            .await;
            let both = "[\"t-1\", \"t-2\"]+T[]";
            let all = "[\"t-1\", \"t-2\", \"t-3\"]+T[]";
            assert_eq!(seen, evi(10, 1, both, 1, both, all, all));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn an_or_remove_under_retry_survives_the_next_write_of_its_key() {
            let seen = evi_scenario(
                vec![
                    or_add_op(MAP, KEY, "v1", "t-1"),
                    or_add_op(MAP, KEY, "v2", "t-2"),
                ],
                or_remove_op(MAP, KEY, "t-1"),
                Some(or_add_op(MAP, KEY, "v3", "t-3")),
            )
            .await;
            let left = "[\"t-2\"]+T[\"t-1\"]";
            let all = "[\"t-2\", \"t-3\"]+T[\"t-1\"]";
            assert_eq!(seen, evi(10, 1, left, 1, left, all, all));
        }

        /// The windows in which the entry is buffered and the store has not
        /// taken it yet: evict while the first store call is parked -> read;
        /// one refusal, evict -> read; accept, evict -> read.
        async fn evi_window(seed: Vec<Operation>, acked: Operation) -> (String, String, String) {
            let wal_dir = tempfile::tempdir().expect("wal tempdir");
            let RefusingStack {
                svc,
                factory,
                write_behind,
                wal: _wal,
                inner,
                journal: _journal,
            } = refusing_stack(&wal_dir);
            let store = factory.get_or_create(MAP, hash_to_partition(KEY));
            for op in seed {
                svc.clone().oneshot(op).await.expect("seed op must succeed");
                grant_up_to(&inner, &write_behind, usize::MAX, Verdict::Accept).await;
            }
            svc.clone()
                .oneshot(acked)
                .await
                .expect("the op under test must be acknowledged");
            inner.wait_store_call_parked().await;
            store.evict_lru(u32::MAX, false);
            let parked = evi_read(&factory).await;
            inner.grant(Verdict::Refuse);
            inner.wait_store_call_parked().await;
            store.evict_lru(u32::MAX, false);
            let retried = evi_read(&factory).await;
            grant_up_to(&inner, &write_behind, usize::MAX, Verdict::Accept).await;
            store.evict_lru(u32::MAX, false);
            let flushed = evi_read(&factory).await;
            (parked, retried, flushed)
        }

        fn thrice(value: &str) -> (String, String, String) {
            (value.to_string(), value.to_string(), value.to_string())
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_write_evicted_before_its_first_flush_reads_the_acked_value_lww_value() {
            let seen = evi_window(vec![route_x("OLD")], route_x("NEW")).await;
            assert_eq!(seen, thrice(EVI_NEW));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_write_evicted_before_its_first_flush_reads_the_acked_value_lww_tombstone() {
            let seen = evi_window(vec![route_x("OLD")], evi_lww_tombstone_op()).await;
            assert_eq!(seen, thrice("tomb"));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_write_evicted_before_its_first_flush_reads_the_acked_value_remove() {
            let seen = evi_window(vec![route_x("OLD")], remove_op(MAP, KEY)).await;
            assert_eq!(seen, thrice("absent"));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_write_evicted_before_its_first_flush_reads_the_acked_value_or_add() {
            let seen = evi_window(
                vec![or_add_op(MAP, KEY, "v1", "t-1")],
                or_add_op(MAP, KEY, "v2", "t-2"),
            )
            .await;
            assert_eq!(seen, thrice("[\"t-1\", \"t-2\"]+T[]"));
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_write_evicted_before_its_first_flush_reads_the_acked_value_or_remove() {
            let seen = evi_window(
                vec![
                    or_add_op(MAP, KEY, "v1", "t-1"),
                    or_add_op(MAP, KEY, "v2", "t-2"),
                ],
                or_remove_op(MAP, KEY, "t-1"),
            )
            .await;
            assert_eq!(seen, thrice("[\"t-2\"]+T[\"t-1\"]"));
        }

        /// `NEW` is refused twice; while its third store call is parked `NEWER`
        /// is acknowledged; the parked call is refused; then the store accepts.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_newer_lww_write_replaces_the_refused_one_and_is_what_the_store_gets() {
            let wal_dir = tempfile::tempdir().expect("wal tempdir");
            let RefusingStack {
                svc,
                factory: _factory,
                write_behind,
                wal: _wal,
                inner,
                journal: _journal,
            } = refusing_stack(&wal_dir);
            svc.clone().oneshot(route_x("OLD")).await.expect("seed");
            grant_up_to(&inner, &write_behind, usize::MAX, Verdict::Accept).await;
            svc.clone().oneshot(route_x("NEW")).await.expect("NEW");
            let refused = grant_up_to(&inner, &write_behind, 2, Verdict::Refuse).await;
            inner.wait_store_call_parked().await;
            svc.clone().oneshot(route_x("NEWER")).await.expect("NEWER");
            inner.grant(Verdict::Refuse);
            // The store is read after each accepted call has returned: the
            // flush task makes one store call at a time, so once the next call
            // is parked or the store is idle, the accepted one has recorded
            // its value.
            let mut accepted = Vec::new();
            let mut parked = inner.settle(&write_behind).await;
            while parked {
                inner.grant(Verdict::Accept);
                parked = inner.settle(&write_behind).await;
                accepted.push(evi_inner(&inner));
            }
            let newer = "String(Utf8String { s: Ok(\"NEWER\") })".to_string();
            assert_eq!(
                (refused, accepted, evi_inner(&inner)),
                (2, vec![newer.clone()], newer)
            );
        }
    }

    // -----------------------------------------------------------------------
    // OR-tag admissibility at ingest (TG-MRK-001)
    //
    // The OR-Map Merkle leaf joins a key's tags with `|` and splits its live tags
    // from its tombstones with `#`. The leaf identifies one (live set, tombstone
    // set) per key only while every stored tag is non-empty and carries neither
    // character, so the op path must refuse such a tag wherever it would be
    // stored verbatim, and must keep a tag the slot already holds removable.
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
                "Ok (the op was applied), want Err(SchemaInvalid) with reason {reason:?}"
            )),
        }
    }

    /// A compact picture of what `key`'s slot holds, for before/after comparison.
    async fn slot_image(factory: &Arc<RecordStoreFactory>, map: &str, key: &str) -> String {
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

    /// Writes `value` into `key`'s slot through the record store, bypassing the
    /// service, the way a slot written before the rule existed looks.
    async fn seed_slot(
        factory: &Arc<RecordStoreFactory>,
        map: &str,
        key: &str,
        value: RecordValue,
    ) {
        factory
            .get_or_create(map, hash_to_partition(key))
            .put(
                &KeyWriteToken::for_test(map, key),
                key,
                value,
                CallerProvenance::CrdtMerge,
            )
            .await
            .expect("seed the slot through the store");
    }

    fn live_or_slot(tag: &str) -> RecordValue {
        RecordValue::OrMap {
            records: vec![OrMapEntry {
                value: Value::String("seeded".into()),
                tag: tag.to_string(),
                timestamp: make_timestamp(),
                ttl_ms: None,
            }],
            tombstones: Vec::new(),
        }
    }

    /// An inadmissible tag is refused at every admission site before anything of
    /// its operation is applied, and only where the tag would be stored: a client
    /// `OR_ADD`, whose inadmissible tag the slot does not hold is replaced by a
    /// minted one (TG-OR-009), and a whole-key REMOVE store no inadmissible tag
    /// and stay accepted (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one table over the eight admission sites plus the guards, asserted once
    async fn or_op_with_an_inadmissible_tag_is_refused_before_the_batch_applies() {
        use topgun_core::messages::sync::OpBatchPayload;

        const MAP: &str = "tag-admission";

        #[derive(Clone, Copy)]
        enum Origin {
            Connection,
            Http,
            Anonymous,
            Trusted,
        }

        #[derive(Clone, Copy)]
        enum Form {
            ClientOp,
            OpBatch,
        }

        fn bare(key: &str) -> ClientOp {
            ClientOp {
                id: Some(format!("op-{key}")),
                map_name: MAP.to_string(),
                key: key.to_string(),
                ..Default::default()
            }
        }

        fn or_remove(key: &str, tag: &str) -> ClientOp {
            ClientOp {
                or_tag: Some(Some(tag.to_string())),
                ..bare(key)
            }
        }

        fn or_add(key: &str, tag: &str) -> ClientOp {
            ClientOp {
                or_record: Some(Some(topgun_core::ORMapRecord {
                    value: rmpv::Value::String("value".into()),
                    timestamp: make_timestamp(),
                    tag: tag.to_string(),
                    ttl_ms: None,
                })),
                ..bare(key)
            }
        }

        fn batch(ctx: OperationContext, ops: Vec<ClientOp>) -> Operation {
            Operation::OpBatch {
                ctx,
                payload: OpBatchMessage {
                    payload: OpBatchPayload {
                        ops,
                        ..Default::default()
                    },
                },
            }
        }

        fn send(form: Form, ctx: OperationContext, op: ClientOp) -> Operation {
            match form {
                Form::ClientOp => Operation::ClientOp {
                    ctx,
                    payload: ClientOpMessage { payload: op },
                },
                Form::OpBatch => batch(ctx, vec![op]),
            }
        }

        let factory = make_factory();
        let registry = Arc::new(ConnectionRegistry::new());
        let frontier = Arc::new(TombstoneFrontier::new(None));
        // One epoch per stamped tombstone, so a tombstone that slips in is also
        // visible as a moved epoch.
        frontier.set_epoch_width(1);
        let svc = Arc::new(
            CrdtService::new(
                Arc::clone(&factory),
                Arc::clone(&registry),
                make_validator(),
                Arc::new(QueryRegistry::new()),
                Arc::new(SchemaService::new()),
            )
            .with_frontier(Arc::clone(&frontier)),
        );
        let (handle, _rx) = registry.register(
            ConnectionKind::Client,
            &crate::network::config::ConnectionConfig::default(),
        );
        handle.metadata.write().await.authenticated = true;
        let conn_id = handle.id;

        let ctx_for = |origin: Origin, key: &str| -> OperationContext {
            match origin {
                Origin::Connection => {
                    let mut ctx = make_ctx_for_key(key);
                    ctx.connection_id = Some(conn_id);
                    ctx
                }
                Origin::Http => make_http_ctx_for_key(key),
                Origin::Anonymous => make_anon_http_ctx_for_key(key),
                // No connection id and a plain `Client` origin: the branch that
                // keeps the caller's timestamp and tag verbatim.
                Origin::Trusted => make_ctx_for_key(key),
            }
        };

        let origins = [
            (Origin::Connection, "client connection"),
            (Origin::Http, "HttpClient"),
            (Origin::Anonymous, "Anonymous"),
            (Origin::Trusted, "trusted"),
        ];
        let forms = [(Form::ClientOp, "ClientOp"), (Form::OpBatch, "OpBatch")];

        // Every sub-case is evaluated and the test asserts once, so a single run
        // names every admission site that lets a tag through.
        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0_usize;

        // (i) Four origins x two operations are the eight admission sites. An
        // OR_REMOVE stores its tag verbatim as a tombstone on every one of them.
        for (o, (origin, origin_name)) in origins.into_iter().enumerate() {
            for (f, (form, form_name)) in forms.into_iter().enumerate() {
                for (t, tag) in ["a|b", "a#b", ""].into_iter().enumerate() {
                    checked += 1;
                    let key = format!("i-{o}-{f}-{t}");
                    // A populated slot makes "unchanged" a real comparison.
                    seed_slot(&factory, MAP, &key, live_or_slot("seed-tag")).await;
                    let slot_before = slot_image(&factory, MAP, &key).await;
                    let epoch_before = frontier.current_epoch();

                    let result = Arc::clone(&svc)
                        .oneshot(send(form, ctx_for(origin, &key), or_remove(&key, tag)))
                        .await;

                    let mut problems: Vec<String> = Vec::new();
                    if let Err(problem) = inadmissible_tag_refusal(&result, MAP, &key, tag) {
                        problems.push(problem);
                    }
                    let slot_after = slot_image(&factory, MAP, &key).await;
                    if slot_after != slot_before {
                        problems.push(format!("the slot changed to {slot_after}"));
                    }
                    let epoch_after = frontier.current_epoch();
                    if epoch_after != epoch_before {
                        problems.push(format!(
                            "current_epoch() moved {epoch_before} -> {epoch_after}"
                        ));
                    }
                    if !problems.is_empty() {
                        failures.push(format!(
                            "(i) {origin_name} / {form_name}, OR_REMOVE or_tag {tag:?}: {}",
                            problems.join("; ")
                        ));
                    }
                }
            }
        }

        // (ii) One operation, an admissible op ahead of the refused one: the
        // refusal must be decided before the first apply, or the per-op
        // re-dispatch that follows a refused batch would apply key X twice.
        for (o, (origin, origin_name)) in origins.into_iter().enumerate() {
            checked += 1;
            let (key_x, key_y) = (format!("ii-{o}-x"), format!("ii-{o}-y"));
            let result = Arc::clone(&svc)
                .oneshot(batch(
                    ctx_for(origin, &key_x),
                    vec![or_add(&key_x, "1:0:n-1"), or_remove(&key_y, "a|b")],
                ))
                .await;

            let mut problems: Vec<String> = Vec::new();
            if let Err(problem) = inadmissible_tag_refusal(&result, MAP, &key_y, "a|b") {
                problems.push(problem);
            }
            let slot_x = slot_image(&factory, MAP, &key_x).await;
            if slot_x != "absent" {
                problems.push(format!("key X was written: {slot_x}"));
            }
            let slot_y = slot_image(&factory, MAP, &key_y).await;
            if slot_y != "absent" {
                problems.push(format!("key Y was written: {slot_y}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(ii) {origin_name} / one OpBatch [OR_ADD X, OR_REMOVE \"a|b\" on Y]: {}",
                    problems.join("; ")
                ));
            }
        }

        // (iii) The trusted branch keeps an OR_ADD's record tag verbatim, so it
        // is an ingest path too.
        for (f, (form, form_name)) in forms.into_iter().enumerate() {
            checked += 1;
            let key = format!("iii-{f}");
            let result = Arc::clone(&svc)
                .oneshot(send(
                    form,
                    ctx_for(Origin::Trusted, &key),
                    or_add(&key, "a#b"),
                ))
                .await;

            let mut problems: Vec<String> = Vec::new();
            if let Err(problem) = inadmissible_tag_refusal(&result, MAP, &key, "a#b") {
                problems.push(problem);
            }
            let slot = slot_image(&factory, MAP, &key).await;
            if slot != "absent" {
                problems.push(format!("the tag was stored: {slot}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(iii) trusted / {form_name}, OR_ADD record tag \"a#b\": {}",
                    problems.join("; ")
                ));
            }
        }

        // (iv) Guard: a client add's inadmissible tag the slot does not hold is
        // replaced by a minted one, and a co-present `or_tag` is ignored, so
        // neither is stored and nothing may be refused (TG-OR-009).
        for (f, (form, form_name)) in forms.into_iter().enumerate() {
            checked += 1;
            let key = format!("iv-{f}");
            let op = ClientOp {
                or_tag: Some(Some("a|b".to_string())),
                ..or_add(&key, "a|b")
            };
            let result = Arc::clone(&svc)
                .oneshot(send(form, ctx_for(Origin::Connection, &key), op))
                .await;

            let mut problems: Vec<String> = Vec::new();
            if let Err(error) = &result {
                problems.push(format!("Err({error:?}), want Ok"));
            }
            let (live, tombstones) = read_or_map(&factory, MAP, &key).await;
            let regenerated_only = matches!(
                live.as_slice(),
                [tag] if tag.ends_with(":test-node") && !tag.contains(['|', '#'])
            );
            if !regenerated_only || !tombstones.is_empty() {
                problems.push(format!(
                    "want one live record under a minted tag and no tombstone, got live \
                     {live:?} / tombstones {tombstones:?}"
                ));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(iv) guard, client connection / {form_name}, OR_ADD with client tag \"a|b\" \
                     and or_tag \"a|b\": {}",
                    problems.join("; ")
                ));
            }
        }

        // (v) Guard: a whole-key REMOVE wins the classification and stores no
        // tag, whatever `or_tag` it carries.
        for (f, (form, form_name)) in forms.into_iter().enumerate() {
            checked += 1;
            let key = format!("v-{f}");
            seed_slot(&factory, MAP, &key, live_or_slot("seed-tag")).await;
            let op = ClientOp {
                op_type: Some("REMOVE".to_string()),
                or_tag: Some(Some("a|b".to_string())),
                ..bare(&key)
            };
            let result = Arc::clone(&svc)
                .oneshot(send(form, ctx_for(Origin::Connection, &key), op))
                .await;

            let mut problems: Vec<String> = Vec::new();
            if let Err(error) = &result {
                problems.push(format!("Err({error:?}), want Ok"));
            }
            let slot = slot_image(&factory, MAP, &key).await;
            if slot != "absent" {
                problems.push(format!("the key was not removed: {slot}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(v) guard, client connection / {form_name}, REMOVE carrying or_tag \"a|b\": {}",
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

    /// A tag a slot already holds stays removable under the rule, in either OR
    /// shape; a different inadmissible tag cannot be added beside it, and a slot
    /// that holds no tag admits none. A failed read of the slot is a transient
    /// error, never a refusal and never an acceptance (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // five stored-state sub-cases, asserted once
    async fn a_stored_inadmissible_tag_stays_removable() {
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

        const MAP: &str = "legacy-tags";
        // The shape a node whose id carried a separator wrote before the rule.
        const LEGACY: &str = "1:0:n#1";

        /// An empty data store that fails ONE load once armed. It is not a null
        /// store, so a non-resident key is looked up in it.
        struct OneLoadFails {
            inner: NullDataStore,
            armed: AtomicBool,
        }

        #[async_trait::async_trait]
        impl MapDataStore for OneLoadFails {
            async fn add(
                &self,
                map: &str,
                key: &str,
                value: &RecordValue,
                now: i64,
            ) -> anyhow::Result<()> {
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
                if self.armed.swap(false, AtomicOrdering::SeqCst) {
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
                sink: &mut dyn LeafSink,
            ) -> anyhow::Result<()> {
                self.inner.enumerate_leaves(map, is_backup, sink).await
            }

            async fn scan_values(
                &self,
                map: &str,
                is_backup: bool,
                max_batch_cost: u64,
            ) -> anyhow::Result<ScanBatch> {
                self.inner.scan_values(map, is_backup, max_batch_cost).await
            }

            async fn scan_values_batched(
                &self,
                map: &str,
                is_backup: bool,
                cursor: ScanCursor,
                max_batch_cost: u64,
            ) -> anyhow::Result<ScanBatch> {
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

        /// A service over `data_store` with one authenticated client connection.
        /// The map carries no query subscription, so the only read a request
        /// makes of a key is the write path's own.
        async fn connected_service(
            data_store: Arc<dyn MapDataStore>,
        ) -> (
            Arc<CrdtService>,
            Arc<RecordStoreFactory>,
            ConnectionId,
            Arc<ConnectionRegistry>,
        ) {
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                data_store,
                Vec::new(),
            ));
            let registry = Arc::new(ConnectionRegistry::new());
            let svc = Arc::new(CrdtService::new(
                Arc::clone(&factory),
                Arc::clone(&registry),
                make_validator(),
                Arc::new(QueryRegistry::new()),
                Arc::new(SchemaService::new()),
            ));
            let (handle, _rx) = registry.register(
                ConnectionKind::Client,
                &crate::network::config::ConnectionConfig::default(),
            );
            handle.metadata.write().await.authenticated = true;
            (svc, factory, handle.id, registry)
        }

        fn or_remove_over(conn: ConnectionId, key: &str, tag: &str) -> Operation {
            let mut op = or_remove_op(MAP, key, tag);
            if let Operation::ClientOp { ctx, .. } = &mut op {
                ctx.connection_id = Some(conn);
            }
            op
        }

        let (svc, factory, conn, _registry) = connected_service(Arc::new(NullDataStore)).await;

        // Every sub-case is evaluated and the test asserts once, so a single run
        // shows which stored states are handled and which are not.
        let mut failures: Vec<String> = Vec::new();
        let mut checked = 0_usize;

        // (a) The stored tag is removable, and removing it again is idempotent.
        seed_slot(&factory, MAP, "a-live", live_or_slot(LEGACY)).await;
        let want_slot = format!("live [] / tombstones {:?}", [LEGACY]);
        for attempt in ["first", "repeated"] {
            checked += 1;
            let result = Arc::clone(&svc)
                .oneshot(or_remove_over(conn, "a-live", LEGACY))
                .await;
            let mut problems: Vec<String> = Vec::new();
            if let Err(error) = &result {
                problems.push(format!("Err({error:?}), want Ok"));
            }
            let slot = slot_image(&factory, MAP, "a-live").await;
            if slot != want_slot {
                problems.push(format!("the slot is {slot}, want {want_slot}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(a) guard, {attempt} OR_REMOVE of the stored live tag {LEGACY:?}: {}",
                    problems.join("; ")
                ));
            }
        }

        // (b) Holding one inadmissible tag admits no other: beside a live legacy
        // record, and beside the legacy tombstone (a) left behind.
        seed_slot(&factory, MAP, "b-live", live_or_slot(LEGACY)).await;
        for (key, other_tag, beside) in [
            ("b-live", "2:0:n#1", "a live legacy record"),
            ("a-live", "a|b", "a legacy tombstone"),
        ] {
            checked += 1;
            let slot_before = slot_image(&factory, MAP, key).await;
            let result = Arc::clone(&svc)
                .oneshot(or_remove_over(conn, key, other_tag))
                .await;
            let mut problems: Vec<String> = Vec::new();
            if let Err(problem) = inadmissible_tag_refusal(&result, MAP, key, other_tag) {
                problems.push(problem);
            }
            let slot_after = slot_image(&factory, MAP, key).await;
            if slot_after != slot_before {
                problems.push(format!("the slot changed to {slot_after}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(b) OR_REMOVE of a different inadmissible tag {other_tag:?} beside {beside}: {}",
                    problems.join("; ")
                ));
            }
        }

        // (c) The legacy tombstone-only shape holds its tags too.
        checked += 1;
        seed_slot(
            &factory,
            MAP,
            "c-legacy",
            RecordValue::OrTombstones {
                tags: vec![LEGACY.to_string()],
            },
        )
        .await;
        {
            let result = Arc::clone(&svc)
                .oneshot(or_remove_over(conn, "c-legacy", LEGACY))
                .await;
            let mut problems: Vec<String> = Vec::new();
            if let Err(error) = &result {
                problems.push(format!("Err({error:?}), want Ok"));
            }
            let (live, tombstones) = read_or_map(&factory, MAP, "c-legacy").await;
            if !live.is_empty() || tombstones != [LEGACY] {
                problems.push(format!(
                    "want the tag kept as the only tombstone, got live {live:?} / tombstones \
                     {tombstones:?}"
                ));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(c) guard, OR_REMOVE of a tag held in a legacy OrTombstones value: {}",
                    problems.join("; ")
                ));
            }
        }

        // (d) An Lww value and an absent key hold no tag, so nothing is admitted.
        seed_slot(
            &factory,
            MAP,
            "d-lww",
            lww_record_to_record_value(&topgun_core::LWWRecord {
                value: Some(rmpv::Value::String("plain".into())),
                timestamp: make_timestamp(),
                ttl_ms: None,
            }),
        )
        .await;
        for (key, holding) in [("d-lww", "an Lww value"), ("d-absent", "no slot")] {
            checked += 1;
            let slot_before = slot_image(&factory, MAP, key).await;
            let result = Arc::clone(&svc)
                .oneshot(or_remove_over(conn, key, "a#b"))
                .await;
            let mut problems: Vec<String> = Vec::new();
            if let Err(problem) = inadmissible_tag_refusal(&result, MAP, key, "a#b") {
                problems.push(problem);
            }
            let slot_after = slot_image(&factory, MAP, key).await;
            if slot_after != slot_before {
                problems.push(format!("the slot changed to {slot_after}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(d) OR_REMOVE \"a#b\" on a key holding {holding}: {}",
                    problems.join("; ")
                ));
            }
        }

        // (e) Guard: when the slot cannot be read, the request fails as a
        // transient error. Reporting it as a refusal would make a retryable
        // fault permanent; accepting it would let the tag in unseen.
        checked += 1;
        {
            let failing = Arc::new(OneLoadFails {
                inner: NullDataStore,
                armed: AtomicBool::new(false),
            });
            let (svc, factory, conn, _registry) =
                connected_service(failing.clone() as Arc<dyn MapDataStore>).await;
            failing.armed.store(true, AtomicOrdering::SeqCst);

            let result = svc
                .oneshot(or_remove_over(conn, "e-non-resident", "a#b"))
                .await;
            let mut problems: Vec<String> = Vec::new();
            match &result {
                Err(OperationError::Internal(_)) => {}
                Err(other) => problems.push(format!("Err({other:?}), want Err(Internal)")),
                Ok(_) => problems.push("Ok (the op was applied), want Err(Internal)".to_string()),
            }
            if failing.armed.load(AtomicOrdering::SeqCst) {
                problems.push("the request never loaded the non-resident key".to_string());
            }
            let slot = slot_image(&factory, MAP, "e-non-resident").await;
            if slot != "absent" {
                problems.push(format!("the tag was stored: {slot}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(e) guard, OR_REMOVE \"a#b\" on a non-resident key whose load fails: {}",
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

    /// The predicate itself, on the table both ingest paths are held to: the
    /// reserved inputs are refused with their own reason, and a tag that only
    /// looks unusual is not (TG-MRK-001).
    #[test]
    fn or_tag_refusal_names_exactly_the_reserved_inputs() {
        const EMPTY: &str = "OR tag is empty";
        const RESERVED: &str = "OR tag contains a reserved character ('|' or '#')";

        for (tag, want) in [
            ("", Some(EMPTY)),
            ("|", Some(RESERVED)),
            ("#", Some(RESERVED)),
            ("a|b", Some(RESERVED)),
            ("a#b", Some(RESERVED)),
            ("a|", Some(RESERVED)),
            ("#a", Some(RESERVED)),
            ("TOP", None),
            ("a:b", None),
            ("1:0:n-1", None),
            ("a b", None),
        ] {
            assert_eq!(or_tag_refusal(tag), want, "tag {tag:?}");
        }
    }

    // -----------------------------------------------------------------------
    // The stored-tag lookup is lazy (TG-MRK-001)
    //
    // An inadmissible tag is admitted only when the key's slot already holds
    // it, which takes a read of the slot. That read is resolved lazily, so
    // three properties need their own proof: an admissible tag costs no read,
    // an unreadable slot refuses rather than admits, and the read never runs
    // ahead of the checks that would have refused the op anyway.
    // -----------------------------------------------------------------------

    /// An empty data store that logs every key it is asked to load and can fail
    /// the next load. It is not a null store, so each read of a non-resident
    /// key reaches it: the log is the list of slot reads that missed memory.
    struct LoadProbe {
        inner: NullDataStore,
        loaded: Mutex<Vec<String>>,
        fail_next_load: std::sync::atomic::AtomicBool,
    }

    impl LoadProbe {
        fn loaded(&self) -> Vec<String> {
            self.loaded.lock().clone()
        }

        fn arm_load_failure(&self) {
            self.fail_next_load
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn load_failure_armed(&self) -> bool {
            self.fail_next_load
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl MapDataStore for LoadProbe {
        async fn add(
            &self,
            map: &str,
            key: &str,
            value: &RecordValue,
            now: i64,
        ) -> anyhow::Result<()> {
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
            if self
                .fail_next_load
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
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
            sink: &mut dyn LeafSink,
        ) -> anyhow::Result<()> {
            self.inner.enumerate_leaves(map, is_backup, sink).await
        }

        async fn scan_values(
            &self,
            map: &str,
            is_backup: bool,
            max_batch_cost: u64,
        ) -> anyhow::Result<ScanBatch> {
            self.inner.scan_values(map, is_backup, max_batch_cost).await
        }

        async fn scan_values_batched(
            &self,
            map: &str,
            is_backup: bool,
            cursor: ScanCursor,
            max_batch_cost: u64,
        ) -> anyhow::Result<ScanBatch> {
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
    struct StoreCreations(Mutex<Vec<(String, u32)>>);

    impl StoreCreations {
        fn created(&self) -> Vec<(String, u32)> {
            self.0.lock().clone()
        }
    }

    impl crate::storage::factory::ObserverFactory for StoreCreations {
        fn create_observer(
            &self,
            map_name: &str,
            partition_id: u32,
        ) -> Option<Arc<dyn MutationObserver>> {
            self.0.lock().push((map_name.to_string(), partition_id));
            None
        }
    }

    /// A service whose slot reads and store resolutions are observable.
    struct ProbedService {
        svc: Arc<CrdtService>,
        factory: Arc<RecordStoreFactory>,
        loads: Arc<LoadProbe>,
        stores: Arc<StoreCreations>,
        conn: ConnectionId,
        _registry: Arc<ConnectionRegistry>,
    }

    /// Builds a fresh [`ProbedService`] with one client connection. No map
    /// carries a query subscription, so a request reads a slot only on its
    /// write path: in the tag admission and in the apply.
    async fn probed_service(
        validator: Arc<WriteAdmission>,
        schema: Arc<SchemaService>,
        authenticated: bool,
    ) -> ProbedService {
        let loads = Arc::new(LoadProbe {
            inner: NullDataStore,
            loaded: Mutex::new(Vec::new()),
            fail_next_load: std::sync::atomic::AtomicBool::new(false),
        });
        let stores = Arc::new(StoreCreations(Mutex::new(Vec::new())));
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
        let registry = Arc::new(ConnectionRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&registry),
            validator,
            Arc::new(QueryRegistry::new()),
            schema,
        ));
        let (handle, _rx) = registry.register(
            ConnectionKind::Client,
            &crate::network::config::ConnectionConfig::default(),
        );
        handle.metadata.write().await.authenticated = authenticated;
        ProbedService {
            svc,
            factory,
            loads,
            stores,
            conn: handle.id,
            _registry: registry,
        }
    }

    async fn plain_probed_service() -> ProbedService {
        probed_service(make_validator(), Arc::new(SchemaService::new()), true).await
    }

    /// The four origins a write can arrive from; each takes its own admission
    /// branch in both handlers.
    #[derive(Clone, Copy, Debug)]
    enum Via {
        Connection,
        Http,
        Anonymous,
        Trusted,
    }

    const EVERY_ORIGIN: [Via; 4] = [Via::Connection, Via::Http, Via::Anonymous, Via::Trusted];

    fn ctx_via(via: Via, conn: ConnectionId, key: &str) -> OperationContext {
        match via {
            Via::Connection => {
                let mut ctx = make_ctx_for_key(key);
                ctx.connection_id = Some(conn);
                ctx
            }
            Via::Http => make_http_ctx_for_key(key),
            Via::Anonymous => make_anon_http_ctx_for_key(key),
            // No connection id and a plain `Client` origin: the branch that
            // keeps the caller's timestamp and tag verbatim.
            Via::Trusted => make_ctx_for_key(key),
        }
    }

    fn probe_bare_op(map: &str, key: &str) -> ClientOp {
        ClientOp {
            id: Some(format!("op-{key}")),
            map_name: map.to_string(),
            key: key.to_string(),
            ..Default::default()
        }
    }

    fn probe_or_remove(map: &str, key: &str, tag: &str) -> ClientOp {
        ClientOp {
            or_tag: Some(Some(tag.to_string())),
            ..probe_bare_op(map, key)
        }
    }

    fn probe_or_add(map: &str, key: &str, tag: &str) -> ClientOp {
        ClientOp {
            or_record: Some(Some(topgun_core::ORMapRecord {
                value: rmpv::Value::String("value".into()),
                timestamp: make_timestamp(),
                tag: tag.to_string(),
                ttl_ms: None,
            })),
            ..probe_bare_op(map, key)
        }
    }

    fn probe_lww_put(map: &str, key: &str, value: rmpv::Value) -> ClientOp {
        ClientOp {
            record: Some(Some(topgun_core::LWWRecord {
                value: Some(value),
                timestamp: make_timestamp(),
                ttl_ms: None,
            })),
            ..probe_bare_op(map, key)
        }
    }

    /// One operation carrying `ops`: a `ClientOp` (exactly one op) or one
    /// `OpBatch`.
    fn probe_operation(as_batch: bool, ctx: OperationContext, mut ops: Vec<ClientOp>) -> Operation {
        if as_batch {
            Operation::OpBatch {
                ctx,
                payload: OpBatchMessage {
                    payload: topgun_core::messages::sync::OpBatchPayload {
                        ops,
                        ..Default::default()
                    },
                },
            }
        } else {
            assert_eq!(ops.len(), 1, "a ClientOp carries exactly one op");
            Operation::ClientOp {
                ctx,
                payload: ClientOpMessage {
                    payload: ops.remove(0),
                },
            }
        }
    }

    fn form_name(as_batch: bool) -> &'static str {
        if as_batch {
            "OpBatch"
        } else {
            "ClientOp"
        }
    }

    /// An admissible tag is decided on its text alone: the admission resolves no
    /// store and reads no slot for it, at the shared function and through both
    /// handlers on every origin (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // three views of one cost claim, asserted once
    async fn admissible_or_tag_costs_no_store_resolution_and_no_read() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        const MAP: &str = "tag-cost";

        let mut failures: Vec<String> = Vec::new();

        // (A) The shared function, driven directly. COUNTED: calls of the store
        // resolver handed to it, loads the data store saw, stores the factory
        // built. Nothing else runs here, so every count is the admission's.
        {
            let probed = plain_probed_service().await;
            let resolutions = AtomicUsize::new(0);
            let resolver_for = |key: &'static str| {
                let (resolutions, factory) = (&resolutions, &probed.factory);
                move || {
                    resolutions.fetch_add(1, AtomicOrdering::SeqCst);
                    factory.get_or_create(MAP, hash_to_partition(key))
                }
            };

            // Admissible tags only: no resolution, no load, no store built.
            let result = admit_or_tags(
                resolver_for("fn-clean"),
                MAP,
                "fn-clean",
                ["TOP", "a:b", "1:0:n-1", "a b"],
            )
            .await;
            let (resolved, loaded, created) = (
                resolutions.load(AtomicOrdering::SeqCst),
                probed.loads.loaded(),
                probed.stores.created(),
            );
            if result.is_err() || resolved != 0 || !loaded.is_empty() || !created.is_empty() {
                failures.push(format!(
                    "(A) admissible tags: want Ok with 0 resolutions, no load and no store built, \
                     got {result:?}, {resolved} resolutions, loads {loaded:?}, stores {created:?}"
                ));
            }

            // One inadmissible tag behind an admissible one, on a key that is
            // neither resident nor durable: exactly one resolution and one read,
            // and the call stops at that refusal (the third tag is never
            // looked up). This is also the control for the probe: an admission
            // read IS visible in the load log.
            resolutions.store(0, AtomicOrdering::SeqCst);
            let result = admit_or_tags(
                resolver_for("fn-absent"),
                MAP,
                "fn-absent",
                ["TOP", "a#b", "c|d"],
            )
            .await
            .map(|()| OperationResponse::Empty);
            let (resolved, loaded) = (
                resolutions.load(AtomicOrdering::SeqCst),
                probed.loads.loaded(),
            );
            let refusal = inadmissible_tag_refusal(&result, MAP, "fn-absent", "a#b");
            if refusal.is_err() || resolved != 1 || loaded != ["fn-absent"] {
                failures.push(format!(
                    "(A) one inadmissible tag on an absent key: want the refusal with 1 \
                     resolution and loads [\"fn-absent\"], got {refusal:?}, {resolved} \
                     resolutions, loads {loaded:?}"
                ));
            }

            // Several inadmissible tags the slot already holds, so every one of
            // them reaches the lookup: still one resolution for the whole call.
            seed_slot(
                &probed.factory,
                MAP,
                "fn-held",
                RecordValue::OrMap {
                    records: vec![OrMapEntry {
                        value: Value::String("seeded".into()),
                        tag: "1:0:n#1".to_string(),
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    }],
                    tombstones: vec!["2:0:n#1".to_string(), "a|b".to_string()],
                },
            )
            .await;
            resolutions.store(0, AtomicOrdering::SeqCst);
            let result = admit_or_tags(
                resolver_for("fn-held"),
                MAP,
                "fn-held",
                ["1:0:n#1", "TOP", "2:0:n#1", "a|b"],
            )
            .await;
            let resolved = resolutions.load(AtomicOrdering::SeqCst);
            if result.is_err() || resolved != 1 {
                failures.push(format!(
                    "(A) three held inadmissible tags: want Ok with exactly 1 resolution, got \
                     {result:?} with {resolved}"
                ));
            }
        }

        // (B) Through `handle_op_batch`, with the admission isolated by a
        // refusal. The batch ends in an op that is refused, and a refusal is
        // decided before the first apply, so NOTHING of this batch is applied:
        // every load and every store built during the request is the
        // admission's own. The admissible ops ahead of the refused one must
        // contribute none, which leaves exactly the refused key's read and the
        // refused key's store.
        let (key_tag, key_put, key_add, key_refused) =
            ("cost-tag", "cost-put", "cost-add", "cost-refused");
        let refused_partition = hash_to_partition(key_refused);
        assert!(
            [key_tag, key_put, key_add]
                .iter()
                .all(|key| hash_to_partition(key) != refused_partition),
            "precondition: the admissible keys must live in other partitions than the refused \
             key, or a store resolved for them could not be told from its store"
        );
        for via in EVERY_ORIGIN {
            let probed = plain_probed_service().await;
            let mut ops = vec![
                probe_or_remove(MAP, key_tag, "TOP"),
                probe_lww_put(MAP, key_put, rmpv::Value::String("v".into())),
            ];
            if matches!(via, Via::Trusted) {
                // The one branch that checks an OR_ADD's own tag.
                ops.push(probe_or_add(MAP, key_add, "1:0:n-1"));
            }
            ops.push(probe_or_remove(MAP, key_refused, "a|b"));

            let result = Arc::clone(&probed.svc)
                .oneshot(probe_operation(
                    true,
                    ctx_via(via, probed.conn, key_tag),
                    ops,
                ))
                .await;

            let refusal = inadmissible_tag_refusal(&result, MAP, key_refused, "a|b");
            let (loaded, created) = (probed.loads.loaded(), probed.stores.created());
            if refusal.is_err()
                || loaded != [key_refused]
                || created != [(MAP.to_string(), refused_partition)]
            {
                failures.push(format!(
                    "(B) {via:?} / OpBatch ending in a refused op: want the refusal, loads \
                     [{key_refused:?}] and the one store of partition {refused_partition}, got \
                     {refusal:?}, loads {loaded:?}, stores {created:?}"
                ));
            }
        }

        // (C) Through both handlers, for a request that IS applied. The apply
        // reads the slot itself, so the admission is isolated by subtraction:
        // the same op is run through the whole request on one fresh service and
        // through the apply alone (`apply_single_op` / `apply_batch_op`, called
        // directly, which contain no admission) on an identical fresh service.
        // COUNTED: the keys each data store was asked to load and the stores
        // each factory built. With no query subscription a request is exactly
        // admission + apply, so equal logs mean the admission added no read and
        // resolved no store of its own. The key is neither resident nor
        // durable, so a read by the admission could not hide behind the
        // apply's: an absent key is loaded again on every read.
        for via in EVERY_ORIGIN {
            for as_batch in [false, true] {
                for (what, op) in [
                    (
                        "admissible OR_REMOVE",
                        probe_or_remove(MAP, "cost-applied", "TOP"),
                    ),
                    (
                        "LWW PUT",
                        probe_lww_put(MAP, "cost-applied", rmpv::Value::String("v".into())),
                    ),
                ] {
                    let request = plain_probed_service().await;
                    let result = Arc::clone(&request.svc)
                        .oneshot(probe_operation(
                            as_batch,
                            ctx_via(via, request.conn, &op.key),
                            vec![op.clone()],
                        ))
                        .await;

                    let apply_only = plain_probed_service().await;
                    // The client branches hand the apply a server stamp.
                    let stamp = (!matches!(via, Via::Trusted)).then(make_timestamp);
                    let applied = if as_batch {
                        let policy = if stamp.is_some() {
                            StampPolicy::Mint
                        } else {
                            StampPolicy::Verbatim
                        };
                        apply_only
                            .svc
                            .apply_batch_op(&op, policy, None, None)
                            .await
                            .map(|_| ())
                    } else {
                        let writer = KeyWriteToken::for_test(&op.map_name, &op.key);
                        apply_only
                            .svc
                            .apply_single_op(
                                &writer,
                                &op,
                                hash_to_partition(&op.key),
                                stamp.as_ref(),
                            )
                            .await
                            .map(|_| ())
                    };

                    let request_cost = (request.loads.loaded(), request.stores.created());
                    let apply_cost = (apply_only.loads.loaded(), apply_only.stores.created());
                    if result.is_err() || applied.is_err() || request_cost != apply_cost {
                        failures.push(format!(
                            "(C) {via:?} / {}, {what}: want the request to cost what its apply \
                             alone costs; request {result:?} with (loads, stores) \
                             {request_cost:?}, apply alone {applied:?} with {apply_cost:?}",
                            form_name(as_batch)
                        ));
                    }
                }
            }
        }

        assert!(
            failures.is_empty(),
            "{} sub-cases failed:\n  {}",
            failures.len(),
            failures.join("\n  ")
        );
    }

    /// When the slot cannot be read the admission fails closed: the request
    /// gets the transient error, never an acceptance and never a refusal, and
    /// nothing of it is applied (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // the function and every ingest site, asserted once
    async fn unreadable_slot_fails_the_or_admission_closed() {
        const MAP: &str = "tag-unreadable";

        let mut failures: Vec<String> = Vec::new();

        // (A) The shared function. Its store resolver cannot fail by type (it
        // returns the store), so the one failure there is to inject is the
        // read's.
        {
            let probed = plain_probed_service().await;
            let resolver = || {
                probed
                    .factory
                    .get_or_create(MAP, hash_to_partition("fn-key"))
            };

            probed.loads.arm_load_failure();
            let result = admit_or_tags(resolver, MAP, "fn-key", ["a#b"]).await;
            if !matches!(result, Err(OperationError::Internal(_))) {
                failures.push(format!(
                    "(A) inadmissible tag, failing read: want Err(Internal), got {result:?}"
                ));
            }
            if probed.loads.load_failure_armed() {
                failures.push("(A) the inadmissible tag never read the slot".to_string());
            }

            // Control: an admissible tag never reaches the failing read.
            probed.loads.arm_load_failure();
            let result = admit_or_tags(resolver, MAP, "fn-key", ["TOP"]).await;
            if result.is_err() || !probed.loads.load_failure_armed() {
                failures.push(format!(
                    "(A) admissible tag, failing read armed: want Ok with the failure still \
                     armed, got {result:?}, armed {}",
                    probed.loads.load_failure_armed()
                ));
            }
        }

        // (B) Through the service. ONE load is failed, on a key that is neither
        // resident nor durable. The admission's read is the first read of the
        // request, so it takes the failure; had the admission let the request
        // through, the apply would have loaded the key a second time,
        // successfully, and stored the tag. So: the error is `Internal`, the
        // load log holds the key exactly once, and the slot is still absent.
        let mut cases: Vec<(Via, bool, &str, ClientOp)> = Vec::new();
        for via in EVERY_ORIGIN {
            for as_batch in [false, true] {
                cases.push((
                    via,
                    as_batch,
                    "OR_REMOVE",
                    probe_or_remove(MAP, "unreadable", "a#b"),
                ));
            }
        }
        for as_batch in [false, true] {
            cases.push((
                Via::Trusted,
                as_batch,
                "OR_ADD",
                probe_or_add(MAP, "unreadable", "a#b"),
            ));
        }
        for (via, as_batch, what, op) in cases {
            let probed = plain_probed_service().await;
            probed.loads.arm_load_failure();

            let result = Arc::clone(&probed.svc)
                .oneshot(probe_operation(
                    as_batch,
                    ctx_via(via, probed.conn, &op.key),
                    vec![op],
                ))
                .await;

            let mut problems: Vec<String> = Vec::new();
            if !matches!(result, Err(OperationError::Internal(_))) {
                problems.push(format!("want Err(Internal), got {result:?}"));
            }
            // Read before `slot_image`, which loads the key itself.
            let loaded = probed.loads.loaded();
            if loaded != ["unreadable"] {
                problems.push(format!(
                    "want the key loaded once, by the admission alone, got {loaded:?}"
                ));
            }
            let slot = slot_image(&probed.factory, MAP, "unreadable").await;
            if slot != "absent" {
                problems.push(format!("the tag was stored: {slot}"));
            }
            if !problems.is_empty() {
                failures.push(format!(
                    "(B) {via:?} / {}, {what} \"a#b\" on an unreadable slot: {}",
                    form_name(as_batch),
                    problems.join("; ")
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

    /// The tag admission runs after the checks that refuse an op outright: an
    /// op the caller may not write keeps its authorisation error and causes no
    /// slot read, and a batch that fails schema validation keeps its schema
    /// error (TG-MRK-001).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // every refusing check on every branch that runs it, asserted once
    async fn or_admission_runs_after_authorisation_and_schema_checks() {
        const MAP: &str = "tag-order";
        const KEY: &str = "order-key";

        #[derive(Clone, Copy, Debug)]
        enum Denied {
            /// Strict service, connection never authenticated.
            UnauthenticatedConnection,
            /// A connection whose context carries the anonymous origin.
            AnonymousOverConnection,
            /// Strict service, HTTP origin with no validated identity.
            HttpWithoutPrincipal,
        }

        let mut failures: Vec<String> = Vec::new();

        // (A) Refused by `admit_write`. The op is an OR_REMOVE of an
        // inadmissible tag on a key that is neither resident nor durable: run
        // first, the tag admission would read the slot (one load, one store
        // built) and answer `SchemaInvalid`. COUNTED: loads and stores built
        // during the request. A refused request applies nothing, so anything
        // counted is the admission's.
        for denied in [
            Denied::UnauthenticatedConnection,
            Denied::AnonymousOverConnection,
            Denied::HttpWithoutPrincipal,
        ] {
            for as_batch in [false, true] {
                let probed = match denied {
                    Denied::AnonymousOverConnection => plain_probed_service().await,
                    Denied::UnauthenticatedConnection | Denied::HttpWithoutPrincipal => {
                        probed_service(
                            make_strict_validator(),
                            Arc::new(SchemaService::new()),
                            false,
                        )
                        .await
                    }
                };
                let ctx = match denied {
                    Denied::UnauthenticatedConnection => ctx_via(Via::Connection, probed.conn, KEY),
                    Denied::AnonymousOverConnection => {
                        let mut ctx = ctx_via(Via::Connection, probed.conn, KEY);
                        ctx.caller_origin = CallerOrigin::Anonymous;
                        ctx
                    }
                    Denied::HttpWithoutPrincipal => {
                        let mut ctx = ctx_via(Via::Http, probed.conn, KEY);
                        ctx.principal = None;
                        ctx
                    }
                };

                let result = Arc::clone(&probed.svc)
                    .oneshot(probe_operation(
                        as_batch,
                        ctx,
                        vec![probe_or_remove(MAP, KEY, "a|b")],
                    ))
                    .await;

                let kept_its_error = match denied {
                    Denied::AnonymousOverConnection => matches!(
                        &result,
                        Err(OperationError::Forbidden { map_name }) if map_name == MAP
                    ),
                    Denied::UnauthenticatedConnection | Denied::HttpWithoutPrincipal => {
                        matches!(&result, Err(OperationError::Unauthorized))
                    }
                };
                let (loaded, created) = (probed.loads.loaded(), probed.stores.created());
                if !kept_its_error || !loaded.is_empty() || !created.is_empty() {
                    failures.push(format!(
                        "(A) {denied:?} / {}: want the authorisation error with no load and no \
                         store built, got {result:?}, loads {loaded:?}, stores {created:?}",
                        form_name(as_batch)
                    ));
                }
            }
        }

        // Control for (A): the same op from a caller that may write is refused
        // for its tag, and that refusal's read shows in the load log.
        for as_batch in [false, true] {
            let probed = probed_service(
                make_strict_validator(),
                Arc::new(SchemaService::new()),
                true,
            )
            .await;
            let result = Arc::clone(&probed.svc)
                .oneshot(probe_operation(
                    as_batch,
                    ctx_via(Via::Connection, probed.conn, KEY),
                    vec![probe_or_remove(MAP, KEY, "a|b")],
                ))
                .await;
            let refusal = inadmissible_tag_refusal(&result, MAP, KEY, "a|b");
            let loaded = probed.loads.loaded();
            if refusal.is_err() || loaded != [KEY] {
                failures.push(format!(
                    "(A) control, authenticated connection / {}: want the tag refusal and loads \
                     [{KEY:?}], got {refusal:?}, loads {loaded:?}",
                    form_name(as_batch)
                ));
            }
        }

        // (B) Refused by `validate_schema_for_op`. No single op can fail both
        // checks: the classes whose tag is checked (an OR_REMOVE, a trusted
        // OR_ADD) carry no schema-validated value. So the order is observable
        // across the ops of one batch: an op that fails its schema, ahead of
        // an op whose tag would be refused, keeps the schema error, and the
        // later op's slot is never read. A tag pass run ahead of the schema
        // pass would answer with the tag refusal and one load instead.
        for via in [Via::Connection, Via::Http, Via::Anonymous] {
            let schema = Arc::new(SchemaService::new());
            schema
                .register_schema("typed-map", make_required_string_schema())
                .await
                .expect("register the schema");
            let probed = probed_service(make_validator(), schema, true).await;

            let result = Arc::clone(&probed.svc)
                .oneshot(probe_operation(
                    true,
                    ctx_via(via, probed.conn, "order-typed"),
                    vec![
                        probe_lww_put(
                            "typed-map",
                            "order-typed",
                            make_rmpv_map(vec![("name", rmpv::Value::Integer(42.into()))]),
                        ),
                        probe_or_remove(MAP, KEY, "a|b"),
                    ],
                ))
                .await;

            let kept_its_error = matches!(
                &result,
                Err(OperationError::SchemaInvalid { map_name, errors })
                    if map_name == "typed-map"
                        && errors.iter().all(|error| !error.contains("OR tag"))
            );
            let (loaded, created) = (probed.loads.loaded(), probed.stores.created());
            if !kept_its_error || !loaded.is_empty() || !created.is_empty() {
                failures.push(format!(
                    "(B) {via:?} / OpBatch [schema-invalid PUT, OR_REMOVE \"a|b\"]: want the \
                     schema error of the first op with no load and no store built, got \
                     {result:?}, loads {loaded:?}, stores {created:?}"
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
    // TTL at ingest (TG-TTL-001): a client write stores its `ttlMs`, with 0
    // meaning none, bumps the map's TTL-write generation when a TTL is stored,
    // and broadcasts the TTL as stored. Each case runs on both stamp branches.
    // -----------------------------------------------------------------------

    /// The two stamp branches of a client write: minted by the server (an HTTP
    /// origin) and kept verbatim (a trusted origin).
    const STAMP_CASES: [&str; 2] = ["mint", "verbatim"];

    /// The context of a client write of `key` on the stamp branch `case`.
    fn ttl_ctx(case: &str, key: &str) -> OperationContext {
        if case == "mint" {
            return make_http_ctx_for_key(key);
        }
        let mut trusted = make_ctx();
        trusted.partition_id = Some(hash_to_partition(key));
        trusted
    }

    struct TtlRig {
        svc: Arc<CrdtService>,
        factory: Arc<RecordStoreFactory>,
        listener: tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
    }

    fn ttl_rig(map: &str) -> TtlRig {
        let factory = make_factory();
        let conn_registry = Arc::new(ConnectionRegistry::new());
        let query_registry = Arc::new(QueryRegistry::new());
        let svc = Arc::new(CrdtService::new(
            Arc::clone(&factory),
            Arc::clone(&conn_registry),
            make_validator(),
            Arc::clone(&query_registry),
            Arc::new(SchemaService::new()),
        ));
        let listener = subscribe_listener(&conn_registry, &query_registry, map);
        TtlRig {
            svc,
            factory,
            listener,
        }
    }

    fn ttl_op(
        ctx: OperationContext,
        map: &str,
        key: &str,
        record: Option<topgun_core::LWWRecord<rmpv::Value>>,
        or_record: Option<topgun_core::ORMapRecord<rmpv::Value>>,
    ) -> Operation {
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    id: Some(format!("ttl-{key}")),
                    map_name: map.to_string(),
                    key: key.to_string(),
                    record: record.map(Some),
                    or_record: or_record.map(Some),
                    ..Default::default()
                },
            },
        }
    }

    impl TtlRig {
        /// Writes `key` as an LWW PUT carrying `ttl_ms` and returns the TTL of
        /// the PUT event the subscriber received, as decoded off the wire.
        async fn put(
            &mut self,
            ctx: OperationContext,
            map: &str,
            key: &str,
            ttl_ms: Option<u64>,
        ) -> Option<u64> {
            let record = topgun_core::LWWRecord {
                value: Some(rmpv::Value::String("v".into())),
                timestamp: make_timestamp(),
                ttl_ms,
            };
            self.svc
                .clone()
                .oneshot(ttl_op(ctx, map, key, Some(record), None))
                .await
                .expect("the PUT is applied");
            let events = drain_server_events(&self.svc.query_registry, &mut self.listener).await;
            assert_eq!(events.len(), 1, "one event per write, got {events:?}");
            events[0]
                .record
                .as_ref()
                .expect("a PUT carries its record")
                .ttl_ms
        }

        /// Writes `key` as an OR_ADD carrying `ttl_ms` and returns the TTL of
        /// the OR_ADD event the subscriber received, as decoded off the wire.
        async fn or_add(
            &mut self,
            ctx: OperationContext,
            map: &str,
            key: &str,
            ttl_ms: Option<u64>,
        ) -> Option<u64> {
            let or_record = topgun_core::ORMapRecord {
                value: rmpv::Value::String("v".into()),
                timestamp: make_timestamp(),
                tag: format!("1700000000000:1:{key}"),
                ttl_ms,
            };
            self.svc
                .clone()
                .oneshot(ttl_op(ctx, map, key, None, Some(or_record)))
                .await
                .expect("the OR_ADD is applied");
            let events = drain_server_events(&self.svc.query_registry, &mut self.listener).await;
            assert_eq!(events.len(), 1, "one event per write, got {events:?}");
            events[0]
                .or_record
                .as_ref()
                .expect("an OR_ADD carries its record")
                .ttl_ms
        }

        async fn stored(&self, map: &str, key: &str) -> RecordValue {
            self.factory
                .get_or_create(map, hash_to_partition(key))
                .get(key, false)
                .await
                .expect("read")
                .expect("the write is stored")
                .value
        }

        async fn stored_lww_ttl(&self, map: &str, key: &str) -> Option<u64> {
            match self.stored(map, key).await {
                RecordValue::Lww { ttl_ms, .. } => ttl_ms,
                other => panic!("expected an LWW value, got {other:?}"),
            }
        }

        async fn stored_or_ttls(&self, map: &str, key: &str) -> Vec<Option<u64>> {
            match self.stored(map, key).await {
                RecordValue::OrMap { records, .. } => records.iter().map(|r| r.ttl_ms).collect(),
                other => panic!("expected an OR value, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn lww_put_stores_ttl() {
        const MAP: &str = "ttl-put";
        let mut rig = ttl_rig(MAP);
        for case in STAMP_CASES {
            let key = format!("k-{case}");
            rig.put(ttl_ctx(case, &key), MAP, &key, Some(5_000)).await;
            assert_eq!(rig.stored_lww_ttl(MAP, &key).await, Some(5_000), "{case}");
        }
    }

    #[tokio::test]
    async fn or_add_stores_ttl() {
        const MAP: &str = "ttl-or-add";
        let mut rig = ttl_rig(MAP);
        for case in STAMP_CASES {
            let key = format!("k-{case}");
            rig.or_add(ttl_ctx(case, &key), MAP, &key, Some(5_000))
                .await;
            assert_eq!(
                rig.stored_or_ttls(MAP, &key).await,
                vec![Some(5_000)],
                "{case}"
            );
        }
    }

    /// A `ttlMs` of 0 is no TTL, as on the client: it is stored as `None`, bumps
    /// nothing, and is broadcast as absent.
    #[tokio::test]
    async fn lww_put_with_ttl_zero_stores_none() {
        const MAP: &str = "ttl-zero";
        let mut rig = ttl_rig(MAP);
        for case in STAMP_CASES {
            let key = format!("lww-{case}");
            let sent = rig.put(ttl_ctx(case, &key), MAP, &key, Some(0)).await;
            assert_eq!(rig.stored_lww_ttl(MAP, &key).await, None, "{case}: PUT");
            assert_eq!(sent, None, "{case}: PUT broadcast");
        }
        for case in STAMP_CASES {
            let key = format!("or-{case}");
            let sent = rig.or_add(ttl_ctx(case, &key), MAP, &key, Some(0)).await;
            assert_eq!(
                rig.stored_or_ttls(MAP, &key).await,
                vec![None],
                "{case}: OR_ADD"
            );
            assert_eq!(sent, None, "{case}: OR_ADD broadcast");
        }
        assert_eq!(
            rig.factory.ttl_write_generation(MAP),
            0,
            "no TTL was stored"
        );
    }

    #[tokio::test]
    async fn lww_put_with_ttl_bumps_generation() {
        const MAP: &str = "ttl-gen-put";
        let mut rig = ttl_rig(MAP);
        let mut expected = 0;
        for case in STAMP_CASES {
            let key = format!("k-{case}");
            rig.put(ttl_ctx(case, &key), MAP, &key, Some(5_000)).await;
            expected += 1;
            assert_eq!(
                rig.factory.ttl_write_generation(MAP),
                expected,
                "{case}: TTL"
            );
        }
        for case in STAMP_CASES {
            rig.put(
                ttl_ctx(case, &format!("plain-{case}")),
                MAP,
                &format!("plain-{case}"),
                None,
            )
            .await;
            assert_eq!(
                rig.factory.ttl_write_generation(MAP),
                expected,
                "{case}: no TTL"
            );
        }
        assert_eq!(rig.factory.ttl_write_generation("other-map"), 0);
    }

    #[tokio::test]
    async fn or_add_with_ttl_bumps_generation() {
        const MAP: &str = "ttl-gen-or";
        let mut rig = ttl_rig(MAP);
        let mut expected = 0;
        for case in STAMP_CASES {
            let key = format!("k-{case}");
            rig.or_add(ttl_ctx(case, &key), MAP, &key, Some(5_000))
                .await;
            expected += 1;
            assert_eq!(
                rig.factory.ttl_write_generation(MAP),
                expected,
                "{case}: TTL"
            );
        }
        for case in STAMP_CASES {
            rig.or_add(
                ttl_ctx(case, &format!("plain-{case}")),
                MAP,
                &format!("plain-{case}"),
                None,
            )
            .await;
            assert_eq!(
                rig.factory.ttl_write_generation(MAP),
                expected,
                "{case}: no TTL"
            );
        }
    }

    /// The PUT broadcast carries the TTL as stored, on both stamp branches.
    #[tokio::test]
    async fn lww_put_broadcasts_stored_ttl() {
        const MAP: &str = "ttl-put-bcast";
        let mut rig = ttl_rig(MAP);
        for case in STAMP_CASES {
            let key = format!("k-{case}");
            let sent = rig.put(ttl_ctx(case, &key), MAP, &key, Some(5_000)).await;
            assert_eq!(sent, Some(5_000), "{case}");
            assert_eq!(sent, rig.stored_lww_ttl(MAP, &key).await, "{case}");
        }
    }

    /// The OR_ADD broadcast carries the TTL as stored, on both stamp branches.
    #[tokio::test]
    async fn or_add_broadcasts_stored_ttl() {
        const MAP: &str = "ttl-or-bcast";
        let mut rig = ttl_rig(MAP);
        for case in STAMP_CASES {
            let key = format!("k-{case}");
            let sent = rig
                .or_add(ttl_ctx(case, &key), MAP, &key, Some(5_000))
                .await;
            assert_eq!(sent, Some(5_000), "{case}");
            assert_eq!(vec![sent], rig.stored_or_ttls(MAP, &key).await, "{case}");
        }
    }

    // -- Expiry removals (TG-TTL-001) --
    //
    // Every test here sets the factory clock far from wall time: 30 days ahead
    // for a record that must be expired, one day before its stamp for a record
    // that must be live. A record stamped near wall time with a one-day TTL is
    // live by the wall clock, and one stamped ten days ago is expired by it, so
    // an expiry decision that read the wall clock instead of the factory clock
    // would flip and turn the test red.
    mod expire_record {
        use super::*;
        use crate::service::domain::index::IndexObserverFactory;
        use crate::service::expiry::expire_record_op;
        use crate::storage::datastores::RedbDataStore;
        use crate::storage::expiry::{ExpiryExpectation, ManualClock};
        use crate::storage::factory::ObserverFactory;
        use crate::storage::map_data_store::DropOutcome;
        use crate::storage::merkle_sync::{MerkleObserverFactory, MerkleSyncManager};
        use topgun_core::messages::base::ChangeEventType;
        use topgun_core::ClockSource;

        const DAY: u64 = 86_400_000;

        fn wall() -> u64 {
            SystemClock.now()
        }

        /// The factory clock of an "expired" case.
        fn expired_now() -> u64 {
            wall() + 30 * DAY
        }

        /// The stamp of a record of a "live" case: ten days old, so its
        /// one-day TTL is over by the wall clock.
        fn old_stamp() -> u64 {
            wall() - 10 * DAY
        }

        fn ts(millis: u64, counter: u32) -> Timestamp {
            Timestamp {
                millis,
                counter,
                node_id: "writer".to_string(),
            }
        }

        fn removed(rendered: &str, kind: &str) -> Option<u64> {
            rendered_series(
                rendered,
                &format!("topgun_expiry_removed_total{{kind=\"{kind}\"}}"),
            )
            .map(|v| v.parse().expect("integer counter"))
        }

        fn skipped(rendered: &str, reason: &str) -> Option<u64> {
            rendered_series(
                rendered,
                &format!("topgun_expiry_skipped_total{{reason=\"{reason}\"}}"),
            )
            .map(|v| v.parse().expect("integer counter"))
        }

        /// Runs `f` on a current-thread runtime with a local metrics recorder,
        /// so every task it spawns counts into that recorder, and returns the
        /// render.
        fn counted<F, Fut, T>(f: F) -> (T, String)
        where
            F: FnOnce() -> Fut,
            Fut: std::future::Future<Output = T>,
        {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime");
            let recorder = PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            let out = metrics::with_local_recorder(&recorder, || rt.block_on(f()));
            (out, handle.render())
        }

        struct Rig {
            _dir: tempfile::TempDir,
            svc: Arc<CrdtService>,
            factory: Arc<RecordStoreFactory>,
            data_store: Arc<dyn MapDataStore>,
            clock: Arc<ManualClock>,
            journal: Arc<JournalStore>,
            merkle: Arc<MerkleSyncManager>,
            index: Arc<IndexObserverFactory>,
            conn_registry: Arc<ConnectionRegistry>,
            query_registry: Arc<QueryRegistry>,
        }

        /// A CRDT service over a redb store, with the Merkle and index
        /// observers of production, a journal, and a factory clock the test
        /// sets.
        fn rig() -> Rig {
            let dir = tempfile::tempdir().expect("tempdir");
            let data_store: Arc<dyn MapDataStore> =
                Arc::new(RedbDataStore::new(dir.path().join("expire.redb")).expect("redb open"));
            let clock = Arc::new(ManualClock::new(0));
            let merkle = Arc::new(MerkleSyncManager::default());
            let index = Arc::new(IndexObserverFactory::new());
            let factory = Arc::new(
                RecordStoreFactory::new(
                    StorageConfig::default(),
                    Arc::clone(&data_store),
                    Vec::new(),
                )
                .with_clock(Arc::clone(&clock) as Arc<dyn ClockSource>)
                .with_observer_factories(vec![
                    Arc::new(MerkleObserverFactory::new(Arc::clone(&merkle)))
                        as Arc<dyn ObserverFactory>,
                    Arc::clone(&index) as Arc<dyn ObserverFactory>,
                ]),
            );
            let conn_registry = Arc::new(ConnectionRegistry::new());
            let query_registry = Arc::new(QueryRegistry::new());
            let journal = Arc::new(JournalStore::new(100));
            let svc = Arc::new(
                CrdtService::new(
                    Arc::clone(&factory),
                    Arc::clone(&conn_registry),
                    make_validator(),
                    Arc::clone(&query_registry),
                    Arc::new(SchemaService::new()),
                )
                .with_journal(Arc::clone(&journal)),
            );
            Rig {
                _dir: dir,
                svc,
                factory,
                data_store,
                clock,
                journal,
                merkle,
                index,
                conn_registry,
                query_registry,
            }
        }

        /// What one subscriber connection received.
        #[derive(Debug, Default)]
        struct Received {
            events: Vec<ServerEventPayload>,
            updates: Vec<(ChangeEventType, String)>,
        }

        /// What `rx` received, once the fan-out lanes have delivered every
        /// write applied before.
        async fn drain(
            query_registry: &QueryRegistry,
            rx: &mut tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>,
        ) -> Received {
            query_registry.fence_lanes().await;
            let mut received = Received::default();
            while let Ok(msg) = rx.try_recv() {
                if let Some(bytes) = msg.payload() {
                    match rmp_serde::from_slice::<Message>(bytes) {
                        Ok(Message::ServerEvent { payload }) => received.events.push(payload),
                        Ok(Message::QueryUpdate { payload }) => {
                            received.updates.push((payload.change_type, payload.key));
                        }
                        _ => {}
                    }
                }
            }
            received
        }

        impl Rig {
            fn listen(
                &self,
                map: &str,
            ) -> tokio::sync::mpsc::Receiver<crate::network::connection::OutboundMessage>
            {
                subscribe_listener(&self.conn_registry, &self.query_registry, map)
            }

            /// An LWW PUT of `value` stamped `stamp`, kept verbatim (trusted
            /// origin), with `ttl_ms`.
            async fn put(
                &self,
                map: &str,
                key: &str,
                value: Option<rmpv::Value>,
                stamp: &Timestamp,
                ttl_ms: Option<u64>,
            ) {
                let record = topgun_core::LWWRecord {
                    value,
                    timestamp: stamp.clone(),
                    ttl_ms,
                };
                self.svc
                    .clone()
                    .oneshot(ttl_op(make_ctx_for_key(key), map, key, Some(record), None))
                    .await
                    .expect("the PUT is applied");
            }

            /// An OR_ADD of the entry `tag` stamped `stamp`, kept verbatim.
            async fn or_add(
                &self,
                map: &str,
                key: &str,
                tag: &str,
                stamp: &Timestamp,
                ttl_ms: Option<u64>,
            ) {
                let or_record = topgun_core::ORMapRecord {
                    value: rmpv::Value::String(format!("v-{tag}").into()),
                    timestamp: stamp.clone(),
                    tag: tag.to_string(),
                    ttl_ms,
                };
                self.svc
                    .clone()
                    .oneshot(ttl_op(
                        make_ctx_for_key(key),
                        map,
                        key,
                        None,
                        Some(or_record),
                    ))
                    .await
                    .expect("the OR_ADD is applied");
            }

            async fn expire(
                &self,
                map: &str,
                key: &str,
                expected: ExpiryExpectation,
            ) -> OperationResponse {
                self.svc
                    .clone()
                    .oneshot(expire_record_op(map, key, expected))
                    .await
                    .expect("the expire is handled")
            }

            async fn stored(&self, map: &str, key: &str) -> Option<RecordValue> {
                self.factory
                    .get_or_create(map, hash_to_partition(key))
                    .get(key, false)
                    .await
                    .expect("read")
                    .map(|r| r.value)
            }

            async fn or_tags(&self, map: &str, key: &str) -> (Vec<String>, Vec<String>) {
                match self.stored(map, key).await {
                    Some(RecordValue::OrMap {
                        records,
                        tombstones,
                    }) => {
                        let mut tags: Vec<String> = records.into_iter().map(|e| e.tag).collect();
                        tags.sort();
                        let mut tombs = tombstones;
                        tombs.sort();
                        (tags, tombs)
                    }
                    other => panic!("expected an OR slot, got {other:?}"),
                }
            }

            fn journal_of(&self, key: &str) -> Vec<JournalEventData> {
                let (events, _) = self.journal.read(0, 100, None, None);
                events.into_iter().filter(|e| e.key == key).collect()
            }
        }

        fn strings(v: &[&str]) -> Vec<String> {
            v.iter().map(|s| (*s).to_string()).collect()
        }

        fn lww(stamp: &Timestamp) -> ExpiryExpectation {
            ExpiryExpectation::Lww {
                timestamp: stamp.clone(),
            }
        }

        #[test]
        fn expire_removes_expired_lww_record() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let stamp = ts(wall(), 1);
                rig.put("m", "k", Some("v".into()), &stamp, Some(DAY)).await;
                rig.clock.set(expired_now());

                let resp = rig.expire("m", "k", lww(&stamp)).await;

                assert!(matches!(resp, OperationResponse::Empty), "{resp:?}");
                assert_eq!(rig.stored("m", "k").await, None, "the record is removed");
                assert_eq!(
                    rig.data_store.load("m", "k").await.expect("load"),
                    None,
                    "no redb row is left"
                );
            });
            assert_eq!(removed(&rendered, "lww_record"), Some(1), "{rendered}");
        }

        /// A PUT that lands while the expire waits between its pre-read and its
        /// acquire replaces the record the sweep saw. The new record is also
        /// expired by the factory clock, so only the timestamp check can tell
        /// the two apart: the expire must skip it as `changed`.
        #[test]
        fn expire_parked_before_acquire_skips_after_put() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let seen = ts(wall(), 1);
                rig.put("m", "k", Some("old".into()), &seen, Some(DAY))
                    .await;
                rig.clock.set(expired_now());

                let mut park = rig.svc.test_park_before_acquire("m", "k");
                let svc = rig.svc.clone();
                let expire = tokio::spawn(svc.oneshot(expire_record_op("m", "k", lww(&seen))));
                park.wait_parked().await;
                let rewritten = ts(wall() + 1, 0);
                rig.put("m", "k", Some("new".into()), &rewritten, Some(DAY))
                    .await;
                park.release();
                expire.await.expect("join").expect("the expire is handled");

                match rig.stored("m", "k").await {
                    Some(RecordValue::Lww {
                        value, timestamp, ..
                    }) => {
                        assert_eq!(value, Value::String("new".into()), "the PUT survives");
                        assert_eq!(timestamp, rewritten);
                    }
                    other => panic!("the PUT's record must survive, got {other:?}"),
                }
            });
            assert_eq!(skipped(&rendered, "changed"), Some(1), "{rendered}");
            assert_eq!(removed(&rendered, "lww_record"), None, "{rendered}");
        }

        #[test]
        fn expire_skips_live_record() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let stamp = ts(old_stamp(), 1);
                rig.put("m", "lww", Some("v".into()), &stamp, Some(DAY))
                    .await;
                rig.or_add("m", "or", "t1", &stamp, Some(DAY)).await;
                rig.clock.set(stamp.millis - DAY);

                rig.expire("m", "lww", lww(&stamp)).await;
                rig.expire("m", "or", ExpiryExpectation::Or).await;

                assert!(
                    matches!(rig.stored("m", "lww").await, Some(RecordValue::Lww { .. })),
                    "the live LWW record is kept"
                );
                assert_eq!(rig.or_tags("m", "or").await, (strings(&["t1"]), vec![]));
            });
            assert_eq!(skipped(&rendered, "not_expired"), Some(2), "{rendered}");
            assert_eq!(removed(&rendered, "lww_record"), None, "{rendered}");
            assert_eq!(removed(&rendered, "or_tag"), None, "{rendered}");
        }

        /// A TTL near `u64::MAX` means never: `expires_at` saturates, so the
        /// record is live 30 days ahead, and a stamp near `u64::MAX` with a
        /// small TTL is live even at the last millisecond, where an unsaturated
        /// sum would have wrapped into the past.
        #[test]
        fn expire_skips_huge_ttl() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let stamp = ts(wall(), 1);
                rig.put("m", "huge", Some("v".into()), &stamp, Some(u64::MAX))
                    .await;
                rig.clock.set(expired_now());
                rig.expire("m", "huge", lww(&stamp)).await;
                assert!(rig.stored("m", "huge").await.is_some(), "u64::MAX TTL");

                let late = ts(u64::MAX - 10, 0);
                rig.put("m", "late", Some("v".into()), &late, Some(1_000))
                    .await;
                rig.clock.set(u64::MAX);
                rig.expire("m", "late", lww(&late)).await;
                assert!(rig.stored("m", "late").await.is_some(), "saturated stamp");
            });
            assert_eq!(skipped(&rendered, "not_expired"), Some(2), "{rendered}");
            assert_eq!(removed(&rendered, "lww_record"), None, "{rendered}");
        }

        /// A stored value of another shape than the sweep saw is a record the
        /// sweep did not see: an LWW record under an OR expectation, and a
        /// legacy `OrTombstones` blob under either expectation, are skipped as
        /// `changed` and kept.
        #[test]
        fn expire_skips_shape_mismatch_as_changed() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let stamp = ts(wall(), 1);
                rig.put("m", "lww", Some("v".into()), &stamp, Some(DAY))
                    .await;
                let legacy = RecordValue::OrTombstones {
                    tags: strings(&["t-gone"]),
                };
                rig.data_store
                    .add("m", "legacy", &legacy, 0)
                    .await
                    .expect("seed a legacy blob");
                rig.clock.set(expired_now());

                rig.expire("m", "lww", ExpiryExpectation::Or).await;
                rig.expire("m", "legacy", lww(&stamp)).await;
                rig.expire("m", "legacy", ExpiryExpectation::Or).await;

                assert!(
                    matches!(rig.stored("m", "lww").await, Some(RecordValue::Lww { .. })),
                    "the LWW record is kept"
                );
                assert!(
                    rig.data_store
                        .load("m", "legacy")
                        .await
                        .expect("load")
                        .is_some(),
                    "the legacy blob is kept"
                );
            });
            assert_eq!(skipped(&rendered, "changed"), Some(3), "{rendered}");
            assert_eq!(removed(&rendered, "lww_record"), None, "{rendered}");
            assert_eq!(removed(&rendered, "or_tag"), None, "{rendered}");
        }

        #[test]
        fn expire_removes_only_expired_or_tags() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let mut rx = rig.listen("m");
                let now = ts(wall(), 1);
                rig.or_add("m", "k", "t-exp-1", &now, Some(DAY)).await;
                rig.or_add("m", "k", "t-exp-2", &now, Some(1_000)).await;
                rig.or_add("m", "k", "t-live", &now, Some(60 * DAY)).await;
                rig.or_add("m", "k", "t-none", &now, None).await;
                // The sweep may have seen this slot as an LWW record; whatever it
                // saw, only the entries expired now are removed.
                rig.or_add("m", "k2", "u-exp", &now, Some(DAY)).await;
                rig.or_add("m", "k2", "u-live", &now, None).await;
                rig.clock.set(expired_now());
                drain(&rig.query_registry, &mut rx).await;

                rig.expire("m", "k", ExpiryExpectation::Or).await;
                rig.expire("m", "k2", lww(&now)).await;

                assert_eq!(
                    rig.or_tags("m", "k").await,
                    (
                        strings(&["t-live", "t-none"]),
                        strings(&["t-exp-1", "t-exp-2"])
                    )
                );
                assert_eq!(
                    rig.or_tags("m", "k2").await,
                    (strings(&["u-live"]), strings(&["u-exp"]))
                );
                let mut removed_tags: Vec<(String, String)> = drain(&rig.query_registry, &mut rx)
                    .await
                    .events
                    .into_iter()
                    .map(|e| {
                        assert_eq!(e.event_type, ServerEventType::OR_REMOVE);
                        (e.key, e.or_tag.expect("an OR_REMOVE names its tag"))
                    })
                    .collect();
                removed_tags.sort();
                assert_eq!(
                    removed_tags,
                    vec![
                        ("k".to_string(), "t-exp-1".to_string()),
                        ("k".to_string(), "t-exp-2".to_string()),
                        ("k2".to_string(), "u-exp".to_string()),
                    ]
                );
            });
            assert_eq!(removed(&rendered, "or_tag"), Some(3), "{rendered}");
        }

        /// An OR_ADD of a live entry that lands while the expire is parked
        /// before its acquire survives; the entry expired before is removed.
        #[test]
        fn expire_parked_before_acquire_keeps_or_add_applied_meanwhile() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let now = ts(wall(), 1);
                rig.or_add("m", "k", "t-exp", &now, Some(DAY)).await;
                rig.clock.set(expired_now());

                let mut park = rig.svc.test_park_before_acquire("m", "k");
                let svc = rig.svc.clone();
                let expire =
                    tokio::spawn(svc.oneshot(expire_record_op("m", "k", ExpiryExpectation::Or)));
                park.wait_parked().await;
                rig.or_add("m", "k", "t-new", &ts(wall(), 2), None).await;
                park.release();
                expire.await.expect("join").expect("the expire is handled");

                assert_eq!(
                    rig.or_tags("m", "k").await,
                    (strings(&["t-new"]), strings(&["t-exp"]))
                );
            });
            assert_eq!(removed(&rendered, "or_tag"), Some(1), "{rendered}");
        }

        /// The expired tags are read under the writer: a client OR_REMOVE of
        /// the expired entry that lands while the expire is parked leaves it
        /// nothing to remove, so it emits nothing and journals nothing.
        #[test]
        fn expire_parked_before_acquire_skips_or_tag_removed_meanwhile() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let mut rx = rig.listen("m");
                let now = ts(wall(), 1);
                rig.or_add("m", "k", "t-exp", &now, Some(DAY)).await;
                rig.clock.set(expired_now());

                let mut park = rig.svc.test_park_before_acquire("m", "k");
                let svc = rig.svc.clone();
                let expire =
                    tokio::spawn(svc.oneshot(expire_record_op("m", "k", ExpiryExpectation::Or)));
                park.wait_parked().await;
                rig.svc
                    .clone()
                    .oneshot(or_remove_op("m", "k", "t-exp"))
                    .await
                    .expect("the client OR_REMOVE is applied");
                drain(&rig.query_registry, &mut rx).await;
                let journaled = rig.journal_of("k").len();
                park.release();
                expire.await.expect("join").expect("the expire is handled");

                assert!(
                    drain(&rig.query_registry, &mut rx).await.events.is_empty(),
                    "the expire emits nothing"
                );
                assert_eq!(rig.journal_of("k").len(), journaled, "nor journals");
            });
            assert_eq!(skipped(&rendered, "not_expired"), Some(1), "{rendered}");
            assert_eq!(removed(&rendered, "or_tag"), None, "{rendered}");
        }

        /// The expiry of an LWW key reaches a subscriber as a SERVER_EVENT
        /// REMOVE and, for a live query holding the key, a QUERY_UPDATE LEAVE.
        #[tokio::test]
        async fn expire_broadcasts_remove_and_query_leave() {
            let rig = rig();
            let mut rx = rig.listen("m");
            let stamp = ts(wall(), 1);
            rig.put("m", "k", Some("v".into()), &stamp, Some(DAY)).await;
            let before = drain(&rig.query_registry, &mut rx).await;
            assert_eq!(
                before.updates,
                vec![(ChangeEventType::ENTER, "k".to_string())],
                "precondition: the query holds the key"
            );
            rig.clock.set(expired_now());

            rig.expire("m", "k", lww(&stamp)).await;

            let after = drain(&rig.query_registry, &mut rx).await;
            assert_eq!(after.events.len(), 1, "{:?}", after.events);
            assert_eq!(after.events[0].event_type, ServerEventType::REMOVE);
            assert_eq!(after.events[0].key, "k");
            assert!(after.events[0].record.is_none());
            assert_eq!(
                after.updates,
                vec![(ChangeEventType::LEAVE, "k".to_string())]
            );
        }

        #[tokio::test]
        async fn an_expiry_removal_takes_no_client_op_token() {
            let rig = rig();
            let stamp = ts(wall(), 1);
            rig.put("m", "k", Some("v".into()), &stamp, Some(DAY)).await;
            rig.clock.set(expired_now());
            let before = rig.svc.op_marks_seen();

            rig.expire("m", "k", lww(&stamp)).await;

            assert_eq!(rig.stored("m", "k").await, None, "precondition: removed");
            assert_eq!(rig.svc.op_marks_seen(), before, "the removal is not seen");
        }

        #[tokio::test]
        async fn expire_journals_delete_with_reason_expired() {
            let rig = rig();
            let stamp = ts(wall(), 1);
            rig.put("m", "k", Some("v".into()), &stamp, Some(DAY)).await;
            rig.or_add("m", "o", "t-exp", &stamp, Some(DAY)).await;
            rig.clock.set(expired_now());

            rig.expire("m", "k", lww(&stamp)).await;
            rig.expire("m", "o", ExpiryExpectation::Or).await;

            let reason = Some(std::collections::HashMap::from([(
                "reason".to_string(),
                rmpv::Value::from("expired"),
            )]));
            for key in ["k", "o"] {
                let events = rig.journal_of(key);
                assert_eq!(events.len(), 2, "{key}: the write and the expiry");
                assert_eq!(events[0].event_type, JournalEventType::PUT, "{key}");
                assert_eq!(events[0].metadata, None, "{key}: a client write");
                assert_eq!(events[1].event_type, JournalEventType::DELETE, "{key}");
                assert_eq!(events[1].metadata, reason, "{key}");
            }
        }

        /// Each journal DELETE of an expiry carries its own stamp from the
        /// server clock, never the zero stamp.
        #[tokio::test]
        async fn expire_journal_stamp_is_server_minted() {
            let rig = rig();
            let stamp = ts(wall(), 1);
            rig.put("m", "k", Some("v".into()), &stamp, Some(DAY)).await;
            rig.or_add("m", "o", "t1", &stamp, Some(DAY)).await;
            rig.or_add("m", "o", "t2", &stamp, Some(DAY)).await;
            rig.clock.set(expired_now());

            rig.expire("m", "k", lww(&stamp)).await;
            rig.expire("m", "o", ExpiryExpectation::Or).await;

            let deletes: Vec<JournalEventData> = ["k", "o"]
                .iter()
                .flat_map(|key| rig.journal_of(key))
                .filter(|e| e.event_type == JournalEventType::DELETE)
                .collect();
            assert_eq!(deletes.len(), 3, "{deletes:?}");
            for event in &deletes {
                assert!(event.timestamp.millis > 0, "{event:?}");
                assert_eq!(event.timestamp.node_id, "test-node", "{event:?}");
                assert_eq!(event.node_id, "test-node", "{event:?}");
            }
            let mut stamps: Vec<&Timestamp> = deletes.iter().map(|e| &e.timestamp).collect();
            stamps.dedup();
            assert_eq!(stamps.len(), 3, "one stamp per event: {deletes:?}");
        }

        /// AC8 in process, LWW: the expiry takes the Merkle leaf, the index
        /// entry and the redb row away with the record.
        #[tokio::test]
        async fn expire_removes_merkle_leaf_index_entry_and_row() {
            let rig = rig();
            let registry = rig.index.register_map("m");
            registry.add_hash_index("name");
            let stamp = ts(wall(), 1);
            let value = make_rmpv_map(vec![("name", rmpv::Value::from("alice"))]);
            rig.put("m", "k", Some(value), &stamp, Some(DAY)).await;
            let lookup = || {
                registry
                    .get_index("name")
                    .expect("the hash index")
                    .lookup_eq(&rmpv::Value::from("alice"))
            };
            assert!(lookup().contains("k"), "precondition: indexed");
            assert_ne!(rig.merkle.aggregate_lww_root_hash("m"), 0, "precondition");
            assert!(rig.data_store.load("m", "k").await.unwrap().is_some());
            rig.clock.set(expired_now());

            rig.expire("m", "k", lww(&stamp)).await;

            assert!(lookup().is_empty(), "the index entry is removed");
            assert_eq!(rig.merkle.aggregate_lww_root_hash("m"), 0, "no Merkle leaf");
            assert_eq!(rig.data_store.load("m", "k").await.unwrap(), None, "no row");
        }

        /// AC8 in process, OR: the expired tag is a tombstone in the slot, the
        /// Merkle leaf is the leaf of that slot, and the row holds it too.
        #[tokio::test]
        async fn expire_tombstones_or_tag_in_merkle_leaf_and_row() {
            let rig = rig();
            let stamp = ts(wall(), 1);
            rig.or_add("m", "k", "t-exp", &stamp, Some(DAY)).await;
            rig.or_add("m", "k", "t-live", &stamp, None).await;
            let before = rig.merkle.aggregate_ormap_root_hash("m");
            rig.clock.set(expired_now());

            rig.expire("m", "k", ExpiryExpectation::Or).await;

            let slot = rig.stored("m", "k").await.expect("the slot");
            let expected = MerkleSyncManager::default();
            let (_, leaf) = crate::storage::map_data_store::merkle_leaf_hash("k", &slot)
                .expect("the slot has a leaf");
            expected.update_ormap("m", hash_to_partition("k"), "k", leaf);
            assert_ne!(rig.merkle.aggregate_ormap_root_hash("m"), before);
            assert_eq!(
                rig.merkle.aggregate_ormap_root_hash("m"),
                expected.aggregate_ormap_root_hash("m"),
                "the leaf is the tombstoned slot's"
            );
            match rig.data_store.load("m", "k").await.unwrap() {
                Some(RecordValue::OrMap {
                    records,
                    tombstones,
                }) => {
                    assert_eq!(tombstones, strings(&["t-exp"]));
                    let tags: Vec<String> = records.into_iter().map(|e| e.tag).collect();
                    assert_eq!(tags, strings(&["t-live"]));
                }
                other => panic!("the row holds the tombstoned slot, got {other:?}"),
            }
        }

        /// An LWW tombstone with a TTL (a PUT of no value) is removed like any
        /// expired LWW record, once: one REMOVE, one journal DELETE, no row and
        /// no leaf afterwards; a second expire finds nothing and emits nothing.
        #[test]
        fn expire_removes_expired_lww_tombstone_once() {
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let mut rx = rig.listen("m");
                let stamp = ts(wall(), 1);
                rig.put("m", "k", None, &stamp, Some(DAY)).await;
                assert!(
                    matches!(
                        rig.stored("m", "k").await,
                        Some(RecordValue::Lww {
                            value: Value::Null,
                            ttl_ms: Some(_),
                            ..
                        })
                    ),
                    "precondition: a tombstone with a TTL"
                );
                drain(&rig.query_registry, &mut rx).await;
                let journaled = rig.journal_of("k").len();
                rig.clock.set(expired_now());

                rig.expire("m", "k", lww(&stamp)).await;
                let first = drain(&rig.query_registry, &mut rx).await;
                assert_eq!(first.events.len(), 1, "{:?}", first.events);
                assert_eq!(first.events[0].event_type, ServerEventType::REMOVE);
                assert_eq!(rig.journal_of("k").len(), journaled + 1);
                assert_eq!(rig.data_store.load("m", "k").await.unwrap(), None);
                assert_eq!(rig.merkle.aggregate_lww_root_hash("m"), 0);

                rig.expire("m", "k", lww(&stamp)).await;
                assert!(
                    drain(&rig.query_registry, &mut rx).await.events.is_empty(),
                    "nothing the second time"
                );
                assert_eq!(rig.journal_of("k").len(), journaled + 1);
            });
            assert_eq!(removed(&rendered, "lww_record"), Some(1), "{rendered}");
            assert_eq!(skipped(&rendered, "absent"), Some(1), "{rendered}");
        }

        /// A tenant dropped after the sweep collected its record and before the
        /// expire runs: the map is neither resident nor stored, so the expire
        /// skips `absent` and creates nothing.
        #[test]
        fn expire_after_tenant_drop_does_not_recreate_map() {
            const MAP: &str = "acme.docs";
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let stamp = ts(wall(), 1);
                let value = RecordValue::Lww {
                    value: Value::String("v".into()),
                    timestamp: stamp.clone(),
                    ttl_ms: Some(DAY),
                };
                rig.data_store
                    .add(MAP, "k", &value, 0)
                    .await
                    .expect("seed the record");
                assert!(rig
                    .data_store
                    .list_maps()
                    .await
                    .unwrap()
                    .contains(&MAP.to_string()));
                assert!(
                    matches!(
                        rig.data_store.drop_tenant("acme").await.expect("drop"),
                        DropOutcome::Done { ref dropped, .. } if dropped == &strings(&[MAP])
                    ),
                    "precondition: the tenant's map is dropped"
                );
                rig.clock.set(expired_now());

                let resp = rig.expire(MAP, "k", lww(&stamp)).await;

                assert!(matches!(resp, OperationResponse::Empty), "{resp:?}");
                assert!(!rig.factory.map_names().contains(&MAP.to_string()));
                assert!(!rig
                    .data_store
                    .list_maps()
                    .await
                    .unwrap()
                    .contains(&MAP.to_string()));
                assert_eq!(rig.data_store.load(MAP, "k").await.unwrap(), None);
            });
            assert_eq!(skipped(&rendered, "absent"), Some(1), "{rendered}");
        }

        /// A tenant drop that finishes while the expire waits for the key's
        /// writer: the absence check runs again under the writer, so the
        /// expire still skips `absent` and creates nothing.
        #[test]
        fn expire_parked_before_acquire_skips_absent_after_tenant_drop() {
            const MAP: &str = "acme.docs";
            let ((), rendered) = counted(|| async {
                let rig = rig();
                let stamp = ts(wall(), 1);
                let value = RecordValue::Lww {
                    value: Value::String("v".into()),
                    timestamp: stamp.clone(),
                    ttl_ms: Some(DAY),
                };
                rig.data_store
                    .add(MAP, "k", &value, 0)
                    .await
                    .expect("seed the record");
                rig.clock.set(expired_now());

                let mut park = rig.svc.test_park_before_acquire(MAP, "k");
                let svc = rig.svc.clone();
                let expire = tokio::spawn(svc.oneshot(expire_record_op(MAP, "k", lww(&stamp))));
                park.wait_parked().await;
                assert!(
                    matches!(
                        rig.data_store.drop_tenant("acme").await.expect("drop"),
                        DropOutcome::Done { ref dropped, .. } if dropped == &strings(&[MAP])
                    ),
                    "precondition: the tenant's map is dropped"
                );
                park.release();
                expire.await.expect("join").expect("the expire is handled");

                assert!(!rig.factory.map_names().contains(&MAP.to_string()));
                assert!(!rig
                    .data_store
                    .list_maps()
                    .await
                    .unwrap()
                    .contains(&MAP.to_string()));
            });
            assert_eq!(skipped(&rendered, "absent"), Some(1), "{rendered}");
        }

        /// The removals of one key are admitted to the fan-out lane together:
        /// one entry below the lane's bound, all three expired tags of `k` go;
        /// at the bound, none of `k2`'s does, and the expire is refused as
        /// `Overloaded`, which the sweep keeps and backs off on.
        #[tokio::test]
        async fn expire_admits_every_removal_of_a_key_at_once() {
            let rig = rig();
            let _rx = rig.listen("m");
            let lanes = rig.query_registry.fanout_lanes();
            let mates = lanes.keys_on_lane_of("m", "k", 2);
            let stamp = ts(wall(), 1);
            for key in ["k", mates[0].as_str()] {
                for tag in ["t1", "t2", "t3"] {
                    rig.or_add("m", key, tag, &stamp, Some(DAY)).await;
                }
            }
            rig.query_registry.fence_lanes().await;
            rig.clock.set(expired_now());
            let lane = lanes.lane_of("m", "k");
            lanes.set_entries_bound(2);
            rig.query_registry.park_fanout_lanes();
            rig.put("m", &mates[1], Some("v".into()), &stamp, None)
                .await;
            assert_eq!(lanes.entries(lane), 1, "one entry below the bound");

            let resp = rig.expire("m", "k", ExpiryExpectation::Or).await;
            assert!(matches!(resp, OperationResponse::Empty), "{resp:?}");
            assert!(
                rig.or_tags("m", "k").await.0.is_empty(),
                "every expired tag is removed"
            );
            assert_eq!(lanes.entries(lane), 4, "the three removals are enqueued");

            let refused = rig
                .svc
                .clone()
                .oneshot(expire_record_op("m", &mates[0], ExpiryExpectation::Or))
                .await;
            assert!(
                matches!(refused, Err(OperationError::Overloaded)),
                "{refused:?}"
            );
            assert_eq!(
                rig.or_tags("m", &mates[0]).await.0,
                strings(&["t1", "t2", "t3"]),
                "no tag is removed"
            );
            rig.query_registry.release_fanout_lanes();
            rig.query_registry.fence_lanes().await;
        }

        /// A write's lane entry carries a confirm — its connection and its ack
        /// stamp — exactly when its OP_ACK carries a stamp and it came over a
        /// connection (TG-LIVE-008): a PUT with a record (the stored stamp)
        /// and a REMOVE with an id (the minted stamp) do; an id-less REMOVE, an
        /// OR op with an id, a PUT without a record, a trusted (verbatim) write,
        /// an expiry removal and an HTTP `/sync` write do not.
        #[tokio::test]
        #[allow(clippy::too_many_lines)]
        async fn the_lane_carries_the_confirm_of_a_stamped_client_write() {
            let rig = rig();
            let _rx = rig.listen("m");
            let config = crate::network::config::ConnectionConfig::default();
            let (writer, _writer_rx) = rig.conn_registry.register(ConnectionKind::Client, &config);
            let lanes = rig.query_registry.fanout_lanes();
            let stamp = ts(wall(), 1);
            let record = || {
                Some(Some(topgun_core::LWWRecord {
                    value: Some(rmpv::Value::from("v")),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                }))
            };
            let op = |id: Option<&str>, key: &str| ClientOp {
                id: id.map(str::to_string),
                map_name: "m".to_string(),
                key: key.to_string(),
                ..Default::default()
            };
            let send = |mut ctx: OperationContext, op: ClientOp| {
                ctx.partition_id = Some(hash_to_partition(&op.key));
                let svc = Arc::clone(&rig.svc);
                async move {
                    let answered = svc
                        .oneshot(Operation::ClientOp {
                            ctx,
                            payload: ClientOpMessage { payload: op },
                        })
                        .await
                        .expect("applied");
                    match answered {
                        OperationResponse::Message(msg) => match *msg {
                            Message::OpAck(ack) => ack.payload.stamps,
                            other => panic!("expected OpAck, got {other:?}"),
                        },
                        other => panic!("expected OpAck, got {other:?}"),
                    }
                }
            };
            let client = || {
                let mut ctx = make_ctx();
                ctx.connection_id = Some(writer.id);
                ctx
            };
            let at = |entry: &OpStamp| Timestamp {
                millis: entry.millis,
                counter: entry.counter,
                node_id: entry.node_id.clone(),
            };

            rig.query_registry.park_fanout_lanes();
            send(
                client(),
                ClientOp {
                    record: record(),
                    ..op(Some("p"), "p")
                },
            )
            .await;
            let stored_p = match rig.stored("m", "p").await {
                Some(RecordValue::Lww { timestamp, .. }) => timestamp,
                other => panic!("p is stored: {other:?}"),
            };
            assert_eq!(
                lanes.queued_confirms("m", "p"),
                [Some((writer.id, stored_p))],
                "a PUT with a record confirms under its stored stamp"
            );

            send(
                client(),
                ClientOp {
                    record: record(),
                    ..op(Some("r1"), "r")
                },
            )
            .await;
            let acked = send(
                client(),
                ClientOp {
                    record: Some(None),
                    ..op(Some("r2"), "r")
                },
            )
            .await
            .expect("the REMOVE's stamp");
            let confirms = lanes.queued_confirms("m", "r");
            assert_eq!(confirms.len(), 2, "{confirms:?}");
            assert_eq!(
                confirms[1],
                Some((writer.id, at(&acked[0]))),
                "a REMOVE with an id confirms under its ack stamp"
            );

            send(
                client(),
                ClientOp {
                    record: record(),
                    ..op(Some("n1"), "n")
                },
            )
            .await;
            send(
                client(),
                ClientOp {
                    record: Some(None),
                    ..op(None, "n")
                },
            )
            .await;
            let confirms = lanes.queued_confirms("m", "n");
            assert_eq!(confirms.len(), 2, "{confirms:?}");
            assert_eq!(confirms[1], None, "an id-less REMOVE confirms nothing");

            let or_record = topgun_core::ORMapRecord {
                value: rmpv::Value::from("v"),
                timestamp: make_timestamp(),
                tag: "t".to_string(),
                ttl_ms: None,
            };
            send(
                client(),
                ClientOp {
                    or_record: Some(Some(or_record)),
                    ..op(Some("o"), "o")
                },
            )
            .await;
            assert_eq!(
                lanes.queued_confirms("m", "o"),
                [None],
                "an OR op confirms nothing"
            );

            send(client(), op(Some("e"), "e")).await;
            assert!(
                lanes.queued_confirms("m", "e").iter().all(Option::is_none),
                "a PUT without a record confirms nothing"
            );

            send(
                make_http_ctx_for_key("h"),
                ClientOp {
                    record: record(),
                    ..op(Some("h1"), "h")
                },
            )
            .await;
            send(
                make_http_ctx_for_key("h"),
                ClientOp {
                    record: Some(None),
                    ..op(Some("h2"), "h")
                },
            )
            .await;
            assert_eq!(
                lanes.queued_confirms("m", "h"),
                [None, None],
                "an HTTP /sync write has no connection to confirm to"
            );

            rig.put("m", "x", Some("v".into()), &stamp, Some(DAY)).await;
            rig.clock.set(expired_now());
            rig.expire("m", "x", lww(&stamp)).await;
            assert_eq!(rig.stored("m", "x").await, None, "precondition: expired");
            assert_eq!(
                lanes.queued_confirms("m", "x"),
                [None, None],
                "a trusted write and an expiry removal confirm nothing"
            );

            rig.query_registry.release_fanout_lanes();
            rig.query_registry.fence_lanes().await;
        }
    }

    // -----------------------------------------------------------------------
    // The fan-out lane (TG-FAN-001)
    // -----------------------------------------------------------------------

    mod fanout {
        use std::collections::BTreeMap;
        use std::time::Duration;

        use super::*;
        use crate::network::connection::OutboundMessage;
        use crate::service::domain::fanout_lane::{FanoutLanes, RefusalBound, KEY_PENDING_BOUND};
        use crate::service::operation::CallerOrigin;

        type Rx = tokio::sync::mpsc::Receiver<OutboundMessage>;

        struct Rig {
            svc: Arc<CrdtService>,
            factory: Arc<RecordStoreFactory>,
            conns: Arc<ConnectionRegistry>,
            registry: Arc<QueryRegistry>,
            journal: Arc<JournalStore>,
        }

        fn rig_over(data_store: Arc<dyn MapDataStore>) -> Rig {
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                data_store,
                Vec::new(),
            ));
            let conns = Arc::new(ConnectionRegistry::new());
            let registry = Arc::new(QueryRegistry::new());
            let journal = Arc::new(JournalStore::new(10_000));
            let svc = Arc::new(
                CrdtService::new(
                    Arc::clone(&factory),
                    Arc::clone(&conns),
                    make_validator(),
                    Arc::clone(&registry),
                    Arc::new(SchemaService::new()),
                )
                .with_journal(Arc::clone(&journal)),
            );
            Rig {
                svc,
                factory,
                conns,
                registry,
                journal,
            }
        }

        fn rig() -> Rig {
            rig_over(Arc::new(NullDataStore))
        }

        /// An LWW put of `key` = `n`, from `origin` (a trusted origin keeps the
        /// stamp; `Anonymous` gets a server stamp).
        fn put_op(map: &str, key: &str, n: i64, origin: CallerOrigin) -> Operation {
            let mut ctx = make_ctx_for_key(key);
            ctx.caller_origin = origin;
            Operation::ClientOp {
                ctx,
                payload: topgun_core::messages::ClientOpMessage {
                    payload: topgun_core::messages::base::ClientOp {
                        map_name: map.to_string(),
                        key: key.to_string(),
                        record: Some(Some(topgun_core::LWWRecord {
                            value: Some(rmpv::Value::from(n)),
                            timestamp: make_timestamp(),
                            ttl_ms: None,
                        })),
                        ..Default::default()
                    },
                },
            }
        }

        impl Rig {
            fn lanes(&self) -> &FanoutLanes {
                self.registry.fanout_lanes()
            }

            /// A client connection holding a query over every value of `map`,
            /// as query id `q-{map}`.
            fn listen(&self, map: &str) -> (ConnectionId, Rx) {
                let config = crate::network::config::ConnectionConfig::default();
                let (handle, rx) = self.conns.register(ConnectionKind::Client, &config);
                self.registry.register(QuerySubscription {
                    query_id: format!("q-{map}"),
                    connection_id: handle.id,
                    map_name: map.to_string(),
                    query: Query::default(),
                    live_window: Arc::new(crate::query::window::LiveWindow::new(vec![], None)),
                    fields: None,
                    delta_buffer: Arc::new(DeltaBuffer::new(64)),
                });
                (handle.id, rx)
            }

            async fn put(&self, map: &str, key: &str, n: i64) -> Result<(), OperationError> {
                self.svc
                    .clone()
                    .oneshot(put_op(map, key, n, CallerOrigin::Client))
                    .await
                    .map(|_| ())
            }

            async fn value(&self, map: &str, key: &str) -> Option<RecordValue> {
                self.factory
                    .get_or_create(map, hash_to_partition(key))
                    .get(key, false)
                    .await
                    .expect("read")
                    .map(|r| r.value)
            }

            fn journal_len(&self) -> usize {
                self.journal.read(0, 10_000, None, None).0.len()
            }
        }

        /// The SERVER_EVENTs on `rx`, and the `(key, value)` of its
        /// QUERY_UPDATEs, once the lanes have delivered every earlier write.
        async fn received(
            registry: &QueryRegistry,
            rx: &mut Rx,
        ) -> (Vec<ServerEventPayload>, Vec<(String, rmpv::Value)>) {
            registry.fence_lanes().await;
            let (mut events, mut updates) = (Vec::new(), Vec::new());
            while let Ok(frame) = rx.try_recv() {
                let Some(bytes) = frame.payload() else {
                    continue;
                };
                match rmp_serde::from_slice::<Message>(bytes) {
                    Ok(Message::ServerEvent { payload }) => events.push(payload),
                    Ok(Message::QueryUpdate { payload }) => {
                        updates.push((payload.key, payload.value));
                    }
                    _ => {}
                }
            }
            (events, updates)
        }

        /// Every file under `dir` with its bytes.
        fn files(dir: &std::path::Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
            let mut out = BTreeMap::new();
            let mut stack = vec![dir.to_path_buf()];
            while let Some(path) = stack.pop() {
                for entry in std::fs::read_dir(&path).expect("read_dir") {
                    let path = entry.expect("entry").path();
                    if path.is_dir() {
                        stack.push(path);
                    } else {
                        let bytes = std::fs::read(&path).expect("read");
                        out.insert(path, bytes);
                    }
                }
            }
            out
        }

        /// A write the lane refuses is refused before it changes anything: the
        /// store, the WAL directory and the journal are as they were, and the
        /// error is the transient `Overloaded`, sent to the client as 429.
        #[tokio::test]
        async fn a_write_refused_by_the_lane_leaves_store_wal_and_journal_unchanged() {
            use crate::storage::datastores::{
                WalBootstrap, WriteBehindConfig, WriteBehindDataStore,
            };
            use crate::storage::wal::{Wal, WalFsyncPolicy, WalWriter};

            let wal_dir = tempfile::tempdir().expect("tempdir");
            let inner: Arc<dyn MapDataStore> = Arc::new(
                crate::storage::map_data_store::WatermarkKeeping::new(NullDataStore),
            );
            let wal = WalWriter::open_over_store(
                wal_dir.path().to_path_buf(),
                WalFsyncPolicy::PerOp,
                Arc::clone(&inner),
            )
            .expect("wal");
            let store = WriteBehindDataStore::new_with_wal(
                inner,
                WriteBehindConfig {
                    write_delay_ms: 60_000,
                    flush_interval_ms: 60_000,
                    shutdown_timeout_ms: 5_000,
                    ..WriteBehindConfig::default()
                },
                Some(WalBootstrap {
                    wal: Arc::clone(&wal) as Arc<dyn Wal>,
                    sequence_start: 1,
                }),
            );
            let rig = rig_over(Arc::clone(&store) as Arc<dyn MapDataStore>);
            let (_s, _rx) = rig.listen("m");
            rig.put("m", "k", 1)
                .await
                .expect("the first write is admitted");
            rig.registry.fence_lanes().await;
            rig.lanes().set_entries_bound(1);
            rig.registry.park_fanout_lanes();
            let mate = rig.lanes().keys_on_lane_of("m", "k", 1).remove(0);
            rig.put("m", &mate, 1)
                .await
                .expect("admitted below the bound");
            let lane = rig.lanes().lane_of("m", "k");
            assert_eq!(rig.lanes().entries(lane), 1, "the lane is at its bound");

            let before = (
                rig.value("m", "k").await,
                files(wal_dir.path()),
                rig.journal_len(),
            );
            let refused = rig.put("m", "k", 2).await;
            assert!(
                matches!(refused, Err(OperationError::Overloaded)),
                "{refused:?}"
            );
            assert_eq!(OperationError::Overloaded.wire_code(), 429);
            assert_eq!(rig.lanes().refusals(lane, RefusalBound::Entries), 1);
            let after = (
                rig.value("m", "k").await,
                files(wal_dir.path()),
                rig.journal_len(),
            );
            assert_eq!(after, before, "the refused write changed nothing");
            assert_eq!(rig.lanes().outstanding(lane), 1, "it took no ticket");
            rig.registry.release_fanout_lanes();
            rig.registry.fence_lanes().await;
        }

        /// Key `k` at its per-key bound is refused also after its map's last
        /// subscription is gone, while another key on its lane is admitted.
        #[tokio::test]
        async fn a_key_at_its_bound_is_refused_after_the_last_unsubscribe() {
            let rig = rig();
            let (s, _rx) = rig.listen("m");
            rig.registry.park_fanout_lanes();
            for n in 0..i64::from(KEY_PENDING_BOUND) {
                rig.put("m", "k", n).await.expect("below the key bound");
            }
            assert_eq!(rig.lanes().pending("m", "k"), KEY_PENDING_BOUND);
            assert!(
                rig.registry.unregister(s, "q-m"),
                "the last subscription goes"
            );

            let stored = rig.value("m", "k").await;
            let refused = rig.put("m", "k", -1).await;
            assert!(
                matches!(refused, Err(OperationError::Overloaded)),
                "{refused:?}"
            );
            let lane = rig.lanes().lane_of("m", "k");
            assert_eq!(rig.lanes().refusals(lane, RefusalBound::Key), 1);
            assert_eq!(rig.value("m", "k").await, stored, "the store is unchanged");
            let mate = rig.lanes().keys_on_lane_of("m", "k", 1).remove(0);
            rig.put("m", &mate, 0)
                .await
                .expect("another key of the lane is admitted");
            rig.registry.release_fanout_lanes();
            rig.registry.fence_lanes().await;
            assert_eq!(rig.lanes().pending("m", "k"), 0);
        }

        /// With `k` pending on a lane at its entries bound, a write of `k` is
        /// refused also after the map's last subscription is gone; a key of the
        /// map with nothing pending on that lane is admitted.
        #[tokio::test]
        async fn the_lane_bounds_hold_for_a_pending_key_after_the_last_unsubscribe() {
            let rig = rig();
            let (s, _rx) = rig.listen("m");
            rig.lanes().set_entries_bound(4);
            rig.registry.park_fanout_lanes();
            let mates = rig.lanes().keys_on_lane_of("m", "k", 4);
            rig.put("m", "k", 1).await.expect("admitted");
            for mate in &mates[..3] {
                rig.put("m", mate, 1).await.expect("admitted");
            }
            let lane = rig.lanes().lane_of("m", "k");
            assert_eq!(rig.lanes().entries(lane), 4, "the lane is at its bound");
            assert!(
                rig.registry.unregister(s, "q-m"),
                "the last subscription goes"
            );

            let stored = rig.value("m", "k").await;
            let refused = rig.put("m", "k", 2).await;
            assert!(
                matches!(refused, Err(OperationError::Overloaded)),
                "{refused:?}"
            );
            assert_eq!(rig.lanes().refusals(lane, RefusalBound::Entries), 1);
            assert_eq!(rig.value("m", "k").await, stored, "the store is unchanged");
            rig.put("m", &mates[3], 1)
                .await
                .expect("a key with nothing pending is admitted");
            rig.registry.release_fanout_lanes();
            rig.registry.fence_lanes().await;
        }

        /// A delivery that panics is contained: its ticket and counts are given
        /// back, the map's query holders lose an owed event (`fanout_failed`),
        /// and the lane delivers its next entry.
        #[tokio::test]
        async fn a_panicking_entry_is_contained_and_the_lane_goes_on() {
            let rig = rig();
            let (s, _rx) = rig.listen("m");
            rig.lanes().panic_on("m", "k");
            rig.put("m", "k", 1).await.expect("the write is applied");
            tokio::time::timeout(Duration::from_secs(2), rig.registry.fence_lanes())
                .await
                .expect("the fence resolves after a panicking entry");
            let lane = rig.lanes().lane_of("m", "k");
            assert_eq!(rig.lanes().panics(lane), 1);
            assert_eq!(rig.lanes().pending("m", "k"), 0);
            assert_eq!(rig.lanes().entries(lane), 0);
            assert!(
                rig.conns.get(s).expect("s").owed_closed(),
                "the map's query holder is disconnected"
            );

            let (_s2, mut rx2) = rig.listen("m");
            rig.put("m", "k", 2)
                .await
                .expect("the next write is applied");
            let next =
                tokio::time::timeout(Duration::from_secs(2), received(&rig.registry, &mut rx2))
                    .await
                    .expect("the next entry is delivered");
            assert_eq!(
                next.0.len(),
                1,
                "the entry after the panic is delivered: {next:?}"
            );
        }

        /// The consumers hold the registry only by `Weak`: dropping it ends
        /// every one of them.
        #[tokio::test(flavor = "multi_thread")]
        async fn the_lane_threads_end_once_the_registry_is_dropped() {
            let rig = rig();
            let (_s, _rx) = rig.listen("m");
            rig.put("m", "k", 1).await.expect("enqueued");
            let watch = rig.lanes().thread_watch();
            assert_eq!(watch.live(), rig.lanes().lane_count(), "the consumers run");
            drop(rig);
            let live =
                tokio::task::spawn_blocking(move || watch.wait_exited(Duration::from_secs(1)))
                    .await
                    .expect("join");
            assert_eq!(live, 0, "every consumer ended within 1 s");
        }

        /// For one key, the frames every subscriber receives are in the order
        /// the writes were applied: concurrent writers on up to eight keys, the
        /// lanes parked and released at random points, and one writer stopped
        /// right after it released the key's writer while another writes the
        /// same key.
        #[allow(clippy::needless_pass_by_value)]
        fn per_key_order(ops: Vec<(usize, usize)>, parks: Vec<bool>, preempted: usize) {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .expect("runtime");
            rt.block_on(async move {
                let rig = Arc::new(rig());
                let (_s, mut rx) = rig.listen("m");
                let put = |rig: Arc<Rig>, key: String, n: i64| async move {
                    rig.svc
                        .clone()
                        .oneshot(put_op("m", &key, n, CallerOrigin::Anonymous))
                        .await
                        .expect("applied");
                };
                let mut writes: HashMap<String, usize> = HashMap::new();
                let mut n = 0i64;

                // One writer stops after its release while another writes the key.
                let key = format!("k{preempted}");
                let mut park = rig.svc.test_park_after_release("m", &key);
                let first = tokio::spawn(put(Arc::clone(&rig), key.clone(), n));
                park.wait_parked().await;
                put(Arc::clone(&rig), key.clone(), n + 1).await;
                park.release();
                first.await.expect("join");
                n += 2;
                *writes.entry(key).or_default() += 2;

                let mut per_writer: BTreeMap<usize, Vec<(String, i64)>> = BTreeMap::new();
                for (writer, key) in ops {
                    let key = format!("k{key}");
                    *writes.entry(key.clone()).or_default() += 1;
                    per_writer.entry(writer).or_default().push((key, n));
                    n += 1;
                }
                let tasks: Vec<_> = per_writer
                    .into_values()
                    .map(|ops| {
                        let rig = Arc::clone(&rig);
                        tokio::spawn(async move {
                            for (key, n) in ops {
                                put(Arc::clone(&rig), key, n).await;
                                tokio::task::yield_now().await;
                            }
                        })
                    })
                    .collect();
                for park in parks {
                    if park {
                        rig.registry.park_fanout_lanes();
                    } else {
                        rig.registry.release_fanout_lanes();
                    }
                    tokio::task::yield_now().await;
                }
                for task in tasks {
                    task.await.expect("join");
                }
                rig.registry.release_fanout_lanes();

                let (events, updates) = received(&rig.registry, &mut rx).await;
                let mut stamps: HashMap<String, Vec<Timestamp>> = HashMap::new();
                let mut event_values: HashMap<String, Vec<rmpv::Value>> = HashMap::new();
                for event in events {
                    let record = event.record.expect("a PUT carries its record");
                    stamps
                        .entry(event.key.clone())
                        .or_default()
                        .push(record.timestamp);
                    event_values
                        .entry(event.key)
                        .or_default()
                        .push(record.value.expect("a value"));
                }
                let mut update_values: HashMap<String, Vec<rmpv::Value>> = HashMap::new();
                for (key, value) in updates {
                    update_values.entry(key).or_default().push(value);
                }
                for (key, count) in &writes {
                    let key_stamps = stamps.get(key).cloned().unwrap_or_default();
                    assert_eq!(
                        key_stamps.len(),
                        *count,
                        "every write of {key} is delivered"
                    );
                    assert!(
                        key_stamps.windows(2).all(|w| w[0] < w[1]),
                        "the SERVER_EVENTs of {key} are in apply order: {key_stamps:?}"
                    );
                    assert_eq!(
                        update_values.get(key),
                        event_values.get(key),
                        "the QUERY_UPDATEs of {key} follow the same order"
                    );
                }
            });
        }

        proptest! {
            #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
            #[test]
            fn a_keys_frames_arrive_in_apply_order(
                ops in prop::collection::vec((0usize..4, 0usize..8), 8..48),
                parks in prop::collection::vec(any::<bool>(), 4..32),
                preempted in 0usize..8,
            ) {
                per_key_order(ops, parks, preempted);
            }
        }
    }

    // -----------------------------------------------------------------------
    // A client OR add keeps its tag (TG-OR-009): one add is one entry under
    // the tag the client holds, a replay changes nothing, and a tag the slot
    // holds with another value is never replaced.
    // -----------------------------------------------------------------------
    mod client_or_tag {
        use super::*;
        use crate::network::connection::OutboundMessage;
        use topgun_core::messages::sync::OpBatchPayload;

        const MAP: &str = "client-tags";
        /// The node id `make_validator` mints under.
        const SERVER_NODE: &str = "test-node";

        #[derive(Clone, Copy, Debug)]
        enum Via {
            Connection,
            Http,
            Anonymous,
        }

        /// The three client origins, each minting the stamp.
        const VIAS: [Via; 3] = [Via::Connection, Via::Http, Via::Anonymous];
        /// `false` sends a `CLIENT_OP`, `true` an `OP_BATCH` of one op.
        const FORMS: [bool; 2] = [false, true];

        /// A clock that never moves, so the stamps a service mints are known in
        /// advance: `{millis}:0:test-node`, then `{millis}:1:test-node`, ...
        struct PinnedClock(u64);

        impl topgun_core::ClockSource for PinnedClock {
            fn now(&self) -> u64 {
                self.0
            }
        }

        struct Rig {
            svc: Arc<CrdtService>,
            factory: Arc<RecordStoreFactory>,
            query_registry: Arc<QueryRegistry>,
            journal: Arc<JournalStore>,
            /// Two authenticated client connections that subscribe to nothing.
            writers: [ConnectionId; 2],
            /// A connection subscribed to `MAP`, which receives every event.
            listener: tokio::sync::mpsc::Receiver<OutboundMessage>,
        }

        /// A service with a journal, two writer connections and one listener.
        /// `pinned_millis` pins the clock the service mints stamps from.
        async fn rig(pinned_millis: Option<u64>) -> Rig {
            let factory = make_factory();
            let conn_registry = Arc::new(ConnectionRegistry::new());
            let query_registry = Arc::new(QueryRegistry::new());
            let journal = Arc::new(JournalStore::new(10_000));
            let validator = match pinned_millis {
                None => make_validator(),
                Some(millis) => Arc::new(WriteAdmission::new(
                    Arc::new(SecurityConfig::default()),
                    Arc::new(Mutex::new(HLC::new(
                        SERVER_NODE.to_string(),
                        Box::new(PinnedClock(millis)),
                    ))),
                )),
            };
            let svc = Arc::new(
                CrdtService::new(
                    Arc::clone(&factory),
                    Arc::clone(&conn_registry),
                    validator,
                    Arc::clone(&query_registry),
                    Arc::new(SchemaService::new()),
                )
                .with_journal(Arc::clone(&journal)),
            );
            let listener = subscribe_listener(&conn_registry, &query_registry, MAP);
            let mut writers = Vec::new();
            for _ in 0..2 {
                let (handle, _rx) = conn_registry.register(
                    ConnectionKind::Client,
                    &crate::network::config::ConnectionConfig::default(),
                );
                handle.metadata.write().await.authenticated = true;
                writers.push(handle.id);
            }
            Rig {
                svc,
                factory,
                query_registry,
                journal,
                writers: [writers[0], writers[1]],
                listener,
            }
        }

        fn or_add(
            key: &str,
            tag: &str,
            value: rmpv::Value,
            timestamp: Timestamp,
            ttl_ms: Option<u64>,
        ) -> ClientOp {
            ClientOp {
                id: Some(format!("add-{key}")),
                map_name: MAP.to_string(),
                key: key.to_string(),
                or_record: Some(Some(topgun_core::ORMapRecord {
                    value,
                    timestamp,
                    tag: tag.to_string(),
                    ttl_ms,
                })),
                ..Default::default()
            }
        }

        fn or_remove(key: &str, tag: &str) -> ClientOp {
            ClientOp {
                id: Some(format!("rm-{key}")),
                map_name: MAP.to_string(),
                key: key.to_string(),
                or_tag: Some(Some(tag.to_string())),
                ..Default::default()
            }
        }

        /// A client stamp, distinct per `counter`.
        fn client_ts(counter: u32) -> Timestamp {
            Timestamp {
                millis: 1_700_000_000_000,
                counter,
                node_id: "client-a".to_string(),
            }
        }

        fn text(value: &str) -> rmpv::Value {
            rmpv::Value::String(value.into())
        }

        impl Rig {
            /// Sends `op` from the client origin `via` (writer `writer` when it
            /// is a connection) as a `CLIENT_OP` or an `OP_BATCH` of one op.
            async fn send(
                &self,
                via: Via,
                writer: usize,
                as_batch: bool,
                op: ClientOp,
            ) -> Result<OperationResponse, OperationError> {
                let ctx = match via {
                    Via::Connection => {
                        let mut ctx = make_ctx_for_key(&op.key);
                        ctx.connection_id = Some(self.writers[writer]);
                        ctx
                    }
                    Via::Http => make_http_ctx_for_key(&op.key),
                    Via::Anonymous => make_anon_http_ctx_for_key(&op.key),
                };
                let operation = if as_batch {
                    Operation::OpBatch {
                        ctx,
                        payload: OpBatchMessage {
                            payload: OpBatchPayload {
                                ops: vec![op],
                                ..Default::default()
                            },
                        },
                    }
                } else {
                    Operation::ClientOp {
                        ctx,
                        payload: ClientOpMessage { payload: op },
                    }
                };
                Arc::clone(&self.svc).oneshot(operation).await
            }

            /// Sends a trusted op: no connection, a plain client origin, so the
            /// stamp and the tag are kept as they arrive.
            async fn send_trusted(&self, op: ClientOp) {
                let ctx = make_ctx_for_key(&op.key);
                Arc::clone(&self.svc)
                    .oneshot(Operation::ClientOp {
                        ctx,
                        payload: ClientOpMessage { payload: op },
                    })
                    .await
                    .expect("a trusted op is applied");
            }

            /// The entries and tombstones `key`'s slot holds.
            async fn slot(&self, key: &str) -> (Vec<OrMapEntry>, Vec<String>) {
                let store = self.factory.get_or_create(MAP, hash_to_partition(key));
                match store.get(key, false).await.unwrap().map(|r| r.value) {
                    Some(RecordValue::OrMap {
                        records,
                        tombstones,
                    }) => (records, tombstones),
                    None => (Vec::new(), Vec::new()),
                    Some(other) => panic!("expected an OR slot, got {other:?}"),
                }
            }

            /// The `OR_ADD` events the listener received for `key` since the
            /// last call.
            async fn or_add_events(&mut self, key: &str) -> Vec<ServerEventPayload> {
                drain_server_events(&self.query_registry, &mut self.listener)
                    .await
                    .into_iter()
                    .filter(|event| event.event_type == ServerEventType::OR_ADD && event.key == key)
                    .collect()
            }

            /// The journal rows recorded for `key`.
            fn journal_rows(&self, key: &str) -> usize {
                self.journal
                    .read(0, 10_000, Some(MAP), None)
                    .0
                    .into_iter()
                    .filter(|event| event.key == key)
                    .count()
            }
        }

        fn is_minted(tag: &str) -> bool {
            tag.ends_with(&format!(":{SERVER_NODE}")) && or_tag_refusal(tag).is_none()
        }

        fn assert_no_failures(failures: &[String], checked: usize) {
            assert!(
                failures.is_empty(),
                "{} of {checked} sub-cases failed:\n  {}",
                failures.len(),
                failures.join("\n  ")
            );
        }

        /// Every client origin and both message forms store the add under the
        /// op's own tag, with the stamp the server minted in place of the
        /// client's, and the event carries that tag.
        #[tokio::test]
        async fn a_client_or_add_is_stored_under_its_own_tag() {
            let mut failures = Vec::new();
            let mut checked = 0;
            for via in VIAS {
                for as_batch in FORMS {
                    checked += 1;
                    let mut rig = rig(None).await;
                    let key = format!("own-{via:?}-{as_batch}");
                    let tag = "1700000000000:3:client-a";
                    let forged = Timestamp {
                        millis: u64::MAX,
                        counter: 3,
                        node_id: "client-a".to_string(),
                    };
                    let result = rig
                        .send(via, 0, as_batch, or_add(&key, tag, text("v"), forged, None))
                        .await;
                    let (live, tombstones) = rig.slot(&key).await;
                    let events = rig.or_add_events(&key).await;
                    let stored_ok = matches!(
                        live.as_slice(),
                        [entry] if entry.tag == tag
                            && entry.timestamp.node_id == SERVER_NODE
                            && entry.timestamp.millis != u64::MAX
                    );
                    let event_ok = matches!(
                        events.as_slice(),
                        [event] if event.or_tag.as_deref() == Some(tag)
                            && event.or_record.as_ref().is_some_and(|r| r.tag == tag)
                    );
                    if result.is_err() || !stored_ok || !tombstones.is_empty() || !event_ok {
                        failures.push(format!(
                            "{via:?} / batch={as_batch}: result {result:?}, live {:?}, \
                             tombstones {tombstones:?}, events {:?}; want one entry under {tag:?} \
                             with a server stamp, and one event carrying it",
                            live.iter()
                                .map(|e| (e.tag.clone(), e.timestamp.clone()))
                                .collect::<Vec<_>>(),
                            events.iter().map(|e| e.or_tag.clone()).collect::<Vec<_>>()
                        ));
                    }
                }
            }
            assert_no_failures(&failures, checked);
        }

        /// The same add delivered twice is one entry with the first delivery's
        /// stamp and TTL, one journal row and one event; both deliveries are
        /// acknowledged.
        #[tokio::test]
        async fn a_replayed_or_add_changes_nothing() {
            let mut failures = Vec::new();
            let mut checked = 0;
            for via in VIAS {
                for as_batch in FORMS {
                    checked += 1;
                    let mut rig = rig(None).await;
                    let key = format!("replay-{via:?}-{as_batch}");
                    let tag = "1700000000000:0:client-a";
                    let first = rig
                        .send(
                            via,
                            0,
                            as_batch,
                            or_add(&key, tag, text("v"), client_ts(0), Some(60_000)),
                        )
                        .await;
                    let (after_first, _) = rig.slot(&key).await;
                    let second = rig
                        .send(
                            via,
                            0,
                            as_batch,
                            or_add(&key, tag, text("v"), client_ts(9), Some(120_000)),
                        )
                        .await;
                    let (live, tombstones) = rig.slot(&key).await;
                    let events = rig.or_add_events(&key).await.len();
                    let rows = rig.journal_rows(&key);
                    let kept_first = match (after_first.as_slice(), live.as_slice()) {
                        ([first], [now]) => {
                            now.tag == tag
                                && now.timestamp == first.timestamp
                                && now.ttl_ms == Some(60_000)
                        }
                        _ => false,
                    };
                    if first.is_err()
                        || second.is_err()
                        || !kept_first
                        || !tombstones.is_empty()
                        || events != 1
                        || rows != 1
                    {
                        failures.push(format!(
                            "{via:?} / batch={as_batch}: results {first:?} / {second:?}, live {:?}, \
                             tombstones {tombstones:?}, {events} events, {rows} journal rows; want \
                             both acked, one entry under {tag:?} with the first stamp and TTL, one \
                             event and one journal row",
                            live.iter()
                                .map(|e| (e.tag.clone(), e.timestamp.clone(), e.ttl_ms))
                                .collect::<Vec<_>>()
                        ));
                    }
                }
            }
            assert_no_failures(&failures, checked);
        }

        /// Add, remove by the add's tag, the add again: the replay finds the tag
        /// tombstoned and is suppressed, with no event and no journal row.
        #[tokio::test]
        async fn a_replayed_or_add_after_its_remove_stays_removed() {
            let mut failures = Vec::new();
            let mut checked = 0;
            for via in VIAS {
                for as_batch in FORMS {
                    checked += 1;
                    let mut rig = rig(None).await;
                    let key = format!("removed-{via:?}-{as_batch}");
                    let tag = "1700000000000:0:client-a";
                    let add = or_add(&key, tag, text("v"), client_ts(0), None);
                    let mut results = vec![rig.send(via, 0, as_batch, add.clone()).await];
                    results.push(rig.send(via, 0, as_batch, or_remove(&key, tag)).await);
                    rig.or_add_events(&key).await;
                    let rows_before = rig.journal_rows(&key);
                    results.push(rig.send(via, 0, as_batch, add).await);
                    let (live, tombstones) = rig.slot(&key).await;
                    let events = rig.or_add_events(&key).await.len();
                    let rows = rig.journal_rows(&key) - rows_before;
                    if results.iter().any(Result::is_err)
                        || !live.is_empty()
                        || tombstones != [tag]
                        || events != 0
                        || rows != 0
                    {
                        failures.push(format!(
                            "{via:?} / batch={as_batch}: results {results:?}, live {:?}, \
                             tombstones {tombstones:?}, {events} events and {rows} journal rows \
                             for the replay; want no live entry, {tag:?} a tombstone, no event, \
                             no row",
                            live.iter().map(|e| e.tag.clone()).collect::<Vec<_>>()
                        ));
                    }
                }
            }
            assert_no_failures(&failures, checked);
        }

        /// A float `NaN` value equals itself, so its replay changes nothing.
        #[tokio::test]
        async fn a_float_nan_value_replays_as_equal() {
            let mut rig = rig(None).await;
            let key = "nan";
            let tag = "1700000000000:0:client-a";
            for counter in [0, 1] {
                rig.send(
                    Via::Connection,
                    0,
                    false,
                    or_add(
                        key,
                        tag,
                        rmpv::Value::F64(f64::NAN),
                        client_ts(counter),
                        None,
                    ),
                )
                .await
                .expect("acked");
            }
            let (live, _) = rig.slot(key).await;
            let tags: Vec<String> = live.iter().map(|e| e.tag.clone()).collect();
            assert_eq!(
                (
                    tags,
                    rig.or_add_events(key).await.len(),
                    rig.journal_rows(key)
                ),
                (vec![tag.to_string()], 1, 1),
                "a NaN value replayed under its tag must equal itself: (live tags, events, rows)"
            );
        }

        /// `-0.0` is not the value `0.0`: an add of `-0.0` under the tag of a live
        /// `0.0` is a different value and is stored beside it under a minted tag.
        #[tokio::test]
        async fn a_minus_zero_value_is_not_equal_to_zero() {
            let mut rig = rig(None).await;
            let key = "zero";
            let tag = "1700000000000:0:client-a";
            for (counter, value) in [(0, 0.0_f64), (1, -0.0_f64)] {
                rig.send(
                    Via::Connection,
                    0,
                    false,
                    or_add(key, tag, rmpv::Value::F64(value), client_ts(counter), None),
                )
                .await
                .expect("acked");
            }
            let (live, _) = rig.slot(key).await;
            let mut kept = live
                .iter()
                .filter(|e| e.tag == tag)
                .map(|e| match e.value {
                    Value::Float(f) => f.to_bits(),
                    _ => u64::MAX,
                })
                .collect::<Vec<_>>();
            kept.sort_unstable();
            let minus_zero_minted = live.iter().any(|e| {
                is_minted(&e.tag)
                    && matches!(e.value, Value::Float(f) if f.to_bits() == (-0.0_f64).to_bits())
            });
            assert!(
                live.len() == 2 && kept == [0.0_f64.to_bits()] && minus_zero_minted,
                "want 0.0 under the client's tag and -0.0 beside it under a minted tag, got {:?}",
                live.iter()
                    .map(|e| (e.tag.clone(), e.value.clone()))
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                (rig.or_add_events(key).await.len(), rig.journal_rows(key)),
                (2, 2),
                "both adds changed the slot: (events, journal rows)"
            );
        }

        /// Writer A adds `(V1, T)`; writer B sends `(V2, T)`. A's entry is kept and
        /// B's value is stored beside it under a minted tag, which B's event
        /// carries.
        #[tokio::test]
        async fn an_or_add_naming_a_live_tag_with_another_value_keeps_both() {
            let mut failures = Vec::new();
            let mut checked = 0;
            for via in VIAS {
                for as_batch in FORMS {
                    checked += 1;
                    let mut rig = rig(None).await;
                    let key = format!("foreign-{via:?}-{as_batch}");
                    let tag = "1700000000000:0:client-a";
                    let a = rig
                        .send(
                            Via::Connection,
                            1,
                            false,
                            or_add(&key, tag, text("v1"), client_ts(0), None),
                        )
                        .await;
                    rig.or_add_events(&key).await;
                    let b = rig
                        .send(
                            via,
                            0,
                            as_batch,
                            or_add(&key, tag, text("v2"), client_ts(1), None),
                        )
                        .await;
                    let (live, tombstones) = rig.slot(&key).await;
                    let events = rig.or_add_events(&key).await;
                    let a_kept = live
                        .iter()
                        .any(|e| e.tag == tag && e.value == Value::String("v1".into()));
                    let b_minted = live
                        .iter()
                        .find(|e| e.value == Value::String("v2".into()))
                        .filter(|e| is_minted(&e.tag))
                        .map(|e| e.tag.clone());
                    let event_ok = matches!(
                        (events.as_slice(), &b_minted),
                        ([event], Some(minted)) if event.or_tag.as_deref() == Some(minted.as_str())
                    );
                    if a.is_err()
                        || b.is_err()
                        || live.len() != 2
                        || !a_kept
                        || b_minted.is_none()
                        || !tombstones.is_empty()
                        || !event_ok
                    {
                        failures.push(format!(
                            "{via:?} / batch={as_batch}: results {a:?} / {b:?}, live {:?}, \
                             tombstones {tombstones:?}, B's events {:?}; want (v1, {tag:?}) kept, \
                             v2 under a minted tag, one event carrying it",
                            live.iter()
                                .map(|e| (e.tag.clone(), e.value.clone()))
                                .collect::<Vec<_>>(),
                            events.iter().map(|e| e.or_tag.clone()).collect::<Vec<_>>()
                        ));
                    }
                }
            }
            assert_no_failures(&failures, checked);
        }

        /// The tag minted for a different-value add goes through the algebra:
        /// (i) held as a tombstone, the add is suppressed, with no event and no
        /// journal row; (ii) held live, it is replaced, so the slot never holds
        /// one tag twice.
        #[tokio::test]
        async fn a_minted_tag_the_slot_holds_is_never_held_twice() {
            const PINNED: u64 = 1_800_000_000_000;
            let minted = format!("{PINNED}:0:{SERVER_NODE}");
            let tag = "1700000000000:0:client-a";
            let mut failures = Vec::new();

            // (i) The next minted tag is already a tombstone of the slot.
            {
                let mut rig = rig(Some(PINNED)).await;
                let key = "minted-tombstoned";
                rig.send_trusted(or_add(key, tag, text("v1"), client_ts(0), None))
                    .await;
                rig.send_trusted(or_remove(key, &minted)).await;
                rig.or_add_events(key).await;
                let rows_before = rig.journal_rows(key);
                let result = rig
                    .send(
                        Via::Connection,
                        0,
                        false,
                        or_add(key, tag, text("v2"), client_ts(1), None),
                    )
                    .await;
                let (live, tombstones) = rig.slot(key).await;
                let events = rig.or_add_events(key).await.len();
                let rows = rig.journal_rows(key) - rows_before;
                let live: Vec<(String, Value)> =
                    live.into_iter().map(|e| (e.tag, e.value)).collect();
                if result.is_err()
                    || live != [(tag.to_string(), Value::String("v1".into()))]
                    || tombstones != [minted.clone()]
                    || events != 0
                    || rows != 0
                {
                    failures.push(format!(
                        "(i) minted tag {minted:?} tombstoned: result {result:?}, live {live:?}, \
                         tombstones {tombstones:?}, {events} events, {rows} journal rows; want the \
                         add suppressed with no event and no row"
                    ));
                }
            }

            // (ii) The next minted tag is already a live entry of the slot,
            // written through the trusted branch.
            {
                let rig = rig(Some(PINNED)).await;
                let key = "minted-live";
                rig.send_trusted(or_add(key, tag, text("v1"), client_ts(0), None))
                    .await;
                rig.send_trusted(or_add(key, &minted, text("v0"), client_ts(1), None))
                    .await;
                let result = rig
                    .send(
                        Via::Connection,
                        0,
                        false,
                        or_add(key, tag, text("v2"), client_ts(2), None),
                    )
                    .await;
                let (live, tombstones) = rig.slot(key).await;
                let under_minted: Vec<Value> = live
                    .iter()
                    .filter(|e| e.tag == minted)
                    .map(|e| e.value.clone())
                    .collect();
                if result.is_err()
                    || live.len() != 2
                    || under_minted != [Value::String("v2".into())]
                    || !tombstones.is_empty()
                {
                    failures.push(format!(
                        "(ii) minted tag {minted:?} live: result {result:?}, live {:?}, \
                         tombstones {tombstones:?}; want exactly one entry under it, holding v2",
                        live.iter()
                            .map(|e| (e.tag.clone(), e.value.clone()))
                            .collect::<Vec<_>>()
                    ));
                }
            }
            assert_no_failures(&failures, 2);
        }

        /// A tag that is inadmissible but held by the slot (written before the
        /// rule) decides the add by that tag: an equal live value is unchanged
        /// and a tombstone suppresses it.
        #[tokio::test]
        async fn a_client_or_add_of_a_held_inadmissible_tag_is_decided_by_its_tag() {
            // The shape a node whose id carried a separator wrote before the rule.
            const LEGACY: &str = "1:0:n#1";
            let mut failures = Vec::new();
            let mut checked = 0;
            for via in VIAS {
                for as_batch in FORMS {
                    for held_live in [true, false] {
                        checked += 1;
                        let mut rig = rig(None).await;
                        let key = format!("held-{via:?}-{as_batch}-{held_live}");
                        let seeded = if held_live {
                            live_or_slot(LEGACY)
                        } else {
                            RecordValue::OrMap {
                                records: Vec::new(),
                                tombstones: vec![LEGACY.to_string()],
                            }
                        };
                        seed_slot(&rig.factory, MAP, &key, seeded).await;
                        let before = slot_image(&rig.factory, MAP, &key).await;
                        let result = rig
                            .send(
                                via,
                                0,
                                as_batch,
                                or_add(&key, LEGACY, text("seeded"), client_ts(0), None),
                            )
                            .await;
                        let after = slot_image(&rig.factory, MAP, &key).await;
                        let events = rig.or_add_events(&key).await.len();
                        let rows = rig.journal_rows(&key);
                        if result.is_err() || after != before || events != 0 || rows != 0 {
                            failures.push(format!(
                                "{via:?} / batch={as_batch} / {}: result {result:?}, slot {after} \
                                 (was {before}), {events} events, {rows} journal rows; want the \
                                 slot unchanged, no event, no row",
                                if held_live {
                                    "held live"
                                } else {
                                    "held as a tombstone"
                                }
                            ));
                        }
                    }
                }
            }
            assert_no_failures(&failures, checked);
        }

        /// A client add whose tag is inadmissible and not held by the slot is
        /// never refused: it is stored under a minted tag, as it always was.
        #[tokio::test]
        async fn a_client_or_add_with_an_inadmissible_tag_is_stored_under_a_minted_tag() {
            let mut failures = Vec::new();
            let mut checked = 0;
            for via in VIAS {
                for as_batch in FORMS {
                    for (t, tag) in ["", "a|b", "a#b"].into_iter().enumerate() {
                        checked += 1;
                        let rig = rig(None).await;
                        let key = format!("fallback-{via:?}-{as_batch}-{t}");
                        let result = rig
                            .send(
                                via,
                                0,
                                as_batch,
                                or_add(&key, tag, text("v"), client_ts(0), None),
                            )
                            .await;
                        let (live, tombstones) = rig.slot(&key).await;
                        let tags: Vec<String> = live.into_iter().map(|e| e.tag).collect();
                        let minted_only = matches!(tags.as_slice(), [only] if is_minted(only));
                        if result.is_err() || !minted_only || !tombstones.is_empty() {
                            failures.push(format!(
                                "{via:?} / batch={as_batch} / tag {tag:?}: result {result:?}, live \
                                 {tags:?}, tombstones {tombstones:?}; want Ok and one entry under \
                                 a minted tag"
                            ));
                        }
                    }
                }
            }
            assert_no_failures(&failures, checked);
        }
    }

    /// A client op delivered more than once — a resend after a lost ack, a
    /// second tab's copy, a resend over the other transport — is applied once
    /// (TG-SYNC-005). Every case is counted in the journal: an applied op that
    /// changed its key writes one entry, a skipped replay writes none.
    ///
    /// An OR_ADD replay that finds its tag live with its value writes no entry
    /// whether it is skipped or applied, so for OR_ADD the generic cases are
    /// told apart only where the slot moved in between (a prune, another
    /// store) or by the durable store; the other kinds write an entry on every
    /// application.
    mod op_replay {
        use super::*;
        use topgun_core::messages::base::{OpOrigin, OpOriginFloors};
        use topgun_core::messages::sync::{OpBatchMessage, OpBatchPayload};
        use topgun_core::types::{PrincipalKind, Value};
        use topgun_core::Principal;

        const MAP_LWW: &str = "replay-lww";
        const MAP_OR: &str = "replay-or";
        const ORIGIN_A: &str = "0123456789abcdef0123456789abcdef";
        const ORIGIN_B: &str = "fedcba9876543210fedcba9876543210";

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Kind {
            LwwPut,
            LwwRemove,
            OrAdd,
            OrRemove,
        }

        const KINDS: [Kind; 4] = [Kind::LwwPut, Kind::LwwRemove, Kind::OrAdd, Kind::OrRemove];

        impl Kind {
            fn map(self) -> &'static str {
                match self {
                    Kind::LwwPut | Kind::LwwRemove => MAP_LWW,
                    Kind::OrAdd | Kind::OrRemove => MAP_OR,
                }
            }
        }

        fn tag_of(key: &str) -> String {
            format!("tag-{key}")
        }

        /// One client op of `kind` on `key`; `id` `None` gives an op with no
        /// identity, which is never checked or marked.
        fn op(kind: Kind, key: &str, id: Option<&str>, origin: &str, value: &str) -> ClientOp {
            let mut op = ClientOp {
                id: id.map(str::to_string),
                map_name: kind.map().to_string(),
                key: key.to_string(),
                op_origin: Some(OpOrigin::from_hex(origin).expect("a valid origin")),
                ..Default::default()
            };
            match kind {
                Kind::LwwPut => {
                    op.record = Some(Some(topgun_core::LWWRecord {
                        value: Some(rmpv::Value::String(value.into())),
                        timestamp: make_timestamp(),
                        ttl_ms: None,
                    }));
                }
                Kind::LwwRemove => op.record = Some(None),
                Kind::OrAdd => {
                    op.or_record = Some(Some(topgun_core::ORMapRecord {
                        value: rmpv::Value::String(value.into()),
                        timestamp: make_timestamp(),
                        tag: tag_of(key),
                        ttl_ms: None,
                    }));
                }
                Kind::OrRemove => op.or_tag = Some(Some(tag_of(key))),
            }
            op
        }

        fn principal(
            tenant: Option<&str>,
            id: &str,
            kind: PrincipalKind,
            roles: &[&str],
        ) -> Principal {
            Principal {
                id: id.to_string(),
                roles: roles.iter().map(|r| (*r).to_string()).collect(),
                tenant: tenant.map(str::to_string),
                kind,
            }
        }

        fn user(id: &str) -> Principal {
            principal(None, id, PrincipalKind::User, &["user"])
        }

        /// An authenticated HTTP context of `who`, routed to `key`'s partition.
        fn http_ctx(who: &Principal, key: &str) -> OperationContext {
            let mut ctx = make_ctx();
            ctx.caller_origin = CallerOrigin::HttpClient;
            ctx.principal = Some(who.clone());
            ctx.partition_id = Some(hash_to_partition(key));
            ctx
        }

        fn single(ctx: OperationContext, op: ClientOp) -> Operation {
            Operation::ClientOp {
                ctx,
                payload: ClientOpMessage { payload: op },
            }
        }

        fn batch(ctx: OperationContext, ops: Vec<ClientOp>) -> Operation {
            Operation::OpBatch {
                ctx,
                payload: OpBatchMessage {
                    payload: OpBatchPayload {
                        ops,
                        ..Default::default()
                    },
                },
            }
        }

        struct Rig {
            svc: Arc<CrdtService>,
            factory: Arc<RecordStoreFactory>,
            frontier: Arc<TombstoneFrontier>,
            journal: Arc<JournalStore>,
            registry: Arc<ConnectionRegistry>,
            store: Arc<ArmableStore>,
            schema: Arc<SchemaService>,
        }

        /// A service over a store whose writes a test can refuse, with a
        /// journal and the tombstone frontier the prune runs on.
        fn rig() -> Rig {
            let store = Arc::new(ArmableStore::default());
            let factory = Arc::new(RecordStoreFactory::new(
                StorageConfig::default(),
                Arc::clone(&store) as Arc<dyn MapDataStore>,
                Vec::new(),
            ));
            let registry = Arc::new(ConnectionRegistry::new());
            let frontier = Arc::new(TombstoneFrontier::new(None));
            frontier.set_epoch_width(1);
            let journal = Arc::new(JournalStore::new(10_000));
            let schema = Arc::new(SchemaService::new());
            let svc = Arc::new(
                CrdtService::new(
                    Arc::clone(&factory),
                    Arc::clone(&registry),
                    make_validator(),
                    Arc::new(QueryRegistry::new()),
                    Arc::clone(&schema) as Arc<dyn SchemaProvider>,
                )
                .with_frontier(Arc::clone(&frontier))
                .with_journal(Arc::clone(&journal)),
            );
            Rig {
                svc,
                factory,
                frontier,
                journal,
                registry,
                store,
                schema,
            }
        }

        impl Rig {
            async fn send(&self, op: Operation) -> Result<OperationResponse, OperationError> {
                Arc::clone(&self.svc).oneshot(op).await
            }

            fn journaled(&self) -> usize {
                self.journal.read(0, 10_000, None, None).0.len()
            }

            /// Puts `key` into the state an op of `kind` acts on, with ops that
            /// carry no identity: a remove needs something to remove.
            async fn seed(&self, who: &Principal, kind: Kind, key: &str) {
                let seed = match kind {
                    Kind::LwwPut | Kind::OrAdd => return,
                    Kind::LwwRemove => op(Kind::LwwPut, key, None, ORIGIN_A, "seed"),
                    Kind::OrRemove => op(Kind::OrAdd, key, None, ORIGIN_A, "seed"),
                };
                self.send(single(http_ctx(who, key), seed)).await.unwrap();
            }

            fn allow_writes_to(&self, key: &str) {
                self.store.reject_keys.lock().remove(key);
            }

            async fn lww_value(&self, key: &str) -> Option<Value> {
                let store = self.factory.get_or_create(MAP_LWW, hash_to_partition(key));
                match store.get(key, false).await.unwrap().map(|r| r.value) {
                    Some(RecordValue::Lww { value, .. }) => Some(value),
                    _ => None,
                }
            }

            /// Whether the durable store holds what the op of `kind` on `key`
            /// leaves there: proof that the op's write-through ran.
            fn durably_applied(&self, kind: Kind, key: &str) -> bool {
                let tag = tag_of(key);
                match (kind, self.store.durable(kind.map(), key)) {
                    (Kind::LwwPut, Some(RecordValue::Lww { value, .. })) => {
                        value == Value::String("v".into())
                    }
                    // A remove deletes the durable row of the seeded value.
                    (Kind::LwwRemove, None) => true,
                    (Kind::LwwRemove, Some(RecordValue::Lww { value, .. })) => value == Value::Null,
                    (Kind::OrAdd, Some(RecordValue::OrMap { records, .. })) => {
                        records.iter().any(|e| e.tag == tag)
                    }
                    (Kind::OrRemove, Some(RecordValue::OrMap { tombstones, .. })) => {
                        tombstones.contains(&tag)
                    }
                    _ => false,
                }
            }

            /// Prunes every tombstone of epoch 1, the ac4 recipe: a second
            /// stamped remove opens epoch 2, the low-water-mark moves strictly
            /// past epoch 1 and the durability watermark opens.
            async fn prune_epoch_one(&self, who: &Principal) {
                let other = "prune-opener";
                self.send(single(
                    http_ctx(who, other),
                    op(Kind::OrAdd, other, None, ORIGIN_B, "x"),
                ))
                .await
                .unwrap();
                self.send(single(
                    http_ctx(who, other),
                    op(Kind::OrRemove, other, None, ORIGIN_B, "x"),
                ))
                .await
                .unwrap();
                assert_eq!(self.frontier.current_epoch(), 2, "epochs 1..=2 stamped");
                let client: String = "a5:alice|dev-1".into();
                self.frontier.set_delivered(ConnectionId(1), 100);
                assert!(
                    self.frontier
                        .confirm_apply_ack(&client, 2, ConnectionId(1))
                        .await
                );
                self.frontier.set_durable_epoch_watermark(1000);
                prune_epoch_tombstones(&self.frontier, &self.factory, &self.svc.key_writer).await;
            }
        }

        /// The journal entries one more application of an op of `kind` writes
        /// once the op was applied before: an LWW op takes a fresh stamp and an
        /// OR_REMOVE is journaled again, while an OR_ADD whose tag is live with
        /// its value changes nothing.
        fn reapplied_entries(kind: Kind) -> usize {
            usize::from(kind != Kind::OrAdd)
        }

        fn ack_of(resp: &OperationResponse) -> &OpAckPayload {
            match resp {
                OperationResponse::Message(msg) => match &**msg {
                    Message::OpAck(ack) => &ack.payload,
                    other => panic!("expected OpAck, got {other:?}"),
                },
                other => panic!("expected OpAck, got {other:?}"),
            }
        }

        // -- a replay does not undo what came after it -------------------

        #[tokio::test]
        async fn a_replayed_lww_put_does_not_undo_a_newer_write_of_another_principal() {
            let rig = rig();
            let (alice, bob) = (user("alice"), user("bob"));
            let a5 = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v1");
            rig.send(single(http_ctx(&alice, "k"), a5.clone()))
                .await
                .unwrap();
            let b1 = op(Kind::LwwPut, "k", Some("1"), ORIGIN_B, "v2");
            rig.send(single(http_ctx(&bob, "k"), b1)).await.unwrap();
            rig.send(single(http_ctx(&alice, "k"), a5)).await.unwrap();

            assert_eq!(
                rig.lww_value("k").await,
                Some(Value::String("v2".into())),
                "alice's replayed op 5 must not undo bob's newer write"
            );
            assert_eq!(rig.journaled(), 2, "two writes applied, the replay skipped");
        }

        #[tokio::test]
        async fn a_replayed_remove_does_not_delete_a_newer_value() {
            let rig = rig();
            let (alice, bob) = (user("alice"), user("bob"));
            rig.seed(&alice, Kind::LwwRemove, "k").await;
            let before = rig.journaled();
            let a5 = op(Kind::LwwRemove, "k", Some("5"), ORIGIN_A, "");
            rig.send(single(http_ctx(&alice, "k"), a5.clone()))
                .await
                .unwrap();
            let b1 = op(Kind::LwwPut, "k", Some("1"), ORIGIN_B, "v2");
            rig.send(single(http_ctx(&bob, "k"), b1)).await.unwrap();
            rig.send(single(http_ctx(&alice, "k"), a5)).await.unwrap();

            assert_eq!(
                rig.lww_value("k").await,
                Some(Value::String("v2".into())),
                "alice's replayed remove must not delete bob's newer value"
            );
            assert_eq!(
                rig.journaled() - before,
                2,
                "remove and put applied, the replay skipped"
            );
        }

        #[tokio::test]
        async fn a_replayed_or_add_after_its_or_remove_and_the_tombstones_prune_adds_no_entry() {
            let rig = rig();
            let alice = user("alice");
            let add = op(Kind::OrAdd, "k", Some("5"), ORIGIN_A, "v");
            rig.send(single(http_ctx(&alice, "k"), add.clone()))
                .await
                .unwrap();
            let remove = op(Kind::OrRemove, "k", Some("6"), ORIGIN_A, "");
            rig.send(single(http_ctx(&alice, "k"), remove))
                .await
                .unwrap();
            rig.prune_epoch_one(&alice).await;
            let (live, tombs) = read_or_map(&rig.factory, MAP_OR, "k").await;
            assert!(
                live.is_empty() && tombs.is_empty(),
                "setup: the tombstone of the removed tag is pruned, got live {live:?}, tombstones {tombs:?}"
            );
            let before = rig.journaled();

            rig.send(single(http_ctx(&alice, "k"), add)).await.unwrap();

            let (live, _) = read_or_map(&rig.factory, MAP_OR, "k").await;
            assert!(
                live.is_empty(),
                "the replayed add must not bring the removed entry back, got {live:?}"
            );
            assert_eq!(
                rig.journaled(),
                before,
                "the replay writes no journal entry"
            );
        }

        #[tokio::test]
        async fn a_replayed_or_remove_after_its_tombstones_prune_adds_no_tombstone() {
            let rig = rig();
            let alice = user("alice");
            let add = op(Kind::OrAdd, "k", Some("5"), ORIGIN_A, "v");
            rig.send(single(http_ctx(&alice, "k"), add)).await.unwrap();
            let remove = op(Kind::OrRemove, "k", Some("6"), ORIGIN_A, "");
            rig.send(single(http_ctx(&alice, "k"), remove.clone()))
                .await
                .unwrap();
            rig.prune_epoch_one(&alice).await;
            let (_, tombs) = read_or_map(&rig.factory, MAP_OR, "k").await;
            assert!(
                tombs.is_empty(),
                "setup: the tombstone is pruned, got {tombs:?}"
            );
            let before = rig.journaled();

            rig.send(single(http_ctx(&alice, "k"), remove))
                .await
                .unwrap();

            let (_, tombs) = read_or_map(&rig.factory, MAP_OR, "k").await;
            assert!(
                tombs.is_empty(),
                "the replayed remove must not store its tombstone again, got {tombs:?}"
            );
            assert_eq!(
                rig.journaled(),
                before,
                "the replay writes no journal entry"
            );
        }

        #[tokio::test]
        async fn a_replayed_or_add_whose_tag_is_live_changes_nothing() {
            let rig = rig();
            let alice = user("alice");
            let add = op(Kind::OrAdd, "k", Some("5"), ORIGIN_A, "v");
            rig.send(single(http_ctx(&alice, "k"), add.clone()))
                .await
                .unwrap();
            rig.send(single(http_ctx(&alice, "k"), add)).await.unwrap();
            let (live, tombs) = read_or_map(&rig.factory, MAP_OR, "k").await;
            assert_eq!(
                live,
                vec![tag_of("k")],
                "one live entry under the client's tag"
            );
            assert!(tombs.is_empty(), "no tombstone, got {tombs:?}");
            assert_eq!(rig.journaled(), 1, "the add is journaled once");
        }

        // -- check and mark under the key's writer ------------------------

        #[tokio::test]
        async fn two_copies_of_one_op_parked_before_the_writer_apply_once() {
            for kind in KINDS {
                let rig = rig();
                let alice = user("alice");
                let key = "k";
                rig.seed(&alice, kind, key).await;
                let before = rig.journaled();
                let the_op = op(kind, key, Some("5"), ORIGIN_A, "v");

                // The test holds the key's writer, so both copies, each released
                // from its park in turn, wait for it together.
                let held = rig.svc.key_writer.acquire(kind.map(), key).await;
                let mut copies = Vec::new();
                for _ in 0..2 {
                    let mut park = rig.svc.test_park_before_acquire(kind.map(), key);
                    let svc = Arc::clone(&rig.svc);
                    let copy = single(http_ctx(&alice, key), the_op.clone());
                    copies.push(tokio::spawn(async move { svc.oneshot(copy).await }));
                    park.wait_parked().await;
                    park.release();
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                drop(held);
                for copy in copies {
                    copy.await.unwrap().expect("both copies are acknowledged");
                }

                assert_eq!(
                    rig.journaled() - before,
                    1,
                    "{kind:?}: two copies of one op apply once"
                );
            }
        }

        #[tokio::test]
        async fn a_batch_that_failed_at_op_n_after_applying_the_ops_before_it_applies_only_op_n_when_re_sent(
        ) {
            for kind in KINDS {
                let rig = rig();
                let alice = user("alice");
                let keys = ["k1", "k2", "k3"];
                for key in keys {
                    rig.seed(&alice, kind, key).await;
                }
                let before = rig.journaled();
                let ops: Vec<ClientOp> = keys
                    .iter()
                    .zip(["1", "2", "3"])
                    .map(|(key, id)| op(kind, key, Some(id), ORIGIN_A, "v"))
                    .collect();

                rig.store.reject_writes_to("k3");
                let failed = rig.send(batch(http_ctx(&alice, "k1"), ops.clone())).await;
                assert!(
                    failed.is_err(),
                    "{kind:?}: setup: op 3's store write fails the batch"
                );
                assert_eq!(
                    rig.journaled() - before,
                    2,
                    "{kind:?}: setup: ops 1 and 2 applied"
                );
                rig.allow_writes_to("k3");

                rig.send(batch(http_ctx(&alice, "k1"), ops)).await.unwrap();

                assert!(
                    rig.durably_applied(kind, "k3"),
                    "{kind:?}: op 3 is applied by the re-send"
                );
                assert_eq!(
                    rig.journaled() - before,
                    2 + reapplied_entries(kind),
                    "{kind:?}: the re-send applies op 3 only"
                );
            }
        }

        #[tokio::test]
        async fn an_op_sent_as_client_op_with_no_partition_in_its_context_and_then_in_an_op_batch_is_applied_once(
        ) {
            for kind in KINDS {
                let rig = rig();
                let alice = user("alice");
                let key = "k";
                assert_ne!(
                    hash_to_partition(key),
                    0,
                    "setup: the key's partition is not the fallback 0"
                );
                let no_partition = || {
                    let mut ctx = http_ctx(&alice, key);
                    ctx.partition_id = None;
                    ctx
                };
                if let Some(seed) = match kind {
                    Kind::LwwRemove => Some(op(Kind::LwwPut, key, None, ORIGIN_A, "seed")),
                    Kind::OrRemove => Some(op(Kind::OrAdd, key, None, ORIGIN_A, "seed")),
                    Kind::LwwPut | Kind::OrAdd => None,
                } {
                    rig.send(single(no_partition(), seed)).await.unwrap();
                }
                let before = rig.journaled();
                let the_op = op(kind, key, Some("5"), ORIGIN_A, "v");

                rig.send(single(no_partition(), the_op.clone()))
                    .await
                    .unwrap();
                rig.send(batch(http_ctx(&alice, key), vec![the_op]))
                    .await
                    .unwrap();

                assert_eq!(
                    rig.journaled() - before,
                    1,
                    "{kind:?}: the op is applied once"
                );
            }
        }

        #[tokio::test]
        async fn an_apply_that_returns_an_error_leaves_no_mark_so_the_re_send_applies() {
            for kind in KINDS {
                let rig = rig();
                let alice = user("alice");
                let key = "k";
                rig.seed(&alice, kind, key).await;
                let the_op = op(kind, key, Some("5"), ORIGIN_A, "v");

                rig.store.reject_writes_to(key);
                let failed = rig
                    .send(single(http_ctx(&alice, key), the_op.clone()))
                    .await;
                assert!(
                    failed.is_err(),
                    "{kind:?}: setup: the store write fails the apply"
                );
                assert!(
                    !rig.durably_applied(kind, key),
                    "{kind:?}: setup: nothing stored"
                );
                rig.allow_writes_to(key);

                rig.send(single(http_ctx(&alice, key), the_op))
                    .await
                    .unwrap();

                assert!(
                    rig.durably_applied(kind, key),
                    "{kind:?}: the re-send of a failed op is applied"
                );
            }
        }

        #[tokio::test]
        async fn a_future_dropped_at_after_apply_park_leaves_no_mark_so_the_re_send_applies() {
            for kind in KINDS {
                let rig = rig();
                let alice = user("alice");
                let key = "k";
                rig.seed(&alice, kind, key).await;
                let the_op = op(kind, key, Some("5"), ORIGIN_A, "v");

                let mut park = rig.svc.test_park_after_apply(kind.map(), key);
                let svc = Arc::clone(&rig.svc);
                let first = single(http_ctx(&alice, key), the_op.clone());
                let task = tokio::spawn(async move { svc.oneshot(first).await });
                park.wait_parked().await;
                task.abort();
                assert!(
                    task.await.unwrap_err().is_cancelled(),
                    "{kind:?}: setup: dropped at the park"
                );
                drop(park);
                let before = rig.journaled();

                rig.send(single(http_ctx(&alice, key), the_op))
                    .await
                    .unwrap();

                assert_eq!(
                    rig.journaled() - before,
                    reapplied_entries(kind),
                    "{kind:?}: the re-send of an op dropped after its apply is applied"
                );
            }
        }

        #[tokio::test]
        async fn an_id_reused_for_another_key_in_the_same_origin_is_applied() {
            // A mark is kept per partition, so only a second key of k1's own
            // partition makes the check meet k1's mark and compare fingerprints;
            // a key of another partition would be applied with or without them.
            let other = (2..100_000)
                .map(|n| format!("k{n}"))
                .find(|k| hash_to_partition(k) == hash_to_partition("k1"))
                .expect("a second key of k1's partition");
            assert_eq!(hash_to_partition(&other), hash_to_partition("k1"));
            for kind in KINDS {
                let rig = rig();
                let alice = user("alice");
                for key in ["k1", other.as_str()] {
                    rig.seed(&alice, kind, key).await;
                }
                let before = rig.journaled();
                for key in ["k1", other.as_str()] {
                    let reused = op(kind, key, Some("5"), ORIGIN_A, "v");
                    rig.send(single(http_ctx(&alice, key), reused))
                        .await
                        .unwrap();
                }
                assert_eq!(
                    rig.journaled() - before,
                    2,
                    "{kind:?}: both ops are applied"
                );
            }
        }

        #[tokio::test]
        async fn a_replay_is_acknowledged_as_accepted() {
            for kind in KINDS {
                let rig = rig();
                let alice = user("alice");
                let key = "k";
                rig.seed(&alice, kind, key).await;
                let the_op = op(kind, key, Some("5"), ORIGIN_A, "v");
                rig.send(single(http_ctx(&alice, key), the_op.clone()))
                    .await
                    .unwrap();
                let before = rig.journaled();

                for replay in [
                    single(http_ctx(&alice, key), the_op.clone()),
                    batch(http_ctx(&alice, key), vec![the_op.clone()]),
                ] {
                    let resp = rig.send(replay).await.expect("a replay is not refused");
                    let ack = ack_of(&resp);
                    assert_eq!(ack.last_id, "5", "{kind:?}: the ack names the replayed id");
                    assert_eq!(ack.achieved_level, Some(WriteConcern::APPLIED), "{kind:?}");
                    assert!(
                        ack.results.is_none(),
                        "{kind:?}: an accepted op carries no result"
                    );
                }
                assert_eq!(
                    rig.journaled(),
                    before,
                    "{kind:?}: neither replay is applied"
                );
            }
        }

        // -- the scope of the evidence --------------------------------------

        /// Sends one LWW put with identity twice under `ctx` and returns the
        /// journal entries the two wrote.
        async fn twice(rig: &Rig, ctx: impl Fn() -> OperationContext) -> usize {
            let before = rig.journaled();
            let the_op = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
            for _ in 0..2 {
                rig.send(single(ctx(), the_op.clone())).await.unwrap();
            }
            rig.journaled() - before
        }

        #[tokio::test]
        async fn an_op_with_no_principal_is_applied_twice() {
            let rig = rig();
            let (handle, _rx) = rig.registry.register(
                ConnectionKind::Client,
                &crate::network::config::ConnectionConfig::default(),
            );
            let conn = handle.id;
            let applied = twice(&rig, || {
                let mut ctx = make_ctx_with_conn(conn);
                ctx.partition_id = Some(hash_to_partition("k"));
                ctx
            })
            .await;
            assert_eq!(
                applied, 2,
                "a NO_AUTH WebSocket op has no scope: applied as before"
            );
        }

        #[tokio::test]
        async fn an_anonymous_http_op_is_applied_twice() {
            let rig = rig();
            let applied = twice(&rig, || {
                let mut ctx = make_ctx();
                ctx.caller_origin = CallerOrigin::Anonymous;
                ctx.partition_id = Some(hash_to_partition("k"));
                ctx
            })
            .await;
            assert_eq!(
                applied, 2,
                "an anonymous op has no scope: applied as before"
            );
        }

        #[tokio::test]
        async fn a_trusted_origin_op_is_applied_twice() {
            let rig = rig();
            let applied = twice(&rig, || {
                let mut ctx = make_ctx();
                ctx.caller_origin = CallerOrigin::Forwarded;
                ctx.principal = Some(user("alice"));
                ctx.partition_id = Some(hash_to_partition("k"));
                ctx
            })
            .await;
            assert_eq!(
                applied, 2,
                "a trusted op has no scope, even with a principal: applied as before"
            );
        }

        #[tokio::test]
        async fn a_websocket_op_with_a_principal_is_applied_once() {
            let rig = rig();
            let (handle, _rx) = rig.registry.register(
                ConnectionKind::Client,
                &crate::network::config::ConnectionConfig::default(),
            );
            let conn = handle.id;
            let applied = twice(&rig, || {
                let mut ctx = make_ctx_with_conn(conn);
                ctx.principal = Some(user("alice"));
                ctx.partition_id = Some(hash_to_partition("k"));
                ctx
            })
            .await;
            assert_eq!(applied, 1, "the WebSocket resend is a replay");
        }

        #[tokio::test]
        async fn two_principals_equal_but_for_their_roles_share_one_scope() {
            let rig = rig();
            let as_admin = principal(Some("t1"), "u", PrincipalKind::User, &["admin"]);
            let as_reader = principal(Some("t1"), "u", PrincipalKind::User, &["reader"]);
            let the_op = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
            rig.send(single(http_ctx(&as_admin, "k"), the_op.clone()))
                .await
                .unwrap();
            rig.send(single(http_ctx(&as_reader, "k"), the_op))
                .await
                .unwrap();
            assert_eq!(rig.journaled(), 1, "roles are not part of the scope");
        }

        #[tokio::test]
        async fn evidence_of_one_scope_is_not_consulted_for_another_tenant_id_or_kind() {
            let rig = rig();
            let owner = principal(Some("t1"), "u", PrincipalKind::User, &["user"]);
            let others = [
                principal(Some("t2"), "u", PrincipalKind::User, &["user"]),
                principal(Some("t1"), "v", PrincipalKind::User, &["user"]),
                principal(Some("t1"), "u", PrincipalKind::Guest, &["user"]),
            ];
            let the_op = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
            rig.send(single(http_ctx(&owner, "k"), the_op.clone()))
                .await
                .unwrap();
            for other in &others {
                rig.send(single(http_ctx(other, "k"), the_op.clone()))
                    .await
                    .unwrap();
            }
            assert_eq!(rig.journaled(), 4, "each other scope's copy is applied");
            rig.send(single(http_ctx(&owner, "k"), the_op))
                .await
                .unwrap();
            assert_eq!(rig.journaled(), 4, "the owner's own copy is still a replay");
        }

        // -- floors (service) ---------------------------------------------

        fn floors(pairs: &[(&str, u64)]) -> OpOriginFloors {
            OpOriginFloors::from_pairs(
                pairs
                    .iter()
                    .map(|(o, v)| (OpOrigin::from_hex(o).expect("a valid origin"), *v)),
            )
        }

        fn with_floors(
            ctx: OperationContext,
            floors: Option<OpOriginFloors>,
            ops: Vec<ClientOp>,
        ) -> Operation {
            Operation::OpBatch {
                ctx,
                payload: OpBatchMessage {
                    payload: OpBatchPayload {
                        ops,
                        op_origin_floors: floors,
                        ..Default::default()
                    },
                },
            }
        }

        /// A rig whose replay index reports to a recorder of its own, so its
        /// gauges can be read.
        fn recorded_rig() -> (metrics_exporter_prometheus::PrometheusRecorder, Rig) {
            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let rig = metrics::with_local_recorder(&recorder, rig);
            (recorder, rig)
        }

        /// The value of one rendered series, `None` when it is not rendered.
        fn series(
            recorder: &metrics_exporter_prometheus::PrometheusRecorder,
            series: &str,
        ) -> Option<f64> {
            recorder.handle().render().lines().find_map(|line| {
                let rest = line.strip_prefix(series)?;
                rest.strip_prefix(' ')?.trim().parse().ok()
            })
        }

        const FLOORS: &str = applied_ops::METRIC_OP_REPLAY_FLOORS;
        const MARKS: &str = applied_ops::METRIC_OP_REPLAY_MARKS;
        const SKIPPED_FLOOR: &str = r#"topgun_op_replay_skipped_total{evidence="floor"}"#;

        /// Sends an LWW put of `ORIGIN_A` with `id`, on a key of its own, as
        /// `who`; returns whether it was applied.
        async fn applies(rig: &Rig, who: &Principal, id: &str) -> bool {
            let key = format!("k{id}");
            let before = rig.journaled();
            let resp = rig
                .send(single(
                    http_ctx(who, &key),
                    op(Kind::LwwPut, &key, Some(id), ORIGIN_A, "v"),
                ))
                .await
                .unwrap();
            assert_eq!(ack_of(&resp).last_id, id, "a skipped op is acked too");
            rig.journaled() > before
        }

        async fn raise(rig: &Rig, ctx: OperationContext, floors: OpOriginFloors) {
            let resp = rig.send(with_floors(ctx, Some(floors), Vec::new())).await;
            assert!(
                matches!(resp, Ok(OperationResponse::Empty)),
                "an op-less floors batch is answered with nothing, got {resp:?}"
            );
        }

        #[tokio::test]
        async fn an_op_less_batch_with_floors_raises_the_floor_and_answers_empty() {
            let (recorder, rig) = recorded_rig();
            let alice = user("alice");
            raise(&rig, http_ctx(&alice, "f"), floors(&[(ORIGIN_A, 10)])).await;
            assert_eq!(series(&recorder, FLOORS), Some(1.0), "one floor installed");

            assert!(
                !applies(&rig, &alice, "9").await,
                "id F - 1 is below the floor"
            );
            assert_eq!(series(&recorder, SKIPPED_FLOOR), Some(1.0));
            assert!(
                applies(&rig, &alice, "10").await,
                "id F is not below the floor"
            );
            assert!(
                applies(&rig, &user("bob"), "9").await,
                "another principal's op is not covered by alice's floor"
            );
        }

        #[tokio::test]
        async fn a_lower_floor_is_ignored() {
            let (recorder, rig) = recorded_rig();
            let alice = user("alice");
            raise(&rig, http_ctx(&alice, "f"), floors(&[(ORIGIN_A, 10)])).await;
            raise(&rig, http_ctx(&alice, "f"), floors(&[(ORIGIN_A, 3)])).await;
            assert_eq!(series(&recorder, FLOORS), Some(1.0));
            assert!(
                !applies(&rig, &alice, "9").await,
                "the floor stays at 10 after a report of 3"
            );
        }

        #[tokio::test]
        async fn a_floor_jump_is_taken() {
            let rig = rig();
            let alice = user("alice");
            raise(&rig, http_ctx(&alice, "f"), floors(&[(ORIGIN_A, 3)])).await;
            raise(&rig, http_ctx(&alice, "f"), floors(&[(ORIGIN_A, 1000)])).await;
            assert!(
                !applies(&rig, &alice, "999").await,
                "the jump to 1000 is taken"
            );
            assert!(applies(&rig, &alice, "1000").await);
        }

        #[tokio::test]
        async fn marks_below_a_raised_floor_are_dropped_at_the_partitions_next_touch() {
            let (recorder, rig) = recorded_rig();
            let alice = user("alice");
            assert!(applies(&rig, &alice, "5").await);
            assert_eq!(
                series(&recorder, MARKS),
                Some(1.0),
                "the applied op is marked"
            );

            raise(&rig, http_ctx(&alice, "f"), floors(&[(ORIGIN_A, 10)])).await;
            assert_eq!(
                series(&recorder, MARKS),
                Some(1.0),
                "a raise locks no partition, so the mark stays until a touch"
            );

            assert!(!applies(&rig, &alice, "5").await, "the resend is a replay");
            assert_eq!(
                series(&recorder, SKIPPED_FLOOR),
                Some(1.0),
                "skipped by the floor"
            );
            assert_eq!(
                series(&recorder, MARKS),
                Some(0.0),
                "the touch dropped the mark below the floor"
            );
        }

        #[tokio::test]
        async fn floors_with_no_scope_are_ignored() {
            let (recorder, rig) = recorded_rig();
            let (handle, _rx) = rig.registry.register(
                ConnectionKind::Client,
                &crate::network::config::ConnectionConfig::default(),
            );
            let conn = handle.id;
            let no_auth_ws = make_ctx_with_conn(conn);
            let mut anonymous = make_ctx();
            anonymous.caller_origin = CallerOrigin::Anonymous;
            let mut trusted = make_ctx();
            trusted.caller_origin = CallerOrigin::Forwarded;
            trusted.principal = Some(user("alice"));
            let mut http_without_principal = make_ctx();
            http_without_principal.caller_origin = CallerOrigin::HttpClient;
            for ctx in [no_auth_ws, anonymous, trusted, http_without_principal] {
                raise(&rig, ctx, floors(&[(ORIGIN_A, 10)])).await;
            }
            assert_eq!(series(&recorder, FLOORS), Some(0.0), "no scope, no floor");
            assert!(applies(&rig, &user("alice"), "5").await);

            let mut ws = make_ctx_with_conn(conn);
            ws.principal = Some(user("alice"));
            raise(&rig, ws, floors(&[(ORIGIN_A, 10)])).await;
            assert_eq!(
                series(&recorder, FLOORS),
                Some(1.0),
                "a WebSocket caller with a principal has a scope"
            );
        }

        #[tokio::test]
        async fn empty_decoded_floors_raise_nothing() {
            let (recorder, rig) = recorded_rig();
            let alice = user("alice");
            let dropped = floors(&[(ORIGIN_A, applied_ops::MAX_OP_ID + 1)]);
            assert!(dropped.is_empty(), "the decoder rules drop the entry");
            for empty in [OpOriginFloors::default(), dropped] {
                raise(&rig, http_ctx(&alice, "f"), empty.clone()).await;
                assert_eq!(series(&recorder, FLOORS), Some(0.0));

                let before = rig.journaled();
                let the_op = op(Kind::LwwPut, "k", None, ORIGIN_A, "v");
                let resp = rig
                    .send(with_floors(
                        http_ctx(&alice, "k"),
                        Some(empty),
                        vec![the_op],
                    ))
                    .await
                    .unwrap();
                ack_of(&resp);
                assert_eq!(
                    rig.journaled() - before,
                    1,
                    "the ops apply as without floors"
                );
            }
            assert_eq!(series(&recorder, FLOORS), Some(0.0));
        }

        #[tokio::test]
        async fn a_batch_carrying_floors_and_ops_raises_the_floors_before_its_ops() {
            let rig = rig();
            let alice = user("alice");
            let below = op(Kind::LwwPut, "k5", Some("5"), ORIGIN_A, "v");
            let at = op(Kind::LwwPut, "k10", Some("10"), ORIGIN_A, "v");
            let resp = rig
                .send(with_floors(
                    http_ctx(&alice, "k5"),
                    Some(floors(&[(ORIGIN_A, 10)])),
                    vec![below, at],
                ))
                .await
                .unwrap();
            assert_eq!(ack_of(&resp).last_id, "10");
            assert_eq!(rig.journaled(), 1, "only the op at the floor applied");
            assert_eq!(
                rig.lww_value("k5").await,
                None,
                "the op below it was skipped"
            );
            assert_eq!(rig.lww_value("k10").await, Some(Value::String("v".into())));
        }

        // -- no origin in a log ------------------------------------------

        #[derive(Clone, Default)]
        struct Capture(Arc<parking_lot::Mutex<Vec<u8>>>);

        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        #[tokio::test]
        async fn no_log_of_the_floors_and_replay_scenarios_names_the_origin() {
            // The scenarios log nothing today, so the capture's emptiness proves
            // nothing; a probe whose callsite another thread registers first is the
            // event a broken capture misses, and it has to show up here.
            fn probe() {
                tracing::trace!("capture probe");
            }

            let capture = Capture::default();
            let writer = capture.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(move || writer.clone())
                .finish();
            // While one dispatcher is registered, a callsite first hit on another
            // test thread takes its interest from that thread's default alone and
            // caches "never", so this capture would miss its events. A second live
            // dispatcher makes every registration ask each of them, this one too.
            let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
            let _guard = tracing::subscriber::set_default(subscriber);

            std::thread::spawn(probe).join().unwrap();

            let rig = rig();
            let alice = user("alice");
            assert!(applies(&rig, &alice, "5").await);
            raise(&rig, http_ctx(&alice, "f"), floors(&[(ORIGIN_A, 10)])).await;
            assert!(!applies(&rig, &alice, "5").await);
            assert!(!applies(&rig, &alice, "9").await);
            assert!(applies(&rig, &alice, "10").await);
            assert!(!applies(&rig, &alice, "10").await);
            probe();

            let logged = String::from_utf8_lossy(&capture.0.lock()).to_lowercase();
            assert!(
                logged.contains("capture probe"),
                "the capture saw an event first registered on another thread"
            );
            let bytes: Vec<u8> = (0..ORIGIN_A.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&ORIGIN_A[i..i + 2], 16).unwrap())
                .collect();
            assert!(!logged.contains(ORIGIN_A), "the origin's hex is logged");
            assert!(
                !logged.contains(&format!("{bytes:?}")),
                "the origin's bytes are logged"
            );
        }

        // -- admission runs before the check ------------------------------

        #[tokio::test]
        async fn a_replay_the_maps_schema_now_refuses_is_rejected_and_the_first_value_kept() {
            let rig = rig();
            let alice = user("alice");
            let first = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
            rig.send(batch(http_ctx(&alice, "k"), vec![first.clone()]))
                .await
                .unwrap();
            rig.schema
                .register_schema(MAP_LWW, make_required_string_schema())
                .await
                .unwrap();

            for replay in [
                batch(http_ctx(&alice, "k"), vec![first.clone()]),
                single(http_ctx(&alice, "k"), first.clone()),
            ] {
                let result = rig.send(replay).await;
                assert!(
                    matches!(result, Err(OperationError::SchemaInvalid { .. })),
                    "a replay no longer admitted is refused, got {result:?}"
                );
            }
            assert_eq!(rig.lww_value("k").await, Some(Value::String("v".into())));
            assert_eq!(rig.journaled(), 1, "only the first application wrote");
        }

        // -- the writer token carries the mark of the op it was taken for ---

        fn origin(hex: &str) -> OpOrigin {
            OpOrigin::from_hex(hex).expect("a valid origin")
        }

        #[tokio::test]
        async fn an_applied_op_with_identity_and_scope_is_seen_with_its_mark() {
            let rig = rig();
            let alice = user("alice");
            let guest = principal(Some("t2"), "g-1", PrincipalKind::Guest, &["user"]);
            rig.send(single(
                http_ctx(&alice, "k"),
                op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v"),
            ))
            .await
            .unwrap();
            rig.send(batch(
                http_ctx(&guest, "o"),
                vec![op(Kind::OrAdd, "o", Some("7"), ORIGIN_B, "v")],
            ))
            .await
            .unwrap();

            assert_eq!(
                rig.svc.op_marks_seen(),
                vec![
                    Some((
                        None,
                        "alice".to_string(),
                        PrincipalKind::User,
                        origin(ORIGIN_A),
                        5
                    )),
                    Some((
                        Some("t2".to_string()),
                        "g-1".to_string(),
                        PrincipalKind::Guest,
                        origin(ORIGIN_B),
                        7
                    )),
                ],
                "each token carries its op's tenant, principal id, kind, origin and id"
            );
        }

        #[tokio::test]
        async fn an_op_without_identity_or_scope_is_seen_with_no_mark() {
            let rig = rig();
            let (handle, _rx) = rig.registry.register(
                ConnectionKind::Client,
                &crate::network::config::ConnectionConfig::default(),
            );
            let alice = user("alice");
            let mut no_origin = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
            no_origin.op_origin = None;
            let not_decimal = op(Kind::LwwPut, "k", Some("abc"), ORIGIN_A, "v");
            let with_identity = op(Kind::LwwPut, "k", Some("6"), ORIGIN_A, "v");
            let routed = |mut ctx: OperationContext| {
                ctx.partition_id = Some(hash_to_partition("k"));
                ctx
            };
            let mut anonymous = make_ctx();
            anonymous.caller_origin = CallerOrigin::Anonymous;
            let mut trusted = make_ctx();
            trusted.caller_origin = CallerOrigin::Forwarded;
            trusted.principal = Some(alice.clone());
            let cases = [
                ("no opOrigin", http_ctx(&alice, "k"), no_origin),
                ("a non-decimal id", http_ctx(&alice, "k"), not_decimal),
                (
                    "an anonymous HTTP op",
                    routed(anonymous),
                    with_identity.clone(),
                ),
                (
                    "a NO_AUTH WebSocket op",
                    routed(make_ctx_with_conn(handle.id)),
                    with_identity.clone(),
                ),
                ("a trusted-origin op", routed(trusted), with_identity),
            ];
            for (case, ctx, the_op) in cases {
                let before = rig.svc.op_marks_seen().len();
                rig.send(single(ctx, the_op)).await.unwrap();
                assert_eq!(
                    rig.svc.op_marks_seen()[before..],
                    [None],
                    "{case}: applied once, its token carries no mark"
                );
            }
        }

        #[tokio::test]
        async fn a_replay_never_reaches_the_mark() {
            let rig = rig();
            let alice = user("alice");
            let the_op = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
            for _ in 0..2 {
                rig.send(single(http_ctx(&alice, "k"), the_op.clone()))
                    .await
                    .unwrap();
            }
            assert_eq!(
                rig.svc.op_marks_seen(),
                vec![Some((
                    None,
                    "alice".to_string(),
                    PrincipalKind::User,
                    origin(ORIGIN_A),
                    5
                ))],
                "the first copy is seen with its mark, the replay is not seen"
            );
        }

        #[tokio::test]
        async fn a_prune_takes_no_client_op_token() {
            let rig = rig();
            let alice = user("alice");
            let key = "pruned";
            for kind in [Kind::OrAdd, Kind::OrRemove] {
                rig.send(single(
                    http_ctx(&alice, key),
                    op(kind, key, None, ORIGIN_A, "v"),
                ))
                .await
                .unwrap();
            }
            let before = rig.svc.op_marks_seen().len();

            rig.prune_epoch_one(&alice).await;

            let store = rig.factory.get_or_create(MAP_OR, hash_to_partition(key));
            let tombstones = match store.get(key, false).await.unwrap().map(|r| r.value) {
                Some(RecordValue::OrMap { tombstones, .. }) => tombstones,
                other => panic!("expected an OR record, got {other:?}"),
            };
            assert!(tombstones.is_empty(), "precondition: the prune ran");
            assert_eq!(
                rig.svc.op_marks_seen()[before..],
                [None, None],
                "only the recipe's two client ops are seen, the prune adds nothing"
            );
        }

        #[tokio::test]
        async fn a_push_diff_takes_no_client_op_token() {
            use crate::service::domain::sync::SyncService;
            use crate::storage::merkle_sync::MerkleSyncManager;
            use topgun_core::messages::{ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload};

            let rig = rig();
            let sync = Arc::new(SyncService::new(
                Arc::new(MerkleSyncManager::default()),
                Arc::clone(&rig.factory),
                Arc::clone(&rig.registry),
                Arc::new(QueryRegistry::new()),
            ));
            let key = "pushed";
            sync.oneshot(Operation::ORMapPushDiff {
                ctx: make_ctx_sync(),
                payload: ORMapPushDiff {
                    payload: ORMapPushDiffPayload {
                        map_name: MAP_OR.to_string(),
                        entries: vec![ORMapEntry {
                            key: key.to_string(),
                            records: vec![topgun_core::ORMapRecord {
                                value: rmpv::Value::String("v".into()),
                                timestamp: make_timestamp(),
                                tag: tag_of(key),
                                ttl_ms: None,
                            }],
                            tombstones: Vec::new(),
                        }],
                    },
                },
            })
            .await
            .unwrap();

            let store = rig.factory.get_or_create(MAP_OR, hash_to_partition(key));
            assert!(
                matches!(
                    store.get(key, false).await.unwrap().map(|r| r.value),
                    Some(RecordValue::OrMap { ref records, .. }) if records.len() == 1
                ),
                "precondition: the diff was merged"
            );
            assert_eq!(rig.svc.op_marks_seen(), Vec::new(), "nothing is seen");
        }

        // -- the cover stamp of a replay over a connection ---------------------

        /// TG-LIVE-008 (c), TG-SYNC-005 (d): a replay over a WebSocket
        /// connection gets a cover stamp `r` in `replayStamps` and one frame of
        /// its key stamped `r` on that connection's live queries only.
        mod replay_cover {
            use super::*;
            use crate::network::connection::OutboundMessage;
            use crate::query::delta_buffer::DeltaBuffer;
            use crate::query::window::LiveWindow;
            use crate::service::domain::fanout_lane::RefusalBound;
            use crate::service::domain::query::QueryService;
            use crate::service::domain::query::QuerySubscription;
            use topgun_core::messages::base::{ChangeEventType, PredicateNode, PredicateOp, Query};
            use topgun_core::messages::client_events::QueryUpdatePayload;
            use topgun_core::messages::query::{
                QueryRespPayload, QuerySubMessage, QuerySubPayload,
            };

            type Rx = tokio::sync::mpsc::Receiver<OutboundMessage>;

            /// A node clock that does not move, so each mint is the previous
            /// stamp's counter plus one and a test can tell whether a stamp was
            /// minted in between.
            struct StillClock;

            impl topgun_core::ClockSource for StillClock {
                fn now(&self) -> u64 {
                    4_000_000_000_000
                }
            }

            /// [`rig`], minting from a clock that does not move, with a query
            /// service over its query registry that mints snapshot watermarks
            /// from that clock, as the production wiring does.
            fn still_rig_with_queries() -> (Rig, Arc<QueryService>) {
                let rig = rig();
                let hlc = Arc::new(Mutex::new(HLC::new(
                    "test-node".to_string(),
                    Box::new(StillClock),
                )));
                let svc = Arc::new(
                    CrdtService::new(
                        Arc::clone(&rig.factory),
                        Arc::clone(&rig.registry),
                        Arc::new(WriteAdmission::new(
                            Arc::new(SecurityConfig::default()),
                            Arc::clone(&hlc),
                        )),
                        Arc::new(QueryRegistry::new()),
                        Arc::clone(&rig.schema) as Arc<dyn SchemaProvider>,
                    )
                    .with_frontier(Arc::clone(&rig.frontier))
                    .with_journal(Arc::clone(&rig.journal)),
                );
                let queries = Arc::new(
                    QueryService::new(
                        Arc::clone(&svc.query_registry),
                        Arc::clone(&rig.factory),
                        Arc::clone(&rig.registry),
                        10_000,
                        None,
                        #[cfg(feature = "datafusion")]
                        None,
                    )
                    .with_node_hlc(hlc),
                );
                (Rig { svc, ..rig }, queries)
            }

            fn still_rig() -> Rig {
                still_rig_with_queries().0
            }

            fn recorded_still_rig() -> (metrics_exporter_prometheus::PrometheusRecorder, Rig) {
                let recorder =
                    metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
                let rig = metrics::with_local_recorder(&recorder, still_rig);
                (recorder, rig)
            }

            const SKIPPED_MARK: &str = r#"topgun_op_replay_skipped_total{evidence="mark"}"#;

            /// `alice`'s context on connection `conn`, routed to `key`.
            fn ws_ctx(conn: ConnectionId, key: &str) -> OperationContext {
                let mut ctx = make_ctx_with_conn(conn);
                ctx.principal = Some(user("alice"));
                ctx.partition_id = Some(hash_to_partition(key));
                ctx
            }

            /// A rejecting filter: no value of these tests has `t`.
            fn rejecting() -> Query {
                Query {
                    predicate: Some(PredicateNode {
                        op: PredicateOp::Eq,
                        attribute: Some("t".to_string()),
                        value: Some(rmpv::Value::from("none")),
                        ..Default::default()
                    }),
                    ..Query::default()
                }
            }

            fn stamp_of(entry: &OpStamp) -> Timestamp {
                Timestamp {
                    millis: entry.millis,
                    counter: entry.counter,
                    node_id: entry.node_id.clone(),
                }
            }

            impl Rig {
                fn queries(&self) -> &Arc<QueryRegistry> {
                    &self.svc.query_registry
                }

                fn connect(&self) -> (ConnectionId, Rx) {
                    let (handle, rx) = self.registry.register(
                        ConnectionKind::Client,
                        &crate::network::config::ConnectionConfig::default(),
                    );
                    (handle.id, rx)
                }

                /// Registers `conn`'s live query `query_id` of `map` and
                /// installs its stream, as a subscribe would.
                fn watch(&self, conn: ConnectionId, query_id: &str, map: &str, query: Query) {
                    self.queries().register(QuerySubscription {
                        query_id: query_id.to_string(),
                        connection_id: conn,
                        map_name: map.to_string(),
                        query,
                        live_window: Arc::new(LiveWindow::new(vec![], None)),
                        fields: None,
                        delta_buffer: Arc::new(DeltaBuffer::new(64)),
                    });
                    let sub = self
                        .queries()
                        .get_subscription(map, conn, query_id)
                        .expect("registered");
                    let handle = self.registry.get(conn).expect("connected");
                    handle.stage.install(&sub);
                }

                /// The `QUERY_UPDATE`s and the `SERVER_EVENT`s `conn` was sent,
                /// once every admitted fan-out is delivered.
                async fn sent(
                    &self,
                    conn: ConnectionId,
                    rx: &mut Rx,
                ) -> (Vec<QueryUpdatePayload>, Vec<ServerEventPayload>) {
                    self.queries().fence_lanes().await;
                    let handle = self.registry.get(conn).expect("connected");
                    let (mut updates, mut events) = (Vec::new(), Vec::new());
                    while let Some(frame) = handle.recv_pumped(rx) {
                        let Some(bytes) = frame.payload() else {
                            continue;
                        };
                        match rmp_serde::from_slice::<Message>(bytes).expect("decodes") {
                            Message::QueryUpdate { payload } => updates.push(payload),
                            Message::ServerEvent { payload } => events.push(payload),
                            _ => {}
                        }
                    }
                    (updates, events)
                }

                async fn stored_lww(&self, map: &str, key: &str) -> Option<RecordValue> {
                    self.factory
                        .get_or_create(map, hash_to_partition(key))
                        .get(key, false)
                        .await
                        .expect("read")
                        .map(|r| r.value)
                }

                /// The next stamp the node clock mints: one counter above the
                /// last one minted.
                fn next_stamp(&self) -> Timestamp {
                    self.svc.write_validator.sanitize_hlc()
                }
            }

            /// Alice puts `k` = "v" as op 5 over `a`, then `b`'s connection
            /// and an observer `o` hold the live query `query`; returns the
            /// put, `b`, `o` and their receivers, drained.
            async fn applied_then_watched(
                rig: &Rig,
                query: &Query,
            ) -> (ClientOp, (ConnectionId, Rx), (ConnectionId, Rx)) {
                let (a, _a_rx) = rig.connect();
                let (b, mut b_rx) = rig.connect();
                let (o, mut o_rx) = rig.connect();
                rig.watch(b, "qb", MAP_LWW, query.clone());
                rig.watch(o, "qo", MAP_LWW, query.clone());
                let put = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
                let resp = rig
                    .send(single(ws_ctx(a, "k"), put.clone()))
                    .await
                    .expect("applied");
                assert!(ack_of(&resp).stamps.is_some(), "the first copy is stamped");
                let _ = rig.sent(b, &mut b_rx).await;
                let _ = rig.sent(o, &mut o_rx).await;
                (put, (b, b_rx), (o, o_rx))
            }

            /// A replay of an applied LWW put on a new connection is
            /// acknowledged with `replayStamps` `r` and no `stamps`, and that
            /// connection's live query gets exactly one frame of the key
            /// stamped `r`, not the stored stamp: the stamped `UPDATE` where
            /// it shows the key, the confirm `LEAVE` where it does not. The
            /// observer's identical query gets nothing, and the record is as
            /// the first copy left it.
            #[tokio::test]
            async fn tg_live_008_a_replay_over_a_connection_is_confirmed_at_its_cover_stamp() {
                for (arm, query, change) in [
                    ("shown", Query::default(), ChangeEventType::UPDATE),
                    ("not shown", rejecting(), ChangeEventType::LEAVE),
                ] {
                    let rig = rig();
                    let (put, (b, mut b_rx), (o, mut o_rx)) =
                        applied_then_watched(&rig, &query).await;
                    let stored = rig.stored_lww(MAP_LWW, "k").await;
                    let Some(RecordValue::Lww { timestamp: c, .. }) = &stored else {
                        panic!("{arm}: k is stored: {stored:?}");
                    };

                    let resp = rig
                        .send(single(ws_ctx(b, "k"), put))
                        .await
                        .unwrap_or_else(|e| panic!("{arm}: a replay is accepted: {e}"));
                    let ack = ack_of(&resp);
                    assert_eq!(ack.stamps, None, "{arm}: a replay has no record stamp");
                    let replay = ack.replay_stamps.clone().expect("a cover stamp");
                    assert_eq!(replay.len(), 1, "{arm}: {replay:?}");
                    assert_eq!(replay[0].op_id, "5");
                    let r = stamp_of(&replay[0]);
                    assert!(r > *c, "{arm}: r is minted after the first copy's stamp");

                    let (updates, _) = rig.sent(b, &mut b_rx).await;
                    let frames: Vec<_> = updates
                        .iter()
                        .map(|u| (u.change_type.clone(), u.key.clone(), u.stamp.clone()))
                        .collect();
                    assert_eq!(
                        frames,
                        [(change, "k".to_string(), Some(r.clone()))],
                        "{arm}: one frame of k stamped r"
                    );
                    let (observed, _) = rig.sent(o, &mut o_rx).await;
                    assert!(
                        observed.is_empty(),
                        "{arm}: the observer gets nothing: {observed:?}"
                    );
                    assert_eq!(
                        rig.stored_lww(MAP_LWW, "k").await,
                        stored,
                        "{arm}: the replay changed no record"
                    );
                }
            }

            /// A replay by `alice`, on another connection whose live query
            /// matches every row, of an op of hers already applied by `ops`:
            /// the writer and the op of each earlier write, in order, their
            /// frames drained before the replay. Asserts one `replayStamps`
            /// entry `r`, above the stored record's stamp, no `stamps` and an
            /// unchanged record; returns whether the key holds a record and
            /// the frames the query got, each with whether it is stamped `r`.
            async fn frames_of_a_replay_after(
                ops: &[(&str, ClientOp)],
                replayed: ClientOp,
            ) -> (bool, Vec<(ChangeEventType, String, rmpv::Value, bool)>) {
                let rig = rig();
                let (a, _a_rx) = rig.connect();
                let (b, mut b_rx) = rig.connect();
                rig.watch(b, "qb", MAP_LWW, Query::default());
                for (who, op) in ops {
                    let mut ctx = ws_ctx(a, &op.key);
                    ctx.principal = Some(user(who));
                    let resp = rig.send(single(ctx, op.clone())).await.expect("applied");
                    assert!(ack_of(&resp).stamps.is_some(), "{who}'s op is applied");
                }
                let _ = rig.sent(b, &mut b_rx).await;
                let key = replayed.key.clone();
                let stored = rig.stored_lww(MAP_LWW, &key).await;

                let resp = rig
                    .send(single(ws_ctx(b, &key), replayed))
                    .await
                    .expect("a replay is accepted");
                let ack = ack_of(&resp);
                assert_eq!(ack.stamps, None, "a replay has no record stamp");
                let replay = ack.replay_stamps.clone().expect("a cover stamp");
                assert_eq!(replay.len(), 1, "{replay:?}");
                let r = stamp_of(&replay[0]);
                if let Some(RecordValue::Lww { timestamp, .. }) = &stored {
                    assert!(r > *timestamp, "r {r:?} is above {timestamp:?}");
                }
                assert_eq!(
                    rig.stored_lww(MAP_LWW, &key).await,
                    stored,
                    "the replay changed no record"
                );
                let (updates, _) = rig.sent(b, &mut b_rx).await;
                let frames = updates
                    .into_iter()
                    .map(|u| (u.change_type, u.key, u.value, u.stamp.as_ref() == Some(&r)))
                    .collect();
                (stored.is_some(), frames)
            }

            /// A put replayed after another writer's newer put of its key is
            /// confirmed with the key's current value, not with its own: the
            /// frame's stamp is above the newer put's, so its own value would
            /// leave the query on the older row.
            #[tokio::test]
            async fn tg_live_008_an_overtaken_put_replay_carries_the_newer_value() {
                let put = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
                let newer = op(Kind::LwwPut, "k", Some("9"), ORIGIN_B, "newer");
                let (held, frames) =
                    frames_of_a_replay_after(&[("alice", put.clone()), ("bob", newer)], put).await;
                assert!(held, "bob's record is stored");
                assert_eq!(
                    frames,
                    [(
                        ChangeEventType::UPDATE,
                        "k".to_string(),
                        rmpv::Value::from("newer"),
                        true
                    )],
                    "one UPDATE with bob's value, stamped r"
                );
            }

            /// A remove replayed while its key is absent is confirmed with a
            /// `LEAVE` stamped with its cover stamp.
            #[tokio::test]
            async fn tg_live_008_a_remove_replay_of_an_absent_key_is_a_stamped_leave() {
                let put = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
                let remove = op(Kind::LwwRemove, "k", Some("6"), ORIGIN_A, "");
                let (held, frames) =
                    frames_of_a_replay_after(&[("alice", put), ("alice", remove.clone())], remove)
                        .await;
                assert!(!held, "the key is absent");
                assert_eq!(
                    frames,
                    [(
                        ChangeEventType::LEAVE,
                        "k".to_string(),
                        rmpv::Value::Nil,
                        true
                    )],
                    "one LEAVE stamped r"
                );
            }

            /// A put replayed after its key was removed is confirmed with a
            /// `LEAVE`, not with the value it once wrote, and does not bring
            /// the key back.
            #[tokio::test]
            async fn tg_live_008_a_put_replay_of_a_removed_key_is_a_stamped_leave() {
                let put = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
                let remove = op(Kind::LwwRemove, "k", Some("6"), ORIGIN_A, "");
                let (held, frames) =
                    frames_of_a_replay_after(&[("alice", put.clone()), ("alice", remove)], put)
                        .await;
                assert!(!held, "the key is absent");
                assert_eq!(
                    frames,
                    [(
                        ChangeEventType::LEAVE,
                        "k".to_string(),
                        rmpv::Value::Nil,
                        true
                    )],
                    "one LEAVE stamped r"
                );
            }

            /// A remove replayed after another writer put its key again is
            /// confirmed with that put's value: a `LEAVE` would drop a row the
            /// map holds.
            #[tokio::test]
            async fn tg_live_008_an_overtaken_remove_replay_carries_the_newer_value() {
                let put = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
                let remove = op(Kind::LwwRemove, "k", Some("6"), ORIGIN_A, "");
                let newer = op(Kind::LwwPut, "k", Some("9"), ORIGIN_B, "newer");
                let (held, frames) = frames_of_a_replay_after(
                    &[("alice", put), ("alice", remove.clone()), ("bob", newer)],
                    remove,
                )
                .await;
                assert!(held, "bob's record is stored");
                assert_eq!(
                    frames,
                    [(
                        ChangeEventType::UPDATE,
                        "k".to_string(),
                        rmpv::Value::from("newer"),
                        true
                    )],
                    "one UPDATE with bob's value, stamped r"
                );
            }

            /// A replay with a cover stamp sends no `SERVER_EVENT`, to a
            /// connection holding the map's events or to anyone, and is not
            /// journaled.
            #[tokio::test]
            async fn tg_live_008_a_replay_is_neither_broadcast_nor_journaled() {
                let rig = rig();
                let (put, (b, mut b_rx), (o, mut o_rx)) =
                    applied_then_watched(&rig, &Query::default()).await;
                let journaled = rig.journaled();

                let resp = rig
                    .send(single(ws_ctx(b, "k"), put))
                    .await
                    .expect("a replay is accepted");
                assert!(ack_of(&resp).replay_stamps.is_some(), "a cover stamp");

                let (_, b_events) = rig.sent(b, &mut b_rx).await;
                let (_, o_events) = rig.sent(o, &mut o_rx).await;
                assert!(b_events.is_empty(), "{b_events:?}");
                assert!(o_events.is_empty(), "no SERVER_EVENT: {o_events:?}");
                assert_eq!(rig.journaled(), journaled, "no journal record");
            }

            /// A replay the lane refuses is answered `Overloaded`, counted as a
            /// replay, and leaves no stamp minted and no entry queued; its
            /// resend is answered as a replay with `replayStamps` and counted
            /// again.
            #[tokio::test]
            async fn tg_sync_005_a_replay_refused_at_the_lane_is_resent_and_counted_again() {
                let (recorder, rig) = recorded_still_rig();
                let (put, (b, mut b_rx), _) = applied_then_watched(&rig, &Query::default()).await;
                let lanes = rig.queries().fanout_lanes();
                let lane = lanes.lane_of(MAP_LWW, "k");
                lanes.set_entries_bound(1);
                rig.queries().park_fanout_lanes();
                let mate = lanes.keys_on_lane_of(MAP_LWW, "k", 1).remove(0);
                rig.send(single(
                    ws_ctx(b, &mate),
                    op(Kind::LwwPut, &mate, None, ORIGIN_B, "m"),
                ))
                .await
                .expect("admitted below the bound");
                assert_eq!(lanes.entries(lane), 1, "the lane is at its bound");
                let before = rig.next_stamp();

                let refused = rig.send(single(ws_ctx(b, "k"), put.clone())).await;
                assert!(
                    matches!(refused, Err(OperationError::Overloaded)),
                    "{refused:?}"
                );
                assert_eq!(lanes.refusals(lane, RefusalBound::Entries), 1);
                assert_eq!(series(&recorder, SKIPPED_MARK), Some(1.0), "counted");
                let after = rig.next_stamp();
                assert_eq!(
                    (after.millis, after.counter),
                    (before.millis, before.counter + 1),
                    "the refused replay minted nothing"
                );
                assert_eq!(lanes.pending(MAP_LWW, "k"), 0, "nothing queued for k");

                lanes.set_entries_bound(1024);
                rig.queries().release_fanout_lanes();
                let resp = rig
                    .send(single(ws_ctx(b, "k"), put))
                    .await
                    .expect("the resend is accepted");
                let replay = ack_of(&resp).replay_stamps.clone().expect("a cover stamp");
                assert_eq!(series(&recorder, SKIPPED_MARK), Some(2.0), "counted again");
                let r = stamp_of(&replay[0]);
                let (updates, _) = rig.sent(b, &mut b_rx).await;
                assert!(
                    updates
                        .iter()
                        .any(|u| u.key == "k" && u.stamp.as_ref() == Some(&r)),
                    "{updates:?}"
                );
            }

            /// A replay whose read of its key fails is answered `Internal`
            /// with no ticket held and nothing minted; the resend reads the
            /// stored put and confirms it with its value at the cover stamp.
            #[tokio::test]
            async fn tg_sync_005_a_replay_whose_read_fails_holds_no_ticket() {
                let rig = still_rig();
                let (put, (b, mut b_rx), _) = applied_then_watched(&rig, &Query::default()).await;
                let lanes = rig.queries().fanout_lanes();
                let lane = lanes.lane_of(MAP_LWW, "k");
                rig.factory
                    .get_or_create(MAP_LWW, hash_to_partition("k"))
                    .evict("k", false);
                rig.store.reject_reads_to("k");
                let outstanding = lanes.outstanding(lane);
                let before = rig.next_stamp();

                let refused = rig.send(single(ws_ctx(b, "k"), put.clone())).await;
                assert!(
                    matches!(refused, Err(OperationError::Internal(_))),
                    "{refused:?}"
                );
                assert_eq!(lanes.outstanding(lane), outstanding, "no ticket held");
                let after = rig.next_stamp();
                assert_eq!(
                    (after.millis, after.counter),
                    (before.millis, before.counter + 1),
                    "the refused replay minted nothing"
                );

                rig.store.reject_read_keys.lock().remove("k");
                let resp = rig
                    .send(single(ws_ctx(b, "k"), put))
                    .await
                    .expect("the resend is accepted");
                let replay = ack_of(&resp).replay_stamps.clone().expect("a cover stamp");
                let r = stamp_of(&replay[0]);
                let (updates, _) = rig.sent(b, &mut b_rx).await;
                let frames: Vec<_> = updates
                    .iter()
                    .map(|u| (u.change_type.clone(), u.value.clone(), u.stamp.clone()))
                    .collect();
                assert_eq!(
                    frames,
                    [(ChangeEventType::UPDATE, rmpv::Value::from("v"), Some(r))],
                    "the stored put, confirmed at r"
                );
            }

            /// `conn`'s live subscribe of every value of the LWW map as
            /// `query_id`; returns its snapshot, once sent.
            async fn subscribe(
                rig: &Rig,
                queries: &Arc<QueryService>,
                conn: ConnectionId,
                rx: &mut Rx,
                query_id: &str,
            ) -> QueryRespPayload {
                let mut ctx =
                    OperationContext::new(1, service_names::QUERY, make_timestamp(), 5000);
                ctx.connection_id = Some(conn);
                let answered = Arc::clone(queries)
                    .oneshot(Operation::QuerySubscribe {
                        ctx,
                        payload: QuerySubMessage {
                            payload: QuerySubPayload {
                                query_id: query_id.to_string(),
                                map_name: MAP_LWW.to_string(),
                                query: Query::default(),
                                fields: None,
                                snapshot_only: false,
                            },
                        },
                    })
                    .await;
                assert!(
                    matches!(answered, Ok(OperationResponse::Empty)),
                    "{answered:?}"
                );
                let handle = rig.registry.get(conn).expect("connected");
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    loop {
                        let Some(frame) = handle.recv_pumped(rx) else {
                            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                            continue;
                        };
                        let Some(bytes) = frame.payload() else {
                            continue;
                        };
                        if let Ok(Message::QueryResp(resp)) = rmp_serde::from_slice(bytes) {
                            if resp.payload.query_id == query_id {
                                return resp.payload;
                            }
                        }
                    }
                })
                .await
                .expect("the snapshot is sent")
            }

            /// A replay parked before the key's writer while a live subscribe
            /// mints its watermark and the earlier copy is applied: its cover
            /// stamp is minted after that apply, so every snapshot of the
            /// connection whose watermark is above it holds the op's value,
            /// and a subscribe after the ack has a watermark above it.
            #[tokio::test(flavor = "multi_thread")]
            async fn tg_live_008_a_snapshot_after_a_cover_stamp_holds_the_replayed_op() {
                let (rig, queries) = still_rig_with_queries();
                let (a, _a_rx) = rig.connect();
                let (b, mut b_rx) = rig.connect();
                let put = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");

                let mut park = rig.svc.test_park_before_acquire(MAP_LWW, "k");
                let replay = {
                    let svc = Arc::clone(&rig.svc);
                    let replay = single(ws_ctx(b, "k"), put.clone());
                    tokio::spawn(async move { svc.oneshot(replay).await })
                };
                park.wait_parked().await;
                let before = subscribe(&rig, &queries, b, &mut b_rx, "before").await;
                rig.send(single(ws_ctx(a, "k"), put))
                    .await
                    .expect("the earlier copy is applied");
                park.release();
                let resp = replay.await.expect("join").expect("the replay is accepted");
                let replay_stamps = ack_of(&resp).replay_stamps.clone().expect("a cover stamp");
                let r = stamp_of(&replay_stamps[0]);
                let after = subscribe(&rig, &queries, b, &mut b_rx, "after").await;

                let holds = |snapshot: &QueryRespPayload| {
                    snapshot
                        .results
                        .iter()
                        .any(|row| row.key == "k" && row.value == rmpv::Value::from("v"))
                };
                for snapshot in [&before, &after] {
                    let w = snapshot
                        .watermark
                        .clone()
                        .expect("a live snapshot's watermark");
                    if w > r {
                        assert!(
                            holds(snapshot),
                            "{}: watermark {w:?} > r {r:?} but no applied copy: {snapshot:?}",
                            snapshot.query_id
                        );
                    }
                }
                assert!(
                    after.watermark.clone().expect("a watermark") > r,
                    "a subscribe after the ack is above r"
                );
            }

            /// A replay over HTTP `/sync`, and a replay of an OR op over a
            /// connection, are answered as before: no `replayStamps` and no
            /// frame.
            #[tokio::test]
            async fn tg_sync_005_http_and_or_replays_get_no_cover_stamp() {
                let rig = rig();
                let alice = user("alice");
                let (b, mut b_rx) = rig.connect();
                rig.watch(b, "qb", MAP_LWW, Query::default());
                rig.watch(b, "qb-or", MAP_OR, Query::default());
                let put = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v");
                let add = op(Kind::OrAdd, "o", Some("6"), ORIGIN_A, "v");
                for first in [put.clone(), add.clone()] {
                    let key = first.key.clone();
                    rig.send(single(http_ctx(&alice, &key), first))
                        .await
                        .expect("applied");
                }
                let _ = rig.sent(b, &mut b_rx).await;

                for (what, replay) in [
                    ("an HTTP LWW replay", single(http_ctx(&alice, "k"), put)),
                    ("a WebSocket OR replay", single(ws_ctx(b, "o"), add)),
                ] {
                    let resp = rig.send(replay).await.expect("accepted");
                    let ack = ack_of(&resp);
                    assert_eq!(ack.stamps, None, "{what}");
                    assert_eq!(ack.replay_stamps, None, "{what}");
                    let (updates, events) = rig.sent(b, &mut b_rx).await;
                    assert!(updates.is_empty(), "{what}: no frame: {updates:?}");
                    assert!(events.is_empty(), "{what}: no event: {events:?}");
                }
            }

            // -- an accepted OR add whose tag is removed -----------------------

            /// What the sender of `op` is answered: the frames ahead of the
            /// acknowledgement as events, and the acknowledgement's bytes.
            fn answer(resp: OperationResponse) -> (Vec<ServerEventPayload>, Vec<u8>) {
                let mut frames = match resp {
                    OperationResponse::Message(frame) => vec![*frame],
                    OperationResponse::Messages(frames) => frames,
                    other => panic!("an accepted op is acknowledged, got {other:?}"),
                };
                let ack = frames.pop().expect("an acknowledgement");
                let events = frames
                    .into_iter()
                    .map(|frame| match frame {
                        Message::ServerEvent { payload } => payload,
                        other => panic!("only events precede the ack, got {other:?}"),
                    })
                    .collect();
                (events, rmp_serde::to_vec_named(&ack).expect("encodes"))
            }

            /// The bytes of the acknowledgement an OR op `id` always got.
            fn or_ack(id: &str) -> Vec<u8> {
                rmp_serde::to_vec_named(&Message::OpAck(OpAckMessage {
                    payload: OpAckPayload {
                        last_id: id.to_string(),
                        achieved_level: Some(WriteConcern::APPLIED),
                        results: None,
                        stamps: None,
                        replay_stamps: None,
                    },
                }))
                .expect("encodes")
            }

            fn removal(key: &str, tag: &str) -> ServerEventPayload {
                ServerEventPayload {
                    map_name: MAP_OR.to_string(),
                    event_type: ServerEventType::OR_REMOVE,
                    key: key.to_string(),
                    record: None,
                    or_record: None,
                    or_tag: Some(tag.to_string()),
                }
            }

            /// `op` with the tag of its OR add replaced.
            fn tagged(mut op: ClientOp, tag: &str) -> ClientOp {
                if let Some(Some(record)) = &mut op.or_record {
                    record.tag = tag.to_string();
                }
                op
            }

            fn on_or_map(mut op: ClientOp) -> ClientOp {
                op.map_name = MAP_OR.to_string();
                op
            }

            /// [`rig`] over the null store, which forgets an evicted record.
            fn null_rig() -> Rig {
                let rig = rig();
                let factory = make_factory();
                let svc = Arc::new(
                    CrdtService::new(
                        Arc::clone(&factory),
                        Arc::clone(&rig.registry),
                        make_validator(),
                        Arc::new(QueryRegistry::new()),
                        Arc::clone(&rig.schema) as Arc<dyn SchemaProvider>,
                    )
                    .with_frontier(Arc::clone(&rig.frontier))
                    .with_journal(Arc::clone(&rig.journal)),
                );
                Rig {
                    svc,
                    factory,
                    ..rig
                }
            }

            impl Rig {
                /// Sends `op` as a single `CLIENT_OP` (`false`) or as a batch
                /// over `conn`, and returns its answer.
                async fn answered(
                    &self,
                    conn: ConnectionId,
                    as_batch: bool,
                    op: ClientOp,
                ) -> (Vec<ServerEventPayload>, Vec<u8>) {
                    let ctx = ws_ctx(conn, &op.key);
                    let operation = if as_batch {
                        batch(ctx, vec![op])
                    } else {
                        single(ctx, op)
                    };
                    answer(self.send(operation).await.expect("accepted"))
                }

                /// Applies `op` with no identity, so it leaves no evidence.
                async fn other(&self, op: ClientOp) {
                    let ctx = http_ctx(&user("bob"), &op.key);
                    self.send(single(ctx, ClientOp { id: None, ..op }))
                        .await
                        .expect("applied");
                }

                /// How often the backend is read while `op` of a key that is
                /// not in memory is answered.
                async fn cold_reads(&self, conn: ConnectionId, op: ClientOp) -> usize {
                    self.factory
                        .get_or_create(MAP_OR, hash_to_partition(&op.key))
                        .evict(&op.key, false);
                    let loads = || self.store.loads.load(std::sync::atomic::Ordering::SeqCst);
                    let before = loads();
                    self.answered(conn, false, op).await;
                    loads() - before
                }

                async fn or_slot(&self, key: &str) -> Option<RecordValue> {
                    self.stored_lww(MAP_OR, key).await
                }
            }

            /// TG-OR-009 (e): a skipped OR add whose tag this store applied and
            /// no longer holds, or holds as a tombstone, is answered with the
            /// tag's `OR_REMOVE` ahead of its ack; one whose tag is live is
            /// answered as always. Nothing changes and nobody else hears it.
            #[tokio::test]
            async fn a_skipped_or_add_whose_tag_is_gone_is_answered_with_its_remove() {
                let mut failures = Vec::new();
                let (key, tag) = ("k", tag_of("k"));
                for (state, named) in [
                    ("its tombstone is held", true),
                    ("its tombstone is pruned", true),
                    ("its key was removed as a whole", true),
                    ("its key is an LWW record now", true),
                    ("it is live alone", false),
                    ("it is live beside others", false),
                    ("its record was evicted over the null store", false),
                ] {
                    let null = state.ends_with("null store");
                    let rig = if null { null_rig() } else { rig() };
                    let (first, _first_rx) = rig.connect();
                    let add = op(Kind::OrAdd, key, Some("5"), ORIGIN_A, "v");
                    rig.answered(first, false, add.clone()).await;
                    let remove = op(Kind::OrRemove, key, None, ORIGIN_B, "");
                    match state {
                        "its tombstone is held" => rig.other(remove).await,
                        "its tombstone is pruned" => {
                            rig.other(remove).await;
                            rig.prune_epoch_one(&user("bob")).await;
                        }
                        "its key was removed as a whole" => {
                            let whole = op(Kind::LwwRemove, key, None, ORIGIN_B, "");
                            rig.other(on_or_map(whole)).await;
                        }
                        "its key is an LWW record now" => {
                            let put = op(Kind::LwwPut, key, None, ORIGIN_B, "w");
                            rig.other(on_or_map(put)).await;
                        }
                        "it is live beside others" => {
                            let beside = op(Kind::OrAdd, key, None, ORIGIN_B, "w");
                            rig.other(tagged(beside, "tag-beside")).await;
                        }
                        _ => {}
                    }
                    if null {
                        rig.factory
                            .get_or_create(MAP_OR, hash_to_partition(key))
                            .evict(key, false);
                        assert_eq!(rig.or_slot(key).await, None, "fixture: forgotten");
                    }

                    let (sender, mut sender_rx) = rig.connect();
                    let (other, mut other_rx) = rig.connect();
                    for conn in [sender, other] {
                        rig.watch(conn, "q", MAP_OR, Query::default());
                    }
                    let (slot, rows) = (rig.or_slot(key).await, rig.journaled());
                    for as_batch in [false, true] {
                        let what = format!("{state}, as a batch: {as_batch}");
                        let (events, ack) = rig.answered(sender, as_batch, add.clone()).await;
                        let expected = if named {
                            vec![removal(key, &tag)]
                        } else {
                            Vec::new()
                        };
                        if events != expected {
                            failures.push(format!("{what}: ahead of the ack {events:?}"));
                        }
                        if ack != or_ack("5") {
                            failures.push(format!("{what}: another ack than always"));
                        }
                        if rig.or_slot(key).await != slot {
                            failures.push(format!("{what}: the slot changed"));
                        }
                        if rig.journaled() != rows {
                            failures.push(format!("{what}: a journal entry"));
                        }
                        for (who, conn, rx) in [
                            ("the sender's queries", sender, &mut sender_rx),
                            ("a second connection", other, &mut other_rx),
                        ] {
                            let sent = rig.sent(conn, rx).await;
                            if !sent.0.is_empty() || !sent.1.is_empty() {
                                failures.push(format!("{what}: {who} got {sent:?}"));
                            }
                        }
                    }
                    let http = rig
                        .send(single(http_ctx(&user("alice"), key), add))
                        .await
                        .expect("accepted");
                    if answer(http) != (Vec::new(), or_ack("5")) {
                        failures.push(format!("{state}: an HTTP client is told"));
                    }
                }
                assert!(failures.is_empty(), "\n  {}", failures.join("\n  "));
            }

            /// TG-OR-009 (e): an add with no evidence that meets its tag's
            /// tombstone is suppressed and answered with the remove. One with
            /// an identity is marked all the same, so its next copy is skipped
            /// and named after the tombstone is pruned, and not stored.
            #[tokio::test]
            async fn an_or_add_a_tombstone_suppresses_is_answered_with_its_remove() {
                for as_batch in [false, true] {
                    let rig = rig();
                    let (conn, _rx) = rig.connect();
                    let named = (vec![removal("k", &tag_of("k"))], or_ack("5"));
                    rig.other(op(Kind::OrRemove, "k", None, ORIGIN_B, "")).await;
                    let add = op(Kind::OrAdd, "k", Some("5"), ORIGIN_A, "v");
                    let anonymous = ClientOp {
                        op_origin: None,
                        ..add.clone()
                    };
                    let rows = rig.journaled();
                    for copy in ["first", "second"] {
                        assert_eq!(
                            rig.answered(conn, as_batch, anonymous.clone()).await,
                            named,
                            "the {copy} copy without an origin"
                        );
                    }
                    assert_eq!(
                        rig.answered(conn, as_batch, add.clone()).await,
                        named,
                        "the first copy of an op with an identity"
                    );
                    assert_eq!(rig.journaled(), rows, "nothing is journaled");
                    assert_eq!(
                        rig.cold_reads(conn, anonymous).await,
                        1,
                        "the merge's own read answers a suppressed add"
                    );

                    rig.prune_epoch_one(&user("bob")).await;
                    let pruned = rig.or_slot("k").await;
                    assert!(!slot_holds_or_tag(pruned.as_ref(), &tag_of("k")), "fixture");
                    assert_eq!(
                        rig.answered(conn, as_batch, add).await,
                        named,
                        "the copy after the prune is skipped by its mark and named"
                    );
                    assert_eq!(rig.or_slot("k").await, pruned, "and not stored");
                }
            }

            /// TG-OR-009 (e): without proof that the tag was removed the answer
            /// is the ack alone, and a slot that cannot be read is no proof
            /// either way: the op is refused as transient and keeps its mark.
            #[tokio::test]
            #[allow(clippy::too_many_lines)]
            async fn an_or_add_is_not_called_removed_without_proof() {
                let mut failures = Vec::new();
                let mut check = |what: &str, got: (Vec<ServerEventPayload>, Vec<u8>), want| {
                    if got != want {
                        failures.push(format!("{what}: ahead of the ack {:?}", got.0));
                    }
                };
                let alice = user("alice");
                let tag = tag_of("k");
                let add = op(Kind::OrAdd, "k", Some("5"), ORIGIN_A, "v");
                let remove = op(Kind::OrRemove, "k", None, ORIGIN_B, "");
                let plain = (Vec::new(), or_ack("5"));
                let named = (vec![removal("k", &tag)], or_ack("5"));

                // A floor says that some ack accepted the add, not that this
                // store ever held it.
                let floored = rig();
                let (conn, _rx) = floored.connect();
                raise(&floored, ws_ctx(conn, "k"), floors(&[(ORIGIN_A, 6)])).await;
                check(
                    "skipped by a floor, the tag absent",
                    floored.answered(conn, false, add.clone()).await,
                    plain.clone(),
                );
                assert_eq!(floored.or_slot("k").await, None, "fixture: skipped");
                floored.other(remove.clone()).await;
                check(
                    "skipped by a floor, the tombstone held",
                    floored.answered(conn, false, add.clone()).await,
                    named.clone(),
                );

                // A tag the leaf cannot take is absent because its value is
                // stored under a minted one.
                let reminted = rig();
                let (conn, _rx) = reminted.connect();
                let inadmissible = tagged(add.clone(), "bad|tag");
                for copy in ["first", "second, skipped by its mark"] {
                    check(
                        &format!("an inadmissible tag, the {copy}"),
                        reminted.answered(conn, false, inadmissible.clone()).await,
                        plain.clone(),
                    );
                }
                let (live, _) = read_or_map(&reminted.factory, MAP_OR, "k").await;
                assert_eq!(live.len(), 1, "fixture: one value, one entry: {live:?}");

                // Never seen here: applied, however old it looks.
                let unseen = rig();
                let (conn, _rx) = unseen.connect();
                check(
                    "never seen",
                    unseen.answered(conn, false, add.clone()).await,
                    plain.clone(),
                );
                assert_eq!(
                    read_or_map(&unseen.factory, MAP_OR, "k").await.0,
                    std::slice::from_ref(&tag),
                    "an add without evidence and without a tombstone is applied"
                );

                // A live tag holding another value sends the add to its minted
                // tag; a tombstone of that one says nothing about the op's own.
                let collided = still_rig();
                let (conn, _rx) = collided.connect();
                collided.other(add.clone()).await;
                let next = collided.next_stamp();
                let mut remove_minted = remove.clone();
                remove_minted.or_tag = Some(Some(format!(
                    "{}:{}:{}",
                    next.millis,
                    next.counter + 2,
                    next.node_id
                )));
                collided.other(remove_minted).await;
                let other_value = op(Kind::OrAdd, "k", Some("5"), ORIGIN_A, "w");
                check(
                    "the minted tag is a tombstone, the op's own is live",
                    collided.answered(conn, false, other_value).await,
                    plain.clone(),
                );
                assert_eq!(
                    read_or_map(&collided.factory, MAP_OR, "k").await.0,
                    [tag],
                    "fixture: the minted tag was suppressed"
                );

                let unread = rig();
                let (conn, _rx) = unread.connect();
                unread.answered(conn, false, add.clone()).await;
                unread.other(remove).await;
                unread.prune_epoch_one(&alice).await;
                unread
                    .factory
                    .get_or_create(MAP_OR, hash_to_partition("k"))
                    .evict("k", false);
                unread.store.reject_reads_to("k");
                for as_batch in [false, true] {
                    let ctx = ws_ctx(conn, "k");
                    let copy = if as_batch {
                        batch(ctx, vec![add.clone()])
                    } else {
                        single(ctx, add.clone())
                    };
                    match unread.send(copy).await {
                        Err(OperationError::Internal(_)) => {}
                        Err(other) => panic!("an unreadable slot: {other:?}"),
                        Ok(resp) => check(
                            &format!("an unreadable slot is acknowledged, as a batch {as_batch}"),
                            answer(resp),
                            (Vec::new(), Vec::new()),
                        ),
                    }
                }
                unread.store.reject_read_keys.lock().remove("k");
                check(
                    "the next copy is skipped by the same mark and named",
                    unread.answered(conn, false, add.clone()).await,
                    named,
                );
                assert_eq!(
                    unread.cold_reads(conn, add).await,
                    1,
                    "one look answers a skipped replay"
                );
                assert!(failures.is_empty(), "\n  {}", failures.join("\n  "));
            }
        }

        /// A client op's replay mark survives a crash through its own WAL
        /// frame (TG-WAL-016): recovery rebuilds the marks of the frames it
        /// replays and the next service seeds them, so a re-send of such an
        /// op after the restart is acknowledged and not applied again.
        ///
        /// Each life of a node runs on its own current-thread runtime over one
        /// memory engine that outlives it. A crash drops the life's tasks
        /// without a drain while the engine refuses, so nothing more is
        /// stored; the next life reopens the WAL directory and recovers.
        mod restart {
            use std::path::Path;
            use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};

            use metrics_exporter_prometheus::PrometheusRecorder;

            use super::*;
            use crate::storage::datastores::engine_store::EngineMapDataStore;
            use crate::storage::datastores::kv_engine::{
                BatchOp, KeyRange, KvCapabilities, KvEngine, KvError, KvResult, KvSnapshot,
                MemKvEngine, WriteBatch, WriteOptions,
            };
            use crate::storage::datastores::rocks_engine::{OpenMode, RocksConfig, RocksKvEngine};
            use crate::storage::datastores::{
                WalBootstrap, WriteBehindConfig, WriteBehindDataStore,
            };
            use crate::storage::map_data_store::wal_partition;
            use crate::storage::wal::{
                OpMark, RecoveredOpMark, Wal, WalEntry, WalFsyncPolicy, WalOp, WalRecovery,
                WalWriter,
            };

            const ACCEPT: u8 = 0;
            const REFUSE_ALL: u8 = 1;
            const REFUSE_KEY: u8 = 2;

            /// The memory engine behind a switch: it accepts every write,
            /// refuses every write, or refuses the writes that hold a row of
            /// one key, with an error that says nothing of its health.
            struct SwitchEngine {
                inner: MemKvEngine,
                mode: AtomicU8,
                key: Mutex<Vec<u8>>,
            }

            impl SwitchEngine {
                fn new() -> Arc<Self> {
                    Arc::new(Self {
                        inner: MemKvEngine::new(),
                        mode: AtomicU8::new(ACCEPT),
                        key: Mutex::new(Vec::new()),
                    })
                }

                fn accept(&self) {
                    self.mode.store(ACCEPT, AtomicOrdering::SeqCst);
                }

                fn refuse_all(&self) {
                    self.mode.store(REFUSE_ALL, AtomicOrdering::SeqCst);
                }

                /// Refuses every write holding a row whose engine key ends
                /// with `key`: its record row and its version row.
                fn refuse_key(&self, key: &str) {
                    *self.key.lock() = key.as_bytes().to_vec();
                    self.mode.store(REFUSE_KEY, AtomicOrdering::SeqCst);
                }
            }

            impl KvEngine for SwitchEngine {
                fn capabilities(&self) -> KvCapabilities {
                    self.inner.capabilities()
                }

                fn get(&self, key: &[u8]) -> KvResult<Option<Vec<u8>>> {
                    self.inner.get(key)
                }

                fn write(&self, batch: WriteBatch, opts: WriteOptions) -> KvResult<()> {
                    let refuse = match self.mode.load(AtomicOrdering::SeqCst) {
                        REFUSE_ALL => true,
                        REFUSE_KEY => {
                            let key = self.key.lock();
                            batch.ops().iter().any(|op| match op {
                                BatchOp::Put { key: k, .. } | BatchOp::Delete { key: k } => {
                                    k.ends_with(&key)
                                }
                                BatchOp::DeleteRange { .. } => false,
                            })
                        }
                        _ => false,
                    };
                    if refuse {
                        return Err(KvError::Other(anyhow::anyhow!("the engine refuses writes")));
                    }
                    self.inner.write(batch, opts)
                }

                fn delete(&self, key: &[u8], opts: WriteOptions) -> KvResult<()> {
                    self.inner.delete(key, opts)
                }

                fn delete_range(
                    &self,
                    start: &[u8],
                    end: &[u8],
                    opts: WriteOptions,
                ) -> KvResult<()> {
                    self.inner.delete_range(start, end, opts)
                }

                fn snapshot(&self) -> KvResult<Box<dyn KvSnapshot + '_>> {
                    self.inner.snapshot()
                }

                fn ingest(
                    &self,
                    range: KeyRange,
                    sorted: Vec<(Vec<u8>, Vec<u8>)>,
                    opts: WriteOptions,
                ) -> KvResult<()> {
                    self.inner.ingest(range, sorted, opts)
                }

                fn sync(&self) -> KvResult<()> {
                    self.inner.sync()
                }

                fn shutdown(&self) -> KvResult<()> {
                    self.inner.shutdown()
                }
            }

            const SKIPPED_MARK: &str = r#"topgun_op_replay_skipped_total{evidence="mark"}"#;

            /// One life of a node.
            struct Life {
                rt: tokio::runtime::Runtime,
                recorder: PrometheusRecorder,
                svc: Arc<CrdtService>,
                factory: Arc<RecordStoreFactory>,
                journal: Arc<JournalStore>,
                store: Arc<WriteBehindDataStore>,
                inner: Arc<EngineMapDataStore<SwitchEngine>>,
                wal: Weak<WalWriter>,
            }

            /// Starts a life as the server does: the store over the engine,
            /// the WAL recovered into it, the write-behind store above the
            /// highest sequence seen, the service over that.
            fn start(engine: &Arc<SwitchEngine>, wal_dir: &Path) -> Life {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let recorder = PrometheusBuilder::new().build_recorder();
                let journal = Arc::new(JournalStore::new(100_000));
                let (svc, factory, store, inner, wal) =
                    metrics::with_local_recorder(&recorder, || {
                        rt.block_on(async {
                            let inner =
                                Arc::new(EngineMapDataStore::open(Arc::clone(engine)).unwrap());
                            let dyn_inner: Arc<dyn MapDataStore> = inner.clone();
                            let writer = WalWriter::open_over_store(
                                wal_dir.to_path_buf(),
                                WalFsyncPolicy::PerOp,
                                Arc::clone(&dyn_inner),
                            )
                            .unwrap();
                            WalRecovery::new(Arc::clone(&writer), Vec::new())
                                .run(Arc::clone(&dyn_inner))
                                .await
                                .unwrap();
                            let sequence_start = writer.max_observed_sequence().await.unwrap() + 1;
                            let wal = Arc::downgrade(&writer);
                            let store = WriteBehindDataStore::new_with_wal(
                                dyn_inner,
                                WriteBehindConfig::default(),
                                Some(WalBootstrap {
                                    wal: writer as Arc<dyn Wal>,
                                    sequence_start,
                                }),
                            );
                            let factory = Arc::new(RecordStoreFactory::new(
                                StorageConfig::default(),
                                Arc::clone(&store) as Arc<dyn MapDataStore>,
                                Vec::new(),
                            ));
                            let svc = Arc::new(
                                CrdtService::new(
                                    Arc::clone(&factory),
                                    Arc::new(ConnectionRegistry::new()),
                                    make_validator(),
                                    Arc::new(QueryRegistry::new()),
                                    Arc::new(SchemaService::new()),
                                )
                                .with_journal(Arc::clone(&journal)),
                            );
                            (svc, factory, store, inner, wal)
                        })
                    });
                Life {
                    rt,
                    recorder,
                    svc,
                    factory,
                    journal,
                    store,
                    inner,
                    wal,
                }
            }

            impl Life {
                fn send(&self, op: Operation) -> OperationResponse {
                    self.rt.block_on(Arc::clone(&self.svc).oneshot(op)).unwrap()
                }

                /// Sends `op` as `who`.
                fn apply(&self, who: &Principal, op: ClientOp) {
                    let key = op.key.clone();
                    self.send(single(http_ctx(who, &key), op));
                }

                fn journaled(&self) -> usize {
                    self.journal.read(0, 100_000, None, None).0.len()
                }

                /// The replays skipped by a mark; the series is registered
                /// at zero, so `Some(0.0)` until one is.
                fn skipped_by_mark(&self) -> Option<f64> {
                    series(&self.recorder, SKIPPED_MARK)
                }

                /// Stores everything buffered; the engine must accept.
                fn flush(&self) {
                    self.rt.block_on(async {
                        self.store.soft_flush().await.unwrap();
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(15);
                        while !self.store.test_is_idle() {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "the flush never left the buffer idle"
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        }
                    });
                }

                fn lww_value(&self, key: &str) -> Option<Value> {
                    let store = self.factory.get_or_create(MAP_LWW, hash_to_partition(key));
                    match self
                        .rt
                        .block_on(store.get(key, false))
                        .unwrap()
                        .map(|r| r.value)
                    {
                        Some(RecordValue::Lww { value, .. }) => Some(value),
                        _ => None,
                    }
                }

                fn or_tags(&self, key: &str) -> (Vec<String>, Vec<String>) {
                    self.rt.block_on(read_or_map(&self.factory, MAP_OR, key))
                }

                fn stored(&self, map: &str, key: &str) -> bool {
                    self.rt
                        .block_on(self.inner.load(map, key))
                        .unwrap()
                        .is_some()
                }

                fn stored_watermark(&self, partition: u32) -> u64 {
                    self.inner
                        .applied_watermarks()
                        .unwrap()
                        .unwrap()
                        .by_partition[partition as usize]
                }

                /// A `kill -9` while the engine refuses: every task of the
                /// life is dropped on this thread without a drain, and no
                /// handle of its stores survives. Returns once its WAL
                /// writer is gone, so the next life can reopen the directory.
                fn crash(self) {
                    let Self {
                        rt,
                        svc,
                        factory,
                        store,
                        inner,
                        wal,
                        ..
                    } = self;
                    let store_weak = Arc::downgrade(&store);
                    drop((svc, factory, store, inner));
                    rt.shutdown_background();
                    assert!(
                        store_weak.upgrade().is_none(),
                        "no task of the crashed life holds its write-behind store"
                    );
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                    while wal.upgrade().is_some() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "the WAL writer was never released"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                }
            }

            /// Registers the maps with one stored write each, so no write of
            /// the test waits on a map registration the engine refuses.
            fn register(life: &Life) {
                let alice = user("alice");
                life.apply(&alice, op(Kind::LwwPut, "registered", None, ORIGIN_A, "r"));
                life.apply(&alice, op(Kind::OrAdd, "registered", None, ORIGIN_A, "r"));
                life.flush();
            }

            /// Puts `key` into the state an op of `kind` acts on, stored.
            fn seed(life: &Life, kind: Kind, key: &str) {
                let alice = user("alice");
                match kind {
                    Kind::LwwPut | Kind::OrAdd => {}
                    Kind::LwwRemove => {
                        life.apply(&alice, op(Kind::LwwPut, key, None, ORIGIN_A, "seed"));
                    }
                    Kind::OrRemove => {
                        life.apply(&alice, op(Kind::OrAdd, key, None, ORIGIN_A, "seed"));
                    }
                }
                life.flush();
            }

            /// Bob's write of `key` after the restart, newer than alice's op
            /// of `kind`, and what it leaves.
            fn bobs_write(kind: Kind, key: &str) -> ClientOp {
                match kind {
                    Kind::LwwPut | Kind::LwwRemove => {
                        op(Kind::LwwPut, key, Some("1"), ORIGIN_B, "v2")
                    }
                    Kind::OrAdd | Kind::OrRemove => {
                        let mut add = op(Kind::OrAdd, key, Some("1"), ORIGIN_B, "v2");
                        if let Some(Some(record)) = add.or_record.as_mut() {
                            record.tag = "tag-bob".to_string();
                        }
                        add
                    }
                }
            }

            /// Bob's write is still what the key holds.
            fn assert_bobs_write_stays(life: &Life, kind: Kind, key: &str) {
                match kind {
                    Kind::LwwPut | Kind::LwwRemove => assert_eq!(
                        life.lww_value(key),
                        Some(Value::String("v2".into())),
                        "{kind:?}: the resend must not undo bob's newer write"
                    ),
                    Kind::OrAdd | Kind::OrRemove => assert!(
                        life.or_tags(key).0.contains(&"tag-bob".to_string()),
                        "{kind:?}: bob's entry stays"
                    ),
                }
            }

            fn newest_segment(wal_dir: &Path) -> std::path::PathBuf {
                let mut segments: Vec<_> = std::fs::read_dir(wal_dir)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .filter(|p| {
                        let name = p.file_name().unwrap().to_string_lossy().into_owned();
                        name.starts_with("stream-") && p.extension().is_some_and(|ext| ext == "log")
                    })
                    .collect();
                segments.sort();
                segments.pop().expect("a stream segment")
            }

            /// Case 1: a resend after a crash of an op whose frame was above
            /// the watermark is not applied again; bob's newer write stays
            /// and the journal holds no entry for the resend.
            #[test]
            fn a_resend_after_a_crash_of_an_op_whose_frame_was_above_the_watermark_is_not_applied_again(
            ) {
                for kind in KINDS {
                    let engine = SwitchEngine::new();
                    let dir = tempfile::tempdir().unwrap();
                    let (alice, bob) = (user("alice"), user("bob"));
                    let life = start(&engine, dir.path());
                    register(&life);
                    seed(&life, kind, "k");
                    engine.refuse_all();
                    let a = op(kind, "k", Some("5"), ORIGIN_A, "v1");
                    life.apply(&alice, a.clone());
                    life.crash();

                    engine.accept();
                    let life = start(&engine, dir.path());
                    life.apply(&bob, bobs_write(kind, "k"));
                    let before = life.journaled();
                    life.apply(&alice, a);
                    assert_eq!(
                        life.skipped_by_mark(),
                        Some(1.0),
                        "{kind:?}: skipped by its mark"
                    );
                    assert_eq!(
                        life.journaled(),
                        before,
                        "{kind:?}: the resend is not journaled"
                    );
                    assert_bobs_write_stays(&life, kind, "k");
                    life.crash();
                }
            }

            /// A key of `map` in `key`'s WAL partition other than `key`.
            fn partition_mate(map: &str, key: &str, prefix: &str) -> String {
                let p = wal_partition(map, key);
                (0..u32::MAX)
                    .map(|i| format!("{prefix}{i}"))
                    .find(|k| k != key && wal_partition(map, k) == p)
                    .unwrap()
            }

            /// Case 1, the gate's variant: a frame whose key a later write
            /// stored before the crash is discarded by the version gate at
            /// the next recovery, and its op is still marked. The later
            /// write is stored by a recovery that refuses the earlier frame
            /// of another key of the partition, which keeps the watermark
            /// below the marked frame.
            #[test]
            fn a_resend_of_an_op_whose_frame_the_gate_discards_is_not_applied_again() {
                let engine = SwitchEngine::new();
                let dir = tempfile::tempdir().unwrap();
                let (alice, bob) = (user("alice"), user("bob"));
                let holder = partition_mate(MAP_LWW, "k", "holder-");

                let life = start(&engine, dir.path());
                register(&life);
                engine.refuse_all();
                life.apply(&bob, op(Kind::LwwPut, &holder, None, ORIGIN_B, "h"));
                let a = op(Kind::LwwPut, "k", Some("5"), ORIGIN_A, "v1");
                life.apply(&alice, a.clone());
                life.apply(&bob, op(Kind::LwwPut, "k", Some("1"), ORIGIN_B, "v2"));
                life.crash();

                // The second life's recovery stores alice's and bob's frames
                // of `k` and refuses the holder's, below them.
                engine.refuse_key(&holder);
                let life = start(&engine, dir.path());
                assert!(life.stored(MAP_LWW, "k"), "precondition: `k` is stored");
                assert!(!life.stored(MAP_LWW, &holder));
                life.crash();

                engine.accept();
                let life = start(&engine, dir.path());
                let before = life.journaled();
                life.apply(&alice, a);
                assert_eq!(life.skipped_by_mark(), Some(1.0), "skipped by its mark");
                assert_eq!(life.journaled(), before);
                assert_eq!(life.lww_value("k"), Some(Value::String("v2".into())));
                life.crash();
            }

            /// Case 2: alice's op A and bob's subsuming B on one key are
            /// coalesced; a flush of other keys commits while B stays
            /// queued; after a crash before B is stored, a resend of A is
            /// skipped and the key keeps B's value.
            #[test]
            fn a_coalesced_earlier_op_survives_a_crash() {
                const KEY: &str = "the-key-under-test";
                for kind in [Kind::LwwPut, Kind::LwwRemove] {
                    let engine = SwitchEngine::new();
                    let dir = tempfile::tempdir().unwrap();
                    let (alice, bob) = (user("alice"), user("bob"));
                    let p = wal_partition(MAP_LWW, KEY);

                    let life = start(&engine, dir.path());
                    register(&life);
                    seed(&life, kind, KEY);
                    engine.refuse_all();
                    let mate = partition_mate(MAP_LWW, KEY, "o-mate-");
                    let mut others = vec![mate];
                    others.extend((0..999).map(|i| format!("o-{i}")));
                    for other in &others {
                        let mut unmarked = op(Kind::LwwPut, other, None, ORIGIN_B, "o");
                        unmarked.op_origin = None;
                        life.apply(&bob, unmarked);
                    }
                    let a = op(kind, KEY, Some("5"), ORIGIN_A, "v1");
                    life.apply(&alice, a.clone());
                    let a_seq = life.store.test_max_assigned_wal_sequence(p);
                    let pending: Vec<u64> = life
                        .store
                        .test_pending_wal_sequences(p)
                        .into_iter()
                        .map(|(seq, _)| seq)
                        .collect();
                    assert!(
                        pending.contains(&a_seq)
                            && !life.store.test_in_flight_wal_sequences(p).contains(&a_seq),
                        "{kind:?}: A is queued, not held by a flush pass"
                    );
                    let mut b = op(Kind::LwwPut, KEY, None, ORIGIN_B, "v2");
                    b.op_origin = None;
                    life.apply(&bob, b);

                    engine.refuse_key(KEY);
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                    life.rt.block_on(async {
                        loop {
                            let mut all = true;
                            for other in &others {
                                if life.inner.load(MAP_LWW, other).await.unwrap().is_none() {
                                    all = false;
                                    break;
                                }
                            }
                            if all {
                                break;
                            }
                            assert!(
                                std::time::Instant::now() < deadline,
                                "{kind:?}: the pass of the other keys was never accepted"
                            );
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    });
                    let stored = life
                        .rt
                        .block_on(life.inner.load(MAP_LWW, KEY))
                        .unwrap()
                        .and_then(|v| match v {
                            RecordValue::Lww { value, .. } => Some(value),
                            _ => None,
                        });
                    assert_eq!(
                        stored,
                        (kind == Kind::LwwRemove).then(|| Value::String("seed".into())),
                        "{kind:?}: neither A nor B of the key under test is stored"
                    );
                    let watermark = life.stored_watermark(p);
                    assert!(
                        watermark < a_seq,
                        "{kind:?}: the stored watermark {watermark} of A's partition stays \
                         below A's sequence {a_seq}"
                    );
                    life.crash();

                    engine.accept();
                    let life = start(&engine, dir.path());
                    let before = life.journaled();
                    life.apply(&alice, a);
                    assert_eq!(
                        life.skipped_by_mark(),
                        Some(1.0),
                        "{kind:?}: skipped by its mark"
                    );
                    assert_eq!(life.journaled(), before);
                    assert_eq!(
                        life.lww_value(KEY),
                        Some(Value::String("v2".into())),
                        "{kind:?}: the key keeps B's value"
                    );
                    life.crash();
                }
            }

            /// Case 3: an op flushed before the crash has its frame at or
            /// below the watermark, so its resend is applied again.
            #[test]
            fn a_resend_of_an_op_flushed_before_the_crash_is_applied_again() {
                for kind in KINDS {
                    let engine = SwitchEngine::new();
                    let dir = tempfile::tempdir().unwrap();
                    let alice = user("alice");
                    let life = start(&engine, dir.path());
                    register(&life);
                    seed(&life, kind, "k");
                    let a = op(kind, "k", Some("5"), ORIGIN_A, "v1");
                    life.apply(&alice, a.clone());
                    life.flush();
                    engine.refuse_all();
                    life.crash();

                    engine.accept();
                    let life = start(&engine, dir.path());
                    let before = life.journaled();
                    life.apply(&alice, a);
                    assert_eq!(life.skipped_by_mark(), Some(0.0), "{kind:?}");
                    assert_eq!(
                        life.journaled() - before,
                        reapplied_entries(kind),
                        "{kind:?}: applied again"
                    );
                    life.crash();
                }
            }

            /// Case 4: an op whose frame was cut is applied once when resent.
            #[test]
            fn a_resend_of_an_op_whose_frame_was_cut_is_applied_once() {
                for kind in KINDS {
                    let engine = SwitchEngine::new();
                    let dir = tempfile::tempdir().unwrap();
                    let alice = user("alice");
                    let life = start(&engine, dir.path());
                    register(&life);
                    seed(&life, kind, "k");
                    engine.refuse_all();
                    let segment = newest_segment(dir.path());
                    let intact = std::fs::metadata(&segment).unwrap().len();
                    let a = op(kind, "k", Some("5"), ORIGIN_A, "v1");
                    life.apply(&alice, a.clone());
                    life.crash();
                    assert!(std::fs::metadata(&segment).unwrap().len() > intact);
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(&segment)
                        .unwrap()
                        .set_len(intact)
                        .unwrap();

                    engine.accept();
                    let life = start(&engine, dir.path());
                    let before = life.journaled();
                    life.apply(&alice, a);
                    assert_eq!(life.skipped_by_mark(), Some(0.0), "{kind:?}");
                    assert_eq!(life.journaled() - before, 1, "{kind:?}: applied once");
                    life.crash();
                }
            }

            /// Case 5: an op whose frame recovery could not store is applied
            /// when resent: no mark without the effect.
            #[test]
            fn a_resend_of_an_op_whose_frame_recovery_could_not_apply_is_applied() {
                const KEY: &str = "the-key-under-test";
                for kind in KINDS {
                    let engine = SwitchEngine::new();
                    let dir = tempfile::tempdir().unwrap();
                    let alice = user("alice");
                    let life = start(&engine, dir.path());
                    register(&life);
                    seed(&life, kind, KEY);
                    engine.refuse_all();
                    let a = op(kind, KEY, Some("5"), ORIGIN_A, "v1");
                    life.apply(&alice, a.clone());
                    life.crash();

                    engine.refuse_key(KEY);
                    let life = start(&engine, dir.path());
                    engine.accept();
                    let before = life.journaled();
                    life.apply(&alice, a);
                    assert_eq!(life.skipped_by_mark(), Some(0.0), "{kind:?}");
                    assert_eq!(life.journaled() - before, 1, "{kind:?}: applied");
                    life.crash();
                }
            }

            /// A store whose WAL recovery left `marks` to hand out, with a
            /// service over it.
            fn seeded(
                wal_dir: &Path,
                marks: Vec<RecoveredOpMark>,
            ) -> (
                tokio::runtime::Runtime,
                PrometheusRecorder,
                Arc<CrdtService>,
                Arc<JournalStore>,
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let recorder = PrometheusBuilder::new().build_recorder();
                let journal = Arc::new(JournalStore::new(1000));
                let svc = metrics::with_local_recorder(&recorder, || {
                    rt.block_on(async {
                        let inner: Arc<dyn MapDataStore> = Arc::new(
                            crate::storage::map_data_store::WatermarkKeeping::new(NullDataStore),
                        );
                        let writer = WalWriter::open_over_store(
                            wal_dir.to_path_buf(),
                            WalFsyncPolicy::None,
                            Arc::clone(&inner),
                        )
                        .unwrap();
                        writer.deposit_recovered_op_marks(marks);
                        let store = WriteBehindDataStore::new_with_wal(
                            inner,
                            WriteBehindConfig::default(),
                            Some(WalBootstrap {
                                wal: writer as Arc<dyn Wal>,
                                sequence_start: 1,
                            }),
                        );
                        let factory = Arc::new(RecordStoreFactory::new(
                            StorageConfig::default(),
                            store as Arc<dyn MapDataStore>,
                            Vec::new(),
                        ));
                        Arc::new(
                            CrdtService::new(
                                factory,
                                Arc::new(ConnectionRegistry::new()),
                                make_validator(),
                                Arc::new(QueryRegistry::new()),
                                Arc::new(SchemaService::new()),
                            )
                            .with_journal(Arc::clone(&journal)),
                        )
                    })
                });
                (rt, recorder, svc, journal)
            }

            fn recovered(key: &str, id: u64) -> RecoveredOpMark {
                RecoveredOpMark {
                    map: MAP_LWW.to_string(),
                    key: key.to_string(),
                    mark: OpMark {
                        tenant: None,
                        principal_id: "alice".to_string(),
                        kind: PrincipalKind::User,
                        origin: OpOrigin::from_hex(ORIGIN_A).unwrap(),
                        id,
                    },
                }
            }

            /// The service seeds the marks its store's recovery rebuilt:
            /// a resend of a seeded op is a replay by its mark, found in the
            /// key's own partition, not the frame's WAL partition. Two
            /// frames of one op (applied twice before the crash) give one
            /// mark.
            #[test]
            fn the_service_seeds_the_recovered_marks_into_the_keys_partition() {
                let key = (0..u32::MAX)
                    .map(|i| format!("s{i}"))
                    .find(|k| wal_partition(MAP_LWW, k) != hash_to_partition(k))
                    .unwrap();
                let dir = tempfile::tempdir().unwrap();
                let (rt, recorder, svc, journal) =
                    seeded(dir.path(), vec![recovered(&key, 5), recovered(&key, 5)]);
                assert_eq!(
                    series(&recorder, MARKS),
                    Some(1.0),
                    "one mark for two frames"
                );
                let resp = rt
                    .block_on(Arc::clone(&svc).oneshot(single(
                        http_ctx(&user("alice"), &key),
                        op(Kind::LwwPut, &key, Some("5"), ORIGIN_A, "v"),
                    )))
                    .unwrap();
                assert_eq!(ack_of(&resp).last_id, "5", "the replay is acked");
                assert_eq!(series(&recorder, SKIPPED_MARK), Some(1.0));
                assert_eq!(journal.read(0, 1000, None, None).0.len(), 0);
                let resp = rt
                    .block_on(Arc::clone(&svc).oneshot(single(
                        http_ctx(&user("alice"), &key),
                        op(Kind::LwwPut, &key, Some("6"), ORIGIN_A, "v"),
                    )))
                    .unwrap();
                assert_eq!(ack_of(&resp).last_id, "6");
                assert_eq!(
                    journal.read(0, 1000, None, None).0.len(),
                    1,
                    "an op with no mark is applied"
                );
            }

            /// Writes, through a WAL, one frame per WAL partition and
            /// sequence: 3870 LWW puts of distinct keys in every partition,
            /// marked or not, with the mix of the replay index's cap
            /// measurement: one principal, 1000 origins in rotation.
            fn write_cost_frames(
                engine: &Arc<RocksKvEngine>,
                wal_dir: &Path,
                marked: bool,
            ) -> usize {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    let inner: Arc<dyn MapDataStore> =
                        Arc::new(EngineMapDataStore::open(Arc::clone(engine)).unwrap());
                    let writer = WalWriter::open_over_store(
                        wal_dir.to_path_buf(),
                        WalFsyncPolicy::None,
                        Arc::clone(&inner),
                    )
                    .unwrap();
                    let per_partition = crate::storage::wal::MAX_RECOVERED_OP_MARKS_PER_PARTITION;
                    let origins: Vec<OpOrigin> = (0..1000u32)
                        .map(|i| OpOrigin::from_hex(&format!("{i:032x}")).unwrap())
                        .collect();
                    let mut counts = vec![0usize; topgun_core::PARTITION_COUNT as usize];
                    let mut written = 0usize;
                    let mut next_id = vec![1u64; origins.len()];
                    let total = per_partition * counts.len();
                    let mut counter = 0u64;
                    while written < total {
                        let key = format!("k-{counter}");
                        counter += 1;
                        let p = wal_partition(MAP_LWW, &key);
                        if counts[p as usize] == per_partition {
                            continue;
                        }
                        counts[p as usize] += 1;
                        let mut entry = WalEntry::new(
                            MAP_LWW.to_string(),
                            key,
                            WalOp::Store {
                                value: crate::storage::wal::WalStorePayload::Record(
                                    RecordValue::Lww {
                                        value: Value::String("8bytes!!".into()),
                                        timestamp: make_timestamp(),
                                        ttl_ms: None,
                                    },
                                ),
                            },
                            Some(make_timestamp()),
                            counts[p as usize] as u64,
                        );
                        if marked {
                            let o = written % origins.len();
                            entry.op_mark = Some(OpMark {
                                tenant: None,
                                principal_id: "user-0123456789".to_string(),
                                kind: PrincipalKind::User,
                                origin: origins[o],
                                id: next_id[o],
                            });
                            next_id[o] += 1;
                        }
                        writer.append(p, &entry).await.unwrap();
                        written += 1;
                    }
                    writer.sync().await.unwrap();
                    writer.finish(false).await.unwrap();
                    written
                })
            }

            /// Recovers `wal_dir` into an empty store, checks that it
            /// rebuilt `marks` marks, then builds a service over it, which
            /// seeds them; prints both times.
            fn recover_and_seed(
                engine: &Arc<RocksKvEngine>,
                wal_dir: &Path,
                label: &str,
                marks: usize,
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                let (recovery_time, store) = rt.block_on(async {
                    let inner: Arc<dyn MapDataStore> =
                        Arc::new(EngineMapDataStore::open(Arc::clone(engine)).unwrap());
                    let writer = WalWriter::open_over_store(
                        wal_dir.to_path_buf(),
                        WalFsyncPolicy::None,
                        Arc::clone(&inner),
                    )
                    .unwrap();
                    let started = std::time::Instant::now();
                    WalRecovery::new(Arc::clone(&writer), Vec::new())
                        .run(Arc::clone(&inner))
                        .await
                        .unwrap();
                    let recovery_time = started.elapsed();
                    // Taken and put back, a move: the cap dropped none.
                    let rebuilt = writer.take_recovered_op_marks();
                    assert_eq!(rebuilt.len(), marks, "{label}: no mark dropped");
                    writer.deposit_recovered_op_marks(rebuilt);
                    let store = WriteBehindDataStore::new_with_wal(
                        inner,
                        WriteBehindConfig::default(),
                        Some(WalBootstrap {
                            wal: writer as Arc<dyn Wal>,
                            sequence_start: 1 << 40,
                        }),
                    );
                    (recovery_time, store)
                });
                let factory = Arc::new(RecordStoreFactory::new(
                    StorageConfig::default(),
                    store as Arc<dyn MapDataStore>,
                    Vec::new(),
                ));
                let started = std::time::Instant::now();
                let svc = rt.block_on(async {
                    CrdtService::new(
                        factory,
                        Arc::new(ConnectionRegistry::new()),
                        make_validator(),
                        Arc::new(QueryRegistry::new()),
                        Arc::new(SchemaService::new()),
                    )
                });
                let new_time = started.elapsed();
                println!(
                    "{label}: recovery {:.3} s, CrdtService::new {:.3} s",
                    recovery_time.as_secs_f64(),
                    new_time.as_secs_f64()
                );
                drop(svc);
            }

            /// The production engine, in `dir`: the memory engine copies its
            /// whole map at every snapshot, which a recovery of 2^20 frames
            /// takes once per frame.
            fn cost_engine(dir: &tempfile::TempDir) -> Arc<RocksKvEngine> {
                Arc::new(
                    RocksKvEngine::open(
                        &dir.path().join("engine.rocksdb"),
                        OpenMode::CreateNew,
                        &RocksConfig::production(256 * 1024 * 1024, -1),
                    )
                    .unwrap(),
                )
            }

            /// Cost of recovering and seeding 1 048 770 marked frames, 3870
            /// in every WAL partition, so the cap drops none. Run alone in its
            /// own process, under `/usr/bin/time -l`, against its unmarked
            /// twin.
            #[test]
            #[ignore = "a measurement, run by hand under /usr/bin/time -l"]
            fn cost_of_recovering_and_seeding_marked_frames() {
                let dir = tempfile::tempdir().unwrap();
                let engine = cost_engine(&dir);
                let written = write_cost_frames(&engine, &dir.path().join("wal"), true);
                assert_eq!(written, 1_048_770);
                recover_and_seed(&engine, &dir.path().join("wal"), "marked", 1_048_770);
            }

            /// The unmarked twin of the measurement above.
            #[test]
            #[ignore = "a measurement, run by hand under /usr/bin/time -l"]
            fn cost_of_recovering_unmarked_frames() {
                let dir = tempfile::tempdir().unwrap();
                let engine = cost_engine(&dir);
                let written = write_cost_frames(&engine, &dir.path().join("wal"), false);
                assert_eq!(written, 1_048_770);
                recover_and_seed(&engine, &dir.path().join("wal"), "unmarked", 0);
            }
        }
    }
}
