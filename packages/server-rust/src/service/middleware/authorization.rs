//! Authorization middleware — RBAC policy enforcement for the operation pipeline.
//!
//! Intercepts every client `Operation` before it reaches domain services and
//! checks it against the configured `PolicyEvaluator`. Operations from trusted
//! origins (Forwarded, System, Backup, Wan) bypass policy evaluation entirely.
//! When no policies are configured the middleware passes all operations through,
//! preserving backward compatibility with deployments that do not use RBAC.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use tower::{Layer, Service};

use crate::service::domain::crdt::{classify_op, OpClass};
use crate::service::domain::sync::{PushRefusal, RefusedPushLog, REFUSED_PUSH_LOG};
use crate::service::operation::{
    CallerOrigin, Operation, OperationContext, OperationError, OperationResponse,
};
use crate::service::policy::{GateDecision, PermissionAction, PolicyDecision, PolicyEvaluator};
use crate::storage::map_data_store::{check_map_name, MapNameViolation};
use topgun_core::messages::sync::ORMapPushDiff;
use topgun_core::types::tenant_owns;

// ---------------------------------------------------------------------------
// AuthorizationLayer
// ---------------------------------------------------------------------------

/// Tower `Layer` that wraps an inner service with RBAC policy enforcement.
///
/// When `PolicyEvaluator` is provided, every `CallerOrigin::Client` operation
/// is checked before being forwarded to the inner service. A `None` evaluator
/// means RBAC is not configured — the layer is a no-op passthrough.
#[derive(Clone)]
pub struct AuthorizationLayer {
    evaluator: Arc<PolicyEvaluator>,
}

impl AuthorizationLayer {
    /// Creates a new layer with the given policy evaluator.
    #[must_use]
    pub fn new(evaluator: Arc<PolicyEvaluator>) -> Self {
        Self { evaluator }
    }
}

impl<S> Layer<S> for AuthorizationLayer {
    type Service = AuthorizationService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthorizationService {
            inner: Arc::new(parking_lot::Mutex::new(inner)),
            evaluator: Arc::clone(&self.evaluator),
            refused_push_log: &REFUSED_PUSH_LOG,
        }
    }
}

// ---------------------------------------------------------------------------
// AuthorizationService
// ---------------------------------------------------------------------------

/// Tower `Service` produced by `AuthorizationLayer`.
///
/// Holds a reference to the `PolicyEvaluator` (shared across all workers via
/// `Arc`). All transport handlers set `ctx.principal` eagerly before pipeline
/// dispatch, so the middleware reads only `ctx.principal`.
pub struct AuthorizationService<S> {
    /// Shared with the future of an OR-Map push, which calls the service only
    /// once the verdicts are in. A worker awaits one operation before it takes
    /// the next, so the lock is never contended and no other call comes between
    /// `poll_ready` and that late one. It is held for the call, never across an
    /// await.
    inner: Arc<parking_lot::Mutex<S>>,
    evaluator: Arc<PolicyEvaluator>,
    /// The process-wide limiter of the operator line for refused entries.
    refused_push_log: &'static RefusedPushLog,
}

impl<S> AuthorizationService<S>
where
    S: Service<Operation, Response = OperationResponse, Error = OperationError> + Send + 'static,
    S::Future: Send + 'static,
{
    /// Evaluates policies with a pre-resolved principal.
    fn call_with_principal(
        &mut self,
        op: Operation,
        principal: Option<topgun_core::Principal>,
    ) -> Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>> {
        let evaluator = Arc::clone(&self.evaluator);
        let (action, map_name) = classify_operation(&op);
        // Reserved internal keyspace guard (resource-keyed, not op-family-keyed).
        // No client-origin op — Client / HttpClient / Anonymous, all of which reach
        // this method — may target the server's own control-plane maps
        // (`_topgun_*` device credentials + tombstone cursors, `__topgun_*` RBAC
        // policies). This sits at the classification point so it fires for EVERY
        // client op family that names a map: writes (`OpBatch`/`ClientOp`/
        // `ORMapPushDiff`) AND reads (a NO_AUTH client must not enumerate the
        // credential-hash rows either). It runs BEFORE the `should_evaluate` gate
        // below, so the NO_AUTH `GateDecision::AllowAll` passthrough cannot skip it;
        // trusted origins never reach here (they early-return in `call`), so the
        // server's own internal writes to these maps stay exempt. Ops with an empty
        // `map_name` (bypass group, `SqlQuery`/`QuerySyncInit`)
        // cannot name a reserved map, so they fall through unaffected. For an
        // `OpBatch` EVERY op is inspected (not just the classified first one) —
        // each op is applied by its own `map_name`, so a reserved map in a
        // non-first position must still be rejected.
        if let Some(reserved) = reserved_target_map_name(&op, &map_name) {
            return Box::pin(async move { Err(OperationError::Forbidden { map_name: reserved }) });
        }
        // Map-name admission (TG-NAME-002). A name the shared rule refuses must
        // not reach a domain service: the write would be appended to the WAL and
        // acknowledged, and then refused by the store. Like the guard above this
        // sits BEFORE the `should_evaluate` gate, so the NO_AUTH
        // `GateDecision::AllowAll` passthrough cannot skip it, and it reads the
        // operation itself rather than the classified name, so an `OpBatch` is
        // refused for an inadmissible name in any position.
        if let Some((name, violation)) = inadmissible_map_name(&op) {
            let refusal = OperationError::invalid_map_name(name, violation);
            // The single-message paths answer a refusal with no frame, so this
            // line is the only place an operator sees it.
            MAP_NAME_REFUSAL_LOG.record(&refusal, Instant::now());
            return Box::pin(async move { Err(refusal) });
        }
        // Tenant boundary (TG-TEN-001). Before the `should_evaluate` gate and
        // before the bypass-group early return below, so neither `AllowAll`,
        // an operator's allow on `*`, the admin-subject bypass nor an operation
        // the policy never sees (locks, `QuerySyncInit`) can cross it.
        if evaluator.tenancy() {
            if let Some(map_name) = tenant_violation(&op, principal.as_ref(), &map_name) {
                return Box::pin(async move { Err(OperationError::Forbidden { map_name }) });
            }
        }
        let Some(action) = action else {
            return Box::pin(self.inner.lock().call(op));
        };
        // An `ORMapPushDiff` is judged entry by entry and goes on without the
        // denied ones (`TG-AUTHZ-004`): the refusal of a key would come out the
        // same at every sync, so its neighbours would never be stored. The
        // service must not see a denied entry, so it is called after the verdicts.
        // A push that names no key is judged below as the one keyless target.
        let op = match op {
            Operation::ORMapPushDiff { ctx, payload } if !payload.payload.entries.is_empty() => {
                let inner = Arc::clone(&self.inner);
                let log = self.refused_push_log;
                return Box::pin(async move {
                    let op = match evaluator.should_evaluate().await {
                        GateDecision::AllowAll => Operation::ORMapPushDiff { ctx, payload },
                        GateDecision::Evaluate => {
                            admit_push(&evaluator, principal.as_ref(), action, ctx, payload, log)
                                .await?
                        }
                        GateDecision::Deny => return Err(OperationError::Forbidden { map_name }),
                    };
                    let fut = inner.lock().call(op);
                    fut.await
                });
            }
            op => op,
        };
        let targets = extract_targets(&op, &map_name);
        let fut = self.inner.lock().call(op);
        Box::pin(async move {
            // Single fail-closed gate shared with the HTTP sync read path.
            // AllowAll = never-configured store (backward-compat passthrough);
            // Evaluate = configured store, run policy enforcement (default-deny
            // even if all rules were since deleted); Deny = store read failure,
            // so reject rather than silently open access on a backend outage.
            match evaluator.should_evaluate().await {
                GateDecision::AllowAll => fut.await,
                GateDecision::Evaluate => {
                    evaluate_and_dispatch(evaluator, principal, action, targets, fut).await
                }
                GateDecision::Deny => Err(OperationError::Forbidden { map_name }),
            }
        })
    }
}

impl<S> Service<Operation> for AuthorizationService<S>
where
    S: Service<Operation, Response = OperationResponse, Error = OperationError> + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = OperationResponse;
    type Error = OperationError;
    type Future = Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.lock().poll_ready(cx)
    }

    fn call(&mut self, op: Operation) -> Self::Future {
        let ctx = op.ctx();
        let caller_origin = ctx.caller_origin;
        // Trusted origins bypass policy evaluation entirely.
        if !matches!(
            caller_origin,
            CallerOrigin::Client | CallerOrigin::HttpClient | CallerOrigin::Anonymous
        ) {
            return Box::pin(self.inner.lock().call(op));
        }

        // Anonymous callers have no principal; pass None through RBAC evaluation.
        if caller_origin == CallerOrigin::Anonymous {
            return self.call_with_principal(op, None);
        }

        // All transport handlers (WebSocket, HTTP) set ctx.principal eagerly before
        // pipeline dispatch, so the middleware reads only ctx.principal.
        //
        // When auth is disabled at the server level (TOPGUN_NO_AUTH=true), WebSocket
        // connections arrive as CallerOrigin::Client with no principal. Rather than
        // returning Unauthorized immediately, fall through to call_with_principal with
        // None so the per-operation bypass group check in classify_operation() can
        // allow operations like PartitionMapRequest that do not require auth.
        let principal = ctx.principal.clone();
        if principal.is_none() {
            return self.call_with_principal(op, None);
        }

        self.call_with_principal(op, principal)
    }
}

// ---------------------------------------------------------------------------
// Operation classification helpers
// ---------------------------------------------------------------------------

/// One resource an operation touches: the map (or topic, counter) it names,
/// the key it writes when it names one, and the record conditions see, `Nil`
/// where the operation shows none.
struct Target {
    map_name: String,
    key: Option<String>,
    data: rmpv::Value,
}

/// Every resource an operation touches, each evaluated on its own
/// (`TG-AUTHZ-004`): one per op of an `OpBatch` and per key of an
/// `EntryProcessBatch`. The entries of an `ORMapPushDiff` are judged by
/// [`admit_push`]; only one without entries comes here. An operation that
/// names no key is one keyless target under its classified name, so a
/// `keyPattern` allow does not match it and a `keyPattern` deny applies.
fn extract_targets(op: &Operation, map_name: &str) -> Vec<Target> {
    let keyed = |key: &str, data: rmpv::Value| Target {
        map_name: map_name.to_string(),
        key: Some(key.to_string()),
        data,
    };
    let keyless = || Target {
        map_name: map_name.to_string(),
        key: None,
        data: rmpv::Value::Nil,
    };
    match op {
        Operation::OpBatch { payload, .. } => payload
            .payload
            .ops
            .iter()
            .map(|client_op| Target {
                map_name: client_op.map_name.clone(),
                key: Some(client_op.key.clone()),
                data: extract_op_data(client_op),
            })
            .collect(),
        Operation::ClientOp { payload, .. } => vec![keyed(
            &payload.payload.key,
            extract_op_data(&payload.payload),
        )],
        Operation::EntryProcess { payload, .. } => vec![keyed(&payload.key, rmpv::Value::Nil)],
        Operation::EntryProcessBatch { payload, .. } if !payload.keys.is_empty() => payload
            .keys
            .iter()
            .map(|key| keyed(key, rmpv::Value::Nil))
            .collect(),
        _ => vec![keyless()],
    }
}

/// The push without the entries whose key the policy denies, each judged as an
/// OR add on its key is; `Forbidden` when none is left.
///
/// The denied entries are counted and reported here: the sender is not told,
/// and the domain service never learns of them.
async fn admit_push(
    evaluator: &PolicyEvaluator,
    principal: Option<&topgun_core::Principal>,
    action: PermissionAction,
    ctx: OperationContext,
    mut payload: ORMapPushDiff,
    log: &RefusedPushLog,
) -> Result<Operation, OperationError> {
    let push = &mut payload.payload;
    let offered = push.entries.len();
    let mut admitted = Vec::with_capacity(offered);
    // Read once for the push: one message can carry tens of thousands of
    // entries, and a caller without any right has them all judged.
    let rules = evaluator.rules_for(principal, action, &push.map_name).await;
    for entry in std::mem::take(&mut push.entries) {
        let verdict = rules.decide(Some(&entry.key), &rmpv::Value::Nil);
        if verdict == PolicyDecision::Allow {
            admitted.push(entry);
        }
    }
    let denied = (offered - admitted.len()) as u64;
    if denied > 0 {
        PushRefusal::Policy.count(denied);
        log.report(
            PushRefusal::Policy,
            &push.map_name,
            ctx.connection_id,
            denied,
            None,
            Instant::now(),
        );
    }
    if admitted.is_empty() {
        return Err(OperationError::Forbidden {
            map_name: std::mem::take(&mut push.map_name),
        });
    }
    push.entries = admitted;
    Ok(Operation::ORMapPushDiff { ctx, payload })
}

/// Evaluates policies against a resolved principal and dispatches to the inner service.
async fn evaluate_and_dispatch<F>(
    evaluator: Arc<PolicyEvaluator>,
    principal: Option<topgun_core::Principal>,
    action: PermissionAction,
    targets: Vec<Target>,
    fut: F,
) -> Result<OperationResponse, OperationError>
where
    F: Future<Output = Result<OperationResponse, OperationError>>,
{
    // Every target is evaluated; one denied target refuses the whole
    // operation (fail-closed atomicity), attributed to that target's map.
    for target in targets {
        let decision = evaluator
            .evaluate_key(
                principal.as_ref(),
                action,
                &target.map_name,
                target.key.as_deref(),
                &target.data,
            )
            .await;
        if decision == PolicyDecision::Deny {
            return Err(OperationError::Forbidden {
                map_name: target.map_name,
            });
        }
    }
    fut.await
}

/// Reserved internal map-name prefixes. Maps under these belong to the server's
/// own control plane — `_topgun_*` (device credentials, tombstone cursors) and
/// `__topgun_*` (RBAC policies) — and must never be the target of a client-origin
/// operation. A single `_topgun_` match does NOT cover `__topgun_` (the second
/// character differs), so both are listed explicitly.
const RESERVED_MAP_PREFIXES: [&str; 2] = ["_topgun_", "__topgun_"];

/// Whether `map_name` names a reserved internal map (see [`RESERVED_MAP_PREFIXES`]).
/// Deliberately narrow: only the `_topgun_`/`__topgun_` families are reserved, so
/// other leading-underscore names (`_internal`, `tags`, …) stay valid. The prefix
/// match is ASCII-case-insensitive so a `_TOPGUN_*` variant cannot slip past the
/// guard if any downstream layer folds map-name case.
pub(crate) fn is_reserved_map_name(map_name: &str) -> bool {
    let bytes = map_name.as_bytes();
    RESERVED_MAP_PREFIXES.iter().any(|prefix| {
        let p = prefix.as_bytes();
        bytes.len() >= p.len() && bytes[..p.len()].eq_ignore_ascii_case(p)
    })
}

/// The reserved map name a client-origin op would target, if any.
///
/// `classify_operation` reports only `ops.first()`'s map for an `OpBatch`, but
/// `handle_op_batch` applies EVERY op by its own `map_name` — so the guard must
/// scan all of them, else a batch like `[{tags}, {_topgun_device_credentials}]`
/// smuggles a reserved write past the single-map check. For every other op family
/// the classified `map_name` is the one resource, so it is checked directly.
fn reserved_target_map_name(op: &Operation, classified_map_name: &str) -> Option<String> {
    if let Operation::OpBatch { payload, .. } = op {
        return payload
            .payload
            .ops
            .iter()
            .find(|client_op| is_reserved_map_name(&client_op.map_name))
            .map(|client_op| client_op.map_name.clone());
    }
    is_reserved_map_name(classified_map_name).then(|| classified_map_name.to_string())
}

/// The name to refuse `op` under when tenancy is on (TG-TEN-001), or `None`
/// when it may pass.
///
/// A principal without a tenant is refused everything but the exempt
/// operations, under the classified name (empty for an operation that names
/// nothing). A principal with tenant `t` is refused the first name the
/// operation carries that `t` does not own: every op of a batch, a lock name,
/// or the classified name. `SqlQuery` classifies to the empty name, which no
/// tenant owns, so it is refused; `QuerySyncInit` classifies the same way but
/// names nothing, so it is admitted by variant.
///
/// Keyed by variant, with no `_` arm on purpose: a new `Operation` variant must
/// fail to compile here until someone decides which names it carries.
fn tenant_violation(
    op: &Operation,
    principal: Option<&topgun_core::Principal>,
    classified_map_name: &str,
) -> Option<String> {
    enum Names<'a> {
        Exempt,
        None,
        Classified,
        Batch(&'a [topgun_core::messages::base::ClientOp]),
        Lock(&'a str),
    }
    let names = match op {
        Operation::Ping { .. }
        | Operation::PartitionMapRequest { .. }
        | Operation::GarbageCollect { .. }
        | Operation::ExpireRecord { .. }
        | Operation::TopicUnsubscribe { .. }
        | Operation::QueryUnsubscribe { .. }
        | Operation::SearchUnsubscribe { .. }
        | Operation::HybridSearchUnsubscribe { .. }
        | Operation::JournalUnsubscribe { .. } => Names::Exempt,

        Operation::QuerySyncInit { .. } => Names::None,
        Operation::JournalRead { payload, .. } if payload.map_name.is_none() => Names::None,
        Operation::JournalSubscribe { payload, .. } if payload.map_name.is_none() => Names::None,
        Operation::ListResolvers { payload, .. } if payload.map_name.is_none() => Names::None,

        Operation::OpBatch { payload, .. } => Names::Batch(&payload.payload.ops),
        Operation::LockRequest { payload, .. } => Names::Lock(&payload.name),
        Operation::LockRelease { payload, .. } => Names::Lock(&payload.name),

        Operation::ClientOp { .. }
        | Operation::ORMapPushDiff { .. }
        | Operation::QuerySubscribe { .. }
        | Operation::MerkleReqBucket { .. }
        | Operation::ORMapMerkleReqBucket { .. }
        | Operation::ORMapDiffRequest { .. }
        | Operation::EntryProcess { .. }
        | Operation::EntryProcessBatch { .. }
        | Operation::Search { .. }
        | Operation::SearchSubscribe { .. }
        | Operation::HybridSearch { .. }
        | Operation::HybridSearchSubscribe { .. }
        | Operation::SyncInit { .. }
        | Operation::ORMapSyncInit { .. }
        | Operation::VectorSearch { .. }
        | Operation::SqlQuery { .. }
        | Operation::TopicPublish { .. }
        | Operation::TopicSubscribe { .. }
        | Operation::CounterSync { .. }
        | Operation::CounterRequest { .. }
        | Operation::JournalRead { .. }
        | Operation::JournalSubscribe { .. }
        | Operation::ListResolvers { .. }
        | Operation::RegisterResolver { .. }
        | Operation::UnregisterResolver { .. } => Names::Classified,
    };
    if matches!(names, Names::Exempt) {
        return None;
    }
    let Some(tenant) = principal.and_then(|p| p.tenant.as_deref()) else {
        return Some(classified_map_name.to_string());
    };
    let not_owned = |name: &str| (!tenant_owns(tenant, name)).then(|| name.to_string());
    match names {
        Names::Exempt | Names::None => None,
        Names::Classified => not_owned(classified_map_name),
        Names::Lock(name) => not_owned(name),
        Names::Batch(ops) => ops
            .iter()
            .find_map(|client_op| not_owned(&client_op.map_name)),
    }
}

/// The first map name `op` carries that the shared rule refuses, with the
/// clause it violates (TG-NAME-002).
///
/// Keyed by variant, with no `_` arm on purpose: a new `Operation` variant must
/// fail to compile here until someone decides whether the name it carries can
/// reach a store. The names are borrowed — an admitted operation allocates
/// nothing here.
fn inadmissible_map_name(op: &Operation) -> Option<(&str, MapNameViolation)> {
    let name: &str = match op {
        // Each op of a batch is applied under its own map name, so every one
        // is checked, not just the first.
        Operation::OpBatch { payload, .. } => {
            return payload.payload.ops.iter().find_map(|client_op| {
                check_map_name(&client_op.map_name)
                    .err()
                    .map(|violation| (client_op.map_name.as_str(), violation))
            });
        }

        Operation::ClientOp { payload, .. } => &payload.payload.map_name,
        Operation::ORMapPushDiff { payload, .. } => &payload.payload.map_name,
        Operation::QuerySubscribe { payload, .. } => &payload.payload.map_name,
        Operation::MerkleReqBucket { payload, .. } => &payload.payload.map_name,
        Operation::ORMapMerkleReqBucket { payload, .. } => &payload.payload.map_name,
        Operation::ORMapDiffRequest { payload, .. } => &payload.payload.map_name,
        Operation::EntryProcess { payload, .. } => &payload.map_name,
        Operation::EntryProcessBatch { payload, .. } => &payload.map_name,
        Operation::Search { payload, .. } => &payload.map_name,
        Operation::SearchSubscribe { payload, .. } => &payload.map_name,
        Operation::HybridSearch { payload, .. } => &payload.map_name,
        Operation::HybridSearchSubscribe { payload, .. } => &payload.map_name,
        Operation::SyncInit { payload, .. } => &payload.map_name,
        Operation::ORMapSyncInit { payload, .. } => &payload.map_name,
        Operation::VectorSearch { payload, .. } => &payload.map_name,

        // Not checked. A topic and a counter are named, but not by a map name;
        // `QuerySyncInit` and `SqlQuery` name no map; `RegisterResolver` and
        // `JournalSubscribe` carry one but make no durable store write under
        // it, so a refused shape there cannot become an acknowledged write the
        // store then drops. `ExpireRecord` names a map that already holds the
        // record it removes, so its name was admitted when that record was
        // written. The rest name no map.
        Operation::TopicPublish { .. }
        | Operation::CounterSync { .. }
        | Operation::QuerySyncInit { .. }
        | Operation::SqlQuery { .. }
        | Operation::Ping { .. }
        | Operation::PartitionMapRequest { .. }
        | Operation::GarbageCollect { .. }
        | Operation::ExpireRecord { .. }
        | Operation::LockRequest { .. }
        | Operation::LockRelease { .. }
        | Operation::TopicSubscribe { .. }
        | Operation::TopicUnsubscribe { .. }
        | Operation::QueryUnsubscribe { .. }
        | Operation::SearchUnsubscribe { .. }
        | Operation::HybridSearchUnsubscribe { .. }
        | Operation::JournalSubscribe { .. }
        | Operation::JournalUnsubscribe { .. }
        | Operation::JournalRead { .. }
        | Operation::RegisterResolver { .. }
        | Operation::UnregisterResolver { .. }
        | Operation::ListResolvers { .. }
        | Operation::CounterRequest { .. } => return None,
    };
    check_map_name(name)
        .err()
        .map(|violation| (name, violation))
}

/// Decides when a refused map name writes its operator line, and writes it.
///
/// A client holding an inadmissible name repeats the refused operation on
/// every sync, and a raw peer can send refusals as fast as it likes, so the
/// line is limited to one per [`MapNameRefusalLog::WINDOW`] for the whole
/// process; the refusals that wrote none are counted and reported by the next
/// line. This decides logging only: the operation is refused either way, and
/// every refusal is still counted as an operation error.
///
/// It counts ingress refusal events; an op refused inside a batch is seen
/// twice (batch, then singleton re-dispatch).
struct MapNameRefusalLog {
    /// When the last line was written, and the refusals that have written none
    /// since then.
    state: Mutex<(Option<Instant>, u64)>,
}

impl MapNameRefusalLog {
    const WINDOW: Duration = Duration::from_secs(60);

    const fn new() -> Self {
        Self {
            state: Mutex::new((None, 0)),
        }
    }

    /// `Some(suppressed)` when a refusal at `now` should write the line:
    /// the refusals that wrote no line since the previous one.
    ///
    /// The time is an argument so the decision can be driven without waiting.
    fn line_due(&self, now: Instant) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (last_line, suppressed) = &mut *state;
        if last_line.is_some_and(|last| now.saturating_duration_since(last) < Self::WINDOW) {
            *suppressed += 1;
            return None;
        }
        *last_line = Some(now);
        Some(std::mem::take(suppressed))
    }

    /// Writes the operator line for `refusal` if one is due at `now`.
    ///
    /// The name is chosen by the client, so it is written with `Debug`
    /// formatting — control characters, line breaks and U+0000 arrive escaped
    /// and cannot break or forge a log line — and it is the copy the error
    /// already cut short, never the whole name.
    fn record(&self, refusal: &OperationError, now: Instant) {
        let OperationError::InvalidMapName {
            map_name,
            violation,
        } = refusal
        else {
            // The one call site passes the error it has just built for a refused
            // name; any other variant here is a wiring mistake, and release
            // builds stay silent rather than write a line about the wrong thing.
            debug_assert!(
                false,
                "MapNameRefusalLog::record called with {refusal:?}, not InvalidMapName"
            );
            return;
        };
        if let Some(suppressed) = self.line_due(now) {
            tracing::warn!(
                map_name = ?map_name,
                violation = ?violation,
                suppressed,
                "refused a client operation that names an inadmissible map"
            );
        }
    }
}

/// The one limiter of the process: a flood of refused names from any number of
/// connections writes one line per window.
static MAP_NAME_REFUSAL_LOG: MapNameRefusalLog = MapNameRefusalLog::new();

/// Maps an `Operation` variant to a `PermissionAction` and a `map_name`.
///
/// Returns `(None, _)` for operations in the bypass group — these pass through
/// without any policy evaluation (e.g., Ping, `PartitionMapRequest`, `GarbageCollect`).
// One flat arm per operation variant, with no `_` arm, so a new variant must be classified here.
#[allow(clippy::too_many_lines)]
fn classify_operation(op: &Operation) -> (Option<PermissionAction>, String) {
    match op {
        // --- Write actions ---
        Operation::ClientOp { payload, .. } => (
            Some(PermissionAction::Write),
            payload.payload.map_name.clone(),
        ),
        Operation::OpBatch { payload, .. } => {
            // Use the map_name from the first op in the batch; fall back to empty.
            let map_name = payload
                .payload
                .ops
                .first()
                .map(|op| op.map_name.clone())
                .unwrap_or_default();
            (Some(PermissionAction::Write), map_name)
        }
        Operation::TopicPublish { payload, .. } => {
            // Topics use a topic name rather than a map_name; use topic as the resource.
            (Some(PermissionAction::Write), payload.topic.clone())
        }
        Operation::EntryProcess { payload, .. } => {
            (Some(PermissionAction::Write), payload.map_name.clone())
        }
        Operation::EntryProcessBatch { payload, .. } => {
            (Some(PermissionAction::Write), payload.map_name.clone())
        }
        Operation::CounterSync { payload, .. } => {
            // Counters use a name field; treat as the resource identifier.
            (Some(PermissionAction::Write), payload.name.clone())
        }
        Operation::ORMapPushDiff { payload, .. } => (
            Some(PermissionAction::Write),
            payload.payload.map_name.clone(),
        ),

        // --- Read actions ---
        Operation::QuerySubscribe { payload, .. } => (
            Some(PermissionAction::Read),
            payload.payload.map_name.clone(),
        ),
        // QuerySyncInit resumes by query_id; SqlQuery may span multiple maps.
        Operation::QuerySyncInit { .. } | Operation::SqlQuery { .. } => {
            (Some(PermissionAction::Read), String::new())
        }
        Operation::VectorSearch { payload, .. } => {
            (Some(PermissionAction::Read), payload.map_name.clone())
        }
        Operation::Search { payload, .. } => {
            (Some(PermissionAction::Read), payload.map_name.clone())
        }
        Operation::SearchSubscribe { payload, .. } => {
            (Some(PermissionAction::Read), payload.map_name.clone())
        }
        Operation::SyncInit { payload, .. } => {
            // SyncInitMessage is flat (no payload wrapper).
            (Some(PermissionAction::Read), payload.map_name.clone())
        }
        Operation::MerkleReqBucket { payload, .. } => (
            Some(PermissionAction::Read),
            payload.payload.map_name.clone(),
        ),
        Operation::ORMapSyncInit { payload, .. } => {
            // ORMapSyncInit is flat (no payload wrapper).
            (Some(PermissionAction::Read), payload.map_name.clone())
        }
        Operation::ORMapMerkleReqBucket { payload, .. } => (
            Some(PermissionAction::Read),
            payload.payload.map_name.clone(),
        ),
        Operation::ORMapDiffRequest { payload, .. } => (
            Some(PermissionAction::Read),
            payload.payload.map_name.clone(),
        ),

        Operation::HybridSearch { payload, .. } => {
            (Some(PermissionAction::Read), payload.map_name.clone())
        }
        Operation::HybridSearchSubscribe { payload, .. } => {
            (Some(PermissionAction::Read), payload.map_name.clone())
        }
        Operation::TopicSubscribe { payload, .. } => {
            (Some(PermissionAction::Read), payload.topic.clone())
        }
        Operation::CounterRequest { payload, .. } => {
            (Some(PermissionAction::Read), payload.name.clone())
        }

        // Without a map these span every map: they are admitted here, and the
        // journal withholds from each principal the events of the maps it may
        // not read (TG-AUTHZ-001). The resolver list is always empty.
        Operation::JournalRead { payload, .. } => {
            optional_map_scope(payload.map_name.as_ref(), PermissionAction::Read)
        }
        Operation::JournalSubscribe { payload, .. } => {
            optional_map_scope(payload.map_name.as_ref(), PermissionAction::Read)
        }
        Operation::ListResolvers { payload, .. } => {
            optional_map_scope(payload.map_name.as_ref(), PermissionAction::Read)
        }
        Operation::RegisterResolver { payload, .. } => {
            (Some(PermissionAction::Write), payload.map_name.clone())
        }
        Operation::UnregisterResolver { payload, .. } => {
            (Some(PermissionAction::Write), payload.map_name.clone())
        }

        // --- Bypass group (no policy check; each exemption is stated in TG-AUTHZ-001) ---
        Operation::Ping { .. }
        | Operation::PartitionMapRequest { .. }
        | Operation::GarbageCollect { .. }
        | Operation::ExpireRecord { .. }
        | Operation::LockRequest { .. }
        | Operation::LockRelease { .. }
        | Operation::TopicUnsubscribe { .. }
        | Operation::QueryUnsubscribe { .. }
        | Operation::SearchUnsubscribe { .. }
        | Operation::HybridSearchUnsubscribe { .. }
        | Operation::JournalUnsubscribe { .. } => (None, String::new()),
    }
}

/// `(action, map)` for an operation whose map is optional: the named map, or
/// the bypass group when none is named.
fn optional_map_scope(
    map_name: Option<&String>,
    action: PermissionAction,
) -> (Option<PermissionAction>, String) {
    match map_name {
        Some(map_name) => (Some(action), map_name.clone()),
        None => (None, String::new()),
    }
}

/// The record a policy condition sees of a single write (`TG-AUTHZ-003`): the
/// value of a put, `Nil` for an OR add, whose value is not shown, and a record
/// without fields for a remove and for a put that stores none.
///
/// It goes by the class the CRDT service applies the op as. A message can carry
/// more than its class uses, and a condition asked about that part would judge
/// another record than the one that is stored.
fn extract_op_data(op: &topgun_core::messages::base::ClientOp) -> rmpv::Value {
    let value = match classify_op(op) {
        OpClass::OrAdd => return rmpv::Value::Nil,
        OpClass::Remove | OpClass::OrRemove => None,
        OpClass::Lww => (op.record.iter().flatten()).find_map(|record| record.value.clone()),
    };
    value
        .filter(|value| !value.is_nil())
        .unwrap_or_else(|| rmpv::Value::Map(Vec::new()))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::doc_markdown)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use topgun_core::types::PrincipalKind;
    use topgun_core::Timestamp;
    use tower::{Layer, Service, ServiceExt};

    use super::*;
    use crate::service::operation::service_names;
    use crate::service::policy::{InMemoryPolicyStore, PolicyStore};
    use crate::storage::map_data_store::MAX_MAP_NAME_BYTES;

    /// Stub inner service that always succeeds.
    struct AlwaysOkService;

    impl Service<Operation> for AlwaysOkService {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future =
            Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, op: Operation) -> Self::Future {
            let call_id = op.ctx().call_id;
            let name = op.ctx().service_name;
            Box::pin(async move {
                Ok(OperationResponse::NotImplemented {
                    service_name: name,
                    call_id,
                })
            })
        }
    }

    fn make_timestamp() -> Timestamp {
        Timestamp {
            millis: 0,
            counter: 0,
            node_id: "test".to_string(),
        }
    }

    /// Builds a Ping operation with the given `CallerOrigin`.
    fn ping_op(origin: CallerOrigin) -> Operation {
        let mut ctx = OperationContext::new(1, service_names::COORDINATION, make_timestamp(), 5000);
        ctx.caller_origin = origin;
        Operation::Ping {
            ctx,
            payload: topgun_core::messages::PingData { timestamp: 0 },
        }
    }

    /// Trusted origins (Forwarded, System, Backup, Wan) must pass through without
    /// calling the evaluator — even when policies exist. This is verified by
    /// using a PolicyEvaluator backed by a store with a Deny-all policy and
    /// confirming the operation still succeeds.
    #[tokio::test]
    async fn trusted_origin_bypasses_policy_evaluation() {
        use crate::service::policy::{PermissionPolicy, PolicyEffect};

        let store = Arc::new(InMemoryPolicyStore::new());
        // Deny-all policy to detect any call to evaluate().
        store
            .upsert_policy(PermissionPolicy {
                id: "deny-all".to_string(),
                map_pattern: "*".to_string(),
                key_pattern: None,
                action: crate::service::policy::PermissionAction::All,
                effect: PolicyEffect::Deny,
                condition: None,
            })
            .await
            .unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        for origin in [
            CallerOrigin::Forwarded,
            CallerOrigin::System,
            CallerOrigin::Backup,
            CallerOrigin::Wan,
        ] {
            let op = ping_op(origin);
            let resp = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
            assert!(
                resp.is_ok(),
                "trusted origin {origin:?} should bypass policy evaluation but got {resp:?}"
            );
        }
    }

    /// When no policies are configured (empty store), client operations pass through.
    #[tokio::test]
    async fn no_policies_allows_all() {
        let store = Arc::new(InMemoryPolicyStore::new());
        let evaluator = Arc::new(PolicyEvaluator::new(store));

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        let mut ctx = OperationContext::new(2, service_names::COORDINATION, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Client;
        ctx.principal = Some(Principal {
            id: "user1".to_string(),
            roles: vec![],
            tenant: None,
            kind: PrincipalKind::User,
        });
        let op = Operation::Ping {
            ctx,
            payload: topgun_core::messages::PingData { timestamp: 0 },
        };

        let resp = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            resp.is_ok(),
            "empty store should allow all ops, got {resp:?}"
        );
    }

    /// A Client-origin operation with `principal = None` is the `TOPGUN_NO_AUTH=true`
    /// posture: the WebSocket handler accepted the connection without an auth token.
    /// The middleware no longer rejects the request outright — instead it forwards
    /// to `call_with_principal(op, None)` and lets `classify_operation()` decide
    /// per-operation. Bypass-group operations (Ping, `PartitionMapRequest`, ...)
    /// pass through, which is what no-auth cluster routing depends on.
    #[tokio::test]
    async fn no_auth_client_with_bypass_op_passes_through() {
        let store = Arc::new(InMemoryPolicyStore::new());
        let evaluator = Arc::new(PolicyEvaluator::new(store));

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        let mut ctx = OperationContext::new(3, service_names::COORDINATION, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Client;
        // principal deliberately left as None (no-auth-server posture).
        let op = Operation::Ping {
            ctx,
            payload: topgun_core::messages::PingData { timestamp: 0 },
        };

        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            result.is_ok(),
            "Client+None on a bypass-group op (Ping) should pass through, got {result:?}"
        );
    }

    /// A Client-origin write with `principal = None` must still be denied when a
    /// policy-gated path is exercised and no Allow-Write policy matches. Proves
    /// that the no-auth bypass for the bypass-group does not open a security
    /// hole for policy-gated operations: writes without a principal cannot
    /// satisfy any write policy, so default-deny applies.
    #[tokio::test]
    async fn no_auth_client_with_policy_gated_write_is_denied() {
        use crate::service::policy::{PermissionPolicy, PolicyEffect};

        let store = Arc::new(InMemoryPolicyStore::new());
        // Only a Read allow policy — write has no Allow, default-deny applies.
        store
            .upsert_policy(PermissionPolicy {
                id: "allow-read-all".to_string(),
                map_pattern: "*".to_string(),
                key_pattern: None,
                action: PermissionAction::Read,
                effect: PolicyEffect::Allow,
                condition: None,
            })
            .await
            .unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        // Build a ClientOp write with CallerOrigin::Client and no principal.
        let record = topgun_core::LWWRecord {
            value: Some(rmpv::Value::Boolean(true)),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let mut ctx = OperationContext::new(22, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Client;
        // principal deliberately left as None.
        let op = Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::sync::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    map_name: "public-map".to_string(),
                    key: "k".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        };

        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            matches!(result, Err(OperationError::Forbidden { .. })),
            "Client+None on a policy-gated write should be Forbidden when no Allow-Write matches, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Record-level condition tests (owner restriction, tombstone, batch atomicity)
    // -----------------------------------------------------------------------

    use crate::service::policy::{
        expr_parser::parse_permission_expr, PermissionPolicy, PolicyEffect,
    };
    use topgun_core::{LWWRecord, Principal};

    /// Helper: builds a policy with `auth.id == data.ownerId` condition.
    fn owner_condition_policy() -> PermissionPolicy {
        PermissionPolicy {
            id: "owner-write".to_string(),
            map_pattern: "*".to_string(),
            key_pattern: None,
            action: PermissionAction::Write,
            effect: PolicyEffect::Allow,
            condition: Some(
                parse_permission_expr("auth.id == data.ownerId")
                    .expect("owner condition should parse"),
            ),
        }
    }

    /// Helper: builds a ClientOp Operation with a record containing the given ownerId value.
    /// The principal is set eagerly on ctx so the authorization middleware can read it directly.
    fn client_op_with_owner(principal: Principal, owner_id: &str) -> Operation {
        let record = LWWRecord {
            value: Some(rmpv::Value::Map(vec![(
                rmpv::Value::String("ownerId".into()),
                rmpv::Value::String(owner_id.into()),
            )])),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let mut ctx = OperationContext::new(10, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Client;
        ctx.principal = Some(principal);
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::sync::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    map_name: "docs".to_string(),
                    key: "doc1".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        }
    }

    /// Helper: builds a ClientOp Operation representing a tombstone (deleted record).
    /// The principal is set eagerly on ctx so the authorization middleware can read it directly.
    fn client_op_tombstone(principal: Principal) -> Operation {
        let record = LWWRecord {
            value: None,
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let mut ctx = OperationContext::new(11, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Client;
        ctx.principal = Some(principal);
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::sync::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    map_name: "docs".to_string(),
                    key: "doc1".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        }
    }

    /// Helper: builds an OpBatch Operation with the given list of (map_name, owner_id) pairs.
    /// The principal is set eagerly on ctx so the authorization middleware can read it directly.
    fn op_batch_with_owners(principal: Principal, ops: &[(&str, &str)]) -> Operation {
        let client_ops: Vec<topgun_core::messages::base::ClientOp> = ops
            .iter()
            .enumerate()
            .map(|(i, (map_name, owner_id))| {
                let record = LWWRecord {
                    value: Some(rmpv::Value::Map(vec![(
                        rmpv::Value::String("ownerId".into()),
                        rmpv::Value::String((*owner_id).into()),
                    )])),
                    timestamp: make_timestamp(),
                    ttl_ms: None,
                };
                topgun_core::messages::base::ClientOp {
                    map_name: (*map_name).to_string(),
                    key: format!("key{i}"),
                    record: Some(Some(record)),
                    ..Default::default()
                }
            })
            .collect();

        let mut ctx = OperationContext::new(12, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Client;
        ctx.principal = Some(principal);
        Operation::OpBatch {
            ctx,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops: client_ops,
                    ..Default::default()
                },
            },
        }
    }

    /// Owner condition allows a write when the record's ownerId matches auth.id.
    #[tokio::test]
    async fn owner_condition_allows_matching_owner() {
        let store = Arc::new(InMemoryPolicyStore::new());
        store.upsert_policy(owner_condition_policy()).await.unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let principal = Principal {
            id: "user1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        };

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        // Record ownerId matches the principal's id
        let op = client_op_with_owner(principal, "user1");
        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            result.is_ok(),
            "matching owner should be allowed, got {result:?}"
        );
    }

    /// Owner condition denies a write when the record's ownerId does NOT match auth.id.
    #[tokio::test]
    async fn owner_condition_denies_non_owner() {
        let store = Arc::new(InMemoryPolicyStore::new());
        store.upsert_policy(owner_condition_policy()).await.unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let principal = Principal {
            id: "user1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        };

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        // Record ownerId does NOT match the principal's id
        let op = client_op_with_owner(principal, "user2");
        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            matches!(result, Err(OperationError::Forbidden { .. })),
            "non-owner should be denied, got {result:?}"
        );
    }

    /// OpBatch is denied when any op in the batch fails the owner condition.
    #[tokio::test]
    async fn op_batch_denied_when_any_op_fails_condition() {
        let store = Arc::new(InMemoryPolicyStore::new());
        store.upsert_policy(owner_condition_policy()).await.unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let principal = Principal {
            id: "user1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        };

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        // Batch: first op matches owner, second does not
        let op = op_batch_with_owners(principal, &[("docs", "user1"), ("docs", "other_user")]);
        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            matches!(result, Err(OperationError::Forbidden { .. })),
            "batch with any non-owner op should be denied, got {result:?}"
        );
    }

    /// OpBatch is allowed when ALL ops in the batch satisfy the owner condition.
    #[tokio::test]
    async fn op_batch_allowed_when_all_ops_pass_condition() {
        let store = Arc::new(InMemoryPolicyStore::new());
        store.upsert_policy(owner_condition_policy()).await.unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let principal = Principal {
            id: "user1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        };

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        // Batch: both ops match owner
        let op = op_batch_with_owners(principal, &[("docs", "user1"), ("notes", "user1")]);
        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            result.is_ok(),
            "batch where all ops match owner should be allowed, got {result:?}"
        );
    }

    /// Helper: builds a SyncInit (read) operation with CallerOrigin::Anonymous (no connection_id).
    fn anon_query_op(map_name: &str) -> Operation {
        let mut ctx = OperationContext::new(20, service_names::SYNC, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Anonymous;
        // No connection_id — anonymous HTTP callers have none.
        Operation::SyncInit {
            ctx,
            payload: topgun_core::messages::SyncInitMessage {
                map_name: map_name.to_string(),
                last_sync_timestamp: None,
            },
        }
    }

    /// Helper: builds a ClientOp write operation with CallerOrigin::Anonymous.
    fn anon_write_op(map_name: &str) -> Operation {
        let record = LWWRecord {
            value: Some(rmpv::Value::Boolean(true)),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let mut ctx = OperationContext::new(21, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Anonymous;
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::sync::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    map_name: map_name.to_string(),
                    key: "k".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        }
    }

    /// Anonymous callers are allowed through when no policies are configured.
    #[tokio::test]
    async fn anonymous_passes_through_when_no_policies() {
        let store = Arc::new(InMemoryPolicyStore::new());
        let evaluator = Arc::new(PolicyEvaluator::new(store));

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        let op = anon_query_op("public-map");
        let resp = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            resp.is_ok(),
            "anonymous with no policies should pass through, got {resp:?}"
        );
    }

    /// Anonymous callers can read when an unconditional Allow-Read policy exists.
    #[tokio::test]
    async fn anonymous_read_allowed_by_unconditional_allow_policy() {
        let store = Arc::new(InMemoryPolicyStore::new());
        store
            .upsert_policy(PermissionPolicy {
                id: "allow-read-all".to_string(),
                map_pattern: "*".to_string(),
                key_pattern: None,
                action: PermissionAction::Read,
                effect: PolicyEffect::Allow,
                condition: None,
            })
            .await
            .unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        let op = anon_query_op("public-map");
        let resp = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            resp.is_ok(),
            "anonymous read with unconditional allow-read policy should pass, got {resp:?}"
        );
    }

    /// Anonymous write operations are denied when policies exist (default-deny with no principal).
    #[tokio::test]
    async fn anonymous_write_denied_when_policies_exist() {
        let store = Arc::new(InMemoryPolicyStore::new());
        // Only a Read allow policy — write has no Allow, so default-deny applies.
        store
            .upsert_policy(PermissionPolicy {
                id: "allow-read-all".to_string(),
                map_pattern: "*".to_string(),
                key_pattern: None,
                action: PermissionAction::Read,
                effect: PolicyEffect::Allow,
                condition: None,
            })
            .await
            .unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        let op = anon_write_op("public-map");
        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            matches!(result, Err(OperationError::Forbidden { .. })),
            "anonymous write should be denied when no Allow-Write policy matches, got {result:?}"
        );
    }

    /// Tombstone writes (record value None) are denied by owner-condition policies
    /// because there is no data to evaluate the condition against.
    #[tokio::test]
    async fn tombstone_write_denied_by_owner_condition() {
        let store = Arc::new(InMemoryPolicyStore::new());
        store.upsert_policy(owner_condition_policy()).await.unwrap();

        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let principal = Principal {
            id: "user1".to_string(),
            roles: vec!["user".to_string()],
            tenant: None,
            kind: PrincipalKind::User,
        };

        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        // Tombstone: record value is None, so data is Nil and condition cannot match
        let op = client_op_tombstone(principal);
        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
        assert!(
            matches!(result, Err(OperationError::Forbidden { .. })),
            "tombstone write against owner condition should be denied, got {result:?}"
        );
    }

    // -----------------------------------------------------------------------
    // R4: reserved internal keyspace guard at the authz checkpoint.
    // -----------------------------------------------------------------------

    /// Helper: an Anonymous `OpBatch` (write) whose single op targets `map_name`.
    fn anon_op_batch_op(map_name: &str) -> Operation {
        let mut ctx = OperationContext::new(30, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Anonymous;
        Operation::OpBatch {
            ctx,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops: vec![topgun_core::messages::base::ClientOp {
                        map_name: map_name.to_string(),
                        key: "k".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            },
        }
    }

    /// Helper: an Anonymous `ORMapPushDiff` (write) targeting `map_name` — the
    /// message-type-swap door that bypasses the `crdt.rs` data-plane arms.
    fn anon_ormap_push_diff_op(map_name: &str) -> Operation {
        let mut ctx = OperationContext::new(31, service_names::SYNC, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Anonymous;
        Operation::ORMapPushDiff {
            ctx,
            payload: topgun_core::messages::sync::ORMapPushDiff {
                payload: topgun_core::messages::sync::ORMapPushDiffPayload {
                    map_name: map_name.to_string(),
                    entries: Vec::new(),
                },
            },
        }
    }

    /// Helper: a TRUSTED-origin (`Forwarded`) `ClientOp` write targeting `map_name`.
    /// Trusted origins early-return before the guard, so an internal write to a
    /// reserved map must still succeed.
    fn trusted_write_op(map_name: &str) -> Operation {
        let record = LWWRecord {
            value: Some(rmpv::Value::Boolean(true)),
            timestamp: make_timestamp(),
            ttl_ms: None,
        };
        let mut ctx = OperationContext::new(32, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Forwarded;
        Operation::ClientOp {
            ctx,
            payload: topgun_core::messages::sync::ClientOpMessage {
                payload: topgun_core::messages::base::ClientOp {
                    map_name: map_name.to_string(),
                    key: "k".to_string(),
                    record: Some(Some(record)),
                    ..Default::default()
                },
            },
        }
    }

    /// AC7: at the authz checkpoint a CLIENT-origin op targeting a reserved
    /// internal map is REJECTED across op families — `OpBatch`/`ClientOp` writes,
    /// `ORMapPushDiff` (the Audit-v2 C2 message-swap door), AND a read — while a
    /// non-reserved map passes and a TRUSTED-origin write to a reserved map still
    /// succeeds. An EMPTY policy store makes `should_evaluate` return `AllowAll`
    /// (the `TOPGUN_NO_AUTH` posture), so this proves the guard fires BEFORE that
    /// permit — no policy store configured.
    #[tokio::test]
    async fn reserved_namespace_rejected_for_client_origin_under_no_auth() {
        let store = Arc::new(InMemoryPolicyStore::new()); // empty → AllowAll (NO_AUTH)
        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        let reserved_ops = [
            anon_op_batch_op("_topgun_device_credentials"), // OpBatch write
            anon_write_op("_topgun_tombstone_cursors_v2"),  // ClientOp write
            anon_ormap_push_diff_op("_topgun_device_credentials"), // ORMapPushDiff door
            anon_query_op("__topgun_policies"),             // read + double-underscore prefix
        ];
        for op in reserved_ops {
            let resp = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
            assert!(
                matches!(resp, Err(OperationError::Forbidden { .. })),
                "client-origin op to a reserved map must be Forbidden, got {resp:?}"
            );
        }

        // Non-reserved leading-underscore / plain maps are unaffected (guard narrow).
        for accepted in [anon_write_op("_internal"), anon_write_op("tags")] {
            let resp = ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(accepted)
                .await;
            assert!(
                resp.is_ok(),
                "client op to a non-reserved map must pass, got {resp:?}"
            );
        }

        // A trusted-origin write to a reserved map still succeeds — internal cursor
        // persistence + device-auth are not broken.
        let resp = ServiceExt::ready(&mut svc)
            .await
            .unwrap()
            .call(trusted_write_op("_topgun_tombstone_cursors_v2"))
            .await;
        assert!(
            resp.is_ok(),
            "trusted-origin write to a reserved map must succeed, got {resp:?}"
        );
    }

    /// AC7b: read-side closure — a client-origin READ of the credential map is
    /// Forbidden, so a NO_AUTH client cannot enumerate the stored credential hashes.
    #[tokio::test]
    async fn reserved_namespace_read_rejected_for_client_origin() {
        let store = Arc::new(InMemoryPolicyStore::new());
        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        let resp = ServiceExt::ready(&mut svc)
            .await
            .unwrap()
            .call(anon_query_op("_topgun_device_credentials"))
            .await;
        assert!(
            matches!(resp, Err(OperationError::Forbidden { .. })),
            "client-origin read of a reserved credential map must be Forbidden, got {resp:?}"
        );
    }

    /// Helper: an Anonymous `OpBatch` whose ops target `maps` in order (multi-op).
    fn anon_op_batch_multi(maps: &[&str]) -> Operation {
        let mut ctx = OperationContext::new(33, service_names::CRDT, make_timestamp(), 5000);
        ctx.caller_origin = CallerOrigin::Anonymous;
        Operation::OpBatch {
            ctx,
            payload: topgun_core::messages::sync::OpBatchMessage {
                payload: topgun_core::messages::sync::OpBatchPayload {
                    ops: maps
                        .iter()
                        .map(|m| topgun_core::messages::base::ClientOp {
                            map_name: (*m).to_string(),
                            key: "k".to_string(),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                },
            },
        }
    }

    /// AC7 (multi-op regression): `classify_operation` reports only `ops.first()`,
    /// so a reserved map in a NON-FIRST batch position must still be rejected —
    /// otherwise `[{tags}, {_topgun_…}]` smuggles the reserved write past the
    /// single-map check (the device-hijack door R4 exists to close). Also asserts a
    /// case-variant prefix cannot evade the guard, and an all-non-reserved batch
    /// still passes. RED without the per-op scan in `reserved_target_map_name`.
    #[tokio::test]
    async fn reserved_namespace_rejected_when_not_first_op_in_batch() {
        let store = Arc::new(InMemoryPolicyStore::new()); // empty → AllowAll (NO_AUTH)
        let evaluator = Arc::new(PolicyEvaluator::new(store));
        let layer = AuthorizationLayer::new(evaluator);
        let mut svc = layer.layer(AlwaysOkService);

        // Reserved map in a non-first position: the innocuous first op must not shield it.
        for smuggle in [
            anon_op_batch_multi(&["tags", "_topgun_device_credentials"]),
            anon_op_batch_multi(&["tags", "_internal", "__topgun_policies"]),
            // Case-variant prefix must not evade the ASCII-case-insensitive check.
            anon_op_batch_multi(&["tags", "_TOPGUN_device_credentials"]),
        ] {
            let resp = ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(smuggle)
                .await;
            assert!(
                matches!(resp, Err(OperationError::Forbidden { .. })),
                "reserved map in a non-first batch position must be Forbidden, got {resp:?}"
            );
        }

        // An all-non-reserved multi-op batch still passes.
        let clean = anon_op_batch_multi(&["tags", "_internal"]);
        let resp = ServiceExt::ready(&mut svc).await.unwrap().call(clean).await;
        assert!(
            resp.is_ok(),
            "all-non-reserved batch must pass, got {resp:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Map-name admission at the authz checkpoint (TG-NAME-002).
    // -----------------------------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};

    use topgun_core::messages::{base, hybrid, messaging, query, search, sync, vector};

    /// Inner service that counts the operations that reach it.
    struct CountingService(Arc<AtomicUsize>);

    impl Service<Operation> for CountingService {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future =
            Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, op: Operation) -> Self::Future {
            self.0.fetch_add(1, Ordering::SeqCst);
            let call_id = op.ctx().call_id;
            let name = op.ctx().service_name;
            Box::pin(async move {
                Ok(OperationResponse::NotImplemented {
                    service_name: name,
                    call_id,
                })
            })
        }
    }

    /// The layer over a counting inner service, under a policy store that was
    /// never configured (`AllowAll`, the NO_AUTH posture) or under a configured
    /// one whose single policy allows everything — so in both a refusal can
    /// only come from the name check, never from a policy.
    async fn counted_service(
        configured: bool,
    ) -> (AuthorizationService<CountingService>, Arc<AtomicUsize>) {
        let store = Arc::new(InMemoryPolicyStore::new());
        if configured {
            store
                .upsert_policy(PermissionPolicy {
                    id: "allow-all".to_string(),
                    map_pattern: "*".to_string(),
                    key_pattern: None,
                    action: PermissionAction::All,
                    effect: PolicyEffect::Allow,
                    condition: None,
                })
                .await
                .unwrap();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let svc = AuthorizationLayer::new(Arc::new(PolicyEvaluator::new(store)))
            .layer(CountingService(Arc::clone(&calls)));
        (svc, calls)
    }

    fn client_ctx(service_name: &'static str, origin: CallerOrigin) -> OperationContext {
        let mut ctx = OperationContext::new(40, service_name, make_timestamp(), 5000);
        ctx.caller_origin = origin;
        ctx
    }

    fn noop_processor() -> messaging::EntryProcessor {
        messaging::EntryProcessor {
            name: "noop".to_string(),
            code: String::new(),
            args: None,
        }
    }

    /// One operation of every family the name check covers, each naming `map`.
    // One literal per family, kept in one list so the count is checkable.
    #[allow(clippy::too_many_lines)]
    fn checked_family_ops(map: &str, origin: CallerOrigin) -> Vec<(&'static str, Operation)> {
        let map_name = map.to_string();
        vec![
            (
                "ClientOp",
                Operation::ClientOp {
                    ctx: client_ctx(service_names::CRDT, origin),
                    payload: sync::ClientOpMessage {
                        payload: base::ClientOp {
                            map_name: map_name.clone(),
                            key: "k".to_string(),
                            ..Default::default()
                        },
                    },
                },
            ),
            (
                "OpBatch",
                Operation::OpBatch {
                    ctx: client_ctx(service_names::CRDT, origin),
                    payload: sync::OpBatchMessage {
                        payload: sync::OpBatchPayload {
                            ops: vec![base::ClientOp {
                                map_name: map_name.clone(),
                                key: "k".to_string(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                    },
                },
            ),
            (
                "EntryProcess",
                Operation::EntryProcess {
                    ctx: client_ctx(service_names::PERSISTENCE, origin),
                    payload: messaging::EntryProcessData {
                        request_id: "r".to_string(),
                        map_name: map_name.clone(),
                        key: "k".to_string(),
                        processor: noop_processor(),
                    },
                },
            ),
            (
                "EntryProcessBatch",
                Operation::EntryProcessBatch {
                    ctx: client_ctx(service_names::PERSISTENCE, origin),
                    payload: messaging::EntryProcessBatchData {
                        request_id: "r".to_string(),
                        map_name: map_name.clone(),
                        keys: vec!["k".to_string()],
                        processor: noop_processor(),
                    },
                },
            ),
            (
                "ORMapPushDiff",
                Operation::ORMapPushDiff {
                    ctx: client_ctx(service_names::SYNC, origin),
                    payload: sync::ORMapPushDiff {
                        payload: sync::ORMapPushDiffPayload {
                            map_name: map_name.clone(),
                            entries: Vec::new(),
                        },
                    },
                },
            ),
            (
                "QuerySubscribe",
                Operation::QuerySubscribe {
                    ctx: client_ctx(service_names::QUERY, origin),
                    payload: query::QuerySubMessage {
                        payload: query::QuerySubPayload {
                            query_id: "q".to_string(),
                            map_name: map_name.clone(),
                            query: base::Query::default(),
                            fields: None,
                            snapshot_only: false,
                        },
                    },
                },
            ),
            (
                "Search",
                Operation::Search {
                    ctx: client_ctx(service_names::SEARCH, origin),
                    payload: search::SearchPayload {
                        request_id: "r".to_string(),
                        map_name: map_name.clone(),
                        query: "text".to_string(),
                        options: None,
                    },
                },
            ),
            (
                "SearchSubscribe",
                Operation::SearchSubscribe {
                    ctx: client_ctx(service_names::SEARCH, origin),
                    payload: search::SearchSubPayload {
                        subscription_id: "s".to_string(),
                        map_name: map_name.clone(),
                        query: "text".to_string(),
                        options: None,
                    },
                },
            ),
            (
                "HybridSearch",
                Operation::HybridSearch {
                    ctx: client_ctx(service_names::SEARCH, origin),
                    payload: hybrid::HybridSearchPayload {
                        request_id: "r".to_string(),
                        map_name: map_name.clone(),
                        query_text: "text".to_string(),
                        methods: vec![hybrid::SearchMethod::Exact],
                        k: 1,
                        query_vector: None,
                        predicate: None,
                        include_value: None,
                        min_score: None,
                    },
                },
            ),
            (
                "HybridSearchSubscribe",
                Operation::HybridSearchSubscribe {
                    ctx: client_ctx(service_names::SEARCH, origin),
                    payload: hybrid::HybridSearchSubPayload {
                        subscription_id: "s".to_string(),
                        map_name: map_name.clone(),
                        query_text: "text".to_string(),
                        methods: vec![hybrid::SearchMethod::Exact],
                        k: 1,
                        query_vector: None,
                        predicate: None,
                        include_value: None,
                        min_score: None,
                    },
                },
            ),
            (
                "SyncInit",
                Operation::SyncInit {
                    ctx: client_ctx(service_names::SYNC, origin),
                    payload: sync::SyncInitMessage {
                        map_name: map_name.clone(),
                        last_sync_timestamp: None,
                    },
                },
            ),
            (
                "MerkleReqBucket",
                Operation::MerkleReqBucket {
                    ctx: client_ctx(service_names::SYNC, origin),
                    payload: sync::MerkleReqBucketMessage {
                        payload: sync::MerkleReqBucketPayload {
                            map_name: map_name.clone(),
                            path: String::new(),
                        },
                    },
                },
            ),
            (
                "ORMapSyncInit",
                Operation::ORMapSyncInit {
                    ctx: client_ctx(service_names::SYNC, origin),
                    payload: sync::ORMapSyncInit {
                        map_name: map_name.clone(),
                        root_hash: 0,
                        bucket_hashes: std::collections::HashMap::new(),
                        last_sync_timestamp: None,
                        claimed_epoch: None,
                    },
                },
            ),
            (
                "ORMapMerkleReqBucket",
                Operation::ORMapMerkleReqBucket {
                    ctx: client_ctx(service_names::SYNC, origin),
                    payload: sync::ORMapMerkleReqBucket {
                        payload: sync::ORMapMerkleReqBucketPayload {
                            map_name: map_name.clone(),
                            path: String::new(),
                        },
                    },
                },
            ),
            (
                "ORMapDiffRequest",
                Operation::ORMapDiffRequest {
                    ctx: client_ctx(service_names::SYNC, origin),
                    payload: sync::ORMapDiffRequest {
                        payload: sync::ORMapDiffRequestPayload {
                            map_name: map_name.clone(),
                            keys: vec!["k".to_string()],
                        },
                    },
                },
            ),
            (
                "VectorSearch",
                Operation::VectorSearch {
                    ctx: client_ctx(service_names::SEARCH, origin),
                    payload: vector::VectorSearchPayload {
                        id: "v".to_string(),
                        map_name,
                        index_name: None,
                        query_vector: Vec::new(),
                        k: 1,
                        ef_search: None,
                        options: None,
                    },
                },
            ),
        ]
    }

    /// One name per clause of the shared rule, in the rule's order.
    fn refused_names() -> Vec<(String, MapNameViolation)> {
        vec![
            (String::new(), MapNameViolation::Empty),
            (
                "x__backup".to_string(),
                MapNameViolation::ReservedBackupSuffix,
            ),
            ("a\0b".to_string(), MapNameViolation::ContainsNul),
            (
                "a".repeat(MAX_MAP_NAME_BYTES + 1),
                MapNameViolation::TooLong,
            ),
        ]
    }

    const CLIENT_ORIGINS: [CallerOrigin; 3] = [
        CallerOrigin::Client,
        CallerOrigin::HttpClient,
        CallerOrigin::Anonymous,
    ];

    /// TG-NAME-002: for every checked family, every refused name and every
    /// client origin, the operation is refused with `InvalidMapName` and the
    /// inner service is never called — whether the policy store was never
    /// configured (where the layer otherwise passes everything through) or is
    /// configured with a policy that allows everything.
    #[tokio::test]
    async fn a_name_outside_the_admissible_set_never_reaches_the_inner_service() {
        for configured in [false, true] {
            let (mut svc, calls) = counted_service(configured).await;
            for (name, expected) in refused_names() {
                for origin in CLIENT_ORIGINS {
                    let ops = checked_family_ops(&name, origin);
                    assert_eq!(ops.len(), 16, "every checked family is exercised");
                    for (family, op) in ops {
                        let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
                        let case = format!(
                            "{family} / {expected:?} / {origin:?} / configured={configured}"
                        );
                        match result {
                            Err(OperationError::InvalidMapName {
                                map_name,
                                violation,
                            }) => {
                                assert_eq!(violation, expected, "{case}");
                                assert!(map_name.len() <= 128, "{case}: echoed name is cut");
                                assert!(name.starts_with(&map_name), "{case}");
                            }
                            other => panic!("{case}: expected InvalidMapName, got {other:?}"),
                        }
                        assert_eq!(calls.load(Ordering::SeqCst), 0, "{case}: inner was called");
                    }
                }
            }
        }
    }

    /// TG-NAME-002: each op of a batch is applied under its own map name, so an
    /// inadmissible name in a non-first position refuses the whole dispatch —
    /// the admissible ops ahead of it must not shield it, and none of them
    /// reaches the inner service in that dispatch.
    #[tokio::test]
    async fn a_refused_op_in_any_batch_position_refuses_the_whole_dispatch() {
        for configured in [false, true] {
            let (mut svc, calls) = counted_service(configured).await;
            for (name, expected) in refused_names() {
                for maps in [
                    vec!["tags", name.as_str()],
                    vec!["tags", name.as_str(), "notes"],
                    vec!["tags", "user-profiles", "notes", name.as_str()],
                ] {
                    let result = ServiceExt::ready(&mut svc)
                        .await
                        .unwrap()
                        .call(anon_op_batch_multi(&maps))
                        .await;
                    let case = format!("{expected:?} at {} of {}", maps.len(), configured);
                    assert!(
                        matches!(
                            result,
                            Err(OperationError::InvalidMapName { violation, .. })
                                if violation == expected
                        ),
                        "{case}: got {result:?}"
                    );
                    assert_eq!(calls.load(Ordering::SeqCst), 0, "{case}: inner was called");
                }
            }

            // The same batches without the offending op are dispatched.
            let result = ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(anon_op_batch_multi(&["tags", "user-profiles", "notes"]))
                .await;
            assert!(result.is_ok(), "an admissible batch passes, got {result:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
    }

    /// The journal read and the three resolver operations: each carries a map
    /// name and makes no durable write under it, so the check leaves them alone.
    fn unchecked_read_family_ops(origin: CallerOrigin) -> Vec<(&'static str, Operation)> {
        vec![
            (
                "JournalRead",
                Operation::JournalRead {
                    ctx: client_ctx(service_names::PERSISTENCE, origin),
                    payload: messaging::JournalReadData {
                        request_id: "j".to_string(),
                        from_sequence: "0".to_string(),
                        limit: None,
                        map_name: Some(String::new()),
                    },
                },
            ),
            (
                "RegisterResolver",
                Operation::RegisterResolver {
                    ctx: client_ctx(service_names::PERSISTENCE, origin),
                    payload: messaging::RegisterResolverData {
                        request_id: "r".to_string(),
                        map_name: String::new(),
                        resolver: messaging::ConflictResolver {
                            name: "noop".to_string(),
                            code: String::new(),
                            priority: None,
                            key_pattern: None,
                        },
                    },
                },
            ),
            (
                "UnregisterResolver",
                Operation::UnregisterResolver {
                    ctx: client_ctx(service_names::PERSISTENCE, origin),
                    payload: messaging::UnregisterResolverData {
                        request_id: "r".to_string(),
                        map_name: String::new(),
                        resolver_name: "noop".to_string(),
                    },
                },
            ),
            (
                "ListResolvers",
                Operation::ListResolvers {
                    ctx: client_ctx(service_names::PERSISTENCE, origin),
                    payload: messaging::ListResolversData {
                        request_id: "r".to_string(),
                        map_name: Some(String::new()),
                    },
                },
            ),
        ]
    }

    /// The families outside the check carry a topic, a counter name, no name at
    /// all, or a map name no durable write is made under. An empty name there
    /// is not a violation: the operation reaches the inner service.
    #[tokio::test]
    async fn unchecked_families_pass_an_empty_classified_name() {
        let (mut svc, calls) = counted_service(false).await;
        let origin = CallerOrigin::Anonymous;
        let ops = vec![
            (
                "TopicPublish",
                Operation::TopicPublish {
                    ctx: client_ctx(service_names::MESSAGING, origin),
                    payload: messaging::TopicPubPayload {
                        topic: String::new(),
                        data: rmpv::Value::Nil,
                    },
                },
            ),
            (
                "CounterSync",
                Operation::CounterSync {
                    ctx: client_ctx(service_names::PERSISTENCE, origin),
                    payload: messaging::CounterStatePayload {
                        name: String::new(),
                        state: messaging::PNCounterState {
                            p: std::collections::HashMap::new(),
                            n: std::collections::HashMap::new(),
                        },
                    },
                },
            ),
            (
                "QuerySyncInit",
                Operation::QuerySyncInit {
                    ctx: client_ctx(service_names::QUERY, origin),
                    payload: query::QuerySyncInitMessage {
                        payload: query::QuerySyncInitPayload {
                            query_id: "q".to_string(),
                            root_hash: 0,
                        },
                    },
                },
            ),
            (
                "SqlQuery",
                Operation::SqlQuery {
                    ctx: client_ctx(service_names::QUERY, origin),
                    payload: query::SqlQueryPayload {
                        sql: "SELECT 1".to_string(),
                        query_id: "q".to_string(),
                    },
                },
            ),
            (
                "JournalSubscribe",
                Operation::JournalSubscribe {
                    ctx: client_ctx(service_names::COORDINATION, origin),
                    payload: messaging::JournalSubscribeData {
                        request_id: "j".to_string(),
                        map_name: Some(String::new()),
                        ..Default::default()
                    },
                },
            ),
        ];
        let ops = ops.into_iter().chain(unchecked_read_family_ops(origin));
        for (expected_calls, (family, op)) in ops.enumerate() {
            let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
            assert!(result.is_ok(), "{family}: got {result:?}");
            assert_eq!(
                calls.load(Ordering::SeqCst),
                expected_calls + 1,
                "{family}: inner was not called"
            );
        }
    }

    /// The rule refuses four things and nothing else: no character class, and
    /// the length bound admits a name of exactly `MAX_MAP_NAME_BYTES` bytes.
    #[tokio::test]
    async fn admissible_names_reach_the_inner_service() {
        let (mut svc, calls) = counted_service(false).await;
        let at_bound = "a".repeat(MAX_MAP_NAME_BYTES);
        let mut expected_calls = 0;
        for name in [
            "user-profiles",
            "users/profiles",
            "notes:abc",
            at_bound.as_str(),
        ] {
            for (family, op) in checked_family_ops(name, CallerOrigin::Client) {
                let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
                expected_calls += 1;
                assert!(result.is_ok(), "{family} on {name:?}: got {result:?}");
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    expected_calls,
                    "{family} on {name:?}: inner was not called"
                );
            }
        }
    }

    /// The operator line is limited to one per window, reports what the
    /// limiter dropped, and cannot be broken or forged by the client-chosen
    /// name. Driven on its own limiter with injected instants: the process-wide
    /// one is shared with every other test that refuses a name.
    #[test]
    fn map_name_refusals_log_once_per_window_with_a_suppressed_count() {
        #[derive(Clone)]
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let captured: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let writer = CapturedLog(Arc::clone(&captured));
        // Scoped, never a global install: this test binary is shared and runs in
        // parallel, so a global subscriber would leak into every other test.
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let lines = || -> Vec<String> {
            let bytes = captured
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            String::from_utf8(bytes)
                .expect("utf-8 log")
                .lines()
                .map(str::to_string)
                .collect()
        };

        let log = MapNameRefusalLog::new();
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);

        let hostile = "a\nb\0c__backup";
        let refusal =
            OperationError::invalid_map_name(hostile, MapNameViolation::ReservedBackupSuffix);
        let oversized =
            OperationError::invalid_map_name(&"z".repeat(4096), MapNameViolation::TooLong);

        // While this subscriber is the only one alive, a test on another thread
        // that reaches the same `warn!` first settles it as "nobody listens"
        // from its own (empty) scope, and the lines below are never written. A
        // second live dispatcher makes every thread ask all subscribers.
        let dispatch = tracing::Dispatch::new(subscriber);
        let _second_dispatcher = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());

        tracing::dispatcher::with_default(&dispatch, || {
            // 100 refusals inside one window: the first writes, 99 do not.
            for i in 0..100 {
                log.record(&refusal, at(i * 500));
            }
            assert_eq!(lines().len(), 1, "one line per window: {:#?}", lines());

            // An error that is not a refused name writes nothing and takes no
            // window. Only a release build can show that: a debug build stops
            // on the assertion instead (the test below).
            #[cfg(not(debug_assertions))]
            {
                log.record(
                    &OperationError::Forbidden {
                        map_name: "m".to_string(),
                    },
                    at(60_000),
                );
                assert_eq!(lines().len(), 1);
            }

            // The next window's line reports the 99 the limiter dropped.
            log.record(&refusal, at(60_000));
            assert_eq!(lines().len(), 2);
            log.record(&refusal, at(60_001));
            assert_eq!(lines().len(), 2);

            // A later window: one suppressed, and an oversized name is cut.
            log.record(&oversized, at(120_000));
        });

        let lines = lines();
        assert_eq!(lines.len(), 3, "{lines:#?}");
        for line in &lines {
            assert!(line.contains("WARN"), "{line}");
        }
        // The line break and the NUL of the name arrive escaped, on one line.
        assert!(
            lines[0].contains(r#"map_name="a\nb\0c__backup""#),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains('\0'), "{}", lines[0]);
        assert!(
            lines[0].contains("violation=ReservedBackupSuffix"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("suppressed=0"), "{}", lines[0]);
        assert!(lines[1].contains("suppressed=99"), "{}", lines[1]);
        assert!(lines[2].contains("violation=TooLong"), "{}", lines[2]);
        assert!(lines[2].contains("suppressed=1"), "{}", lines[2]);
        assert!(lines[2].contains(&"z".repeat(128)), "{}", lines[2]);
        assert!(!lines[2].contains(&"z".repeat(129)), "{}", lines[2]);
    }

    /// The limiter is for refused names only: handing it any other error is a
    /// wiring mistake, and a debug build stops on it.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "not InvalidMapName")]
    fn map_name_refusal_log_asserts_on_another_error_in_debug() {
        MapNameRefusalLog::new().record(
            &OperationError::Forbidden {
                map_name: "m".to_string(),
            },
            Instant::now(),
        );
    }

    /// TG-AUTHZ-001: the operations that name a map or a topic are held to the
    /// policy of that map or topic. Policy: allow Read and Write on `*`, deny
    /// Read and Write on `secret`.
    mod scope {
        use super::*;
        use crate::network::connection::{ConnectionId, ConnectionRegistry};
        use crate::service::domain::journal::JournalStore;
        use crate::service::domain::persistence::PersistenceService;
        use crate::service::policy::{PermissionPolicy, PolicyEffect};
        use topgun_core::messages::{
            messaging, vector, JournalEventData, JournalEventType, Message,
        };

        async fn secret_denied_policy() -> Arc<PolicyEvaluator> {
            let store = Arc::new(InMemoryPolicyStore::new());
            for (id, action, effect, pattern) in [
                (
                    "allow-read",
                    PermissionAction::Read,
                    PolicyEffect::Allow,
                    "*",
                ),
                (
                    "allow-write",
                    PermissionAction::Write,
                    PolicyEffect::Allow,
                    "*",
                ),
                (
                    "deny-read",
                    PermissionAction::Read,
                    PolicyEffect::Deny,
                    "secret",
                ),
                (
                    "deny-write",
                    PermissionAction::Write,
                    PolicyEffect::Deny,
                    "secret",
                ),
            ] {
                store
                    .upsert_policy(PermissionPolicy {
                        id: id.to_string(),
                        map_pattern: pattern.to_string(),
                        key_pattern: None,
                        action,
                        effect,
                        condition: None,
                    })
                    .await
                    .unwrap();
            }
            Arc::new(PolicyEvaluator::new(store))
        }

        fn user_ctx(service_name: &'static str) -> OperationContext {
            let mut ctx = client_ctx(service_name, CallerOrigin::Client);
            ctx.principal = Some(Principal {
                id: "user".to_string(),
                roles: vec![],
                tenant: None,
                kind: PrincipalKind::User,
            });
            ctx
        }

        fn vector_search(map: &str) -> Operation {
            Operation::VectorSearch {
                ctx: user_ctx(service_names::SEARCH),
                payload: vector::VectorSearchPayload {
                    id: "v".to_string(),
                    map_name: map.to_string(),
                    index_name: None,
                    query_vector: Vec::new(),
                    k: 1,
                    ef_search: None,
                    options: None,
                },
            }
        }

        fn topic_subscribe(topic: &str) -> Operation {
            Operation::TopicSubscribe {
                ctx: user_ctx(service_names::MESSAGING),
                payload: messaging::TopicSubPayload {
                    topic: topic.to_string(),
                },
            }
        }

        fn counter_request(name: &str, connection: ConnectionId) -> Operation {
            let mut ctx = user_ctx(service_names::PERSISTENCE);
            ctx.connection_id = Some(connection);
            Operation::CounterRequest {
                ctx,
                payload: messaging::CounterRequestPayload {
                    name: name.to_string(),
                },
            }
        }

        fn counter_sync(name: &str) -> Operation {
            Operation::CounterSync {
                ctx: user_ctx(service_names::PERSISTENCE),
                payload: messaging::CounterStatePayload {
                    name: name.to_string(),
                    state: messaging::PNCounterState {
                        p: std::collections::HashMap::new(),
                        n: std::collections::HashMap::new(),
                    },
                },
            }
        }

        fn register_resolver(map: &str) -> Operation {
            Operation::RegisterResolver {
                ctx: user_ctx(service_names::PERSISTENCE),
                payload: messaging::RegisterResolverData {
                    request_id: "r".to_string(),
                    map_name: map.to_string(),
                    resolver: messaging::ConflictResolver {
                        name: "noop".to_string(),
                        code: String::new(),
                        priority: None,
                        key_pattern: None,
                    },
                },
            }
        }

        fn unregister_resolver(map: &str) -> Operation {
            Operation::UnregisterResolver {
                ctx: user_ctx(service_names::PERSISTENCE),
                payload: messaging::UnregisterResolverData {
                    request_id: "r".to_string(),
                    map_name: map.to_string(),
                    resolver_name: "noop".to_string(),
                },
            }
        }

        fn list_resolvers(map: Option<&str>) -> Operation {
            Operation::ListResolvers {
                ctx: user_ctx(service_names::PERSISTENCE),
                payload: messaging::ListResolversData {
                    request_id: "r".to_string(),
                    map_name: map.map(str::to_string),
                },
            }
        }

        fn journal_read(map: Option<&str>) -> Operation {
            Operation::JournalRead {
                ctx: user_ctx(service_names::PERSISTENCE),
                payload: messaging::JournalReadData {
                    request_id: "j".to_string(),
                    from_sequence: "0".to_string(),
                    limit: Some(100),
                    map_name: map.map(str::to_string),
                },
            }
        }

        fn journal_subscribe(map: Option<&str>, connection: ConnectionId) -> Operation {
            let mut ctx = user_ctx(service_names::PERSISTENCE);
            ctx.connection_id = Some(connection);
            Operation::JournalSubscribe {
                ctx,
                payload: messaging::JournalSubscribeData {
                    request_id: format!("j-{}", connection.0),
                    map_name: map.map(str::to_string),
                    ..Default::default()
                },
            }
        }

        /// Each `(family, secret op, public op)` is refused on `secret` and
        /// answered on `public`.
        async fn assert_scoped(cases: Vec<(&str, Operation, Operation)>) {
            let mut svc =
                AuthorizationLayer::new(secret_denied_policy().await).layer(AlwaysOkService);
            for (family, secret, public) in cases {
                let result = ServiceExt::ready(&mut svc)
                    .await
                    .unwrap()
                    .call(secret)
                    .await;
                assert!(
                    matches!(result, Err(OperationError::Forbidden { ref map_name }) if map_name == "secret"),
                    "{family} on secret: got {result:?}"
                );
                let result = ServiceExt::ready(&mut svc)
                    .await
                    .unwrap()
                    .call(public)
                    .await;
                assert!(result.is_ok(), "{family} on public: got {result:?}");
            }
        }

        #[tokio::test]
        async fn vector_search_is_held_to_the_read_policy_of_its_map() {
            assert_scoped(vec![(
                "VectorSearch",
                vector_search("secret"),
                vector_search("public"),
            )])
            .await;
        }

        #[tokio::test]
        async fn resolver_operations_are_held_to_the_policy_of_their_map() {
            assert_scoped(vec![
                (
                    "RegisterResolver",
                    register_resolver("secret"),
                    register_resolver("public"),
                ),
                (
                    "UnregisterResolver",
                    unregister_resolver("secret"),
                    unregister_resolver("public"),
                ),
                (
                    "ListResolvers",
                    list_resolvers(Some("secret")),
                    list_resolvers(Some("public")),
                ),
            ])
            .await;
        }

        #[tokio::test]
        async fn topic_subscribe_is_held_to_the_read_policy_of_its_topic() {
            assert_scoped(vec![(
                "TopicSubscribe",
                topic_subscribe("secret"),
                topic_subscribe("public"),
            )])
            .await;
        }

        /// Reading a counter is held to the read policy of its name: a denied
        /// counter is neither answered nor subscribed to, a readable one is both.
        #[tokio::test]
        async fn counter_request_is_held_to_the_read_policy_of_its_counter() {
            let persistence = Arc::new(PersistenceService::new(
                Arc::new(ConnectionRegistry::new()),
                "node".to_string(),
            ));
            let counters = persistence.counter_registry_arc();
            let mut svc = AuthorizationLayer::new(secret_denied_policy().await).layer(persistence);
            let connection = ConnectionId(3);

            let result = ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(counter_request("secret", connection))
                .await;
            assert!(
                matches!(result, Err(OperationError::Forbidden { ref map_name }) if map_name == "secret"),
                "got {result:?}"
            );
            assert!(counters.subscribers("secret").is_empty());

            let result = ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(counter_request("public", connection))
                .await
                .unwrap();
            let OperationResponse::Message(message) = result else {
                panic!("expected a message, got {result:?}");
            };
            assert!(
                matches!(*message, Message::CounterResponse { ref payload } if payload.name == "public"),
                "got {message:?}"
            );
            assert_eq!(counters.subscribers("public"), vec![connection]);
        }

        #[tokio::test]
        async fn journal_operations_naming_a_map_are_held_to_its_read_policy() {
            assert_scoped(vec![
                (
                    "JournalRead",
                    journal_read(Some("secret")),
                    journal_read(Some("public")),
                ),
                (
                    "JournalSubscribe",
                    journal_subscribe(Some("secret"), ConnectionId(1)),
                    journal_subscribe(Some("public"), ConnectionId(1)),
                ),
            ])
            .await;
        }

        /// Under NO_AUTH (a store that was never configured) no client op may
        /// name a reserved map, in any family that now carries one.
        #[tokio::test]
        async fn newly_scoped_operations_cannot_name_a_reserved_map_under_no_auth() {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut svc = AuthorizationLayer::new(Arc::new(PolicyEvaluator::new(Arc::new(
                InMemoryPolicyStore::new(),
            ))))
            .layer(CountingService(Arc::clone(&calls)));
            let reserved = "_topgun_device_credentials";
            for op in [
                vector_search(reserved),
                register_resolver(reserved),
                unregister_resolver(reserved),
                list_resolvers(Some(reserved)),
                journal_read(Some(reserved)),
                journal_subscribe(Some(reserved), ConnectionId(1)),
                counter_request(reserved, ConnectionId(1)),
                counter_sync(reserved),
            ] {
                let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
                assert!(
                    matches!(result, Err(OperationError::Forbidden { .. })),
                    "got {result:?}"
                );
            }
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }

        fn event(map: &str, key: &str) -> JournalEventData {
            JournalEventData {
                sequence: String::new(),
                event_type: JournalEventType::PUT,
                map_name: map.to_string(),
                key: key.to_string(),
                value: None,
                previous_value: None,
                timestamp: make_timestamp(),
                node_id: "test".to_string(),
                metadata: None,
            }
        }

        /// The authorization layer over a real persistence service, sharing a
        /// journal that holds `secret`, `public` and reserved-map events.
        fn journal_pipeline(
            policy: Arc<PolicyEvaluator>,
        ) -> (
            AuthorizationService<Arc<PersistenceService>>,
            Arc<JournalStore>,
        ) {
            let journal = Arc::new(JournalStore::new(100).with_policy(Arc::clone(&policy)));
            journal.append(event("secret", "s1"));
            journal.append(event("public", "p1"));
            journal.append(event("_topgun_device_credentials", "d1"));
            journal.append(event("public", "p2"));
            let persistence = Arc::new(PersistenceService::with_journal_store(
                Arc::new(ConnectionRegistry::new()),
                "node".to_string(),
                Arc::clone(&journal),
            ));
            (AuthorizationLayer::new(policy).layer(persistence), journal)
        }

        async fn read_keys(svc: &mut AuthorizationService<Arc<PersistenceService>>) -> Vec<String> {
            let response = ServiceExt::ready(svc)
                .await
                .unwrap()
                .call(journal_read(None))
                .await
                .unwrap();
            let OperationResponse::Message(message) = response else {
                panic!("expected a message, got {response:?}");
            };
            let Message::JournalReadResponse(page) = *message else {
                panic!("expected JournalReadResponse");
            };
            page.events.into_iter().map(|e| e.key).collect()
        }

        /// A journal read without a map returns only the events of maps the
        /// principal may read, and never those of a reserved map.
        #[tokio::test]
        async fn journal_read_without_a_map_returns_only_readable_maps() {
            let (mut svc, _) = journal_pipeline(secret_denied_policy().await);
            assert_eq!(read_keys(&mut svc).await, vec!["p1", "p2"]);
        }

        /// A live subscription without a map is not delivered an event of a
        /// map its principal may not read; one of a readable map is delivered.
        #[tokio::test]
        async fn journal_subscription_without_a_map_is_delivered_only_readable_maps() {
            let (mut svc, journal) = journal_pipeline(secret_denied_policy().await);
            let connection = ConnectionId(7);
            ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(journal_subscribe(None, connection))
                .await
                .unwrap();
            assert!(journal
                .subscribers_for("secret", &JournalEventType::PUT)
                .is_empty());
            assert_eq!(
                journal.subscribers_for("public", &JournalEventType::PUT),
                vec![connection]
            );
        }

        /// Under NO_AUTH every non-reserved map is readable, and a reserved
        /// map's events reach no client by read or by subscription.
        #[tokio::test]
        async fn reserved_map_events_reach_no_client_under_no_auth() {
            let no_auth = Arc::new(PolicyEvaluator::new(Arc::new(InMemoryPolicyStore::new())));
            let (mut svc, journal) = journal_pipeline(no_auth);
            assert_eq!(read_keys(&mut svc).await, vec!["s1", "p1", "p2"]);
            let connection = ConnectionId(8);
            ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(journal_subscribe(None, connection))
                .await
                .unwrap();
            assert!(journal
                .subscribers_for("_topgun_device_credentials", &JournalEventType::PUT)
                .is_empty());
            assert_eq!(
                journal.subscribers_for("secret", &JournalEventType::PUT),
                vec![connection]
            );
        }

        fn op_of(op: base::ClientOp) -> Operation {
            Operation::ClientOp {
                ctx: user_ctx(service_names::CRDT),
                payload: sync::ClientOpMessage { payload: op },
            }
        }

        fn batch_of(ops: Vec<base::ClientOp>) -> Operation {
            Operation::OpBatch {
                ctx: user_ctx(service_names::CRDT),
                payload: sync::OpBatchMessage {
                    payload: sync::OpBatchPayload {
                        ops,
                        ..Default::default()
                    },
                },
            }
        }

        /// Every operation but the single writes and the batch, on the map `m` where
        /// it names one: none of them shows its record.
        fn operations_without_a_record() -> Vec<(&'static str, Operation)> {
            let ctx = || user_ctx(service_names::PERSISTENCE);
            let keyless = Operation::EntryProcessBatch {
                ctx: ctx(),
                payload: messaging::EntryProcessBatchData {
                    request_id: "r".to_string(),
                    map_name: "m".to_string(),
                    keys: Vec::new(),
                    processor: noop_processor(),
                },
            };
            let push = Operation::ORMapPushDiff {
                ctx: ctx(),
                payload: ORMapPushDiff {
                    payload: sync::ORMapPushDiffPayload {
                        map_name: "m".to_string(),
                        entries: vec![push_entry("k")],
                    },
                },
            };
            let topic = Operation::TopicPublish {
                ctx: ctx(),
                payload: messaging::TopicPubPayload {
                    topic: "m".to_string(),
                    data: rmpv::Value::Nil,
                },
            };
            let resume = Operation::QuerySyncInit {
                ctx: ctx(),
                payload: query::QuerySyncInitMessage {
                    payload: query::QuerySyncInitPayload {
                        query_id: "q".to_string(),
                        root_hash: 0,
                    },
                },
            };
            let sql = Operation::SqlQuery {
                ctx: ctx(),
                payload: query::SqlQueryPayload {
                    sql: "SELECT 1".to_string(),
                    query_id: "q".to_string(),
                },
            };
            let mut ops = checked_family_ops("m", CallerOrigin::Client);
            ops.retain(|(family, _)| !matches!(*family, "ClientOp" | "OpBatch"));
            ops.extend([
                ("EntryProcessBatch, no keys", keyless),
                ("ORMapPushDiff, an entry", push),
                ("TopicPublish", topic),
                ("QuerySyncInit", resume),
                ("SqlQuery", sql),
                ("TopicSubscribe", topic_subscribe("m")),
                ("CounterRequest", counter_request("m", ConnectionId(1))),
                ("CounterSync", counter_sync("m")),
                ("RegisterResolver", register_resolver("m")),
                ("UnregisterResolver", unregister_resolver("m")),
                ("ListResolvers", list_resolvers(Some("m"))),
                ("JournalRead", journal_read(Some("m"))),
                (
                    "JournalSubscribe",
                    journal_subscribe(Some("m"), ConnectionId(1)),
                ),
            ]);
            ops
        }

        fn push_entry(key: &str) -> sync::ORMapEntry {
            sync::ORMapEntry {
                key: key.to_string(),
                records: vec![or_record(record_of(&[("x", 1)]))],
                tombstones: Vec::new(),
            }
        }

        fn record_of(fields: &[(&str, i64)]) -> rmpv::Value {
            let fields = fields.iter().map(|(name, n)| ((*name).into(), (*n).into()));
            rmpv::Value::Map(fields.collect())
        }

        fn or_record(value: rmpv::Value) -> topgun_core::ORMapRecord<rmpv::Value> {
            topgun_core::ORMapRecord {
                value,
                timestamp: make_timestamp(),
                tag: "1:0:c".to_string(),
                ttl_ms: None,
            }
        }

        fn lww_record(value: Option<rmpv::Value>) -> topgun_core::LWWRecord<rmpv::Value> {
            topgun_core::LWWRecord {
                value,
                timestamp: make_timestamp(),
                ttl_ms: None,
            }
        }

        /// The policies of `(effect, action, condition)` on every map, a deny beside
        /// an allow of everything. They go past the admin API, as stored ones do.
        async fn conditional(
            effect: PolicyEffect,
            action: PermissionAction,
            key_pattern: Option<&str>,
            condition: &str,
        ) -> Arc<PolicyEvaluator> {
            let store = Arc::new(InMemoryPolicyStore::new());
            let policy = PermissionPolicy {
                id: "conditional".to_string(),
                map_pattern: "*".to_string(),
                key_pattern: key_pattern.map(str::to_string),
                action,
                effect,
                condition: Some(
                    crate::service::policy::expr_parser::parse_permission_expr(condition).unwrap(),
                ),
            };
            if effect == PolicyEffect::Deny {
                store
                    .upsert_policy(PermissionPolicy {
                        id: "allow-all".to_string(),
                        key_pattern: None,
                        action: PermissionAction::All,
                        effect: PolicyEffect::Allow,
                        condition: None,
                        ..policy.clone()
                    })
                    .await
                    .unwrap();
            }
            store.upsert_policy(policy).await.unwrap();
            Arc::new(PolicyEvaluator::new(store))
        }

        /// Whether `op` passes the layer; a refusal must be one of the policy.
        async fn admitted(policy: &Arc<PolicyEvaluator>, op: Operation) -> bool {
            let mut svc = AuthorizationLayer::new(Arc::clone(policy)).layer(AlwaysOkService);
            match ServiceExt::ready(&mut svc).await.unwrap().call(op).await {
                Ok(_) => true,
                Err(OperationError::Forbidden { .. }) => false,
                Err(other) => panic!("not a policy's refusal: {other:?}"),
            }
        }

        /// TG-AUTHZ-003: an operation whose record is not shown is refused under a
        /// condition on a record field, whatever it asks; a put is judged by its
        /// value, and a remove as a record without fields, whatever else the message
        /// holds.
        #[tokio::test]
        #[allow(clippy::too_many_lines)] // every operation, and what single writes can hold
        async fn a_record_that_is_not_shown_opens_nothing() {
            use PermissionAction::{All, Read, Write};
            use PolicyEffect::{Allow, Deny};

            let policies = [
                conditional(Allow, All, None, "!(data.x == 1)").await,
                conditional(Allow, All, None, "data.x == null").await,
                conditional(Deny, All, None, "data.x == 1").await,
            ];

            let unseen = operations_without_a_record();
            let mut variants: std::collections::HashSet<_> = (unseen.iter())
                .map(|(_, op)| std::mem::discriminant(op))
                .collect();
            variants.insert(std::mem::discriminant(&op_of(base::ClientOp::default())));
            variants.insert(std::mem::discriminant(&batch_of(Vec::new())));
            assert_eq!(variants.len(), 27, "every operation a policy judges");
            for (n, policy) in policies.iter().enumerate() {
                for (label, op) in operations_without_a_record() {
                    assert!(classify_operation(&op).0.is_some(), "{label}");
                    assert!(!admitted(policy, op).await, "{label}, policy {n}");
                }
            }

            let write = || base::ClientOp {
                map_name: "m".to_string(),
                key: "k".to_string(),
                ..Default::default()
            };
            let put = |value| base::ClientOp {
                record: Some(Some(lww_record(value))),
                ..write()
            };
            let of = |fields: &[(&str, i64)]| Some(record_of(fields));
            let add = |beside: Option<rmpv::Value>| base::ClientOp {
                record: beside.map(|value| Some(lww_record(Some(value)))),
                or_record: Some(Some(or_record(record_of(&[("x", 1)])))),
                or_tag: Some(Some("1:0:c".to_string())),
                ..write()
            };
            let remove = |record| base::ClientOp {
                op_type: Some("REMOVE".to_string()),
                record,
                ..write()
            };
            let or_remove = |record| base::ClientOp {
                or_tag: Some(Some("1:0:c".to_string())),
                record,
                ..write()
            };
            let beside = |fields| Some(Some(lww_record(of(fields))));
            let (always, never) = ([true; 3], [false; 3]);
            let rows: Vec<(&str, base::ClientOp, [bool; 3])> = vec![
                ("a put with x: 1", put(of(&[("x", 1)])), never),
                ("a put with x: 2", put(of(&[("x", 2)])), [true, false, true]),
                ("a put without x", put(of(&[("y", 1)])), always),
                ("a put of null", put(None), always),
                ("a put of nil", put(Some(rmpv::Value::Nil)), always),
                ("a put without a record", write(), always),
                ("a remove", remove(None), always),
                (
                    "a tombstone",
                    base::ClientOp {
                        record: Some(None),
                        ..write()
                    },
                    always,
                ),
                ("a remove with a value", remove(beside(&[("x", 1)])), always),
                (
                    "a remove with an add",
                    base::ClientOp {
                        op_type: Some("REMOVE".to_string()),
                        ..add(None)
                    },
                    always,
                ),
                ("an OR remove", or_remove(None), always),
                (
                    "an OR remove with a value",
                    or_remove(beside(&[("x", 1)])),
                    always,
                ),
                (
                    "a put beside a null add",
                    base::ClientOp {
                        or_record: Some(None),
                        or_tag: Some(Some("1:0:c".to_string())),
                        ..put(of(&[("x", 2)]))
                    },
                    [true, false, true],
                ),
                ("an OR add", add(None), never),
                ("an OR add beside {}", add(of(&[])), never),
                ("an OR add beside x: 2", add(of(&[("x", 2)])), never),
            ];
            for (label, op, expected) in rows {
                for (n, (policy, expected)) in policies.iter().zip(expected).enumerate() {
                    let single = admitted(policy, op_of(op.clone())).await;
                    assert_eq!(single, expected, "{label}, policy {n}");
                    // In a batch each op is judged by itself, and one refuses it all.
                    let good = put(of(&[("y", 1)]));
                    let batch = batch_of(vec![good.clone(), op.clone(), good]);
                    let batch = admitted(policy, batch).await;
                    assert_eq!(batch, expected, "{label}, in a batch, policy {n}");
                }
            }

            // The caller is `user`; a remove cannot name its owner.
            let owner = conditional(Allow, Write, None, "auth.id == data.ownerId").await;
            let mine = rmpv::Value::Map(vec![("ownerId".into(), "user".into())]);
            let mine = || Some(lww_record(Some(mine.clone())));
            let own_put = base::ClientOp {
                record: Some(mine()),
                ..write()
            };
            assert!(admitted(&owner, op_of(own_put)).await);
            for op in [remove(Some(mine())), or_remove(Some(mine()))] {
                assert!(!admitted(&owner, op_of(op.clone())).await, "{op:?}");
            }

            // A push loses the entries the condition is asked about, and only those.
            let deny = conditional(Deny, Write, Some("no:*"), "data.x == 1").await;
            let reached = push_entries::Reached::default();
            let mut svc = AuthorizationLayer::new(deny).layer(reached.clone());
            let push = Operation::ORMapPushDiff {
                ctx: user_ctx(service_names::SYNC),
                payload: ORMapPushDiff {
                    payload: sync::ORMapPushDiffPayload {
                        map_name: "m".to_string(),
                        entries: ["no:1", "ok:1", "no:2"].map(push_entry).to_vec(),
                    },
                },
            };
            let result = ServiceExt::ready(&mut svc).await.unwrap().call(push).await;
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(reached.entries(), Some(vec![push_entry("ok:1")]));

            // The journal without a map judges the map of each event.
            for policy in [
                conditional(Allow, Read, None, "!(data.x == 1)").await,
                conditional(Allow, Read, None, "data.x == null").await,
                conditional(Deny, Read, None, "data.x == 1").await,
            ] {
                let (mut svc, journal) = journal_pipeline(policy);
                assert_eq!(read_keys(&mut svc).await, Vec::<String>::new());
                ServiceExt::ready(&mut svc)
                    .await
                    .unwrap()
                    .call(journal_subscribe(None, ConnectionId(9)))
                    .await
                    .unwrap();
                let subscribers = journal.subscribers_for("public", &JournalEventType::PUT);
                assert!(subscribers.is_empty(), "{subscribers:?}");
            }
        }

        /// TG-AUTHZ-003: under a condition on a record field a put is refused if the
        /// condition, the store and a client could each read its value differently,
        /// whatever the policy's effect; any other value is judged once, by content.
        #[tokio::test]
        #[allow(clippy::too_many_lines)] // one row for each way a value can be read
        async fn a_put_that_can_be_read_in_two_ways_is_refused() {
            use base::{PredicateNode, PredicateOp as Op};
            use rmpv::Value as V;
            use PermissionAction::{Read, Write};
            use PolicyEffect::{Allow, Deny};

            let s = |text: &str| V::from(text);
            let map = |fields: &[(V, V)]| V::Map(fields.to_vec());
            let x = |value: V| map(&[(s("x"), value)]);
            let is = |op: Op, attribute: &str, value: V| PredicateNode {
                op,
                attribute: Some(attribute.to_string()),
                value: Some(value),
                ..Default::default()
            };
            let not = |node| PredicateNode {
                op: Op::Not,
                children: Some(vec![node]),
                ..Default::default()
            };
            let refers = |op: Op, attribute: &str, value_ref: &str| PredicateNode {
                op,
                attribute: Some(attribute.to_string()),
                value_ref: Some(value_ref.to_string()),
                ..Default::default()
            };
            let is_bad = |attribute: &str| is(Op::Eq, attribute, s("bad"));
            let twice = |first: V, last: V| map(&[(s("x"), first), (s("x"), last)]);
            let (ok, bad) = (|| s("ok"), || s("bad"));
            let date = || V::Ext(-1, vec![0, 0, 0, 1]);
            let above = || V::from(u64::MAX);
            let over = |attribute: &str| is(Op::Gt, attribute, V::from(1000));
            // What the TypeScript client reads as the number 5000.
            let big = || V::Ext(0x42, 5000_i64.to_be_bytes().to_vec());
            let both = |a, b| PredicateNode {
                op: Op::And,
                children: Some(vec![a, b]),
                ..Default::default()
            };
            let ab = |a: V, b: V| map(&[(s("a"), a), (s("b"), b)]);
            let ba = |a: V, b: V| map(&[(s("b"), b), (s("a"), a)]);
            let one_two = || ab(V::from(1), V::from(2));
            let null = |op: Op| PredicateNode {
                op,
                attribute: Some("x".to_string()),
                ..Default::default()
            };

            // The condition, the value, and whether a put of it is admitted: under
            // the condition as an allow, and as a deny beside an allow of everything.
            let (neither, allow, deny) = ((false, false), (true, false), (false, true));
            let rows: Vec<(&str, PredicateNode, V, (bool, bool))> = vec![
                ("x once", is_bad("x"), x(bad()), allow),
                ("x once, another", is_bad("x"), x(ok()), deny),
                (
                    "x twice, bad last",
                    is_bad("x"),
                    twice(ok(), bad()),
                    neither,
                ),
                (
                    "x twice, bad first",
                    is_bad("x"),
                    twice(bad(), ok()),
                    neither,
                ),
                (
                    "a.x twice, bad last",
                    is_bad("a.x"),
                    map(&[(s("a"), twice(ok(), bad()))]),
                    neither,
                ),
                (
                    "a.x twice, bad first",
                    is_bad("a.x"),
                    map(&[(s("a"), twice(bad(), ok()))]),
                    neither,
                ),
                (
                    "the name 5",
                    is_bad("5"),
                    map(&[(V::from(5), bad())]),
                    neither,
                ),
                (
                    "the name true",
                    is_bad("true"),
                    map(&[(V::from(true), bad())]),
                    neither,
                ),
                (
                    "the name nil",
                    is_bad("nil"),
                    map(&[(V::Nil, bad())]),
                    neither,
                ),
                (
                    "the text true, then true",
                    is_bad("true"),
                    map(&[(s("true"), ok()), (V::from(true), bad())]),
                    neither,
                ),
                (
                    "the name null",
                    is_bad("null"),
                    map(&[(V::Nil, bad())]),
                    neither,
                ),
                (
                    "the name 5.0",
                    is_bad("5"),
                    map(&[(V::F64(5.0), bad())]),
                    neither,
                ),
                (
                    "a name of bytes",
                    is_bad("x"),
                    map(&[(V::Binary(b"x".to_vec()), bad())]),
                    neither,
                ),
                (
                    "a name of bytes that is no text",
                    is_bad("x"),
                    map(&[(V::Binary(vec![0xff]), bad())]),
                    neither,
                ),
                (
                    "x three times, bad in the middle",
                    is_bad("x"),
                    map(&[
                        (s("x"), ok()),
                        (s("y"), ok()),
                        (s("x"), bad()),
                        (s("x"), ok()),
                    ]),
                    neither,
                ),
                ("x twice, the same", is_bad("x"), twice(ok(), ok()), neither),
                (
                    "0, then 2^64-1",
                    over("x"),
                    twice(V::from(0), above()),
                    neither,
                ),
                (
                    "0, then 2^64-1, in an object",
                    over("o.x"),
                    map(&[(s("o"), twice(V::from(0), above()))]),
                    neither,
                ),
                (
                    "not, 0, then 2^64-1",
                    not(is(Op::Lt, "x", V::from(1000))),
                    twice(V::from(0), above()),
                    neither,
                ),
                (
                    "a text, then a date",
                    both(null(Op::IsNotNull), is(Op::Neq, "x", ok())),
                    twice(ok(), date()),
                    neither,
                ),
                ("an extension of 5000", over("x"), x(big()), neither),
                (
                    "an extension of 5000, in an object",
                    over("o.x"),
                    map(&[(s("o"), x(big()))]),
                    neither,
                ),
                (
                    "a date in a list, beside x",
                    is_bad("x"),
                    map(&[(s("x"), ok()), (s("l"), V::Array(vec![date()]))]),
                    neither,
                ),
                (
                    "a name twice in an object in a list, beside x",
                    is_bad("x"),
                    map(&[(s("x"), ok()), (s("l"), V::Array(vec![twice(ok(), bad())]))]),
                    neither,
                ),
                (
                    "one name in several objects",
                    is_bad("x"),
                    map(&[
                        (s("x"), bad()),
                        (s("o"), x(bad())),
                        (s("l"), V::Array(vec![x(ok()), x(ok())])),
                    ]),
                    allow,
                ),
                ("2^63", over("x"), x(V::from(1_u64 << 63)), neither),
                ("2^63-1", over("x"), x(V::from(i64::MAX)), allow),
                (
                    "-2^63",
                    is(Op::Lt, "x", V::from(0)),
                    x(V::from(i64::MIN)),
                    allow,
                ),
                (
                    "2^64-1 < 0",
                    is(Op::Lt, "x", V::from(0)),
                    x(above()),
                    neither,
                ),
                (
                    "2^64-1 > 1000",
                    is(Op::Gt, "x", V::from(1000)),
                    x(above()),
                    neither,
                ),
                ("a date is null", null(Op::IsNull), x(date()), neither),
                (
                    "a date is not null",
                    null(Op::IsNotNull),
                    x(date()),
                    neither,
                ),
                ("null is null", null(Op::IsNull), x(V::Nil), allow),
                (
                    "a date as the whole value",
                    null(Op::IsNull),
                    date(),
                    neither,
                ),
                (
                    "not, a date as the whole value",
                    not(is(Op::Eq, "x", V::from(1))),
                    date(),
                    neither,
                ),
                (
                    "F32 alone",
                    is(Op::Gt, "x", V::from(1)),
                    x(V::F32(1.5)),
                    allow,
                ),
                (
                    "F32 in an object",
                    is(Op::Eq, "x", map(&[(s("a"), V::F64(1.5))])),
                    x(map(&[(s("a"), V::F32(1.5))])),
                    allow,
                ),
                (
                    "1.0 for 1 in an object",
                    is(Op::Eq, "x", map(&[(s("a"), V::from(1))])),
                    x(map(&[(s("a"), V::F64(1.0))])),
                    allow,
                ),
                (
                    "1.0 for 1 in a list",
                    is(Op::Eq, "x", V::Array(vec![one_two()])),
                    x(V::Array(vec![ab(V::F64(1.0), V::from(2))])),
                    allow,
                ),
                (
                    "another order of the names",
                    is(Op::Eq, "x", one_two()),
                    x(ba(V::from(1), V::from(2))),
                    allow,
                ),
                (
                    "another order in the condition",
                    is(Op::Eq, "x", ba(V::from(1), V::from(2))),
                    x(one_two()),
                    allow,
                ),
                (
                    "another order, not equal",
                    is(Op::Neq, "x", one_two()),
                    x(ba(V::from(1), V::from(2))),
                    deny,
                ),
                (
                    "NaN above",
                    is(Op::Gt, "x", V::from(5)),
                    x(V::F64(f64::NAN)),
                    deny,
                ),
                (
                    "NaN, not at most",
                    not(is(Op::Lte, "x", V::from(5))),
                    x(V::F64(f64::NAN)),
                    allow,
                ),
                (
                    "bytes are no text",
                    is_bad("x"),
                    x(V::Binary(b"bad".to_vec())),
                    deny,
                ),
                ("a bare text", null(Op::IsNull), s("text"), allow),
                (
                    "a list of pairs",
                    not(is(Op::Eq, "x", V::from(1))),
                    V::Array(vec![V::Array(vec![s("x"), V::from(1)])]),
                    allow,
                ),
                (
                    "x twice, by reference, the key first",
                    refers(Op::Eq, "resource.key", "data.x"),
                    twice(s("k"), ok()),
                    neither,
                ),
                (
                    "x twice, by reference, the key last",
                    refers(Op::Eq, "resource.key", "data.x"),
                    twice(ok(), s("k")),
                    neither,
                ),
            ];
            for (label, condition, value, expected) in rows {
                let mut verdicts = [false; 2];
                for (effect, verdict) in [PolicyEffect::Allow, PolicyEffect::Deny]
                    .into_iter()
                    .zip(&mut verdicts)
                {
                    let store = Arc::new(InMemoryPolicyStore::new());
                    let rule = |id: &str, effect, condition| PermissionPolicy {
                        id: id.to_string(),
                        map_pattern: "*".to_string(),
                        key_pattern: None,
                        action: PermissionAction::Write,
                        effect,
                        condition,
                    };
                    if effect == PolicyEffect::Deny {
                        let everything = rule("everything", PolicyEffect::Allow, None);
                        store.upsert_policy(everything).await.unwrap();
                    }
                    let conditional = rule("conditional", effect, Some(condition.clone()));
                    store.upsert_policy(conditional).await.unwrap();
                    let policy = Arc::new(PolicyEvaluator::new(store));
                    let put = base::ClientOp {
                        map_name: "m".to_string(),
                        key: "k".to_string(),
                        record: Some(Some(lww_record(Some(value.clone())))),
                        ..Default::default()
                    };
                    *verdict = admitted(&policy, op_of(put)).await;
                }
                assert_eq!(verdicts, [expected.0, expected.1], "{label}: {value}");
            }

            // Only where a policy on writes to the map names a record field, and
            // then for every key: a `keyPattern` does not narrow it.
            for (effect, action, key_pattern, condition, expected) in [
                (Allow, Write, None, "auth.id == 'user'", true),
                (Deny, Write, None, "auth.id == 'other'", true),
                (Deny, Read, None, "data.x == 1", true),
                (Deny, Write, Some("no:*"), "data.x == 1", false),
            ] {
                let policy = conditional(effect, action, key_pattern, condition).await;
                for value in [twice(ok(), ok()), x(date()), x(above())] {
                    let put = base::ClientOp {
                        map_name: "m".to_string(),
                        key: "k".to_string(),
                        record: Some(Some(lww_record(Some(value.clone())))),
                        ..Default::default()
                    };
                    assert_eq!(
                        admitted(&policy, op_of(put)).await,
                        expected,
                        "{effect:?} {action:?} {key_pattern:?} if {condition}: {value}"
                    );
                }
            }
        }
    }
    /// TG-TEN-001: with tenancy on, a client operation reaches a domain
    /// service only for a principal with a tenant and only for names that
    /// tenant owns, whatever the policies say.
    mod tenant {
        use super::*;

        const ADMIN: &str = "admin-subject";

        /// The layer over a counting inner service with tenancy set as given,
        /// under a never-configured policy store or a configured one whose
        /// single policy allows everything, with `ADMIN` on the admin-subject
        /// list — so a refusal can only come from the tenant boundary.
        async fn service(
            configured: bool,
            tenancy: bool,
        ) -> (AuthorizationService<CountingService>, Arc<AtomicUsize>) {
            let store = Arc::new(InMemoryPolicyStore::new());
            if configured {
                store
                    .upsert_policy(PermissionPolicy {
                        id: "allow-all".to_string(),
                        map_pattern: "*".to_string(),
                        key_pattern: None,
                        action: PermissionAction::All,
                        effect: PolicyEffect::Allow,
                        condition: None,
                    })
                    .await
                    .unwrap();
            }
            let admins = Arc::new(std::iter::once(ADMIN.to_string()).collect());
            let evaluator =
                PolicyEvaluator::with_admin_subjects(store, admins).with_tenancy(tenancy);
            let calls = Arc::new(AtomicUsize::new(0));
            let svc = AuthorizationLayer::new(Arc::new(evaluator))
                .layer(CountingService(Arc::clone(&calls)));
            (svc, calls)
        }

        fn principal(id: &str, tenant: Option<&str>) -> Principal {
            Principal {
                id: id.to_string(),
                roles: vec![],
                tenant: tenant.map(str::to_string),
                kind: PrincipalKind::User,
            }
        }

        fn as_principal(
            ops: Vec<(String, Operation)>,
            principal: Option<&Principal>,
        ) -> Vec<(String, Operation)> {
            ops.into_iter()
                .map(|(family, mut op)| {
                    if let Some(p) = principal {
                        op.set_principal(p.clone());
                    }
                    (family, op)
                })
                .collect()
        }

        fn ctx(service_name: &'static str) -> OperationContext {
            client_ctx(service_name, CallerOrigin::Client)
        }

        fn client_op(map: &str, op_type: &str) -> Operation {
            Operation::ClientOp {
                ctx: ctx(service_names::CRDT),
                payload: sync::ClientOpMessage {
                    payload: base::ClientOp {
                        map_name: map.to_string(),
                        key: "k".to_string(),
                        op_type: Some(op_type.to_string()),
                        ..Default::default()
                    },
                },
            }
        }

        fn op_batch(maps: &[&str]) -> Operation {
            Operation::OpBatch {
                ctx: ctx(service_names::CRDT),
                payload: sync::OpBatchMessage {
                    payload: sync::OpBatchPayload {
                        ops: maps
                            .iter()
                            .map(|m| base::ClientOp {
                                map_name: (*m).to_string(),
                                key: "k".to_string(),
                                ..Default::default()
                            })
                            .collect(),
                        ..Default::default()
                    },
                },
            }
        }

        fn sql_query() -> Operation {
            Operation::SqlQuery {
                ctx: ctx(service_names::QUERY),
                payload: query::SqlQueryPayload {
                    sql: "SELECT 1".to_string(),
                    query_id: "q".to_string(),
                },
            }
        }

        fn lock_request(name: &str) -> Operation {
            Operation::LockRequest {
                ctx: ctx(service_names::COORDINATION),
                payload: messaging::LockRequestPayload {
                    request_id: "l".to_string(),
                    name: name.to_string(),
                    ttl: None,
                },
            }
        }

        fn lock_release(name: &str) -> Operation {
            Operation::LockRelease {
                ctx: ctx(service_names::COORDINATION),
                payload: messaging::LockReleasePayload {
                    request_id: None,
                    name: name.to_string(),
                    fencing_token: 1,
                },
            }
        }

        fn journal_read(map: Option<&str>) -> Operation {
            Operation::JournalRead {
                ctx: ctx(service_names::PERSISTENCE),
                payload: messaging::JournalReadData {
                    request_id: "j".to_string(),
                    from_sequence: "0".to_string(),
                    limit: None,
                    map_name: map.map(str::to_string),
                },
            }
        }

        fn journal_subscribe(map: Option<&str>) -> Operation {
            Operation::JournalSubscribe {
                ctx: ctx(service_names::PERSISTENCE),
                payload: messaging::JournalSubscribeData {
                    request_id: "j".to_string(),
                    map_name: map.map(str::to_string),
                    ..Default::default()
                },
            }
        }

        fn list_resolvers(map: Option<&str>) -> Operation {
            Operation::ListResolvers {
                ctx: ctx(service_names::PERSISTENCE),
                payload: messaging::ListResolversData {
                    request_id: "r".to_string(),
                    map_name: map.map(str::to_string),
                },
            }
        }

        /// Every operation that names a resource, each naming one of tenant
        /// `t`'s: maps `t.orders` and `t.docs`, topic `t.chat`, counter
        /// `t.hits`, lock `t.l`. Labelled with the name it must be refused
        /// under.
        // One literal per family, kept in one list so the count is checkable.
        #[allow(clippy::too_many_lines)]
        fn named_ops(t: &str) -> Vec<(String, Operation)> {
            let orders = format!("{t}.orders");
            let docs = format!("{t}.docs");
            let chat = format!("{t}.chat");
            let hits = format!("{t}.hits");
            let lock = format!("{t}.l");
            let mut ops: Vec<(String, Operation)> =
                checked_family_ops(&orders, CallerOrigin::Client)
                    .into_iter()
                    .map(|(family, op)| (format!("{family} {orders}"), op))
                    .collect();
            ops.extend([
                (format!("REMOVE {orders}"), client_op(&orders, "REMOVE")),
                (format!("OR_ADD {docs}"), client_op(&docs, "OR_ADD")),
                (format!("OR_REMOVE {docs}"), client_op(&docs, "OR_REMOVE")),
                (
                    format!("OpBatch non-first {orders}"),
                    op_batch(&["a.orders", &orders]),
                ),
                (
                    format!("TopicSubscribe {chat}"),
                    Operation::TopicSubscribe {
                        ctx: ctx(service_names::MESSAGING),
                        payload: messaging::TopicSubPayload {
                            topic: chat.clone(),
                        },
                    },
                ),
                (
                    format!("TopicPublish {chat}"),
                    Operation::TopicPublish {
                        ctx: ctx(service_names::MESSAGING),
                        payload: messaging::TopicPubPayload {
                            topic: chat,
                            data: rmpv::Value::Nil,
                        },
                    },
                ),
                (
                    format!("CounterRequest {hits}"),
                    Operation::CounterRequest {
                        ctx: ctx(service_names::PERSISTENCE),
                        payload: messaging::CounterRequestPayload { name: hits.clone() },
                    },
                ),
                (
                    format!("CounterSync {hits}"),
                    Operation::CounterSync {
                        ctx: ctx(service_names::PERSISTENCE),
                        payload: messaging::CounterStatePayload {
                            name: hits,
                            state: messaging::PNCounterState {
                                p: std::collections::HashMap::new(),
                                n: std::collections::HashMap::new(),
                            },
                        },
                    },
                ),
                (format!("LockRequest {lock}"), lock_request(&lock)),
                (format!("LockRelease {lock}"), lock_release(&lock)),
                (
                    format!("RegisterResolver {orders}"),
                    Operation::RegisterResolver {
                        ctx: ctx(service_names::PERSISTENCE),
                        payload: messaging::RegisterResolverData {
                            request_id: "r".to_string(),
                            map_name: orders.clone(),
                            resolver: messaging::ConflictResolver {
                                name: "noop".to_string(),
                                code: String::new(),
                                priority: None,
                                key_pattern: None,
                            },
                        },
                    },
                ),
                (
                    format!("UnregisterResolver {orders}"),
                    Operation::UnregisterResolver {
                        ctx: ctx(service_names::PERSISTENCE),
                        payload: messaging::UnregisterResolverData {
                            request_id: "r".to_string(),
                            map_name: orders.clone(),
                            resolver_name: "noop".to_string(),
                        },
                    },
                ),
                (
                    format!("ListResolvers {orders}"),
                    list_resolvers(Some(&orders)),
                ),
                (format!("JournalRead {orders}"), journal_read(Some(&orders))),
                (
                    format!("JournalSubscribe {orders}"),
                    journal_subscribe(Some(&orders)),
                ),
            ]);
            ops
        }

        /// The operations exempt from the boundary: no principal or tenant
        /// needed, nothing named.
        fn exempt_ops() -> Vec<(String, Operation)> {
            vec![
                (
                    "Ping".to_string(),
                    Operation::Ping {
                        ctx: ctx(service_names::COORDINATION),
                        payload: messaging::PingData { timestamp: 0 },
                    },
                ),
                (
                    "PartitionMapRequest".to_string(),
                    Operation::PartitionMapRequest {
                        ctx: ctx(service_names::COORDINATION),
                        payload: None,
                    },
                ),
                (
                    "GarbageCollect".to_string(),
                    Operation::GarbageCollect {
                        ctx: ctx(service_names::COORDINATION),
                    },
                ),
                (
                    "TopicUnsubscribe".to_string(),
                    Operation::TopicUnsubscribe {
                        ctx: ctx(service_names::MESSAGING),
                        payload: messaging::TopicUnsubPayload {
                            topic: "b.chat".to_string(),
                        },
                    },
                ),
                (
                    "QueryUnsubscribe".to_string(),
                    Operation::QueryUnsubscribe {
                        ctx: ctx(service_names::QUERY),
                        payload: query::QueryUnsubMessage {
                            payload: query::QueryUnsubPayload {
                                query_id: "q".to_string(),
                            },
                        },
                    },
                ),
                (
                    "SearchUnsubscribe".to_string(),
                    Operation::SearchUnsubscribe {
                        ctx: ctx(service_names::SEARCH),
                        payload: search::SearchUnsubPayload {
                            subscription_id: "s".to_string(),
                        },
                    },
                ),
                (
                    "HybridSearchUnsubscribe".to_string(),
                    Operation::HybridSearchUnsubscribe {
                        ctx: ctx(service_names::SEARCH),
                        payload: hybrid::HybridSearchUnsubPayload {
                            subscription_id: "s".to_string(),
                        },
                    },
                ),
                (
                    "JournalUnsubscribe".to_string(),
                    Operation::JournalUnsubscribe {
                        ctx: ctx(service_names::PERSISTENCE),
                        payload: messaging::JournalUnsubscribeData {
                            subscription_id: "j".to_string(),
                        },
                    },
                ),
            ]
        }

        /// Operations that need a principal with a tenant but are not
        /// name-checked.
        fn tenant_only_ops() -> Vec<(String, Operation)> {
            vec![
                (
                    "QuerySyncInit".to_string(),
                    Operation::QuerySyncInit {
                        ctx: ctx(service_names::QUERY),
                        payload: query::QuerySyncInitMessage {
                            payload: query::QuerySyncInitPayload {
                                query_id: "q".to_string(),
                                root_hash: 0,
                            },
                        },
                    },
                ),
                ("JournalRead without a map".to_string(), journal_read(None)),
                (
                    "JournalSubscribe without a map".to_string(),
                    journal_subscribe(None),
                ),
                (
                    "ListResolvers without a map".to_string(),
                    list_resolvers(None),
                ),
            ]
        }

        async fn call(
            svc: &mut AuthorizationService<CountingService>,
            op: Operation,
        ) -> Result<OperationResponse, OperationError> {
            ServiceExt::ready(svc).await.unwrap().call(op).await
        }

        /// Asserts every op is refused as `Forbidden` and none reaches the inner
        /// service; with `by_name`, under the name its label ends with when
        /// that is a dotted name.
        async fn assert_refused(
            svc: &mut AuthorizationService<CountingService>,
            calls: &AtomicUsize,
            ops: Vec<(String, Operation)>,
            by_name: bool,
            case: &str,
        ) {
            let before = calls.load(Ordering::SeqCst);
            for (family, op) in ops {
                let named = family
                    .rsplit(' ')
                    .next()
                    .filter(|n| by_name && n.contains('.'));
                let result = call(svc, op).await;
                match result {
                    Err(OperationError::Forbidden { map_name }) => {
                        if let Some(named) = named {
                            assert_eq!(map_name, named, "{case}: {family}");
                        }
                    }
                    other => panic!("{case}: {family}: expected Forbidden, got {other:?}"),
                }
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    before,
                    "{case}: {family}: inner was called"
                );
            }
        }

        async fn assert_admitted(
            svc: &mut AuthorizationService<CountingService>,
            calls: &AtomicUsize,
            ops: Vec<(String, Operation)>,
            case: &str,
        ) {
            for (family, op) in ops {
                let before = calls.load(Ordering::SeqCst);
                let result = call(svc, op).await;
                assert!(result.is_ok(), "{case}: {family}: got {result:?}");
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    before + 1,
                    "{case}: {family}: inner was not called"
                );
            }
        }

        /// AC1 / AC2: tenant `a` is refused every operation naming a resource
        /// of tenant `b`, and admitted the same operations on its own — under
        /// a policy that allows everything, a never-configured store, and as
        /// an admin subject.
        #[tokio::test]
        async fn a_tenant_reaches_only_its_own_resources_whatever_the_policy() {
            assert_eq!(named_ops("b").len(), 31, "every naming family is exercised");
            for configured in [true, false] {
                for id in ["user-a", ADMIN] {
                    let case = format!("configured={configured} subject={id}");
                    let a = principal(id, Some("a"));
                    let (mut svc, calls) = service(configured, true).await;
                    assert_refused(
                        &mut svc,
                        &calls,
                        as_principal(named_ops("b"), Some(&a)),
                        true,
                        &case,
                    )
                    .await;
                    assert_refused(
                        &mut svc,
                        &calls,
                        as_principal(vec![("SqlQuery".to_string(), sql_query())], Some(&a)),
                        true,
                        &case,
                    )
                    .await;
                    assert_admitted(
                        &mut svc,
                        &calls,
                        as_principal(named_ops("a"), Some(&a)),
                        &case,
                    )
                    .await;
                }
            }
        }

        /// AC2: tenant `a` is admitted the exempt operations and the
        /// tenant-only ones, whose classified name is empty.
        #[tokio::test]
        async fn a_tenant_is_admitted_the_operations_that_name_nothing() {
            for configured in [true, false] {
                let a = principal("user-a", Some("a"));
                let (mut svc, calls) = service(configured, true).await;
                let ops = exempt_ops().into_iter().chain(tenant_only_ops()).collect();
                assert_admitted(
                    &mut svc,
                    &calls,
                    as_principal(ops, Some(&a)),
                    &format!("configured={configured}"),
                )
                .await;
            }
        }

        /// AC2: a principal without a tenant, and an anonymous caller, are
        /// refused everything outside the exempt list and admitted that list.
        #[tokio::test]
        async fn a_caller_without_a_tenant_is_refused_all_but_the_exempt_operations() {
            for configured in [true, false] {
                for id in ["user", ADMIN] {
                    let no_tenant = principal(id, None);
                    for who in [Some(&no_tenant), None] {
                        let case = format!("configured={configured} {who:?}");
                        let (mut svc, calls) = service(configured, true).await;
                        let refused = named_ops("a")
                            .into_iter()
                            .chain(tenant_only_ops())
                            .chain([("SqlQuery".to_string(), sql_query())])
                            .collect();
                        assert_refused(&mut svc, &calls, as_principal(refused, who), false, &case)
                            .await;
                        assert_admitted(&mut svc, &calls, as_principal(exempt_ops(), who), &case)
                            .await;
                    }
                }
            }
        }

        /// The prefix is byte-wise and ends at the separator: tenant `a` does
        /// not own `ab.x`, `A.x`, `a` or `a.`.
        #[tokio::test]
        async fn ownership_is_a_case_sensitive_prefix_up_to_the_separator() {
            let a = principal("user-a", Some("a"));
            let (mut svc, calls) = service(true, true).await;
            for name in ["ab.x", "A.x", "a", "a."] {
                let ops = vec![
                    (format!("ClientOp {name}"), client_op(name, "PUT")),
                    (format!("LockRequest {name}"), lock_request(name)),
                ];
                assert_refused(&mut svc, &calls, as_principal(ops, Some(&a)), true, name).await;
            }
        }

        /// With tenancy off the boundary does not exist: a tenant principal
        /// reaches another tenant's names, and a principal without a tenant
        /// reaches every operation, under a never-configured store.
        #[tokio::test]
        async fn with_tenancy_off_nothing_is_refused_by_tenant() {
            let (mut svc, calls) = service(false, false).await;
            for who in [principal("user-a", Some("a")), principal("user", None)] {
                let ops = named_ops("b")
                    .into_iter()
                    .chain(tenant_only_ops())
                    .chain([("SqlQuery".to_string(), sql_query())])
                    .collect();
                assert_admitted(&mut svc, &calls, as_principal(ops, Some(&who)), &who.id).await;
            }
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn key_pattern_is_checked_against_every_key_an_operation_writes() {
        use crate::service::policy::{PermissionPolicy, PolicyEffect};
        use topgun_core::messages::{base, messaging, sync};

        let store = Arc::new(InMemoryPolicyStore::new());
        store
            .upsert_policy(PermissionPolicy {
                id: "presence".to_string(),
                map_pattern: "t.*".to_string(),
                key_pattern: Some("{auth.id}:*".to_string()),
                action: PermissionAction::Write,
                effect: PolicyEffect::Allow,
                condition: None,
            })
            .await
            .unwrap();
        let mut svc =
            AuthorizationLayer::new(Arc::new(PolicyEvaluator::new(store))).layer(AlwaysOkService);

        let ctx = |service_name: &'static str| {
            let mut ctx = OperationContext::new(1, service_name, make_timestamp(), 5000);
            ctx.caller_origin = CallerOrigin::Client;
            ctx.principal = Some(Principal {
                id: "alice".to_string(),
                roles: vec![],
                tenant: None,
                kind: PrincipalKind::User,
            });
            ctx
        };
        let client_op = |map: &str, key: &str, op_type: Option<&str>| base::ClientOp {
            map_name: map.to_string(),
            key: key.to_string(),
            op_type: op_type.map(str::to_string),
            ..Default::default()
        };
        let single = |key: &str, op_type: Option<&str>| Operation::ClientOp {
            ctx: ctx(service_names::CRDT),
            payload: sync::ClientOpMessage {
                payload: client_op("t.presence", key, op_type),
            },
        };
        let batch = |ops: &[(&str, &str)]| Operation::OpBatch {
            ctx: ctx(service_names::CRDT),
            payload: sync::OpBatchMessage {
                payload: sync::OpBatchPayload {
                    ops: ops
                        .iter()
                        .map(|(map, key)| client_op(map, key, None))
                        .collect(),
                    ..Default::default()
                },
            },
        };
        let push_diff = |keys: &[&str]| Operation::ORMapPushDiff {
            ctx: ctx(service_names::SYNC),
            payload: sync::ORMapPushDiff {
                payload: sync::ORMapPushDiffPayload {
                    map_name: "t.presence".to_string(),
                    entries: keys
                        .iter()
                        .map(|k| sync::ORMapEntry {
                            key: (*k).to_string(),
                            records: vec![],
                            tombstones: vec![],
                        })
                        .collect(),
                },
            },
        };
        let processor = messaging::EntryProcessor {
            name: "p".to_string(),
            code: "return value;".to_string(),
            args: None,
        };
        let entry_process = |key: &str| Operation::EntryProcess {
            ctx: ctx(service_names::PERSISTENCE),
            payload: messaging::EntryProcessData {
                request_id: "r".to_string(),
                map_name: "t.presence".to_string(),
                key: key.to_string(),
                processor: processor.clone(),
            },
        };
        let entry_process_batch = |keys: &[&str]| Operation::EntryProcessBatch {
            ctx: ctx(service_names::PERSISTENCE),
            payload: messaging::EntryProcessBatchData {
                request_id: "r".to_string(),
                map_name: "t.presence".to_string(),
                keys: keys.iter().map(|k| (*k).to_string()).collect(),
                processor: processor.clone(),
            },
        };
        let counter_sync = Operation::CounterSync {
            ctx: ctx(service_names::PERSISTENCE),
            payload: messaging::CounterStatePayload {
                name: "t.presence".to_string(),
                state: messaging::PNCounterState {
                    p: std::collections::HashMap::new(),
                    n: std::collections::HashMap::new(),
                },
            },
        };

        let admitted = vec![
            ("own key", single("alice:tab1", None)),
            (
                "own batch",
                batch(&[("t.presence", "alice:1"), ("t.cursor", "alice:2")]),
            ),
            ("own push diff", push_diff(&["alice:1", "alice:2"])),
            ("own entry process", entry_process("alice:1")),
            (
                "own entry batch",
                entry_process_batch(&["alice:1", "alice:2"]),
            ),
        ];
        for (label, op) in admitted {
            let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
            assert!(result.is_ok(), "{label}: {result:?}");
        }

        // Each refusal names the map of the op, entry or key that was denied.
        let refused = vec![
            ("foreign key", single("bob:tab1", None)),
            ("bare id", single("alice", None)),
            ("deeper key", single("alice:a:b", None)),
            ("foreign remove", single("bob:tab1", Some("REMOVE"))),
            (
                "batch, second op foreign",
                batch(&[("t.presence", "alice:1"), ("t.cursor", "bob:1")]),
            ),
            (
                "push diff, every entry foreign",
                push_diff(&["bob:1", "bob:2"]),
            ),
            ("entry process", entry_process("bob:1")),
            (
                "entry batch, second key foreign",
                entry_process_batch(&["alice:1", "bob:1"]),
            ),
            ("keyless counter", counter_sync),
        ];
        for (label, op) in refused {
            let denied = if label.starts_with("batch") {
                "t.cursor"
            } else {
                "t.presence"
            };
            let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
            assert!(
                matches!(&result, Err(OperationError::Forbidden { map_name }) if map_name == denied),
                "{label}: {result:?}"
            );
        }
    }

    /// `TG-AUTHZ-004` for an OR-Map push: the domain service gets the entries
    /// whose key the policy allows and nothing of the others.
    mod push_entries {
        use async_trait::async_trait;
        use topgun_core::messages::sync::{ORMapEntry, ORMapPushDiff, ORMapPushDiffPayload};
        use topgun_core::ORMapRecord;

        use super::*;
        use crate::service::policy::{PermissionPolicy, PolicyEffect, PolicyError};

        const MAP: &str = "t.notes";

        /// Inner service that keeps every operation that reaches it.
        #[derive(Clone, Default)]
        pub(super) struct Reached(Arc<Mutex<Vec<Operation>>>);

        impl Reached {
            fn take(&self) -> Vec<Operation> {
                std::mem::take(&mut self.0.lock().unwrap())
            }

            /// The entries of the one push that reached the service, if any did.
            pub(super) fn entries(&self) -> Option<Vec<ORMapEntry>> {
                let mut reached = self.take();
                assert!(reached.len() <= 1, "one push, one call: {reached:?}");
                match reached.pop()? {
                    Operation::ORMapPushDiff { payload, .. } => Some(payload.payload.entries),
                    other => panic!("expected a push, got {other:?}"),
                }
            }
        }

        impl Service<Operation> for Reached {
            type Response = OperationResponse;
            type Error = OperationError;
            type Future = std::future::Ready<Result<OperationResponse, OperationError>>;

            fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, op: Operation) -> Self::Future {
                self.0.lock().unwrap().push(op);
                std::future::ready(Ok(OperationResponse::Empty))
            }
        }

        /// How the policy store answers.
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Answers {
            AtOnce,
            AfterAWait,
            GateFails,
            ReadFails,
        }

        struct Store {
            inner: InMemoryPolicyStore,
            answers: Answers,
        }

        impl Store {
            async fn wait(&self) {
                if self.answers == Answers::AfterAWait {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        }

        #[async_trait]
        impl PolicyStore for Store {
            async fn get_policies(&self, map: &str) -> Result<Vec<PermissionPolicy>, PolicyError> {
                self.wait().await;
                if self.answers == Answers::ReadFails {
                    return Err(PolicyError::Internal("injected".to_string()));
                }
                self.inner.get_policies(map).await
            }
            async fn list_policies(&self) -> Result<Vec<PermissionPolicy>, PolicyError> {
                self.inner.list_policies().await
            }
            async fn upsert_policy(&self, policy: PermissionPolicy) -> Result<(), PolicyError> {
                self.inner.upsert_policy(policy).await
            }
            async fn delete_policy(&self, id: &str) -> Result<(), PolicyError> {
                self.inner.delete_policy(id).await
            }
            async fn is_configured(&self) -> Result<bool, PolicyError> {
                self.wait().await;
                if self.answers == Answers::GateFails {
                    return Err(PolicyError::Internal("injected".to_string()));
                }
                self.inner.is_configured().await
            }
        }

        /// The layer over `Reached`; a configured store allows writes of
        /// `ok:*` keys in every map, `ok:secret` excepted.
        async fn layered(
            configured: bool,
            answers: Answers,
            tenancy: bool,
        ) -> (AuthorizationService<Reached>, Reached) {
            let store = Store {
                inner: InMemoryPolicyStore::new(),
                answers,
            };
            if configured {
                for (id, key, effect) in [
                    ("ok-keys", "ok:*", PolicyEffect::Allow),
                    ("not-this-one", "ok:secret", PolicyEffect::Deny),
                ] {
                    store
                        .upsert_policy(PermissionPolicy {
                            id: id.to_string(),
                            map_pattern: "**".to_string(),
                            key_pattern: Some(key.to_string()),
                            action: PermissionAction::Write,
                            effect,
                            condition: None,
                        })
                        .await
                        .unwrap();
                }
            }
            let reached = Reached::default();
            let evaluator = PolicyEvaluator::new(Arc::new(store)).with_tenancy(tenancy);
            let svc = AuthorizationLayer::new(Arc::new(evaluator)).layer(reached.clone());
            (svc, reached)
        }

        fn ctx(service_name: &'static str) -> OperationContext {
            let mut ctx = client_ctx(service_name, CallerOrigin::Client);
            ctx.principal = Some(Principal {
                id: "alice".to_string(),
                roles: vec![],
                tenant: Some("t".to_string()),
                kind: PrincipalKind::User,
            });
            ctx
        }

        /// An entry whose content is unlike that of any other `n`.
        fn entry(key: &str, n: u32) -> ORMapEntry {
            ORMapEntry {
                key: key.to_string(),
                records: vec![ORMapRecord {
                    value: rmpv::Value::from(n),
                    timestamp: make_timestamp(),
                    tag: format!("{n}:0:c"),
                    ttl_ms: Some(u64::from(n)),
                }],
                tombstones: vec![format!("{n}:1:c")],
            }
        }

        fn entries(keys: &[&str]) -> Vec<ORMapEntry> {
            keys.iter().zip(1..).map(|(key, n)| entry(key, n)).collect()
        }

        fn push(map: &str, keys: &[&str]) -> Operation {
            Operation::ORMapPushDiff {
                ctx: ctx(service_names::SYNC),
                payload: ORMapPushDiff {
                    payload: ORMapPushDiffPayload {
                        map_name: map.to_string(),
                        entries: entries(keys),
                    },
                },
            }
        }

        async fn call(
            svc: &mut AuthorizationService<Reached>,
            op: Operation,
        ) -> Result<OperationResponse, OperationError> {
            ServiceExt::ready(svc).await.unwrap().call(op).await
        }

        #[tokio::test]
        #[allow(clippy::too_many_lines)] // one filter, its shapes and its whole-push refusals
        async fn a_push_reaches_the_service_without_its_denied_entries() {
            let mixed: [(&str, &[&str]); 6] = [
                ("first", &["no:1", "ok:1", "ok:2"]),
                ("middle", &["ok:1", "no:1", "ok:2"]),
                ("last", &["ok:1", "ok:2", "no:1"]),
                ("several", &["no:1", "ok:1", "ok:secret", "no:2", "ok:2"]),
                ("a denied key twice", &["no:1", "ok:1", "no:1", "ok:2"]),
                ("an allowed key twice", &["ok:1", "no:1", "ok:1"]),
            ];
            for answers in [Answers::AtOnce, Answers::AfterAWait] {
                let (mut svc, reached) = layered(true, answers, false).await;
                for (label, keys) in mixed {
                    let result = call(&mut svc, push(MAP, keys)).await;
                    assert!(
                        matches!(result, Ok(OperationResponse::Empty)),
                        "{answers:?}, {label}: {result:?}"
                    );
                    let mut allowed = entries(keys);
                    allowed.retain(|e| e.key == "ok:1" || e.key == "ok:2");
                    assert_eq!(reached.entries(), Some(allowed), "{answers:?}, {label}");
                }
                // Without entries it is judged as an operation that names no
                // key, which no allow with a `keyPattern` matches.
                for (label, keys) in [
                    ("all denied", &["no:1", "ok:secret"][..]),
                    ("no entries", &[]),
                ] {
                    let result = call(&mut svc, push(MAP, keys)).await;
                    assert!(
                        matches!(&result, Err(OperationError::Forbidden { map_name }) if map_name == MAP),
                        "{answers:?}, {label}: {result:?}"
                    );
                    let entries = reached.entries().unwrap_or_default();
                    assert_eq!(entries, vec![], "{answers:?}, {label}");
                }
            }
            // Not only without entries: the service is not called at all.
            let (mut svc, reached) = layered(true, Answers::AtOnce, false).await;
            let _ = call(&mut svc, push(MAP, &["no:1", "no:2"])).await;
            assert!(reached.take().is_empty(), "all denied: not called");

            let keys = ["no:1", "ok:1"];
            let (mut svc, reached) = layered(false, Answers::AtOnce, false).await;
            assert!(call(&mut svc, push(MAP, &keys)).await.is_ok());
            assert_eq!(reached.entries(), Some(entries(&keys)), "no policy at all");

            // The rules are read once for the push, so a read that fails denies
            // all of it.
            for answers in [Answers::GateFails, Answers::ReadFails] {
                let (mut svc, reached) = layered(true, answers, false).await;
                let result = call(&mut svc, push(MAP, &["ok:1", "ok:2"])).await;
                assert!(
                    matches!(&result, Err(OperationError::Forbidden { map_name }) if map_name == MAP),
                    "{answers:?}: {result:?}"
                );
                assert_eq!(reached.entries(), None, "{answers:?}: not called");
            }

            // What the map's name decides refuses the push whole.
            let (mut svc, reached) = layered(true, Answers::AtOnce, true).await;
            assert!(call(&mut svc, push(MAP, &["ok:1"])).await.is_ok());
            assert_eq!(reached.take().len(), 1, "fixture: a map of the tenant");
            for map in ["_topgun_x", "other.notes"] {
                let result = call(&mut svc, push(map, &["ok:1", "no:1"])).await;
                assert!(
                    matches!(result, Err(OperationError::Forbidden { .. })),
                    "{map}: {result:?}"
                );
            }
            let result = call(&mut svc, push("t.notes__backup", &["ok:1", "no:1"])).await;
            assert!(
                matches!(result, Err(OperationError::InvalidMapName { .. })),
                "{result:?}"
            );

            // Every other operation of several keys is refused by one of them.
            let batch = Operation::OpBatch {
                ctx: ctx(service_names::CRDT),
                payload: sync::OpBatchMessage {
                    payload: sync::OpBatchPayload {
                        ops: ["ok:1", "no:1", "ok:2"]
                            .map(|key| base::ClientOp {
                                map_name: MAP.to_string(),
                                key: key.to_string(),
                                ..Default::default()
                            })
                            .to_vec(),
                        ..Default::default()
                    },
                },
            };
            let entry_batch = Operation::EntryProcessBatch {
                ctx: ctx(service_names::PERSISTENCE),
                payload: messaging::EntryProcessBatchData {
                    request_id: "r".to_string(),
                    map_name: MAP.to_string(),
                    keys: ["ok:1", "no:1"].map(str::to_string).to_vec(),
                    processor: noop_processor(),
                },
            };
            let _ = reached.take();
            for op in [batch, entry_batch] {
                let result = call(&mut svc, op).await;
                assert!(
                    matches!(result, Err(OperationError::Forbidden { .. })),
                    "{result:?}"
                );
            }
        }

        /// The service is called late for a push, from inside its future. A call
        /// that panics there, and a push that is cut while it is judged, leave
        /// the lock of the layer and the permit of the load shedder free.
        #[tokio::test]
        async fn a_late_call_that_panics_or_is_cut_blocks_no_later_operation() {
            use crate::service::middleware::{LoadShedLayer, TimeoutLayer};

            struct PanicsOnce(bool, Reached);
            impl Service<Operation> for PanicsOnce {
                type Response = OperationResponse;
                type Error = OperationError;
                type Future = std::future::Ready<Result<OperationResponse, OperationError>>;

                fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                    Poll::Ready(Ok(()))
                }

                fn call(&mut self, op: Operation) -> Self::Future {
                    assert!(std::mem::replace(&mut self.0, true), "injected");
                    self.1.call(op)
                }
            }

            let (layer, reached) = layered(true, Answers::AfterAWait, false).await;
            let evaluator = Arc::clone(&layer.evaluator);
            let mut svc = LoadShedLayer::new(1).layer(TimeoutLayer.layer(
                AuthorizationLayer::new(evaluator).layer(PanicsOnce(false, reached.clone())),
            ));

            let call = ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(push(MAP, &["ok:1"]));
            let panicked = tokio::spawn(call).await.expect_err("the service panics");
            assert!(panicked.is_panic(), "{panicked:?}");

            // Cut at the first wait of the policy store.
            let mut op = push(MAP, &["ok:1"]);
            if let Operation::ORMapPushDiff { ctx, .. } = &mut op {
                ctx.call_timeout_ms = 0;
            }
            let result = ServiceExt::ready(&mut svc).await.unwrap().call(op).await;
            assert!(
                matches!(result, Err(OperationError::Timeout { .. })),
                "{result:?}"
            );
            assert_eq!(reached.entries(), None, "the cut push is not handed on");

            let result = ServiceExt::ready(&mut svc)
                .await
                .unwrap()
                .call(push(MAP, &["ok:1"]))
                .await;
            assert!(matches!(result, Ok(OperationResponse::Empty)), "{result:?}");
            assert_eq!(reached.entries(), Some(entries(&["ok:1"])));
        }

        /// The line of a push that lost entries to the policy says how many and
        /// from which connection, and names no key, value, tag or principal.
        #[test]
        fn refused_entries_are_counted_and_said_by_reason() {
            use crate::network::connection::ConnectionId;

            let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
            let handle = recorder.handle();
            let lines = metrics::with_local_recorder(&recorder, || {
                crate::service::domain::sync::tests::warnings_of(async {
                    let (mut svc, _) = layered(true, Answers::AtOnce, false).await;
                    svc.refused_push_log = Box::leak(Box::new(RefusedPushLog::new()));
                    for keys in [&["no:1", "ok:1", "no:2"][..], &["no:1", "no:2", "no:3"]] {
                        let mut op = push(MAP, keys);
                        op.set_connection_id(ConnectionId(77));
                        let _ = call(&mut svc, op).await;
                    }
                })
            });
            let [line] = lines.as_slice() else {
                panic!("want one line in the window, got {lines:#?}");
            };
            for part in [
                "WARN",
                MAP,
                "connection_id=77",
                "reason=\"policy\"",
                "refused=2",
                "suppressed=0",
            ] {
                assert!(line.contains(part), "{part} is missing: {line}");
            }
            for hidden in ["no:", "ok:", ":0:c", "alice"] {
                assert!(!line.contains(hidden), "{hidden} is shown: {line}");
            }
            // Counted all the same, also for the push that lost everything.
            let counted = "topgun_or_push_entries_refused_total{reason=\"policy\"} 5";
            assert!(
                handle.render().lines().any(|line| line == counted),
                "{}",
                handle.render()
            );
        }
    }
}
