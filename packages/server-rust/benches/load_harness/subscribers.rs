//! The subscriber arm of the open loop: reader connections holding live
//! queries on the written map, what they receive, and a check of what they
//! hold against a fresh query once the writes have stopped.
//!
//! Each reader connection has a receive task, which only reads frames off the
//! socket and stamps their arrival, and a processing task, which decodes them
//! and applies them to the reader's view. Delivery latency is taken at the
//! arrival stamp, so the harness's own decoding is not charged to the server;
//! a processing task that falls behind shows up as unread frames
//! (`reader_behind`), not as a slower server. A slow reader is throttled in its
//! receive task instead, so the server meets a socket that drains slowly; the
//! throttle ends with the window, so what the socket holds is read before the
//! check.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use hdrhistogram::Histogram;
use serde::Serialize;
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use topgun_core::messages::base::SortField;
use topgun_core::messages::{
    ChangeEventType, Message, PredicateNode, PredicateOp, Query, QueryRespPayload, QuerySubMessage,
    QuerySubPayload, SortDirection,
};
use topgun_server::service::domain::predicate::{evaluate_predicate, EvalContext};

use crate::connection_pool::ConnectionPool;
use crate::open_loop::Heartbeat;

/// The map every writer writes and every reader subscribes to.
pub const MAP: &str = "bench";

/// A reader with more unread frames than this measures its own lag, not the
/// server's (`reader_behind`).
pub const READER_BEHIND_FRAMES: i64 = 100_000;

/// The longest wait for the next snapshot or fresh result, and for quiesce,
/// before the run is given up or marked. Snapshots are waited for as long as
/// they keep coming: 10^4 live subscribes take minutes on one node.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(60);
const QUIESCE_CAP: Duration = Duration::from_secs(300);

/// Live subscribes a reader keeps unanswered at once, and how long it waits
/// for one's snapshot before sending it again. The server answers a live
/// subscribe it sheds or times out before registering it with an empty
/// snapshot and then `QUERY_SNAPSHOT_OVERFLOW`, which this harness counts as
/// a snapshot and does not resubscribe, and any other failure with
/// `QUERY_FAILED`, so an unbounded burst loses subscribes for good.
const SUBSCRIBE_WINDOW: usize = 8;
const RESUBSCRIBE_AFTER: Duration = Duration::from_secs(10);

/// Connections and in-flight one-shot queries of the fresh-query check.
const CHECK_CONNECTIONS: usize = 4;
const CHECK_IN_FLIGHT: usize = 16;

/// Rows per page of the check's read of the whole map: the server's default
/// `max_query_records`, the most one query returns.
pub const CHECK_PAGE_ROWS: u32 = 10_000;

const HIST_MAX_US: u64 = 3_600_000_000;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Which rows a subscription asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SubPredicate {
    None,
    Eq,
    Range,
}

impl std::str::FromStr for SubPredicate {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "none" => Ok(Self::None),
            "eq" => Ok(Self::Eq),
            "range" => Ok(Self::Range),
            other => Err(format!(
                "--sub-predicate {other}: expected none, eq or range"
            )),
        }
    }
}

/// `--sub-sort field:asc|desc`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubSort {
    pub field: String,
    pub descending: bool,
}

impl std::str::FromStr for SubSort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let (field, dir) = s
            .split_once(':')
            .ok_or_else(|| format!("--sub-sort {s}: expected field:asc or field:desc"))?;
        let descending = match dir {
            "asc" => false,
            "desc" => true,
            _ => return Err(format!("--sub-sort {s}: expected field:asc or field:desc")),
        };
        if field.is_empty() {
            return Err(format!("--sub-sort {s}: the field is empty"));
        }
        Ok(Self {
            field: field.to_string(),
            descending,
        })
    }
}

/// The subscriber arm's flags. `readers` is `None` when the arm is off.
#[derive(Debug, Clone, Serialize)]
pub struct SubscriberConfig {
    pub readers: Option<usize>,
    pub buckets: u64,
    pub subs_per_reader: usize,
    pub predicate: SubPredicate,
    pub sort: Option<SubSort>,
    pub limit: Option<u32>,
    pub slow_readers: usize,
    /// Subscriptions per slow reader; `subs_per_reader` when not given.
    pub slow_reader_subs: Option<usize>,
    /// A slow reader's least gap between two frames, up to the window's end;
    /// from then on it reads at full speed, so it catches up before the check.
    pub slow_reader_frame_us: u64,
    /// When above 0, a slow reader instead reads nothing from the start of
    /// the measurement window for this many milliseconds, then reads at full
    /// speed: a reader that stopped and resumed.
    pub slow_reader_stop_ms: u64,
    pub quiesce_ms: u64,
    /// Rows per page of the check's read of the whole map: [`CHECK_PAGE_ROWS`],
    /// smaller only in the self-test, so that a small map takes several pages.
    pub check_page_rows: u32,
}

impl Default for SubscriberConfig {
    fn default() -> Self {
        Self {
            readers: None,
            buckets: 100,
            subs_per_reader: 1,
            predicate: SubPredicate::None,
            sort: None,
            limit: None,
            slow_readers: 0,
            slow_reader_subs: None,
            slow_reader_frame_us: 2000,
            slow_reader_stop_ms: 0,
            quiesce_ms: 2000,
            check_page_rows: CHECK_PAGE_ROWS,
        }
    }
}

impl SubscriberConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.buckets == 0 {
            return Err("--sub-buckets must be greater than 0".into());
        }
        if self.subs_per_reader == 0 {
            return Err("--subs-per-reader must be greater than 0".into());
        }
        if self.slow_reader_subs == Some(0) {
            return Err("--slow-reader-subs must be greater than 0".into());
        }
        if self.limit == Some(0) {
            return Err("--sub-limit must be greater than 0".into());
        }
        if self.readers.is_none() && self.slow_readers > 0 {
            return Err("--slow-readers needs --subscribers".into());
        }
        Ok(())
    }

    fn slow_subs(&self) -> usize {
        self.slow_reader_subs.unwrap_or(self.subs_per_reader)
    }

    /// Subscription `i`'s query.
    pub fn query(&self, i: u64) -> Query {
        let b = self.buckets;
        let attr = |op, v: u64| PredicateNode {
            op,
            attribute: Some("bucket".into()),
            value: Some(rmpv::Value::from(v)),
            ..Default::default()
        };
        let predicate = match self.predicate {
            SubPredicate::None => None,
            SubPredicate::Eq => Some(attr(PredicateOp::Eq, i % b)),
            SubPredicate::Range => {
                let width = b.div_ceil(10);
                let x = (i * width) % b;
                Some(PredicateNode {
                    op: PredicateOp::And,
                    children: Some(vec![
                        attr(PredicateOp::Gte, x),
                        attr(PredicateOp::Lt, x + width),
                    ]),
                    ..Default::default()
                })
            }
        };
        Query {
            predicate,
            sort: self.sort.as_ref().map(|s| {
                vec![SortField {
                    field: s.field.clone(),
                    direction: if s.descending {
                        SortDirection::Desc
                    } else {
                        SortDirection::Asc
                    },
                }]
            }),
            limit: self.limit,
            ..Default::default()
        }
    }
}

// ---------------------------------------------------------------------------
// Frames
// ---------------------------------------------------------------------------

/// The `MsgPack` prefix of a `CHUNK` (`TG-WS-002`): a three-entry map whose
/// first entry is `type: "CHUNK"`.
const CHUNK_PREFIX: &[u8] = b"\x83\xa4type\xa5CHUNK";

/// Reassembles the `CHUNK`s of a chunk-capable connection into messages.
#[derive(Default)]
pub struct Reassembly {
    buf: Vec<u8>,
}

impl Reassembly {
    /// A whole message, or `None` while a chunked one is incomplete.
    pub fn push(&mut self, bytes: Vec<u8>) -> Result<Option<Vec<u8>>> {
        if !bytes.starts_with(CHUNK_PREFIX) {
            return Ok(Some(bytes));
        }
        let value = rmpv::decode::read_value(&mut bytes.as_slice())
            .map_err(|e| anyhow!("undecodable CHUNK: {e}"))?;
        let field = |name: &str| {
            value
                .as_map()
                .and_then(|m| m.iter().find(|(k, _)| k.as_str() == Some(name)))
                .map(|(_, v)| v)
        };
        let last = field("last").and_then(rmpv::Value::as_bool);
        let data = field("data").and_then(rmpv::Value::as_slice);
        let (Some(last), Some(data)) = (last, data) else {
            bail!("CHUNK without last or data");
        };
        self.buf.extend_from_slice(data);
        Ok(last.then(|| std::mem::take(&mut self.buf)))
    }
}

/// One server message, reduced to what a reader reads.
#[derive(Debug)]
pub enum ReaderFrame {
    Update {
        query_id: String,
        key: String,
        value: rmpv::Value,
        change: ChangeEventType,
    },
    Resp(QueryRespPayload),
    /// An `ERROR`, which names no query.
    Error {
        code: u32,
        message: String,
    },
    ServerEvent,
    Pong,
    Other,
}

impl ReaderFrame {
    pub fn decode(bytes: &[u8]) -> Self {
        match rmp_serde::from_slice::<Message>(bytes) {
            Ok(Message::QueryUpdate { payload }) => Self::Update {
                query_id: payload.query_id,
                key: payload.key,
                value: payload.value,
                change: payload.change_type,
            },
            Ok(Message::QueryResp(m)) => Self::Resp(m.payload),
            Ok(Message::ServerEvent { .. }) => Self::ServerEvent,
            Ok(Message::Error { payload }) => Self::Error {
                code: payload.code,
                message: payload.message,
            },
            Ok(Message::Pong(_)) => Self::Pong,
            _ => Self::Other,
        }
    }
}

/// The `t` field of a written value: its scheduled instant in µs since t0.
pub fn value_t(value: &rmpv::Value) -> Option<u64> {
    value
        .as_map()?
        .iter()
        .find(|(k, _)| k.as_str() == Some("t"))?
        .1
        .as_u64()
}

// ---------------------------------------------------------------------------
// One reader's state
// ---------------------------------------------------------------------------

/// The instants a reader measures against, fixed once every snapshot is in.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub t0: Instant,
    pub window_start: Instant,
    pub window_end: Instant,
}

/// What one reader holds and counted.
pub struct ReaderState {
    pub slow: bool,
    /// Query id → (key → value).
    pub views: HashMap<String, HashMap<String, rmpv::Value>>,
    /// Query ids whose first `QUERY_RESP` arrived.
    snapshotted: HashSet<String>,
    pub deliveries: u64,
    pub map_events: u64,
    pub frames: u64,
    pub resnapshots: u64,
    pub query_errors: u64,
    pub anomalies: u64,
    pub latency: Histogram<u64>,
    pub disconnected: bool,
    /// Query id → subscribes sent again whose answer is still expected.
    pub resent: Arc<std::sync::Mutex<HashMap<String, u32>>>,
}

impl ReaderState {
    pub fn new(slow: bool, query_ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            slow,
            views: query_ids.into_iter().map(|q| (q, HashMap::new())).collect(),
            snapshotted: HashSet::new(),
            deliveries: 0,
            map_events: 0,
            frames: 0,
            resnapshots: 0,
            query_errors: 0,
            anomalies: 0,
            latency: Histogram::new_with_bounds(1, HIST_MAX_US, 3).expect("valid bounds"),
            disconnected: false,
            resent: Arc::default(),
        }
    }

    /// Applies one message received at `at`. Returns whether it was the first
    /// snapshot of one of this reader's subscriptions. Counts and latency are
    /// taken only for frames that arrived inside the measurement window.
    pub fn apply(&mut self, frame: ReaderFrame, at: Instant, timing: Option<&Timing>) -> bool {
        let in_window = timing.is_some_and(|t| at >= t.window_start && at < t.window_end);
        match frame {
            ReaderFrame::Update {
                query_id,
                key,
                value,
                change,
            } => {
                let Some(view) = self.views.get_mut(&query_id) else {
                    self.anomalies += 1;
                    return false;
                };
                if in_window {
                    self.deliveries += 1;
                    if let (Some(timing), Some(t)) = (timing, value_t(&value)) {
                        self.latency
                            .saturating_record(delivery_latency_us(timing.t0, at, t).max(1));
                    }
                }
                match change {
                    ChangeEventType::LEAVE => {
                        view.remove(&key);
                    }
                    ChangeEventType::ENTER | ChangeEventType::UPDATE => {
                        view.insert(key, value);
                    }
                }
                false
            }
            ReaderFrame::Resp(resp) => {
                let Some(view) = self.views.get_mut(&resp.query_id) else {
                    self.anomalies += 1;
                    return false;
                };
                if resp.error.is_some() || resp.code.is_some() {
                    self.query_errors += 1;
                    return false;
                }
                *view = resp.results.into_iter().map(|e| (e.key, e.value)).collect();
                if self.snapshotted.insert(resp.query_id.clone()) {
                    return true;
                }
                // The answer to a subscribe sent again lands within seconds of
                // it, before the window; it is not a re-snapshot.
                let before_window = timing.is_none_or(|t| at < t.window_start);
                let mut resent = self.resent.lock().expect("resent map");
                match resent.get_mut(&resp.query_id) {
                    Some(n) if *n > 0 && before_window => *n -= 1,
                    _ => self.resnapshots += 1,
                }
                false
            }
            ReaderFrame::ServerEvent => {
                if in_window {
                    self.map_events += 1;
                }
                false
            }
            ReaderFrame::Pong => false,
            ReaderFrame::Error { .. } | ReaderFrame::Other => {
                self.anomalies += 1;
                false
            }
        }
    }
}

/// A delivery's latency: from the write's scheduled instant (`t`, µs since
/// `t0`) to the frame's arrival at the reader.
pub fn delivery_latency_us(t0: Instant, received_at: Instant, t: u64) -> u64 {
    let since_t0 =
        u64::try_from(received_at.saturating_duration_since(t0).as_micros()).unwrap_or(u64::MAX);
    since_t0.saturating_sub(t)
}

// ---------------------------------------------------------------------------
// The reader set
// ---------------------------------------------------------------------------

struct Shared {
    timing: OnceLock<Timing>,
    snapshots: AtomicU64,
    snapshot_notify: Notify,
    /// Frames no reader could attribute, e.g. an `ERROR` shedding a subscribe.
    anomalies: AtomicU64,
    /// Nanoseconds since `epoch` of the last non-`PONG` frame any reader got.
    last_frame_ns: AtomicU64,
    epoch: Instant,
}

struct Reader {
    recv: JoinHandle<()>,
    process: JoinHandle<ReaderState>,
    backlog: Arc<AtomicI64>,
    max_backlog: Arc<AtomicI64>,
    _heartbeat: Heartbeat,
}

/// The running readers of one run.
pub struct ReaderSet {
    readers: Vec<Reader>,
    shared: Arc<Shared>,
    subscriptions: u64,
    /// Snapshots received when the subscribe phase returned.
    pub snapshots_at_warmup_start: u64,
}

/// Every subscription with its index and owning reader.
fn plan(config: &SubscriberConfig) -> Vec<(usize, bool, Vec<u64>)> {
    let n = config.readers.unwrap_or(0);
    let m = config.subs_per_reader as u64;
    let mut out: Vec<(usize, bool, Vec<u64>)> = (0..n)
        .map(|r| (r, false, (r as u64 * m..(r as u64 + 1) * m).collect()))
        .collect();
    let base = n as u64 * m;
    let ms = config.slow_subs() as u64;
    for s in 0..config.slow_readers {
        let first = base + s as u64 * ms;
        out.push((n + s, true, (first..first + ms).collect()));
    }
    out
}

fn sub_id(i: u64) -> String {
    format!("sub-{i}")
}

fn query_sub(query_id: String, query: Query, snapshot_only: bool) -> Vec<u8> {
    rmp_serde::to_vec_named(&Message::QuerySub(QuerySubMessage {
        payload: QuerySubPayload {
            query_id,
            map_name: MAP.to_string(),
            query,
            fields: None,
            snapshot_only,
        },
    }))
    .expect("serialize QUERY_SUB")
}

impl ReaderSet {
    /// Opens the readers, subscribes every subscription and returns once every
    /// snapshot is in (or fails once none has arrived for [`SNAPSHOT_TIMEOUT`]).
    pub async fn start(
        addr: SocketAddr,
        jwt_secret: &str,
        config: &SubscriberConfig,
    ) -> Result<Self> {
        let plan = plan(config);
        let pool = Arc::new(ConnectionPool::new(addr, plan.len(), jwt_secret).await?);
        let shared = Arc::new(Shared {
            timing: OnceLock::new(),
            snapshots: AtomicU64::new(0),
            anomalies: AtomicU64::new(0),
            snapshot_notify: Notify::new(),
            last_frame_ns: AtomicU64::new(0),
            epoch: Instant::now(),
        });
        let mut readers = Vec::with_capacity(plan.len());
        let mut subscribing = tokio::task::JoinSet::new();
        let mut subscriptions = 0;
        for (conn, slow, subs) in plan {
            let snapshotted = Arc::new(std::sync::Mutex::new(HashSet::new()));
            let state = ReaderState::new(slow, subs.iter().map(|i| sub_id(*i)));
            let resent = Arc::clone(&state.resent);
            readers.push(spawn_reader(
                Arc::clone(&pool),
                conn,
                state,
                (config.slow_reader_frame_us, config.slow_reader_stop_ms),
                Arc::clone(&shared),
                Arc::clone(&snapshotted),
            ));
            subscriptions += subs.len() as u64;
            subscribing.spawn(subscribe_reader(
                Arc::clone(&pool),
                conn,
                subs,
                config.clone(),
                snapshotted,
                resent,
                Arc::clone(&shared),
            ));
        }
        let mut set = Self {
            readers,
            shared,
            subscriptions,
            snapshots_at_warmup_start: 0,
        };
        let waited = set.wait_for_snapshots().await;
        subscribing.abort_all();
        waited?;
        set.snapshots_at_warmup_start = set.shared.snapshots.load(Ordering::Acquire);
        Ok(set)
    }

    async fn wait_for_snapshots(&self) -> Result<()> {
        loop {
            let notified = self.shared.snapshot_notify.notified();
            if self.shared.snapshots.load(Ordering::Acquire) >= self.subscriptions {
                return Ok(());
            }
            if tokio::time::timeout(SNAPSHOT_TIMEOUT, notified)
                .await
                .is_err()
            {
                bail!(
                    "{} of {} subscription snapshots arrived, then none for {:?} \
                     ({} frames no reader could attribute)",
                    self.shared.snapshots.load(Ordering::Acquire),
                    self.subscriptions,
                    SNAPSHOT_TIMEOUT,
                    self.shared.anomalies.load(Ordering::Acquire)
                );
            }
        }
    }

    pub fn subscriptions(&self) -> u64 {
        self.subscriptions
    }

    /// Fixes the instants deliveries are measured against.
    pub fn set_timing(&self, timing: Timing) {
        let _ = self.shared.timing.set(timing);
    }

    /// Waits until no reader has received a frame (other than `PONG`) for
    /// `quiesce`, with nothing left unread. Returns whether that happened
    /// before [`QUIESCE_CAP`], and how long it took.
    pub async fn quiesce(&self, quiesce: Duration) -> (bool, Duration) {
        let start = Instant::now();
        loop {
            let last = self.shared.epoch
                + Duration::from_nanos(self.shared.last_frame_ns.load(Ordering::Acquire));
            let idle = Instant::now().saturating_duration_since(last.max(start));
            let unread = self
                .readers
                .iter()
                .any(|r| r.backlog.load(Ordering::Acquire) > 0);
            if idle >= quiesce && !unread {
                return (true, start.elapsed());
            }
            if start.elapsed() >= QUIESCE_CAP {
                return (false, start.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Stops every reader and returns their states and the most unread frames
    /// any reader had.
    pub async fn stop(self) -> Result<(Vec<ReaderState>, i64)> {
        let mut states = Vec::with_capacity(self.readers.len());
        let mut max_backlog = 0;
        for reader in self.readers {
            reader.recv.abort();
            let _ = reader.recv.await;
            states.push(reader.process.await?);
            max_backlog = max_backlog.max(reader.max_backlog.load(Ordering::Acquire));
        }
        Ok((states, max_backlog))
    }
}

/// Sends one reader's live subscribes, at most [`SUBSCRIBE_WINDOW`]
/// unanswered at once, sending again one unanswered for
/// [`RESUBSCRIBE_AFTER`]; ends once every one has its snapshot.
async fn subscribe_reader(
    pool: Arc<ConnectionPool>,
    conn: usize,
    subs: Vec<u64>,
    config: SubscriberConfig,
    snapshotted: Arc<std::sync::Mutex<HashSet<String>>>,
    resent: Arc<std::sync::Mutex<HashMap<String, u32>>>,
    shared: Arc<Shared>,
) -> Result<()> {
    let mut pending: VecDeque<u64> = subs.into();
    let mut unanswered: Vec<(u64, Instant)> = Vec::new();
    loop {
        let notified = shared.snapshot_notify.notified();
        {
            let done = snapshotted.lock().expect("snapshot set");
            unanswered.retain(|(i, _)| !done.contains(&sub_id(*i)));
        }
        while unanswered.len() < SUBSCRIBE_WINDOW {
            let Some(i) = pending.pop_front() else {
                break;
            };
            pool.send_to(conn, &query_sub(sub_id(i), config.query(i), false))
                .await?;
            unanswered.push((i, Instant::now()));
        }
        if unanswered.is_empty() {
            return Ok(());
        }
        for (i, sent) in &mut unanswered {
            if sent.elapsed() >= RESUBSCRIBE_AFTER {
                *resent
                    .lock()
                    .expect("resent map")
                    .entry(sub_id(*i))
                    .or_default() += 1;
                pool.send_to(conn, &query_sub(sub_id(*i), config.query(*i), false))
                    .await?;
                *sent = Instant::now();
            }
        }
        let _ = tokio::time::timeout(Duration::from_millis(100), notified).await;
    }
}

enum Inbound {
    Frame(Instant, Vec<u8>),
    Disconnected,
}

fn spawn_reader(
    pool: Arc<ConnectionPool>,
    conn: usize,
    mut state: ReaderState,
    (slow_frame_us, slow_stop_ms): (u64, u64),
    shared: Arc<Shared>,
    snapshotted: Arc<std::sync::Mutex<HashSet<String>>>,
) -> Reader {
    let slow = state.slow;
    let (tx, mut rx) = mpsc::unbounded_channel::<Inbound>();
    let backlog = Arc::new(AtomicI64::new(0));
    let max_backlog = Arc::new(AtomicI64::new(0));
    let heartbeat = Heartbeat::start(Arc::clone(&pool), conn);

    let recv = {
        let (backlog, max_backlog) = (Arc::clone(&backlog), Arc::clone(&max_backlog));
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let frame_gap = Duration::from_micros(slow_frame_us);
            let mut next_read = Instant::now();
            let mut stopped = false;
            loop {
                if slow && slow_stop_ms > 0 {
                    // Stopped once, for the stated span from the window's start.
                    // Entered once the window has begun: the reader reads through
                    // warm-up, and a late first frame does not stretch the stop.
                    let begun = shared
                        .timing
                        .get()
                        .filter(|timing| Instant::now() >= timing.window_start);
                    if let (false, Some(timing)) = (stopped, begun) {
                        let until = timing.window_start + Duration::from_millis(slow_stop_ms);
                        tokio::time::sleep_until(until).await;
                        stopped = true;
                    }
                } else if slow {
                    // Slow through the window only: at its pace, what the kernel
                    // holds for it arrives long after quiesce and the check.
                    let end = shared.timing.get().map(|t| t.window_end);
                    tokio::time::sleep_until(end.map_or(next_read, |end| next_read.min(end))).await;
                }
                let Ok(bytes) = pool.recv_from(conn).await else {
                    let _ = tx.send(Inbound::Disconnected);
                    return;
                };
                let at = Instant::now();
                if slow && slow_stop_ms == 0 {
                    next_read = (next_read + frame_gap).max(at);
                }
                let n = backlog.fetch_add(1, Ordering::AcqRel) + 1;
                max_backlog.fetch_max(n, Ordering::AcqRel);
                if tx.send(Inbound::Frame(at, bytes)).is_err() {
                    return;
                }
            }
        })
    };

    let process = {
        let backlog = Arc::clone(&backlog);
        tokio::spawn(async move {
            let mut reassembly = Reassembly::default();
            while let Some(inbound) = rx.recv().await {
                let (at, bytes) = match inbound {
                    Inbound::Frame(at, bytes) => (at, bytes),
                    Inbound::Disconnected => {
                        state.disconnected = true;
                        break;
                    }
                };
                let message = reassembly.push(bytes);
                let frame = match message {
                    Ok(Some(message)) => Some(ReaderFrame::decode(&message)),
                    Ok(None) => None,
                    Err(_) => Some(ReaderFrame::Other),
                };
                if let Some(frame) = frame {
                    state.frames += 1;
                    if !matches!(frame, ReaderFrame::Pong) {
                        let ns =
                            u64::try_from(at.saturating_duration_since(shared.epoch).as_nanos())
                                .unwrap_or(u64::MAX);
                        shared.last_frame_ns.fetch_max(ns, Ordering::AcqRel);
                    }
                    let resp_id = match &frame {
                        ReaderFrame::Resp(resp) => Some(resp.query_id.clone()),
                        _ => None,
                    };
                    let anomalies = state.anomalies;
                    let first_snapshot = state.apply(frame, at, shared.timing.get());
                    shared
                        .anomalies
                        .fetch_add(state.anomalies - anomalies, Ordering::AcqRel);
                    if first_snapshot {
                        if let Some(id) = resp_id {
                            snapshotted.lock().expect("snapshot set").insert(id);
                        }
                        shared.snapshots.fetch_add(1, Ordering::AcqRel);
                        shared.snapshot_notify.notify_waiters();
                    }
                }
                backlog.fetch_sub(1, Ordering::AcqRel);
            }
            state
        })
    };

    Reader {
        recv,
        process,
        backlog,
        max_backlog,
        _heartbeat: heartbeat,
    }
}

// ---------------------------------------------------------------------------
// The fresh-query check
// ---------------------------------------------------------------------------

/// How one view compares with a fresh query of the same query.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ViewDiff {
    /// Keys missing from either side, plus keys present on both with
    /// different values.
    pub mismatches: u64,
}

/// A value with every map's entries in key order: a client reads a map as an
/// object, and the server does not keep one field order on every path (a
/// fresh query's rows come back with their fields sorted).
fn canonical(value: &rmpv::Value) -> rmpv::Value {
    match value {
        rmpv::Value::Map(entries) => {
            let mut entries: Vec<(rmpv::Value, rmpv::Value)> = entries
                .iter()
                .map(|(k, v)| (canonical(k), canonical(v)))
                .collect();
            entries.sort_by_cached_key(|(k, _)| k.to_string());
            rmpv::Value::Map(entries)
        }
        rmpv::Value::Array(items) => rmpv::Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Compares a reader's view with a fresh result, by key and by value.
pub fn compare_view(
    view: &HashMap<String, rmpv::Value>,
    fresh: &HashMap<String, rmpv::Value>,
) -> ViewDiff {
    let mut mismatches = 0;
    for (key, value) in view {
        if fresh.get(key).map(canonical) != Some(canonical(value)) {
            mismatches += 1;
        }
    }
    mismatches += fresh.keys().filter(|k| !view.contains_key(*k)).count() as u64;
    ViewDiff { mismatches }
}

/// A fresh result the check cannot compare: the server cut it short of what
/// the query asks for (`max_query_records`), which `has_more` with fewer rows
/// than the limit, or with no limit, tells.
fn truncated(query: &Query, resp: &QueryRespPayload) -> bool {
    resp.has_more == Some(true)
        && query
            .limit
            .is_none_or(|limit| resp.results.len() < limit as usize)
}

/// Runs one one-shot query per subscription index, `CHECK_IN_FLIGHT` at a
/// time on each of `CHECK_CONNECTIONS` connections.
async fn fresh_results(
    addr: SocketAddr,
    jwt_secret: &str,
    config: &SubscriberConfig,
    indices: Vec<u64>,
) -> Result<HashMap<u64, QueryRespPayload>> {
    if indices.is_empty() {
        return Ok(HashMap::new());
    }
    let conns = CHECK_CONNECTIONS.min(indices.len());
    let pool = Arc::new(ConnectionPool::new(addr, conns, jwt_secret).await?);
    let queue = Arc::new(Mutex::new(indices.into_iter().collect::<VecDeque<u64>>()));
    let mut tasks = tokio::task::JoinSet::new();
    for conn in 0..conns {
        let (pool, queue, config) = (Arc::clone(&pool), Arc::clone(&queue), config.clone());
        tasks.spawn(async move {
            let _heartbeat = Heartbeat::start(Arc::clone(&pool), conn);
            let mut out = HashMap::new();
            let mut in_flight = 0usize;
            let mut reassembly = Reassembly::default();
            loop {
                while in_flight < CHECK_IN_FLIGHT {
                    let Some(i) = queue.lock().await.pop_front() else {
                        break;
                    };
                    pool.send_to(
                        conn,
                        &query_sub(format!("fresh-{i}"), config.query(i), true),
                    )
                    .await?;
                    in_flight += 1;
                }
                if in_flight == 0 {
                    return Ok::<_, anyhow::Error>(out);
                }
                let bytes = tokio::time::timeout(SNAPSHOT_TIMEOUT, pool.recv_from(conn))
                    .await
                    .map_err(|_| anyhow!("a fresh query was not answered in time"))??;
                let Some(message) = reassembly.push(bytes)? else {
                    continue;
                };
                let resp = match ReaderFrame::decode(&message) {
                    ReaderFrame::Resp(resp) => resp,
                    ReaderFrame::Error { code, message } => {
                        bail!("a fresh query was answered with ERROR {code}: {message}")
                    }
                    _ => continue,
                };
                {
                    let i: u64 = resp
                        .query_id
                        .strip_prefix("fresh-")
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| anyhow!("unexpected query id {}", resp.query_id))?;
                    if resp.error.is_some() || resp.code.is_some() {
                        bail!("fresh query {i} refused: {:?} {:?}", resp.code, resp.error);
                    }
                    out.insert(i, resp);
                    in_flight -= 1;
                }
            }
        });
    }
    let mut all = HashMap::new();
    while let Some(joined) = tasks.join_next().await {
        all.extend(joined??);
    }
    Ok(all)
}

/// The whole map, read once in pages of `page_rows` rows sorted by `bucket`.
/// The server breaks a tie of sort values by key and continues a cursor after
/// the page's last row, so the pages hold every row once; a key that comes
/// twice fails the read. Run after quiesce, when nothing writes.
async fn whole_map(
    addr: SocketAddr,
    jwt_secret: &str,
    page_rows: u32,
) -> Result<HashMap<String, rmpv::Value>> {
    let pool = Arc::new(ConnectionPool::new(addr, 1, jwt_secret).await?);
    let _heartbeat = Heartbeat::start(Arc::clone(&pool), 0);
    let mut reassembly = Reassembly::default();
    let mut rows = HashMap::new();
    let mut cursor = None;
    for page in 0u64.. {
        let id = format!("whole-{page}");
        let query = Query {
            sort: Some(vec![SortField {
                field: "bucket".into(),
                direction: SortDirection::Asc,
            }]),
            limit: Some(page_rows),
            cursor: cursor.take(),
            ..Default::default()
        };
        pool.send_to(0, &query_sub(id.clone(), query, true)).await?;
        let resp = loop {
            let bytes = tokio::time::timeout(SNAPSHOT_TIMEOUT, pool.recv_from(0))
                .await
                .map_err(|_| anyhow!("page {page} of the map was not answered in time"))??;
            let Some(message) = reassembly.push(bytes)? else {
                continue;
            };
            match ReaderFrame::decode(&message) {
                ReaderFrame::Resp(resp) if resp.query_id == id => break resp,
                ReaderFrame::Error { code, message } => {
                    bail!("page {page} of the map was answered with ERROR {code}: {message}")
                }
                _ => {}
            }
        };
        if resp.error.is_some() || resp.code.is_some() {
            bail!(
                "page {page} of the map refused: {:?} {:?}",
                resp.code,
                resp.error
            );
        }
        let empty = resp.results.is_empty();
        for entry in resp.results {
            if rows.insert(entry.key.clone(), entry.value).is_some() {
                bail!("the map read returned {} twice", entry.key);
            }
        }
        if resp.has_more != Some(true) {
            return Ok(rows);
        }
        if empty {
            bail!("page {page} of the map is empty but says more rows follow");
        }
        cursor = Some(
            resp.next_cursor
                .ok_or_else(|| anyhow!("page {page} of the map has more rows and no cursor"))?,
        );
    }
    unreachable!("the page counter does not run out")
}

/// The rows of `rows` each query's predicate matches, by the server's own
/// evaluator; the queries are spread over the cores, since every one reads
/// every row.
fn filter_views(
    rows: &[(String, rmpv::Value)],
    queries: &[(u64, Option<PredicateNode>)],
) -> HashMap<u64, HashMap<String, rmpv::Value>> {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let per_thread = queries.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let parts: Vec<_> = queries
            .chunks(per_thread)
            .map(|part| {
                scope.spawn(move || {
                    part.iter()
                        .map(|(i, predicate)| {
                            let matched = rows
                                .iter()
                                .filter(|(_, value)| {
                                    predicate.as_ref().is_none_or(|p| {
                                        evaluate_predicate(p, &EvalContext::data_only(value))
                                    })
                                })
                                .cloned()
                                .collect();
                            (*i, matched)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        parts
            .into_iter()
            .flat_map(|part| part.join().expect("a filter thread panicked"))
            .collect()
    })
}

/// The outcome of comparing every view with a fresh query.
#[derive(Debug, Default, Clone, Serialize)]
pub struct CheckOutcome {
    pub view_mismatches: u64,
    pub views_checked: u64,
    /// Views of connected readers whose fresh result was truncated.
    pub views_unchecked: u64,
    /// Why the fresh queries could not be run, when they could not.
    pub error: Option<String>,
    /// Views of readers the server disconnected: not compared, since a
    /// disconnected reader is behind by design; the disconnect itself is
    /// reported (and invalidates the run unless the reader is slow).
    pub views_disconnected: u64,
}

pub async fn check_views(
    addr: SocketAddr,
    jwt_secret: &str,
    config: &SubscriberConfig,
    states: &[ReaderState],
) -> Result<CheckOutcome> {
    let mut outcome = CheckOutcome::default();
    let mut wanted = Vec::new();
    for state in states {
        for id in state.views.keys() {
            let i: u64 = id
                .strip_prefix("sub-")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| anyhow!("unexpected subscription id {id}"))?;
            if state.disconnected {
                outcome.views_disconnected += 1;
            } else {
                wanted.push(i);
            }
        }
    }
    // A query whose result is a set (no sort, no limit) is checked against one
    // read of the whole map, filtered by the server's own predicate evaluator.
    // A query of its own per subscription scans the whole map each time, which
    // at 10^4 subscriptions over the 4·10^5 rows of a 10^4 writes/s run does not
    // finish. A sorted or limited query keeps its own query: which rows its
    // page holds is the server's to say.
    let (set, ordered): (Vec<u64>, Vec<u64>) = wanted.iter().copied().partition(|&i| {
        let query = config.query(i);
        query.sort.is_none() && query.limit.is_none()
    });
    let read = async {
        let expected = if set.is_empty() {
            HashMap::new()
        } else {
            let rows: Vec<(String, rmpv::Value)> =
                whole_map(addr, jwt_secret, config.check_page_rows)
                    .await?
                    .into_iter()
                    .collect();
            let queries: Vec<(u64, Option<PredicateNode>)> = set
                .iter()
                .map(|&i| (i, config.query(i).predicate))
                .collect();
            tokio::task::spawn_blocking(move || filter_views(&rows, &queries)).await?
        };
        let fresh = fresh_results(addr, jwt_secret, config, ordered.clone()).await?;
        Ok::<_, anyhow::Error>((expected, fresh))
    };
    let (expected, fresh) = match read.await {
        Ok(read) => read,
        Err(e) => {
            // The run's own figures stand; only its views go unchecked.
            outcome.views_unchecked = wanted.len() as u64;
            outcome.error = Some(format!("{e:#}"));
            return Ok(outcome);
        }
    };
    for state in states {
        if state.disconnected {
            continue;
        }
        for (id, view) in &state.views {
            let i: u64 = id["sub-".len()..].parse()?;
            let own;
            let fresh_view = if let Some(rows) = expected.get(&i) {
                rows
            } else {
                let resp = fresh
                    .get(&i)
                    .ok_or_else(|| anyhow!("no fresh result for {id}"))?;
                if truncated(&config.query(i), resp) {
                    outcome.views_unchecked += 1;
                    continue;
                }
                own = resp
                    .results
                    .iter()
                    .map(|e| (e.key.clone(), e.value.clone()))
                    .collect::<HashMap<String, rmpv::Value>>();
                &own
            };
            outcome.view_mismatches += compare_view(view, fresh_view).mismatches;
            outcome.views_checked += 1;
        }
    }
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Server metrics
// ---------------------------------------------------------------------------

/// The live-delivery series of one recorder render; a family the server does
/// not register is `null`.
#[derive(Debug, Default, Clone, Serialize)]
pub struct ServerMetrics {
    pub live_event_loss_disconnects_total: Option<BTreeMap<String, f64>>,
    pub live_resnapshots: Option<BTreeMap<String, f64>>,
    pub fanout_lane: Option<BTreeMap<String, f64>>,
    pub live_stage: Option<BTreeMap<String, f64>>,
}

/// Every sample whose series name starts with `prefix`, keyed by the series
/// (name and labels); `None` when there is none.
pub fn scrape_family(render: &str, prefix: &str) -> Option<BTreeMap<String, f64>> {
    let family: BTreeMap<String, f64> = render
        .lines()
        .filter(|l| l.starts_with(prefix))
        .filter_map(|l| {
            let (series, value) = l.rsplit_once(' ')?;
            Some((series.to_string(), value.trim().parse().ok()?))
        })
        .collect();
    (!family.is_empty()).then_some(family)
}

impl ServerMetrics {
    pub fn scrape(render: &str) -> Self {
        Self {
            live_event_loss_disconnects_total: scrape_family(
                render,
                "topgun_live_event_loss_disconnects_total",
            ),
            live_resnapshots: scrape_family(render, "topgun_live_resnapshots_"),
            fanout_lane: scrape_family(render, "topgun_fanout_lane_"),
            live_stage: scrape_family(render, "topgun_live_stage_"),
        }
    }
}

// ---------------------------------------------------------------------------
// The arm's measurement and report block
// ---------------------------------------------------------------------------

/// Everything the subscriber arm measured.
pub struct SubscriberMeasurement {
    pub subscriptions: u64,
    pub snapshots_at_warmup_start: u64,
    pub states: Vec<ReaderState>,
    pub max_unread_frames: i64,
    pub quiesced: bool,
    pub quiesce_wait: Duration,
    pub check: CheckOutcome,
    pub metrics: ServerMetrics,
    /// Whether the server under test is built from the sources of
    /// [`BEFORE_SERVER`]; `None` when `git` could not tell.
    pub before_server: Option<bool>,
    pub harness_wake_lag: HarnessWakeLag,
}

/// The writers' wake lag over warm-up and window against its bound
/// (`--max-wake-lag-ms`): a harness that kept its own schedule through
/// warm-up, when the before server drops readers, also kept reading them.
#[derive(Debug, Clone, Copy)]
pub struct HarnessWakeLag {
    pub p999_us: u64,
    pub samples: u64,
    pub max_ms: u64,
}

impl HarnessWakeLag {
    /// Within the bound, on at least one sample: no sample shows nothing.
    pub fn ok(&self) -> bool {
        self.samples > 0 && self.p999_us <= self.max_ms.saturating_mul(1000)
    }
}

/// The server sources the "before" figures are taken on. That server drops a
/// reader at its first lost live event (`TG-LIVE-003`), which at the matrix
/// rate is the measured outcome, not a broken run.
pub const BEFORE_SERVER: &str = "e040f7ee";

/// The outbound channel capacity of a connection on [`BEFORE_SERVER`]. A
/// reader whose own unread frames reached it may have stopped reading
/// itself, so its disconnect is the harness's, not the server's.
const BEFORE_CHANNEL_CAPACITY: i64 = 256;

/// Whether the server sources this binary was compiled from equal
/// [`BEFORE_SERVER`]'s: `src` of the crate's own directory (not the process's
/// working directory, which may be another checkout) has no change against
/// it and no untracked file. `None` when `git` cannot answer.
pub fn server_src_is_before() -> Option<bool> {
    src_matches(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
        BEFORE_SERVER,
    )
}

/// Whether `dir/src` equals `base`'s, untracked files included.
fn src_matches(dir: &std::path::Path, base: &str) -> Option<bool> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .ok()
    };
    let diff = git(&["diff", "--quiet", base, "--", "src"])?;
    let same = match diff.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => return None,
    };
    let status = git(&["status", "--porcelain", "--", "src"])?;
    if !status.status.success() {
        return None;
    }
    Some(same && status.stdout.is_empty())
}

/// The "before" server's recorded outcome of an arm whose readers it
/// dropped: every disconnect the server counted was `channel_full`, and no
/// reader's own backlog reached the channel capacity.
#[derive(Debug, Clone, Serialize)]
pub struct BeforeOutcome {
    pub kind: &'static str,
    pub disconnects: u64,
    pub slow_reader_disconnects: u64,
    pub channel_full: u64,
    pub max_unread_frames: i64,
}

/// The mechanical predicate of [`BeforeOutcome`]; `None` when it does not
/// hold or nothing was disconnected.
pub fn before_outcome(
    before_server: Option<bool>,
    disconnects: u64,
    slow_reader_disconnects: u64,
    metrics: &ServerMetrics,
    max_unread_frames: i64,
    harness_ok: bool,
) -> Option<BeforeOutcome> {
    let total = disconnects + slow_reader_disconnects;
    let losses = metrics.live_event_loss_disconnects_total.as_ref()?;
    let (mut channel_full, mut other) = (0u64, 0u64);
    for (series, value) in losses {
        if series.contains("cause=\"channel_full\"") {
            channel_full += *value as u64;
        } else {
            other += *value as u64;
        }
    }
    let holds = before_server == Some(true)
        && total > 0
        && other == 0
        && channel_full >= total
        && max_unread_frames < BEFORE_CHANNEL_CAPACITY
        && harness_ok;
    holds.then_some(BeforeOutcome {
        kind: "readers_disconnected",
        disconnects,
        slow_reader_disconnects,
        channel_full,
        max_unread_frames,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct DeliveryLatency {
    pub count: u64,
    pub p50: u64,
    pub p99: u64,
    pub p999: u64,
    pub max: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlowReaders {
    pub readers: usize,
    pub frames: u64,
    pub resnapshots: u64,
    pub disconnects: u64,
}

/// The report's `subscribers` block.
#[derive(Debug, Clone, Serialize)]
pub struct SubscribersBlock {
    pub config: SubscriberConfig,
    pub subscriptions: u64,
    pub snapshots_at_warmup_start: u64,
    /// `QUERY_UPDATE` frames of the non-slow readers inside the window.
    pub deliveries: u64,
    pub deliveries_per_sec: f64,
    /// `SERVER_EVENT` frames of the non-slow readers inside the window.
    pub map_events: u64,
    pub map_events_per_sec: f64,
    pub delivery_latency_us: DeliveryLatency,
    pub resnapshots: u64,
    /// Non-slow readers the server disconnected.
    pub disconnects: u64,
    pub query_errors: u64,
    pub protocol_anomalies: u64,
    pub slow_readers: SlowReaders,
    pub max_unread_frames: i64,
    pub quiesced: bool,
    pub quiesce_wait_ms: u64,
    pub view_mismatches: u64,
    pub views_checked: u64,
    pub views_unchecked: u64,
    pub views_disconnected: u64,
    pub server_metrics: ServerMetrics,
    pub before_server: Option<bool>,
    /// The writers' wake lag p99.9 over warm-up and window, and whether it is
    /// within `--max-wake-lag-ms` (else `generator_saturated`).
    pub harness_wake_lag_warmup_window_p999_ms: f64,
    pub harness_wake_lag_warmup_window_samples: u64,
    pub harness_wake_lag_ok: bool,
    /// Why the fresh-query check could not run; its views count as unchecked.
    pub check_error: Option<String>,
    /// Set when the "before" server dropped readers (see [`before_outcome`]);
    /// those disconnects then do not invalidate the run.
    pub before_outcome: Option<BeforeOutcome>,
}

impl SubscribersBlock {
    pub fn of(m: &SubscriberMeasurement, config: &SubscriberConfig, duration_secs: u64) -> Self {
        let mut latency = Histogram::<u64>::new_with_bounds(1, HIST_MAX_US, 3).expect("bounds");
        let (mut deliveries, mut map_events, mut resnapshots, mut disconnects) = (0, 0, 0, 0);
        let (mut query_errors, mut anomalies) = (0, 0);
        let mut slow = SlowReaders {
            readers: 0,
            frames: 0,
            resnapshots: 0,
            disconnects: 0,
        };
        for s in &m.states {
            query_errors += s.query_errors;
            anomalies += s.anomalies;
            if s.slow {
                slow.readers += 1;
                slow.frames += s.frames;
                slow.resnapshots += s.resnapshots;
                slow.disconnects += u64::from(s.disconnected);
                continue;
            }
            latency.add(&s.latency).expect("same bounds");
            deliveries += s.deliveries;
            map_events += s.map_events;
            resnapshots += s.resnapshots;
            disconnects += u64::from(s.disconnected);
        }
        let secs = duration_secs as f64;
        let harness_wake_lag_ok = m.harness_wake_lag.ok();
        let before_outcome = before_outcome(
            m.before_server,
            disconnects,
            slow.disconnects,
            &m.metrics,
            m.max_unread_frames,
            harness_wake_lag_ok,
        );
        Self {
            config: config.clone(),
            subscriptions: m.subscriptions,
            snapshots_at_warmup_start: m.snapshots_at_warmup_start,
            deliveries,
            deliveries_per_sec: deliveries as f64 / secs,
            map_events,
            map_events_per_sec: map_events as f64 / secs,
            delivery_latency_us: DeliveryLatency {
                count: latency.len(),
                p50: latency.value_at_quantile(0.50),
                p99: latency.value_at_quantile(0.99),
                p999: latency.value_at_quantile(0.999),
                max: latency.max(),
            },
            resnapshots,
            disconnects,
            query_errors,
            protocol_anomalies: anomalies,
            slow_readers: slow,
            max_unread_frames: m.max_unread_frames,
            quiesced: m.quiesced,
            quiesce_wait_ms: m.quiesce_wait.as_millis() as u64,
            view_mismatches: m.check.view_mismatches,
            views_checked: m.check.views_checked,
            views_unchecked: m.check.views_unchecked,
            views_disconnected: m.check.views_disconnected,
            server_metrics: m.metrics.clone(),
            before_server: m.before_server,
            harness_wake_lag_warmup_window_p999_ms: m.harness_wake_lag.p999_us as f64 / 1000.0,
            harness_wake_lag_warmup_window_samples: m.harness_wake_lag.samples,
            harness_wake_lag_ok,
            check_error: m.check.error.clone(),
            before_outcome,
        }
    }

    /// The validity reasons this block adds.
    pub fn invalid_reasons(&self) -> Vec<&'static str> {
        let mut reasons = Vec::new();
        if self.max_unread_frames > READER_BEHIND_FRAMES {
            reasons.push("reader_behind");
        }
        if self.view_mismatches > 0 {
            reasons.push("view_mismatch");
        }
        if self.disconnects > 0 && self.before_outcome.is_none() {
            reasons.push("disconnect");
        }
        if !self.quiesced {
            reasons.push("not_quiesced");
        }
        if self.views_unchecked > 0 {
            reasons.push("view_unchecked");
        }
        reasons
    }
}

// ---------------------------------------------------------------------------
// Self-tests
// ---------------------------------------------------------------------------

fn update_frame(query_id: &str, key: &str, t: u64, change: ChangeEventType) -> Vec<u8> {
    rmp_serde::to_vec_named(&Message::QueryUpdate {
        payload: topgun_core::messages::QueryUpdatePayload {
            query_id: query_id.to_string(),
            key: key.to_string(),
            value: rmpv::Value::Map(vec![
                (rmpv::Value::from("v"), rmpv::Value::from(1)),
                (rmpv::Value::from("t"), rmpv::Value::from(t)),
            ]),
            change_type: change,
            stamp: None,
        },
    })
    .expect("serialize QUERY_UPDATE")
}

/// A delivery of a value written for `t` = 1 000 µs, received 5 000 µs after
/// t0, is recorded as 4 000 µs: from the write's schedule, not from anything
/// the server or the reader did.
pub fn delivery_latency_is_from_the_scheduled_instant() {
    let t0 = Instant::now();
    let timing = Timing {
        t0,
        window_start: t0,
        window_end: t0 + Duration::from_secs(1),
    };
    let mut state = ReaderState::new(false, ["q".to_string()]);
    let frame = ReaderFrame::decode(&update_frame("q", "k", 1_000, ChangeEventType::ENTER));
    state.apply(frame, t0 + Duration::from_micros(5_000), Some(&timing));
    assert_eq!(state.deliveries, 1);
    assert_eq!(state.latency.len(), 1);
    let recorded = state.latency.max();
    assert!(
        (3_990..=4_010).contains(&recorded),
        "recorded {recorded} us, expected 4000"
    );
    assert_eq!(state.views["q"].len(), 1);
    let leave = ReaderFrame::decode(&update_frame("q", "k", 2_000, ChangeEventType::LEAVE));
    state.apply(leave, t0 + Duration::from_micros(6_000), Some(&timing));
    assert!(state.views["q"].is_empty(), "LEAVE removes the key");
}

/// A view that holds a key with a stale value differs from the fresh result
/// by exactly one; a missing and an extra key count one each; the same fields
/// in another order are the same value.
pub fn compare_counts_a_stale_value() {
    let v = |n: i64| {
        rmpv::Value::Map(vec![
            (rmpv::Value::from("v"), rmpv::Value::from(n)),
            (rmpv::Value::from("bucket"), rmpv::Value::from(3)),
        ])
    };
    let reordered = |n: i64| {
        rmpv::Value::Map(vec![
            (rmpv::Value::from("bucket"), rmpv::Value::from(3)),
            (rmpv::Value::from("v"), rmpv::Value::from(n)),
        ])
    };
    let fresh: HashMap<String, rmpv::Value> =
        [("a".to_string(), v(1)), ("b".to_string(), v(2))].into();
    let stale: HashMap<String, rmpv::Value> =
        [("a".to_string(), v(1)), ("b".to_string(), v(1))].into();
    assert_eq!(compare_view(&stale, &fresh).mismatches, 1);
    assert_eq!(compare_view(&fresh, &fresh).mismatches, 0);
    let same: HashMap<String, rmpv::Value> = [
        ("a".to_string(), reordered(1)),
        ("b".to_string(), reordered(2)),
    ]
    .into();
    assert_eq!(compare_view(&same, &fresh).mismatches, 0);
    let other: HashMap<String, rmpv::Value> =
        [("a".to_string(), v(1)), ("c".to_string(), v(2))].into();
    assert_eq!(compare_view(&other, &fresh).mismatches, 2);
}

/// A second `QUERY_RESP` for an active id replaces the view and counts one
/// re-snapshot; a chunked message is reassembled before it is decoded.
pub fn resp_replaces_and_chunks_reassemble() {
    let resp = |keys: &[&str]| {
        rmp_serde::to_vec_named(&Message::QueryResp(
            topgun_core::messages::QueryRespMessage {
                payload: QueryRespPayload {
                    query_id: "q".into(),
                    results: keys
                        .iter()
                        .map(|k| topgun_core::messages::QueryResultEntry {
                            key: (*k).to_string(),
                            value: rmpv::Value::from(1),
                        })
                        .collect(),
                    ..Default::default()
                },
            },
        ))
        .expect("serialize QUERY_RESP")
    };
    let mut state = ReaderState::new(false, ["q".to_string()]);
    let now = Instant::now();
    let timing = Timing {
        t0: now,
        window_start: now + Duration::from_secs(1),
        window_end: now + Duration::from_secs(3),
    };
    state.resent.lock().expect("resent").insert("q".into(), 1);
    assert!(state.apply(ReaderFrame::decode(&resp(&["a", "b"])), now, None));
    let after_t0 = now + Duration::from_millis(500);
    assert!(!state.apply(ReaderFrame::decode(&resp(&["a"])), after_t0, Some(&timing)));
    assert_eq!(
        state.resnapshots, 0,
        "the answer to a resent subscribe, after t0, is no re-snapshot"
    );
    let in_window = now + Duration::from_secs(2);
    assert!(!state.apply(ReaderFrame::decode(&resp(&["c"])), in_window, Some(&timing)));
    assert_eq!(state.resnapshots, 1);
    assert_eq!(state.views["q"].keys().collect::<Vec<_>>(), vec!["c"]);

    let whole = resp(&["x", "y", "z"]);
    let chunk = |last: bool, data: &[u8]| {
        let mut out = Vec::new();
        rmpv::encode::write_value(
            &mut out,
            &rmpv::Value::Map(vec![
                (rmpv::Value::from("type"), rmpv::Value::from("CHUNK")),
                (rmpv::Value::from("last"), rmpv::Value::from(last)),
                (
                    rmpv::Value::from("data"),
                    rmpv::Value::Binary(data.to_vec()),
                ),
            ]),
        )
        .expect("encode CHUNK");
        out
    };
    let mut r = Reassembly::default();
    let (a, b) = whole.split_at(whole.len() / 2);
    assert!(r.push(chunk(false, a)).expect("chunk").is_none());
    assert_eq!(r.push(chunk(true, b)).expect("chunk"), Some(whole));
}

/// The "before" server's disconnects with `channel_full` and a reader backlog
/// below the channel capacity are its recorded outcome; on any other server,
/// with another cause, or with the backlog at the capacity, they invalidate.
pub fn before_outcome_only_on_the_before_server() {
    let metrics = |full: f64, other: f64| ServerMetrics {
        live_event_loss_disconnects_total: Some(BTreeMap::from([
            (
                "topgun_live_event_loss_disconnects_total{cause=\"channel_full\"}".to_string(),
                full,
            ),
            (
                "topgun_live_event_loss_disconnects_total{cause=\"encode_failed\"}".to_string(),
                other,
            ),
        ])),
        ..ServerMetrics::default()
    };
    let block_lag = |before: Option<bool>, m: ServerMetrics, backlog: i64, lag_us: u64| {
        let mut states = vec![ReaderState::new(false, ["q".to_string()])];
        states[0].disconnected = true;
        let measurement = SubscriberMeasurement {
            subscriptions: 1,
            snapshots_at_warmup_start: 1,
            states,
            max_unread_frames: backlog,
            quiesced: true,
            quiesce_wait: Duration::ZERO,
            check: CheckOutcome::default(),
            metrics: m,
            before_server: before,
            harness_wake_lag: HarnessWakeLag {
                p999_us: lag_us,
                samples: u64::from(lag_us > 0),
                max_ms: 5,
            },
        };
        SubscribersBlock::of(&measurement, &SubscriberConfig::default(), 1)
    };
    let block = |before, m, backlog| block_lag(before, m, backlog, 5_000);
    let before = block(Some(true), metrics(1.0, 0.0), 127);
    assert_eq!(
        before.before_outcome.as_ref().map(|o| o.kind),
        Some("readers_disconnected")
    );
    assert!(!before.invalid_reasons().contains(&"disconnect"));
    for after in [
        block(Some(false), metrics(1.0, 0.0), 127),
        block(None, metrics(1.0, 0.0), 127),
        block(Some(true), metrics(1.0, 1.0), 127),
        block(Some(true), metrics(1.0, 0.0), 256),
        block(Some(true), metrics(0.0, 0.0), 127),
        block(Some(true), ServerMetrics::default(), 127),
        block_lag(Some(true), metrics(1.0, 0.0), 127, 5_001),
        block_lag(Some(true), metrics(1.0, 0.0), 127, 0),
    ] {
        assert!(after.before_outcome.is_none());
        assert!(after.invalid_reasons().contains(&"disconnect"));
    }
    // The warm-up check only withholds the exemption; generator_saturated
    // stays the window rule's, so a run that needs no exemption is judged as
    // on any server.
    for block in [before, block_lag(Some(true), metrics(1.0, 0.0), 127, 5_001)] {
        assert!(!block.invalid_reasons().contains(&"generator_saturated"));
    }
}

/// The before-server check reads the tree the binary was compiled from,
/// whatever the working directory, and an untracked file under `src` or a
/// change against the base makes it false.
pub fn before_server_is_the_compiled_tree() {
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let cwd = std::env::current_dir().expect("cwd");
    std::env::set_current_dir(elsewhere.path()).expect("cd");
    let answered = server_src_is_before();
    std::env::set_current_dir(cwd).expect("cd back");
    assert!(
        answered.is_some(),
        "git answers from the crate's own directory"
    );

    let repo = tempfile::tempdir().expect("tempdir");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args([
                "-c",
                "user.name=h",
                "-c",
                "user.email=h@h",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q"]);
    std::fs::create_dir(repo.path().join("src")).expect("mkdir");
    std::fs::write(repo.path().join("src/a.rs"), "a").expect("write");
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    assert_eq!(src_matches(repo.path(), &base), Some(true));
    std::fs::write(repo.path().join("src/b.rs"), "b").expect("write");
    assert_eq!(
        src_matches(repo.path(), &base),
        Some(false),
        "untracked file"
    );
    std::fs::remove_file(repo.path().join("src/b.rs")).expect("rm");
    std::fs::write(repo.path().join("src/a.rs"), "changed").expect("write");
    assert_eq!(src_matches(repo.path(), &base), Some(false), "changed file");
}

/// A fresh result is uncomparable only when the server cut it short of the
/// query: `has_more` with no limit or with fewer rows than the limit.
pub fn truncated_only_short_of_the_query() {
    let rows = |n: usize, more: bool| QueryRespPayload {
        results: (0..n)
            .map(|i| topgun_core::messages::QueryResultEntry {
                key: i.to_string(),
                value: rmpv::Value::Nil,
            })
            .collect(),
        has_more: more.then_some(true),
        ..Default::default()
    };
    let limited = |limit| Query {
        limit: Some(limit),
        ..Query::default()
    };
    assert!(truncated(&Query::default(), &rows(3, true)));
    assert!(!truncated(&Query::default(), &rows(3, false)));
    assert!(!truncated(&limited(3), &rows(3, true)), "a full page");
    assert!(
        truncated(&limited(5), &rows(3, true)),
        "clamped below the limit"
    );
}

/// Each query keeps exactly the rows its predicate matches: none keeps every
/// row, `eq` one bucket, a range its buckets, and a row with no `bucket`
/// matches no predicate.
pub fn filter_keeps_the_rows_the_predicate_matches() {
    let row = |key: &str, bucket: Option<u64>| {
        let mut fields = vec![(rmpv::Value::from("v"), rmpv::Value::from(1))];
        if let Some(b) = bucket {
            fields.push((rmpv::Value::from("bucket"), rmpv::Value::from(b)));
        }
        (key.to_string(), rmpv::Value::Map(fields))
    };
    let rows: Vec<(String, rmpv::Value)> = (0..10)
        .map(|n| row(&format!("k{n}"), Some(n % 5)))
        .chain(std::iter::once(row("bare", None)))
        .collect();
    let keys = |m: &HashMap<String, rmpv::Value>| {
        let mut k: Vec<String> = m.keys().cloned().collect();
        k.sort();
        k
    };
    let config = |predicate| SubscriberConfig {
        buckets: 5,
        predicate,
        ..SubscriberConfig::default()
    };
    let eq = config(SubPredicate::Eq);
    let range = config(SubPredicate::Range);
    let got = filter_views(
        &rows,
        &[
            (0, None),
            (7, eq.query(7).predicate),
            (2, range.query(2).predicate),
        ],
    );
    assert_eq!(got[&0].len(), 11, "no predicate keeps every row");
    assert_eq!(keys(&got[&7]), ["k2", "k7"], "eq keeps bucket 7 % 5");
    assert_eq!(
        keys(&got[&2]),
        ["k2", "k7"],
        "the range [2, 3) keeps bucket 2"
    );
    assert_eq!(got[&7]["k2"], rows[2].1, "the row's value is kept whole");
}

pub const SELF_TESTS: [(&str, fn()); 7] = [
    (
        "filter_keeps_the_rows_the_predicate_matches",
        filter_keeps_the_rows_the_predicate_matches,
    ),
    (
        "before_outcome_only_on_the_before_server",
        before_outcome_only_on_the_before_server,
    ),
    (
        "before_server_is_the_compiled_tree",
        before_server_is_the_compiled_tree,
    ),
    (
        "truncated_only_short_of_the_query",
        truncated_only_short_of_the_query,
    ),
    (
        "delivery_latency_is_from_the_scheduled_instant",
        delivery_latency_is_from_the_scheduled_instant,
    ),
    ("compare_counts_a_stale_value", compare_counts_a_stale_value),
    (
        "resp_replaces_and_chunks_reassemble",
        resp_replaces_and_chunks_reassemble,
    ),
];
