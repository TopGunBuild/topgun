//! Partition-based operation dispatcher.
//!
//! Routes operations to per-partition worker tasks via bounded MPSC channels.
//! Each worker owns its own `OperationPipeline`, processing operations
//! sequentially within its shard -- no shared mutex needed.
//!
//! Routing rule:
//! - `partition_id = Some(id)` → `workers[id % worker_count]`
//! - `partition_id = None`     → dedicated global worker

use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::{pin, Pin};
use std::task::{Context, Poll};

use tokio::sync::{mpsc, oneshot, Semaphore, SemaphorePermit};
use tower::Service;
use tracing::info;

use super::domain::crdt::panic_payload_message;
use super::operation::{Operation, OperationError, OperationPipeline, OperationResponse};

/// Operations that ended in a panic of their handler (`TG-DISP-002`).
pub(crate) const OPERATION_PANICS_TOTAL: &str = "topgun_operation_panics_total";

/// Sync requests that are in the global inbox or with its worker at a time
/// (`TG-SYNC-006`). The worker runs one operation at a time, so these keep it
/// busy, and the rest of the inbox stays free for every other request.
const SYNC_TURNS: usize = 8;

// ---------------------------------------------------------------------------
// DispatchRequest
// ---------------------------------------------------------------------------

/// A request dispatched to a partition worker.
///
/// Carries the operation and a oneshot channel for the response so the caller
/// can await the result without blocking the worker.
pub struct DispatchRequest {
    pub operation: Operation,
    pub response_tx: oneshot::Sender<Result<OperationResponse, OperationError>>,
}

// ---------------------------------------------------------------------------
// DispatchConfig
// ---------------------------------------------------------------------------

/// Configuration for the partition dispatcher.
pub struct DispatchConfig {
    /// Number of partition worker tasks.
    /// Defaults to the number of logical CPUs available to the process.
    pub worker_count: usize,
    /// Bounded channel buffer size per worker.
    /// Backpressure kicks in when a worker's inbox exceeds this threshold.
    pub channel_buffer_size: usize,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            worker_count: std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(4),
            channel_buffer_size: 256,
        }
    }
}

// ---------------------------------------------------------------------------
// PartitionDispatcher
// ---------------------------------------------------------------------------

/// Routes operations to partition-sharded worker tasks.
///
/// Each worker owns its own `OperationPipeline` and processes operations
/// sequentially. Operations are routed by `partition_id % worker_count`.
/// Non-partition operations (`partition_id = None`) go to a dedicated
/// global worker.
///
/// Dropping this struct drops all sender halves, causing worker tasks to drain
/// and exit cleanly -- no explicit shutdown protocol is needed.
pub struct PartitionDispatcher {
    /// Per-worker MPSC senders, indexed by worker index (`0..worker_count`).
    workers: Vec<mpsc::Sender<DispatchRequest>>,
    /// Dedicated sender for operations with no partition affinity.
    global_worker: mpsc::Sender<DispatchRequest>,
    /// Number of partition workers (excluding the global worker).
    worker_count: usize,
    /// The turns of the node's sync requests, [`SYNC_TURNS`] of them.
    sync_turns: Semaphore,
    /// The enqueue hold and the inbox-order log of this dispatcher.
    #[cfg(test)]
    seam: EnqueueSeam,
}

impl PartitionDispatcher {
    /// Create a new dispatcher, spawn N+1 worker tasks, and return the handle.
    ///
    /// `pipeline_factory` is called exactly `worker_count + 1` times: once per
    /// partition worker and once for the global worker. Each call must return a
    /// fresh, independent `OperationPipeline`.
    pub fn new<F>(config: &DispatchConfig, pipeline_factory: F) -> Self
    where
        F: Fn() -> OperationPipeline,
    {
        metrics::describe_counter!(
            OPERATION_PANICS_TOTAL,
            "Operations whose handler panicked and that were answered with an internal error"
        );
        metrics::counter!(OPERATION_PANICS_TOTAL).increment(0);

        let worker_count = config.worker_count;
        let buffer = config.channel_buffer_size;

        let mut workers = Vec::with_capacity(worker_count);

        for i in 0..worker_count {
            let (tx, rx) = mpsc::channel::<DispatchRequest>(buffer);
            let pipeline = pipeline_factory();
            spawn_worker(pipeline, rx, format!("partition-worker-{i}"));
            workers.push(tx);
        }

        let (global_tx, global_rx) = mpsc::channel::<DispatchRequest>(buffer);
        let global_pipeline = pipeline_factory();
        spawn_worker(global_pipeline, global_rx, "global-worker".to_string());

        info!("partition dispatcher started with {} workers", worker_count);

        Self {
            workers,
            global_worker: global_tx,
            worker_count,
            sync_turns: Semaphore::new(SYNC_TURNS),
            #[cfg(test)]
            seam: EnqueueSeam::default(),
        }
    }

    /// Waits for one of the node's turns for a sync request, first come first
    /// served. The caller enqueues the request while it holds the turn and
    /// drops the turn once the worker has answered.
    ///
    /// A map's walk is many requests, and the walks of many clients begin at
    /// once after a restart. Without the wait they fill the inbox, and the
    /// requests refused there are not only theirs. Nothing bounds the waiters
    /// here; a connection has at most as many as it has requests in flight.
    pub(crate) async fn sync_turn(&self) -> Option<SemaphorePermit<'_>> {
        // Nothing closes the semaphore, so this is never `None`.
        self.sync_turns.acquire().await.ok()
    }

    /// Dispatch an operation to the appropriate worker and await its response.
    ///
    /// Reads `operation.ctx().partition_id` to determine routing:
    /// - `Some(id)`: routes to `workers[id % worker_count]`.
    /// - `None`: routes to the dedicated global worker.
    ///
    /// The same as [`Self::enqueue`] followed by awaiting the
    /// [`EnqueuedOperation`] it returns.
    ///
    /// # Errors
    ///
    /// Returns `OperationError::Overloaded` immediately if the target worker's
    /// channel is full (non-blocking rejection). Returns
    /// `OperationError::Internal` if the operation's handler panicked
    /// (`TG-DISP-002`), if the channel is closed (the worker task has ended) or
    /// if the worker's response channel is dropped before sending a result.
    pub async fn dispatch(
        &self,
        operation: Operation,
    ) -> Result<OperationResponse, OperationError> {
        self.enqueue(operation)?.await
    }

    /// Puts an operation into the inbox of the worker it is routed to, without
    /// waiting, and returns the pending response.
    ///
    /// Routing is that of [`Self::dispatch`]. On `Ok` the operation is in the
    /// worker's inbox: a worker runs its inbox in order, one operation at a
    /// time, so anything enqueued to the same worker later runs after it,
    /// whether or not the returned [`EnqueuedOperation`] is awaited or dropped.
    /// A caller that must order a later message behind this one waits only for
    /// this call to return (`TG-LIVE-006`).
    ///
    /// In test builds the dispatcher also carries an enqueue seam: a hold, set
    /// by `test_hold_enqueue` for one operation kind (and query id), that the
    /// WebSocket dispatch awaits through `test_enqueue_seam` right before it
    /// enqueues; and a log, read by `test_enqueue_log`, to which this call
    /// appends the kind, query id and target worker of every operation it puts
    /// into an inbox, in inbox order while one task enqueues at a time (the
    /// push follows the send). Neither exists outside `cfg(test)`.
    ///
    /// # Errors
    ///
    /// Returns `OperationError::Overloaded` if the target worker's inbox is
    /// full, and `OperationError::Internal` if its channel is closed (the
    /// worker task has ended); in both cases nothing was enqueued.
    pub fn enqueue(&self, operation: Operation) -> Result<EnqueuedOperation, OperationError> {
        let partition_id = operation.ctx().partition_id;

        let sender = match partition_id {
            Some(id) => &self.workers[id as usize % self.worker_count],
            None => &self.global_worker,
        };

        #[cfg(test)]
        let record = {
            let (kind, query_id) = EnqueueKind::of(&operation);
            EnqueueRecord {
                kind,
                query_id,
                target: match partition_id {
                    Some(id) => EnqueueTarget::Partition(id as usize % self.worker_count),
                    None => EnqueueTarget::Global,
                },
            }
        };

        let (response_tx, response_rx) = oneshot::channel();
        let request = DispatchRequest {
            operation,
            response_tx,
        };

        // Non-blocking send: reject immediately when the worker inbox is full
        // rather than holding the caller's task hostage until space is available.
        sender.try_send(request).map_err(|e| match e {
            tokio::sync::mpsc::error::TrySendError::Full(_) => OperationError::Overloaded,
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {
                OperationError::Internal(anyhow::anyhow!("worker channel closed"))
            }
        })?;

        // Appended only once the request is in the inbox, so the log is in
        // inbox order for one worker.
        #[cfg(test)]
        self.seam.log.lock().push(record);

        Ok(EnqueuedOperation { response_rx })
    }
}

// ---------------------------------------------------------------------------
// Enqueue seam (test builds only)
// ---------------------------------------------------------------------------

/// The kind of an operation, as the enqueue seam tells operations apart.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnqueueKind {
    QuerySub,
    QueryUnsub,
    Ping,
    Other,
}

#[cfg(test)]
impl EnqueueKind {
    /// The kind of `operation` and the query id it names, if any.
    fn of(operation: &Operation) -> (Self, Option<String>) {
        match operation {
            Operation::QuerySubscribe { payload, .. } => {
                (Self::QuerySub, Some(payload.payload.query_id.clone()))
            }
            Operation::QueryUnsubscribe { payload, .. } => {
                (Self::QueryUnsub, Some(payload.payload.query_id.clone()))
            }
            Operation::Ping { .. } => (Self::Ping, None),
            _ => (Self::Other, None),
        }
    }
}

/// The inbox an operation was put into.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnqueueTarget {
    /// The global worker's.
    Global,
    /// The partition worker's of this index.
    Partition(usize),
}

/// One operation [`PartitionDispatcher::enqueue`] put into an inbox.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnqueueRecord {
    pub(crate) kind: EnqueueKind,
    pub(crate) query_id: Option<String>,
    pub(crate) target: EnqueueTarget,
}

/// The hold and the log of one dispatcher: instance-scoped, so tests that run
/// in parallel do not see each other's.
#[cfg(test)]
#[derive(Default)]
struct EnqueueSeam {
    hold: parking_lot::Mutex<Option<ArmedHold>>,
    log: parking_lot::Mutex<Vec<EnqueueRecord>>,
}

/// An armed enqueue hold: what it matches, and whether it was released.
#[cfg(test)]
struct ArmedHold {
    kind: EnqueueKind,
    /// `None` matches any query id.
    query_id: Option<String>,
    released: tokio::sync::watch::Receiver<bool>,
}

/// The test's side of an enqueue hold. Dropping it releases the hold too, so a
/// failing test never leaves an operation parked.
#[cfg(test)]
pub(crate) struct EnqueueHold {
    release: tokio::sync::watch::Sender<bool>,
}

#[cfg(test)]
impl EnqueueHold {
    /// Lets every operation the hold stops, now and later, go on.
    pub(crate) fn release(&self) {
        self.release.send_replace(true);
    }
}

#[cfg(test)]
impl PartitionDispatcher {
    /// Arms the enqueue hold: from now until it is released, every operation
    /// of `kind` (of `query_id`, if given) waits in [`Self::test_enqueue_seam`].
    /// Panics if a hold is armed already.
    pub(crate) fn test_hold_enqueue(
        &self,
        kind: EnqueueKind,
        query_id: Option<&str>,
    ) -> EnqueueHold {
        let (release, released) = tokio::sync::watch::channel(false);
        let previous = self.seam.hold.lock().replace(ArmedHold {
            kind,
            query_id: query_id.map(str::to_string),
            released,
        });
        assert!(previous.is_none(), "an enqueue hold is armed already");
        EnqueueHold { release }
    }

    /// Waits while the armed hold matches `operation` and is not released;
    /// returns at once otherwise. Awaited right before the operation is
    /// enqueued.
    pub(crate) async fn test_enqueue_seam(&self, operation: &Operation) {
        let (kind, query_id) = EnqueueKind::of(operation);
        let released = self.seam.hold.lock().as_ref().and_then(|hold| {
            (hold.kind == kind && (hold.query_id.is_none() || hold.query_id == query_id))
                .then(|| hold.released.clone())
        });
        if let Some(mut released) = released {
            // An error means the test dropped its handle, which releases too.
            let _ = released.wait_for(|released| *released).await;
        }
    }

    /// Every operation enqueued so far, in the order it entered its inbox.
    pub(crate) fn test_enqueue_log(&self) -> Vec<EnqueueRecord> {
        self.seam.log.lock().clone()
    }

    /// A dispatcher whose global worker never runs: the receiver of its global
    /// inbox is returned undrained, so the inbox stays full once filled, as
    /// long as the caller keeps the receiver.
    pub(crate) fn with_parked_global<F>(
        config: &DispatchConfig,
        pipeline_factory: F,
    ) -> (Self, mpsc::Receiver<DispatchRequest>)
    where
        F: Fn() -> OperationPipeline,
    {
        let mut dispatcher = Self::new(config, pipeline_factory);
        // Dropping the spawned global worker's sender ends that worker.
        let (global_tx, global_rx) = mpsc::channel(config.channel_buffer_size);
        dispatcher.global_worker = global_tx;
        (dispatcher, global_rx)
    }
}

// ---------------------------------------------------------------------------
// EnqueuedOperation
// ---------------------------------------------------------------------------

/// An operation in a worker's inbox; awaiting it yields the worker's response.
///
/// Dropping it does not take the operation back out of the inbox: the worker
/// still runs it and its response is discarded.
#[must_use = "the operation runs either way; await this to get its response"]
pub struct EnqueuedOperation {
    response_rx: oneshot::Receiver<Result<OperationResponse, OperationError>>,
}

impl Future for EnqueuedOperation {
    type Output = Result<OperationResponse, OperationError>;

    /// # Errors
    ///
    /// Yields `OperationError::Internal` if the worker's response channel is
    /// dropped before it sends a result, and the worker's own error otherwise
    /// (`OperationError::Internal` for a panicked handler, `TG-DISP-002`).
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.response_rx).poll(cx).map(|received| {
            received.map_err(|_| {
                OperationError::Internal(anyhow::anyhow!("worker response channel closed"))
            })?
        })
    }
}

// ---------------------------------------------------------------------------
// Worker task
// ---------------------------------------------------------------------------

/// Spawn a worker task that owns `pipeline` and processes `DispatchRequest`s
/// received from `rx` until the sender side is dropped.
///
/// A panic in an operation's handler ends that operation and not the worker
/// (`TG-DISP-002`): it is counted, logged and answered with
/// [`OperationError::Internal`], and the worker goes on to the next request.
fn spawn_worker(
    mut pipeline: OperationPipeline,
    mut rx: mpsc::Receiver<DispatchRequest>,
    name: String,
) {
    tokio::spawn(async move {
        while let Some(DispatchRequest {
            operation,
            response_tx,
        }) = rx.recv().await
        {
            // Read before the operation moves: the operation itself is never
            // formatted, because it holds a client's data.
            let ctx = operation.ctx();
            let (call_id, service, partition) = (ctx.call_id, ctx.service_name, ctx.partition_id);

            let outcome = {
                // `poll_ready`, the synchronous part of `call` and the future it
                // returns are one block, because a handler may panic in any of them.
                // BoxService requires `&mut self`, which we hold exclusively here.
                let mut handler = pin!(async {
                    poll_fn(|cx| pipeline.poll_ready(cx)).await?;
                    pipeline.call(operation).await
                });
                // Unwind-safe although the pipeline is used again: no layer keeps
                // per-call state in itself, the load-shed permit and every guard a
                // handler holds release on drop, and the std locks a handler takes
                // recover from poison.
                poll_fn(
                    |cx| match catch_unwind(AssertUnwindSafe(|| handler.as_mut().poll(cx))) {
                        Ok(poll) => poll.map(Ok),
                        // Ready, so the block the unwind poisoned is not polled again.
                        Err(payload) => Poll::Ready(Err(payload)),
                    },
                )
                .await
            };

            let result = outcome.unwrap_or_else(|payload| {
                // Nothing here may panic: a panic outside the catch ends the worker.
                metrics::counter!(OPERATION_PANICS_TOTAL).increment(1);
                // The message may hold a client's value: cut, and Debug-formatted so
                // that a line break in it cannot forge a log line.
                let panic_message: String = panic_payload_message(payload.as_ref())
                    .chars()
                    .take(256)
                    .collect();
                tracing::error!(
                    worker = %name,
                    service,
                    call_id,
                    ?partition,
                    ?panic_message,
                    "an operation's handler panicked; the operation is answered with an \
                     internal error and the worker keeps serving"
                );
                // A payload's own `Drop` may panic, and so may the one that yields.
                if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
                    std::mem::forget(second);
                }
                Err(OperationError::Internal(anyhow::anyhow!(
                    "the operation's handler panicked"
                )))
            });

            // Ignore send errors: the caller may have timed out and dropped
            // the oneshot receiver before the worker finished.
            let _ = response_tx.send(result);
        }

        tracing::debug!("worker {} exiting: sender dropped", name);
    });
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io;
    use std::panic::panic_any;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::task::Context;
    use std::time::Duration;

    use metrics_exporter_prometheus::PrometheusBuilder;
    use topgun_core::messages::{ClientOp, ClientOpMessage};
    use topgun_core::{LWWRecord, Timestamp};
    use tower::Service;

    use super::*;
    use crate::service::middleware::pipeline::build_operation_pipeline;
    use crate::service::operation::ErrorDisposition;
    use crate::service::operation::{service_names, OperationContext};
    use crate::service::router::OperationRouter;
    use crate::service::ServerConfig;

    // -----------------------------------------------------------------------
    // Stub service
    // -----------------------------------------------------------------------

    /// Records which `partition_id` was routed to it, returns Ack.
    struct EchoService;

    impl Service<Operation> for EchoService {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future =
            Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, op: Operation) -> Self::Future {
            let call_id = op.ctx().call_id;
            Box::pin(async move { Ok(OperationResponse::Ack { call_id }) })
        }
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn make_pipeline() -> OperationPipeline {
        let mut router = OperationRouter::new();
        router.register(service_names::CRDT, EchoService);
        router.register(service_names::SYNC, EchoService);
        router.register(service_names::QUERY, EchoService);
        router.register(service_names::MESSAGING, EchoService);
        router.register(service_names::COORDINATION, EchoService);
        router.register(service_names::SEARCH, EchoService);
        router.register(service_names::PERSISTENCE, EchoService);
        let config = ServerConfig {
            max_concurrent_operations: 1000,
            ..ServerConfig::default()
        };
        build_operation_pipeline(router, &config, None)
    }

    fn make_op_with_partition(call_id: u64, partition_id: Option<u32>) -> Operation {
        let mut ctx = OperationContext::new(
            call_id,
            service_names::CRDT,
            Timestamp {
                millis: 0,
                counter: 0,
                node_id: "test".to_string(),
            },
            5000,
        );
        ctx.partition_id = partition_id;
        Operation::GarbageCollect { ctx }
    }

    fn make_dispatcher() -> PartitionDispatcher {
        let config = DispatchConfig {
            worker_count: 4,
            channel_buffer_size: 64,
        };
        PartitionDispatcher::new(&config, make_pipeline)
    }

    // -----------------------------------------------------------------------
    // A handler that panics
    // -----------------------------------------------------------------------

    /// Where in serving an operation the handler panics.
    #[derive(Clone, Copy, Debug)]
    enum PanicsIn {
        Ready,
        Call,
        /// In the second poll of the future: the first one is `Pending`.
        Poll,
    }

    /// Panics once, on the first operation that gets to the armed place, and
    /// serves every other one.
    #[derive(Clone)]
    struct PanicOnce {
        panics_in: PanicsIn,
        panic: fn(),
        armed: Arc<AtomicBool>,
    }

    impl PanicOnce {
        fn new(panics_in: PanicsIn, panic: fn()) -> Self {
            Self {
                panics_in,
                panic,
                armed: Arc::new(AtomicBool::new(true)),
            }
        }

        fn fire(&self) {
            if self.armed.swap(false, Ordering::SeqCst) {
                (self.panic)();
            }
        }

        /// One partition worker and the global worker, each behind the built
        /// pipeline with room for `max_concurrent_operations`.
        fn dispatcher(self, max_concurrent_operations: u32) -> PartitionDispatcher {
            PartitionDispatcher::new(
                &DispatchConfig {
                    worker_count: 1,
                    channel_buffer_size: 64,
                },
                move || {
                    let mut router = OperationRouter::new();
                    router.register(service_names::CRDT, self.clone());
                    let config = ServerConfig {
                        max_concurrent_operations,
                        ..ServerConfig::default()
                    };
                    build_operation_pipeline(router, &config, None)
                },
            )
        }
    }

    impl Service<Operation> for PanicOnce {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future =
            Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            if matches!(self.panics_in, PanicsIn::Ready) {
                self.fire();
            }
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, op: Operation) -> Self::Future {
            if matches!(self.panics_in, PanicsIn::Call) {
                self.fire();
            }
            let this = self.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                if matches!(this.panics_in, PanicsIn::Poll) {
                    this.fire();
                }
                Ok(OperationResponse::Ack {
                    call_id: op.ctx().call_id,
                })
            })
        }
    }

    fn plain_panic() {
        panic!("stub handler panics");
    }

    struct PanicsWhenDropped;

    impl Drop for PanicsWhenDropped {
        fn drop(&mut self) {
            panic!("the panic payload panics in its drop");
        }
    }

    /// `TG-DISP-002`: whatever of the four shapes the panic has, and on either
    /// kind of worker, the panicking operation is answered, and so are the one
    /// queued behind it and the one that comes later.
    #[tokio::test]
    async fn a_handler_panic_costs_its_operation_only() {
        let shapes: [(&str, PanicsIn, fn()); 4] = [
            ("in call", PanicsIn::Call, plain_panic),
            ("in a poll", PanicsIn::Poll, plain_panic),
            ("in poll_ready", PanicsIn::Ready, plain_panic),
            ("in the payload's drop", PanicsIn::Poll, || {
                panic_any(PanicsWhenDropped);
            }),
        ];
        for (shape, panics_in, panic) in shapes {
            for partition in [Some(0), None] {
                let dispatcher = PanicOnce::new(panics_in, panic).dispatcher(1000);
                let case = format!("panic {shape}, partition {partition:?}");
                tokio::time::timeout(Duration::from_secs(10), async {
                    // Both are in the worker's inbox before it first runs: this is
                    // a current-thread runtime, and the first poll of each sends.
                    let (panicking, queued) = tokio::join!(
                        biased;
                        dispatcher.dispatch(make_op_with_partition(1, partition)),
                        dispatcher.dispatch(make_op_with_partition(2, partition)),
                    );
                    assert!(
                        matches!(panicking, Err(OperationError::Internal(_))),
                        "{case}: the panicking operation, got {panicking:?}"
                    );
                    assert!(
                        matches!(queued, Ok(OperationResponse::Ack { call_id: 2 })),
                        "{case}: the operation queued behind it, got {queued:?}"
                    );
                    let later = dispatcher
                        .dispatch(make_op_with_partition(3, partition))
                        .await;
                    assert!(
                        matches!(later, Ok(OperationResponse::Ack { call_id: 3 })),
                        "{case}: the operation after it, got {later:?}"
                    );
                })
                .await
                .unwrap_or_else(|_| panic!("{case}: not answered in time"));
            }
        }
    }

    /// `TG-DISP-002`: with room for one operation, a permit kept by the panic
    /// would refuse every later one.
    #[tokio::test]
    async fn a_handler_panic_returns_its_load_shed_permit() {
        for panics_in in [PanicsIn::Call, PanicsIn::Poll] {
            let dispatcher = PanicOnce::new(panics_in, plain_panic).dispatcher(1);
            let panicking = dispatcher
                .dispatch(make_op_with_partition(1, Some(0)))
                .await;
            assert!(
                matches!(panicking, Err(OperationError::Internal(_))),
                "{panics_in:?}: got {panicking:?}"
            );
            let next = dispatcher
                .dispatch(make_op_with_partition(2, Some(0)))
                .await;
            assert!(
                matches!(next, Ok(OperationResponse::Ack { call_id: 2 })),
                "{panics_in:?}: the next operation must find the permit, got {next:?}"
            );
        }
    }

    /// `TG-DISP-002`: the answer is a fixed text, and transient: the operation
    /// may be half applied, so the client must not retire it.
    #[tokio::test]
    async fn a_handler_panic_is_answered_without_its_message() {
        let dispatcher =
            PanicOnce::new(PanicsIn::Poll, || panic!("a client's secret")).dispatcher(1000);
        let err = dispatcher
            .dispatch(make_op_with_partition(1, Some(0)))
            .await
            .expect_err("the handler panics");
        assert_eq!(
            err.to_string(),
            "internal error: the operation's handler panicked"
        );
        assert!(!format!("{err:?}").contains("secret"), "{err:?}");
        assert!(matches!(err.disposition(), ErrorDisposition::Transient));
        assert_eq!(err.wire_code(), 500);
    }

    /// 10 000 characters, a line break near the front, and byte 256 inside one.
    fn long_message() -> String {
        format!("a\n{}", "\u{20ac}".repeat(9_998))
    }

    /// `TG-DISP-002`: one `ERROR` line per panic, whatever the payload.
    #[test]
    fn a_handler_panic_is_logged_once_with_its_worker_and_service() {
        #[derive(Clone, Default)]
        struct CapturedLog(Arc<Mutex<Vec<u8>>>);

        impl io::Write for CapturedLog {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        assert!(!long_message().is_char_boundary(256));
        let cut = format!(r#""a\n{}""#, "\u{20ac}".repeat(254));
        let cases: [(fn(), &str); 4] = [
            (|| panic!("a literal"), r#""a literal""#),
            (|| panic_any(String::from("a string")), r#""a string""#),
            (
                || panic_any(42_u32),
                r#""<panic payload was neither &str nor String>""#,
            ),
            (|| panic_any(long_message()), &cut),
        ];

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        for (panic, message) in cases {
            let captured = CapturedLog::default();
            let writer = captured.clone();
            let dispatch = tracing::Dispatch::new(
                tracing_subscriber::fmt()
                    .with_writer(move || writer.clone())
                    .with_ansi(false)
                    .finish(),
            );
            // Other tests reach the same callsite with no subscriber and could
            // settle it as "nobody listens" while this one is the only one alive.
            // A second live dispatcher makes every thread ask all subscribers.
            let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());

            tracing::dispatcher::with_default(&dispatch, || {
                runtime.block_on(async {
                    let dispatcher = PanicOnce::new(PanicsIn::Poll, panic).dispatcher(1000);
                    let mut ctx = make_op_with_partition(7, Some(5)).ctx().clone();
                    ctx.call_id = 7;
                    let operation = Operation::ClientOp {
                        payload: ClientOpMessage {
                            payload: ClientOp {
                                map_name: "the-map".to_string(),
                                key: "the-key".to_string(),
                                record: Some(Some(LWWRecord {
                                    value: Some(rmpv::Value::from("the-value")),
                                    timestamp: ctx.timestamp.clone(),
                                    ttl_ms: None,
                                })),
                                ..ClientOp::default()
                            },
                        },
                        ctx,
                    };
                    let panicking = dispatcher.dispatch(operation).await;
                    assert!(panicking.is_err(), "{panicking:?}");
                    let next = dispatcher
                        .dispatch(make_op_with_partition(8, Some(5)))
                        .await;
                    assert!(next.is_ok(), "{message}: the next operation, got {next:?}");
                });
            });

            let log = String::from_utf8(captured.0.lock().unwrap().clone()).expect("utf-8 log");
            let about: Vec<&str> = log
                .lines()
                .filter(|line| !line.contains("partition dispatcher started"))
                .collect();
            assert_eq!(about.len(), 1, "{message}: one line:\n{log}");
            let line = about[0];
            for part in [
                "ERROR",
                "worker=partition-worker-0",
                r#"service="crdt""#,
                "call_id=7",
                "partition=Some(5)",
                &format!("panic_message={message}"),
            ] {
                assert!(line.contains(part), "{part} is not in: {line}");
            }
            for part in ["the-map", "the-key", "the-value"] {
                assert!(!line.contains(part), "{part} is in: {line}");
            }
        }
    }

    /// `TG-DISP-002`: on `/metrics` from the first scrape, and once per panic.
    #[test]
    fn a_handler_panic_is_counted_from_zero() {
        let recorder = PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let rendered = || {
            handle
                .render()
                .lines()
                .find_map(|line| line.strip_prefix("topgun_operation_panics_total "))
                .map(str::to_string)
        };

        metrics::with_local_recorder(&recorder, || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread runtime");
            runtime.block_on(async {
                let dispatcher = PanicOnce::new(PanicsIn::Poll, plain_panic).dispatcher(1000);
                assert_eq!(rendered().as_deref(), Some("0"), "after new");
                let panicking = dispatcher
                    .dispatch(make_op_with_partition(1, Some(0)))
                    .await;
                assert!(panicking.is_err(), "{panicking:?}");
                assert_eq!(rendered().as_deref(), Some("1"), "after one panic");
                let next = dispatcher
                    .dispatch(make_op_with_partition(2, Some(0)))
                    .await;
                assert!(next.is_ok(), "{next:?}");
                assert_eq!(rendered().as_deref(), Some("1"), "after a success");
            });
        });
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[test]
    fn dispatch_config_default_has_sensible_values() {
        let config = DispatchConfig::default();
        assert!(config.worker_count > 0, "worker_count must be at least 1");
        assert_eq!(config.channel_buffer_size, 256);
    }

    /// Filling the channel to capacity must cause the next `dispatch()` call to
    /// return `OperationError::Overloaded` without blocking.
    ///
    /// We bypass `dispatch()` for the slot-filling step so the test doesn't
    /// need to await a response that will never arrive (no real worker attached).
    #[tokio::test]
    async fn full_channel_returns_overloaded_immediately() {
        // channel_buffer_size: 1 means the channel holds exactly 1 item.
        let (tx, _rx) = mpsc::channel::<DispatchRequest>(1);
        let (global_tx, _global_rx) = mpsc::channel::<DispatchRequest>(1);

        let dispatcher = PartitionDispatcher {
            workers: vec![tx.clone()],
            global_worker: global_tx,
            worker_count: 1,
            sync_turns: Semaphore::new(SYNC_TURNS),
            seam: EnqueueSeam::default(),
        };

        // Pre-fill the channel by sending directly via the raw sender so we
        // don't block waiting for a response from a non-existent worker.
        let (dummy_tx, _dummy_rx) = oneshot::channel();
        let filler = DispatchRequest {
            operation: make_op_with_partition(0, Some(0)),
            response_tx: dummy_tx,
        };
        tx.try_send(filler)
            .expect("channel should accept first item");

        // Now the channel is full. dispatch() must return Overloaded at once.
        let op = make_op_with_partition(2, Some(0));
        let result = dispatcher.dispatch(op).await;
        assert!(
            matches!(result, Err(OperationError::Overloaded)),
            "dispatch into full channel must return OperationError::Overloaded, got: {result:?}",
        );
    }

    #[tokio::test]
    async fn partition_routing_is_deterministic() {
        let dispatcher = make_dispatcher();

        // The same partition_id must always go to the same worker (id % count).
        // We verify this indirectly by checking that responses are returned for
        // several calls with known partition IDs.
        for partition_id in [0u32, 1, 2, 3, 7, 11, 100, 271] {
            let op = make_op_with_partition(u64::from(partition_id), Some(partition_id));
            let result = dispatcher.dispatch(op).await;
            assert!(result.is_ok(), "partition {partition_id} should succeed");
        }
    }

    #[tokio::test]
    async fn global_worker_handles_none_partition_id() {
        let dispatcher = make_dispatcher();
        let op = make_op_with_partition(999, None);
        let result = dispatcher.dispatch(op).await;
        assert!(
            result.is_ok(),
            "None partition_id should route to global worker"
        );
        assert!(matches!(
            result.unwrap(),
            OperationResponse::Ack { call_id: 999 }
        ));
    }

    #[tokio::test]
    async fn response_delivered_via_oneshot() {
        let dispatcher = make_dispatcher();
        let op = make_op_with_partition(42, Some(0));
        let result = dispatcher.dispatch(op).await;
        assert!(matches!(result, Ok(OperationResponse::Ack { call_id: 42 })));
    }

    #[tokio::test]
    async fn closed_channel_returns_internal_error() {
        // Build a dispatcher then drop all senders by taking the struct apart.
        // We can't easily close the worker's receiver externally, but we can
        // construct a dispatcher with a manually closed sender.
        let (tx, rx) = mpsc::channel::<DispatchRequest>(1);
        let (global_tx, global_rx) = mpsc::channel::<DispatchRequest>(1);

        // Drop the receivers so the channels are "closed" from the worker side.
        drop(rx);
        drop(global_rx);

        let dispatcher = PartitionDispatcher {
            workers: vec![tx],
            global_worker: global_tx,
            worker_count: 1,
            sync_turns: Semaphore::new(SYNC_TURNS),
            seam: EnqueueSeam::default(),
        };

        let op = make_op_with_partition(1, Some(0));
        let result = dispatcher.dispatch(op).await;
        assert!(
            matches!(result, Err(OperationError::Internal(_))),
            "closed channel should return OperationError::Internal, got: {result:?}",
        );
    }
}
