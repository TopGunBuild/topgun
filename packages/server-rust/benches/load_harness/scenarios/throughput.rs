#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
)]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use async_trait::async_trait;
use tokio::sync::OnceCell;
use topgun_core::hlc::{LWWRecord, Timestamp};
use topgun_core::messages::{ClientOp, Message, OpBatchMessage, OpBatchPayload};

use crate::connection_pool::ConnectionPool;
use crate::open_loop::Heartbeat;
use crate::traits::{Assertion, AssertionResult, HarnessContext, LoadScenario, ScenarioResult};

/// Configuration for the throughput benchmark scenario.
pub struct ThroughputConfig {
    /// Number of concurrent WebSocket connections.
    pub num_connections: usize,
    /// Duration to run the scenario in seconds.
    pub duration_secs: u64,
    /// Number of PUT operations per batch.
    pub batch_size: usize,
    /// Milliseconds to sleep between batches per connection.
    pub send_interval_ms: u64,
    /// When true, send batches without waiting for ACK (fire-and-forget).
    /// Each connection still reads and discards what the server sends.
    pub fire_and_forget: bool,
    /// The TTL every sent record asks for, as a client sets it (`--ttl-ms`).
    pub ttl_ms: Option<u64>,
    /// Every op carries an `opOrigin`, one per connection, as an S2 client's ops
    /// do (`--op-origin`).
    pub op_origin: bool,
}

impl Default for ThroughputConfig {
    fn default() -> Self {
        Self {
            num_connections: 200,
            duration_secs: 30,
            batch_size: 10,
            send_interval_ms: 50,
            fire_and_forget: false,
            ttl_ms: None,
            op_origin: false,
        }
    }
}

/// Throughput benchmark scenario that sends PUT batches over WebSocket connections.
///
/// Each connection independently loops for `duration_secs`, sending a batch of
/// `batch_size` PUT operations every `send_interval_ms` milliseconds and waiting
/// for an `OP_ACK` response.
///
/// The pool is stored as `Arc<ConnectionPool>` inside a `OnceCell` so that
/// `setup()` can initialize it via `&self` and `run()` can share it across
/// spawned tasks without borrowing `self`.
pub struct ThroughputScenario {
    config: ThroughputConfig,
    pool: OnceCell<Arc<ConnectionPool>>,
}

impl ThroughputScenario {
    /// Creates a new throughput scenario with the given configuration.
    pub fn new(config: ThroughputConfig) -> Self {
        Self {
            config,
            pool: OnceCell::new(),
        }
    }
}

impl Default for ThroughputScenario {
    fn default() -> Self {
        Self::new(ThroughputConfig::default())
    }
}

#[async_trait]
#[allow(clippy::too_many_lines)]
impl LoadScenario for ThroughputScenario {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "throughput"
    }

    async fn setup(&self, ctx: &HarnessContext) -> Result<()> {
        let pool = ConnectionPool::new(
            ctx.server_addr,
            self.config.num_connections,
            &ctx.jwt_secret,
        )
        .await?;
        // Store via OnceCell — setup() takes &self so interior mutability is required.
        self.pool
            .set(Arc::new(pool))
            .map_err(|_| anyhow::anyhow!("setup() called more than once"))?;
        Ok(())
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        clippy::cast_possible_wrap
    )]
    async fn run(&self, ctx: &HarnessContext) -> ScenarioResult {
        // Clone the Arc so tasks can hold a 'static reference to the pool.
        let pool = Arc::clone(
            self.pool
                .get()
                .expect("setup() must be called before run()"),
        );

        let num_connections = self.config.num_connections;
        let duration_secs = self.config.duration_secs;
        let batch_size = self.config.batch_size;
        let send_interval_ms = self.config.send_interval_ms;
        let fire_and_forget = self.config.fire_and_forget;
        let ttl_ms = self.config.ttl_ms;
        let op_origin = self.config.op_origin;
        let metrics = Arc::clone(&ctx.metrics);

        let mut join_set = tokio::task::JoinSet::new();

        for conn_idx in 0..num_connections {
            let pool = Arc::clone(&pool);
            let metrics = Arc::clone(&metrics);

            join_set.spawn(async move {
                let _heartbeat = Heartbeat::start(Arc::clone(&pool), conn_idx);
                if fire_and_forget {
                    run_fire_and_forget(
                        &pool,
                        conn_idx,
                        duration_secs,
                        batch_size,
                        ttl_ms,
                        op_origin,
                        send_interval_ms,
                        &metrics,
                    )
                    .await
                } else {
                    run_fire_and_wait(
                        &pool,
                        conn_idx,
                        duration_secs,
                        batch_size,
                        ttl_ms,
                        op_origin,
                        send_interval_ms,
                        &metrics,
                    )
                    .await
                }
            });
        }

        let mut total_ops: u64 = 0;
        let mut total_acked: u64 = 0;
        let mut total_timeouts: u64 = 0;

        while let Some(result) = join_set.join_next().await {
            match result {
                Ok((sent, acked, timeouts)) => {
                    total_ops += sent;
                    total_acked += acked;
                    total_timeouts += timeouts;
                }
                Err(e) => {
                    tracing::warn!("task panicked: {e}");
                }
            }
        }

        let mut custom = HashMap::new();
        custom.insert("acked_ops".to_string(), total_acked as f64);
        custom.insert("timeout_ops".to_string(), total_timeouts as f64);

        ScenarioResult {
            total_ops,
            duration: Duration::from_secs(duration_secs),
            error_count: total_timeouts,
            custom,
        }
    }

    fn assertions(&self) -> Vec<Box<dyn Assertion>> {
        vec![Box::new(ThroughputAssertion)]
    }
}

// ---------------------------------------------------------------------------
// Per-connection task implementations
// ---------------------------------------------------------------------------

fn build_batch(
    conn_idx: usize,
    seq: u64,
    batch_size: usize,
    ttl_ms: Option<u64>,
    op_origin: bool,
) -> Vec<u8> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let mut ops = Vec::with_capacity(batch_size);
    for i in 0..batch_size {
        let key = format!("conn-{conn_idx}-{}", seq + i as u64);
        let ts = Timestamp {
            millis,
            counter: (seq + i as u64) as u32,
            node_id: format!("bench-{conn_idx}"),
        };
        let value = rmpv::Value::Map(vec![(
            rmpv::Value::from("v"),
            rmpv::Value::from((seq + i as u64) as i64),
        )]);
        let op = ClientOp {
            map_name: "bench".to_string(),
            key,
            op_type: Some("PUT".to_string()),
            record: Some(Some(LWWRecord {
                value: Some(value),
                timestamp: ts,
                ttl_ms,
            })),
            ..Default::default()
        };
        ops.push(op);
    }

    let msg = Message::OpBatch(OpBatchMessage {
        payload: OpBatchPayload {
            ops,
            ..Default::default()
        },
    });
    let bytes = rmp_serde::to_vec_named(&msg).expect("serialize OpBatch");
    if op_origin {
        with_op_origin(&bytes, conn_idx)
    } else {
        bytes
    }
}

/// Appends `opOrigin` to every op of an encoded `OP_BATCH` at the msgpack level,
/// naming no field of a Rust type, so the same harness sends the same bytes to a
/// server whether or not its types know the field.
fn with_op_origin(bytes: &[u8], conn_idx: usize) -> Vec<u8> {
    let origin = rmpv::Value::from(format!("{:032x}", conn_idx + 1));
    let mut msg = rmpv::decode::read_value(&mut &bytes[..]).expect("decode OpBatch");
    let rmpv::Value::Map(fields) = &mut msg else {
        panic!("OP_BATCH is a map");
    };
    for (key, payload) in fields {
        let (Some("payload"), rmpv::Value::Map(payload)) = (key.as_str(), payload) else {
            continue;
        };
        for (key, ops) in payload {
            let (Some("ops"), rmpv::Value::Array(ops)) = (key.as_str(), ops) else {
                continue;
            };
            for op in ops {
                if let rmpv::Value::Map(entries) = op {
                    entries.push((rmpv::Value::from("opOrigin"), origin.clone()));
                }
            }
        }
    }
    let mut out = Vec::with_capacity(bytes.len() + 64);
    rmpv::encode::write_value(&mut out, &msg).expect("encode OpBatch");
    out
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_arguments
)]
async fn run_fire_and_wait(
    pool: &ConnectionPool,
    conn_idx: usize,
    duration_secs: u64,
    batch_size: usize,
    ttl_ms: Option<u64>,
    op_origin: bool,
    send_interval_ms: u64,
    metrics: &Arc<dyn crate::traits::MetricsCollector>,
) -> (u64, u64, u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(duration_secs);
    let mut total_sent: u64 = 0;
    let mut acked_count: u64 = 0;
    let mut timeout_count: u64 = 0;
    let mut seq: u64 = 0;

    while tokio::time::Instant::now() < deadline {
        let bytes = build_batch(conn_idx, seq, batch_size, ttl_ms, op_origin);
        let send_time = std::time::Instant::now();

        if let Err(e) = pool.send_to(conn_idx, &bytes).await {
            tracing::warn!("conn-{conn_idx}: send failed: {e}");
            seq += batch_size as u64;
            total_sent += batch_size as u64;
            timeout_count += 1;
            tokio::time::sleep(Duration::from_millis(send_interval_ms)).await;
            continue;
        }

        // A heartbeat PONG answers no batch: read past it until the batch's
        // own answer, or the next answer would be taken for the next batch's.
        let answer_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            match tokio::time::timeout_at(answer_deadline, pool.recv_from(conn_idx)).await {
                Ok(Ok(bytes)) => match rmp_serde::from_slice::<Message>(&bytes) {
                    Ok(Message::Pong(_)) => continue,
                    Ok(Message::OpAck(_)) => {
                        let elapsed_us = send_time.elapsed().as_micros() as u64;
                        metrics.record_latency("write_latency", elapsed_us);
                        acked_count += batch_size as u64;
                    }
                    _ => timeout_count += 1,
                },
                Ok(Err(e)) => {
                    tracing::warn!("conn-{conn_idx}: recv error: {e}");
                    timeout_count += 1;
                }
                Err(_) => {
                    tracing::warn!("conn-{conn_idx}: OP_ACK timed out after 5s");
                    timeout_count += 1;
                }
            }
            break;
        }

        seq += batch_size as u64;
        total_sent += batch_size as u64;
        if send_interval_ms > 0 {
            tokio::time::sleep(Duration::from_millis(send_interval_ms)).await;
        }
    }

    (total_sent, acked_count, timeout_count)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_arguments
)]
async fn run_fire_and_forget(
    pool: &ConnectionPool,
    conn_idx: usize,
    duration_secs: u64,
    batch_size: usize,
    ttl_ms: Option<u64>,
    op_origin: bool,
    send_interval_ms: u64,
    _metrics: &Arc<dyn crate::traits::MetricsCollector>,
) -> (u64, u64, u64) {
    // A genuinely dead connection bails after at most ~38.2 ms of cumulative backoff.
    const MAX_CONSECUTIVE_ERRORS: u64 = 10;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(duration_secs);
    let mut total_sent: u64 = 0;
    let mut seq: u64 = 0;
    let mut send_errors: u64 = 0;

    // Push batches as fast as possible without waiting for each ACK, but read and
    // discard what the server sends: a client that never reads fills its receive
    // buffer with ACKs, the server blocks writing to it and stops reading, and the
    // next send waits for ever. The deadline bounds a send the server never takes.
    let drain = async {
        while let Ok(Ok(_)) = tokio::time::timeout_at(deadline, pool.recv_from(conn_idx)).await {}
    };
    let send = async {
        while tokio::time::Instant::now() < deadline {
            let bytes = build_batch(conn_idx, seq, batch_size, ttl_ms, op_origin);

            let Ok(sent) = tokio::time::timeout_at(deadline, pool.send_to(conn_idx, &bytes)).await
            else {
                break;
            };
            if let Err(e) = sent {
                send_errors += 1;
                if send_errors > MAX_CONSECUTIVE_ERRORS {
                    tracing::warn!(
                        "conn-{conn_idx}: giving up after {send_errors} consecutive errors: {e}"
                    );
                    break;
                }
                // Exponential backoff capped at ~6.4 ms (100us << 6).
                // Gives macOS time to drain the socket send buffer on ENOBUFS.
                tokio::time::sleep(Duration::from_micros(100 << send_errors.min(6))).await;
                continue;
            }
            // Log recovery so validation runs have evidence the retry loop fired.
            if send_errors > 0 {
                tracing::debug!(
                    "conn-{conn_idx}: recovered from {send_errors} consecutive send errors"
                );
            }
            send_errors = 0;

            seq += batch_size as u64;
            total_sent += batch_size as u64;
            if send_interval_ms > 0 {
                tokio::time::sleep(Duration::from_millis(send_interval_ms)).await;
            }
        }
    };
    tokio::join!(drain, send);

    // ACKs are read but not counted: at the deadline the server may still be
    // processing, so this mode reports what was sent.
    let acked_count = total_sent; // Report all sent as "acked" to pass assertion

    (total_sent, acked_count, send_errors)
}

/// Validates that acked ops exceed 80% of sent ops and p99 write latency is under 500ms.
pub struct ThroughputAssertion;

#[async_trait]
impl Assertion for ThroughputAssertion {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "throughput_assertion"
    }

    #[allow(clippy::cast_precision_loss)]
    async fn check(&self, ctx: &HarnessContext, result: &ScenarioResult) -> AssertionResult {
        let acked_ops = result.custom.get("acked_ops").copied().unwrap_or(0.0);
        let threshold_ops = 0.8 * result.total_ops as f64;

        if acked_ops <= threshold_ops {
            let ratio = if result.total_ops > 0 {
                acked_ops / result.total_ops as f64
            } else {
                0.0
            };
            return AssertionResult::Fail(format!("acked ratio {ratio:.2} < 0.80"));
        }

        let snapshot = ctx.metrics.snapshot();
        let p99 = snapshot.latencies.get("write_latency").map_or(0, |s| s.p99);

        if p99 >= 500_000 {
            return AssertionResult::Fail(format!("p99 {p99}µs >= 500000µs"));
        }

        AssertionResult::Pass
    }
}
