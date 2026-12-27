//! Partition-based operation dispatcher.
//!
//! Routes operations to per-partition worker tasks via bounded MPSC channels.
//! Each worker owns its own `OperationPipeline`, processing operations
//! sequentially within its shard -- no shared mutex needed.
//!
//! Routing rule:
//! - `partition_id = Some(id)` → `workers[id % worker_count]`
//! - `partition_id = None`     → dedicated global worker

use std::any::Any;
use std::future::{poll_fn, Future};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::pin;
use std::task::Poll;

use tokio::sync::{mpsc, oneshot};
use tower::Service;
use tracing::info;

use super::operation::{Operation, OperationError, OperationPipeline, OperationResponse};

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
        }
    }

    /// Dispatch an operation to the appropriate worker and await its response.
    ///
    /// Reads `operation.ctx().partition_id` to determine routing:
    /// - `Some(id)`: routes to `workers[id % worker_count]`.
    /// - `None`: routes to the dedicated global worker.
    ///
    /// # Errors
    ///
    /// Returns `OperationError::Overloaded` immediately if the target worker's
    /// channel is full (non-blocking rejection). Returns
    /// `OperationError::Internal` if the operation's handler panicked, if the
    /// channel is closed, or if the worker's response channel is dropped before
    /// sending a result.
    pub async fn dispatch(
        &self,
        operation: Operation,
    ) -> Result<OperationResponse, OperationError> {
        let partition_id = operation.ctx().partition_id;

        let sender = match partition_id {
            Some(id) => &self.workers[id as usize % self.worker_count],
            None => &self.global_worker,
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

        response_rx.await.map_err(|_| {
            OperationError::Internal(anyhow::anyhow!("worker response channel closed"))
        })?
    }
}

// ---------------------------------------------------------------------------
// Worker task
// ---------------------------------------------------------------------------

/// The message of a caught panic, for the log.
///
/// Cut, because it may hold a client's value. Log it `Debug`-formatted, so that
/// a line break in it cannot forge a log line.
pub(crate) fn panic_text(payload: Box<dyn Any + Send>) -> String {
    let message = if let Some(message) = payload.downcast_ref::<&'static str>() {
        message
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.as_str()
    } else {
        "<panic payload was neither &str nor String>"
    };
    let text = message.chars().take(256).collect();
    // A payload's own `Drop` may panic, and so may the one that yields. Either
    // would end the task this function keeps alive.
    if let Err(second) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(second);
    }
    text
}

/// Awaits `work` and gives a panic in it as its message, so that the panic ends
/// this work and not the task that goes on to serve other clients.
///
/// The caller answers for the state `work` shares with others: an unwind
/// releases the guards that were held and undoes nothing.
pub(crate) async fn catch_panic<T>(work: impl Future<Output = T>) -> Result<T, String> {
    let mut work = pin!(work);
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            // Ready, so a future that has panicked is not polled again.
            Err(payload) => Poll::Ready(Err(panic_text(payload))),
        },
    )
    .await
}

/// Spawn a worker task that owns `pipeline` and processes `DispatchRequest`s
/// received from `rx` until the sender side is dropped.
///
/// A panic in an operation's handler ends that operation and not the worker: it
/// is logged and answered with [`OperationError::Internal`], and the worker goes
/// on to the next request. All searches and queries of a node share one worker,
/// so without this one request could end them for every client.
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
            // Read before the operation moves. The operation itself is never
            // logged, because it holds a client's data.
            let ctx = operation.ctx();
            let (call_id, service, partition) = (ctx.call_id, ctx.service_name, ctx.partition_id);

            // `poll_ready`, the synchronous part of `call` and the future it
            // returns are one block, because a handler may panic in any of them.
            // BoxService requires `&mut self`, which we hold exclusively here.
            //
            // The pipeline can be used again after a panic: no layer keeps state
            // of a call in itself, and the load-shed permit is released on drop.
            // A handler that panics half way leaves what it had done, as one that
            // returns an error half way does; its caller gets the error and may
            // send the operation again. An index that must not be seen half
            // written is repaired where it is written.
            let outcome = catch_panic(async {
                poll_fn(|cx| pipeline.poll_ready(cx)).await?;
                pipeline.call(operation).await
            })
            .await;

            let result = outcome.unwrap_or_else(|panic_message| {
                tracing::error!(
                    worker = %name,
                    service,
                    call_id,
                    ?partition,
                    ?panic_message,
                    "an operation's handler panicked; the operation is answered with an \
                     internal error and the worker keeps serving"
                );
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
    use std::pin::Pin;
    use std::task::Context;

    use topgun_core::Timestamp;

    use super::*;
    use crate::service::middleware::pipeline::build_operation_pipeline;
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

    /// Where the stub handler panics; an operation with another `call_id` is
    /// acknowledged.
    const PANIC_IN_CALL: u64 = 1;
    const PANIC_IN_FUTURE: u64 = 2;
    const PANIC_AFTER_AN_AWAIT: u64 = 3;

    struct PanickingService;

    impl Service<Operation> for PanickingService {
        type Response = OperationResponse;
        type Error = OperationError;
        type Future =
            Pin<Box<dyn Future<Output = Result<OperationResponse, OperationError>> + Send>>;

        fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, op: Operation) -> Self::Future {
            let call_id = op.ctx().call_id;
            assert!(call_id != PANIC_IN_CALL, "injected");
            Box::pin(async move {
                assert!(call_id != PANIC_IN_FUTURE, "injected");
                tokio::task::yield_now().await;
                assert!(call_id != PANIC_AFTER_AN_AWAIT, "injected");
                Ok(OperationResponse::Ack { call_id })
            })
        }
    }

    /// One operation that panics gets an error, and the worker it shares with
    /// others answers the next one.
    #[tokio::test]
    async fn a_panicking_handler_ends_its_operation_and_not_the_worker() {
        let config = DispatchConfig {
            worker_count: 1,
            channel_buffer_size: 8,
        };
        // One permit, so a permit that a panic kept would refuse the next call.
        let dispatcher = PartitionDispatcher::new(&config, || {
            let mut router = OperationRouter::new();
            router.register(service_names::CRDT, PanickingService);
            let config = ServerConfig {
                max_concurrent_operations: 1,
                ..ServerConfig::default()
            };
            build_operation_pipeline(router, &config, None)
        });

        for partition_id in [None, Some(0)] {
            for call_id in [PANIC_IN_CALL, PANIC_IN_FUTURE, PANIC_AFTER_AN_AWAIT] {
                let answer = dispatcher
                    .dispatch(make_op_with_partition(call_id, partition_id))
                    .await;
                assert_eq!(
                    answer.expect_err("a panic is an error").to_string(),
                    "internal error: the operation's handler panicked"
                );
                let next = dispatcher
                    .dispatch(make_op_with_partition(42, partition_id))
                    .await;
                assert!(
                    matches!(next, Ok(OperationResponse::Ack { call_id: 42 })),
                    "the worker must go on after panic {call_id}, got: {next:?}"
                );
            }
        }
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
        };

        let op = make_op_with_partition(1, Some(0));
        let result = dispatcher.dispatch(op).await;
        assert!(
            matches!(result, Err(OperationError::Internal(_))),
            "closed channel should return OperationError::Internal, got: {result:?}",
        );
    }
}
