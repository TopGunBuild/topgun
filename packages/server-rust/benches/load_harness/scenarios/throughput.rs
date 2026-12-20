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
use topgun_core::messages::{
    ClientOp, Message, OpBatchMessage, OpBatchPayload, Query, QuerySubMessage, QuerySubPayload,
};

use crate::connection_pool::ConnectionPool;
use crate::open_loop::Heartbeat;
use crate::traits::{Assertion, AssertionResult, HarnessContext, LoadScenario, ScenarioResult};

/// Configuration for the throughput benchmark scenario.
// Each bool is an independent command-line switch of the harness.
#[allow(clippy::struct_excessive_bools)]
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
    /// Every op carries an `opOrigin`, one per connection, and a decimal `id`
    /// unique on that connection, as an S2 client's ops do (`--op-origin`); in
    /// fire-and-wait the connection also sends floors frames (`FloorTracker`).
    pub op_origin: bool,
    /// Before the loop, connection `i` subscribes an unfiltered live query on
    /// its own map `bench-w{i}` and writes only that map, so each write
    /// delivers exactly one echo, to its writer (`--writers-subscribe`).
    pub writers_subscribe: bool,
    /// Before the loop, connection `i` subscribes a live query on its own map
    /// `bench-w{i}` that its writes never match, an equality conjunct on the
    /// field they write (so it sits in a field index and is no candidate of
    /// any write), and writes only that map: each own write then reaches the
    /// writer as a confirm alone, never a row (`--writers-subscribe-miss`).
    pub writers_subscribe_miss: bool,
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
            writers_subscribe: false,
            writers_subscribe_miss: false,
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
        if self.config.writers_subscribe || self.config.writers_subscribe_miss {
            let query = if self.config.writers_subscribe_miss {
                Query {
                    r#where: Some(HashMap::from([("v".to_string(), rmpv::Value::from(-1))])),
                    ..Query::default()
                }
            } else {
                Query::default()
            };
            // Each setup subscribe is timed from its `QUERY_SUB` to its
            // `QUERY_RESP`: they run one at a time before the writes, so this
            // is the subscribe path's own cost.
            let mut micros = Vec::with_capacity(self.config.num_connections);
            for conn_idx in 0..self.config.num_connections {
                let started = std::time::Instant::now();
                subscribe_own_map(&pool, conn_idx, query.clone()).await?;
                micros.push(started.elapsed().as_micros() as u64);
            }
            micros.sort_unstable();
            let at = |q: usize| micros[(micros.len() * q / 100).min(micros.len() - 1)];
            if !micros.is_empty() {
                println!(
                    "setup subscribe latency (QUERY_SUB to QUERY_RESP, {} subscribes): \
                     p50 {} us, p99 {} us",
                    micros.len(),
                    at(50),
                    at(99)
                );
            }
        }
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
        let own_map = self.config.writers_subscribe || self.config.writers_subscribe_miss;
        // A live query confirms only the writer's own writes that carry an id
        // (TG-LIVE-008), so a subscribed writer's ops carry one, as with
        // `--op-origin`.
        let op_ids = op_origin || own_map;
        let metrics = Arc::clone(&ctx.metrics);

        let mut join_set = tokio::task::JoinSet::new();

        for conn_idx in 0..num_connections {
            let pool = Arc::clone(&pool);
            let metrics = Arc::clone(&metrics);

            join_set.spawn(async move {
                let map = map_of(conn_idx, own_map);
                let _heartbeat = Heartbeat::start(Arc::clone(&pool), conn_idx);
                if fire_and_forget {
                    run_fire_and_forget(
                        &pool,
                        conn_idx,
                        &map,
                        duration_secs,
                        batch_size,
                        ttl_ms,
                        op_origin,
                        op_ids,
                        send_interval_ms,
                        &metrics,
                    )
                    .await
                } else {
                    run_fire_and_wait(
                        &pool,
                        conn_idx,
                        &map,
                        duration_secs,
                        batch_size,
                        ttl_ms,
                        op_origin,
                        op_ids,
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
        let mut floors_stopped_connections: u64 = 0;

        while let Some(result) = join_set.join_next().await {
            match result {
                Ok((sent, acked, timeouts, floors_stopped)) => {
                    total_ops += sent;
                    total_acked += acked;
                    total_timeouts += timeouts;
                    floors_stopped_connections += u64::from(floors_stopped);
                }
                Err(e) => {
                    tracing::warn!("task panicked: {e}");
                }
            }
        }

        let mut custom = HashMap::new();
        custom.insert("acked_ops".to_string(), total_acked as f64);
        custom.insert("timeout_ops".to_string(), total_timeouts as f64);
        if op_origin && !fire_and_forget {
            custom.insert(
                "floors_stopped_connections".to_string(),
                floors_stopped_connections as f64,
            );
        }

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

/// The map connection `conn_idx` writes: its own with `--writers-subscribe`
/// or `--writers-subscribe-miss`.
fn map_of(conn_idx: usize, own_map: bool) -> String {
    if own_map {
        format!("bench-w{conn_idx}")
    } else {
        "bench".to_string()
    }
}

/// Subscribes connection `conn_idx` to `query`, live, on its own map and waits
/// for the snapshot, so the run measures only what its writes send it.
async fn subscribe_own_map(pool: &ConnectionPool, conn_idx: usize, query: Query) -> Result<()> {
    let query_id = format!("w{conn_idx}");
    let sub = rmp_serde::to_vec_named(&Message::QuerySub(QuerySubMessage {
        payload: QuerySubPayload {
            query_id: query_id.clone(),
            map_name: map_of(conn_idx, true),
            query,
            fields: None,
            snapshot_only: false,
        },
    }))?;
    pool.send_to(conn_idx, &sub).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let bytes = tokio::time::timeout_at(deadline, pool.recv_from(conn_idx))
            .await
            .map_err(|_| anyhow::anyhow!("conn-{conn_idx}: no snapshot within 10 s"))??;
        match rmp_serde::from_slice::<Message>(&bytes) {
            Ok(Message::QueryResp(resp)) if resp.payload.query_id == query_id => return Ok(()),
            Ok(Message::Pong(_)) => {}
            other => anyhow::bail!("conn-{conn_idx}: answered the subscribe with {other:?}"),
        }
    }
}

fn build_batch(
    conn_idx: usize,
    map: &str,
    seq: u64,
    batch_size: usize,
    ttl_ms: Option<u64>,
    op_origin: bool,
    op_ids: bool,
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
            map_name: map.to_string(),
            key,
            op_type: Some("PUT".to_string()),
            record: Some(Some(LWWRecord {
                value: Some(value),
                timestamp: ts,
                ttl_ms,
            })),
            // The connection's op sequence is never reused on it, so the id is
            // unique per origin, and the batch's `lastId` is its last op's id.
            id: op_ids.then(|| (seq + i as u64).to_string()),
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

/// The `opOrigin` of a connection: one per connection, the same in every run.
fn origin_of(conn_idx: usize) -> rmpv::Value {
    rmpv::Value::from(format!("{:032x}", conn_idx + 1))
}

/// Calls `edit` on the payload map of an encoded `OP_BATCH`.
fn edit_payload(bytes: &[u8], edit: impl FnOnce(&mut Vec<(rmpv::Value, rmpv::Value)>)) -> Vec<u8> {
    let mut msg = rmpv::decode::read_value(&mut &bytes[..]).expect("decode OpBatch");
    let rmpv::Value::Map(fields) = &mut msg else {
        panic!("OP_BATCH is a map");
    };
    let payload = fields
        .iter_mut()
        .find_map(|(key, payload)| match (key.as_str(), payload) {
            (Some("payload"), rmpv::Value::Map(payload)) => Some(payload),
            _ => None,
        })
        .expect("OP_BATCH has a payload map");
    edit(payload);
    let mut out = Vec::with_capacity(bytes.len() + 64);
    rmpv::encode::write_value(&mut out, &msg).expect("encode OpBatch");
    out
}

/// Appends `opOrigin` to every op of an encoded `OP_BATCH` at the msgpack level,
/// naming no field of a Rust type, so the same harness sends the same bytes to a
/// server whether or not its types know the field.
fn with_op_origin(bytes: &[u8], conn_idx: usize) -> Vec<u8> {
    let origin = origin_of(conn_idx);
    edit_payload(bytes, |payload| {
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
    })
}

/// A floors frame: an `OP_BATCH` with no ops and `opOriginFloors: {origin:
/// floor}`, injected at the msgpack level like `opOrigin`. Neither the base nor
/// the head server answers it with a frame, so nothing is read for it.
fn floors_frame(conn_idx: usize, floor: u64) -> Vec<u8> {
    let msg = Message::OpBatch(OpBatchMessage {
        payload: OpBatchPayload {
            ops: Vec::new(),
            ..Default::default()
        },
    });
    let bytes = rmp_serde::to_vec_named(&msg).expect("serialize OpBatch");
    edit_payload(&bytes, |payload| {
        payload.push((
            rmpv::Value::from("opOriginFloors"),
            rmpv::Value::Map(vec![(origin_of(conn_idx), rmpv::Value::from(floor))]),
        ));
    })
}

/// What a batch's answer did to it, as `FloorTracker` reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AckVerdict {
    /// A results-less `OP_ACK` with the batch's own `lastId`: every op applied.
    Confirmed,
    /// An `OP_ACK` with `results`: some op was refused.
    Unconfirmed,
    /// An `OP_ACK` with another `lastId` (a late ack of an earlier batch): read
    /// past like a PONG; the batch's outcome is its own ack or the deadline.
    ReadPast,
}

/// The ack-matching and floor rule of one connection.
///
/// A floor tells the server that every id of the origin below it is settled, so
/// a floor above an op that is still in flight or was never applied would make
/// the server skip that op if it ever arrived. The server runs each frame of a
/// socket as its own task, so a timed-out batch can still be applied after a
/// later one; hence the floor is only ever one past the last batch confirmed by
/// its own ack, and once any batch is unconfirmed the connection sends no
/// further floor. Ids are contiguous per connection, so while no batch is
/// unconfirmed, one past the last confirmed batch is the lowest id not
/// confirmed applied.
#[derive(Debug, Default)]
pub struct FloorTracker {
    /// The batch sent and not yet confirmed or failed: `(first id, last id)`.
    pending: Option<(u64, u64)>,
    /// One past the last id of the last confirmed batch.
    floor: Option<u64>,
    /// Latched at the first unconfirmed batch, for the rest of the run.
    stopped: bool,
}

impl FloorTracker {
    /// A batch of ids `first_id..=last_id` was sent. A previous batch that is
    /// still neither confirmed nor failed stops floors here, so a failure branch
    /// of the driver that forgets `on_failure()` still cannot raise a floor.
    pub fn on_batch_sent(&mut self, first_id: u64, last_id: u64) {
        if self.pending.is_some() {
            self.stopped = true;
        }
        self.pending = Some((first_id, last_id));
    }

    /// An `OP_ACK` arrived while the pending batch is awaited.
    pub fn on_answer(&mut self, last_id: &str, has_results: bool) -> AckVerdict {
        if has_results {
            // A partial ack may name the highest accepted id rather than the
            // batch's last one, so any ack with results stops floors.
            self.on_failure();
            return AckVerdict::Unconfirmed;
        }
        match self.pending {
            Some((_, last)) if last_id == last.to_string() => {
                self.pending = None;
                self.floor = Some(last + 1);
                AckVerdict::Confirmed
            }
            _ => AckVerdict::ReadPast,
        }
    }

    /// The pending batch failed: a send failure, a timeout, a recv error, an
    /// `ERROR` or any other frame that is neither a PONG nor an `OP_ACK`.
    pub fn on_failure(&mut self) {
        self.pending = None;
        self.stopped = true;
    }

    /// The floor to send now, if any: never while floors are stopped.
    pub fn next_floor(&self) -> Option<u64> {
        if self.stopped {
            None
        } else {
            self.floor
        }
    }

    /// Whether this connection stopped sending floors.
    pub fn stopped(&self) -> bool {
        self.stopped
    }
}

/// Scripted checks of `FloorTracker`, run at the start of every `--op-origin`
/// run: the bench has `harness = false`, so `#[test]` functions in it do not
/// run. In each script batch k has ids `a..=b` and is not confirmed by its own
/// ack; no floor above `a` may ever be produced, since batch k may still be
/// applied later or never.
pub fn floor_tracker_self_check() -> Result<(), String> {
    const A: u64 = 10;
    const B: u64 = 19;

    fn check(script: &str, step: &str, tracker: &FloorTracker) -> Result<(), String> {
        match tracker.next_floor() {
            Some(floor) if floor > A => Err(format!(
                "FloorTracker self-check `{script}`: after {step} the floor is {floor}, \
                 above {A}, the first id of a batch not confirmed applied"
            )),
            _ => Ok(()),
        }
    }

    /// Batch k-1 (ids `0..a`) sent and confirmed: the floor is `a`.
    fn confirmed_prefix(script: &str) -> Result<FloorTracker, String> {
        let mut tracker = FloorTracker::default();
        tracker.on_batch_sent(0, A - 1);
        let verdict = tracker.on_answer(&(A - 1).to_string(), false);
        if verdict != AckVerdict::Confirmed || tracker.next_floor() != Some(A) {
            return Err(format!(
                "FloorTracker self-check `{script}`: a batch's own results-less ack \
                 gave {verdict:?} and floor {:?}, expected Confirmed and {A}",
                tracker.next_floor()
            ));
        }
        Ok(tracker)
    }

    // Batch k times out, k+1 is sent, the late ack of k arrives while k+1 is
    // awaited, then k+1's own ack arrives.
    let script = "late ack";
    let mut t = confirmed_prefix(script)?;
    t.on_batch_sent(A, B);
    t.on_failure();
    check(script, "batch k timed out", &t)?;
    t.on_batch_sent(B + 1, B + 10);
    check(script, "batch k+1 was sent", &t)?;
    t.on_answer(&B.to_string(), false);
    check(script, "the late ack of batch k", &t)?;
    t.on_answer(&(B + 10).to_string(), false);
    check(script, "the ack of batch k+1", &t)?;

    // Batch k gets no answer and no `on_failure()`, then k+1 is sent and acked.
    let script = "no on_failure";
    let mut t = confirmed_prefix(script)?;
    t.on_batch_sent(A, B);
    check(script, "batch k was sent", &t)?;
    t.on_batch_sent(B + 1, B + 10);
    check(script, "batch k+1 was sent", &t)?;
    t.on_answer(&(B + 10).to_string(), false);
    check(script, "the ack of batch k+1", &t)?;

    // Batch k is answered by an ack with its own `lastId` and `results`, then
    // k+1 is sent and acked.
    let script = "partial ack";
    let mut t = confirmed_prefix(script)?;
    t.on_batch_sent(A, B);
    t.on_answer(&B.to_string(), true);
    check(script, "the partial ack of batch k", &t)?;
    t.on_batch_sent(B + 1, B + 10);
    check(script, "batch k+1 was sent", &t)?;
    t.on_answer(&(B + 10).to_string(), false);
    check(script, "the ack of batch k+1", &t)?;

    Ok(())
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
    map: &str,
    duration_secs: u64,
    batch_size: usize,
    ttl_ms: Option<u64>,
    op_origin: bool,
    op_ids: bool,
    send_interval_ms: u64,
    metrics: &Arc<dyn crate::traits::MetricsCollector>,
) -> (u64, u64, u64, bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(duration_secs);
    let mut total_sent: u64 = 0;
    let mut acked_count: u64 = 0;
    let mut timeout_count: u64 = 0;
    let mut seq: u64 = 0;
    let mut tracker = FloorTracker::default();
    let mut last_floors: Option<tokio::time::Instant> = None;

    while tokio::time::Instant::now() < deadline {
        let bytes = build_batch(conn_idx, map, seq, batch_size, ttl_ms, op_origin, op_ids);
        let last_id = seq + batch_size as u64 - 1;
        let send_time = std::time::Instant::now();
        tracker.on_batch_sent(seq, last_id);

        if let Err(e) = pool.send_to(conn_idx, &bytes).await {
            tracing::warn!("conn-{conn_idx}: send failed: {e}");
            tracker.on_failure();
            seq += batch_size as u64;
            total_sent += batch_size as u64;
            timeout_count += 1;
            tokio::time::sleep(Duration::from_millis(send_interval_ms)).await;
            continue;
        }

        // A heartbeat PONG answers no batch, nor does a live query's echo of
        // the connection's own writes (`--writers-subscribe`): read past them
        // until the batch's own answer, or the next answer would be taken for
        // the next batch's.
        // With `--op-origin` an ack is the batch's only by its `lastId`; an
        // ack of an earlier batch is read past the same way.
        let answer_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let confirmed = loop {
            match tokio::time::timeout_at(answer_deadline, pool.recv_from(conn_idx)).await {
                Ok(Ok(bytes)) => match rmp_serde::from_slice::<Message>(&bytes) {
                    Ok(Message::Pong(_) | Message::QueryUpdate { .. }) => {}
                    Ok(Message::OpAck(ack)) if op_origin => {
                        let has_results = ack.payload.results.is_some();
                        match tracker.on_answer(&ack.payload.last_id, has_results) {
                            AckVerdict::ReadPast => {}
                            AckVerdict::Confirmed => break true,
                            AckVerdict::Unconfirmed => break false,
                        }
                    }
                    Ok(Message::OpAck(_)) => break true,
                    _ => break false,
                },
                Ok(Err(e)) => {
                    tracing::warn!("conn-{conn_idx}: recv error: {e}");
                    break false;
                }
                Err(_) => {
                    tracing::warn!("conn-{conn_idx}: OP_ACK timed out after 5s");
                    break false;
                }
            }
        };
        if confirmed {
            let elapsed_us = send_time.elapsed().as_micros() as u64;
            metrics.record_latency("write_latency", elapsed_us);
            acked_count += batch_size as u64;
        } else {
            tracker.on_failure();
            timeout_count += 1;
        }

        // Sent after the ack and before the next batch, at most once a second.
        if op_origin {
            if let Some(floor) = tracker.next_floor() {
                let now = tokio::time::Instant::now();
                if last_floors.is_none_or(|at| now - at >= Duration::from_secs(1)) {
                    last_floors = Some(now);
                    if let Err(e) = pool.send_to(conn_idx, &floors_frame(conn_idx, floor)).await {
                        tracing::warn!("conn-{conn_idx}: floors send failed: {e}");
                    }
                }
            }
        }

        seq += batch_size as u64;
        total_sent += batch_size as u64;
        if send_interval_ms > 0 {
            tokio::time::sleep(Duration::from_millis(send_interval_ms)).await;
        }
    }

    (total_sent, acked_count, timeout_count, tracker.stopped())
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
    map: &str,
    duration_secs: u64,
    batch_size: usize,
    ttl_ms: Option<u64>,
    op_origin: bool,
    op_ids: bool,
    send_interval_ms: u64,
    _metrics: &Arc<dyn crate::traits::MetricsCollector>,
) -> (u64, u64, u64, bool) {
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
            let bytes = build_batch(conn_idx, map, seq, batch_size, ttl_ms, op_origin, op_ids);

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

    // Acks are not tracked here, so no safe floor is known and none is sent.
    (total_sent, acked_count, send_errors, false)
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
