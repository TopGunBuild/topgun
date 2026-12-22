//! A connection's own LWW writes are confirmed on each of its live queries of
//! the map (TG-LIVE-008), under a partition of the other nodes and with the
//! fan-out lanes parked while two writers write at once: for every own op of a
//! key, each of the writer's queries has received a frame of that key stamped
//! with at least the op's ack stamp — also the query no write of the run
//! matches, which no frame of a written key reaches but a confirm. A writer
//! that subscribes during its own in-flight writes, and a writer whose stream
//! is marked by a stage overflow during them and re-snapshotted, end every own
//! op by a stamped frame or by a snapshot that covers it — by its `watermark`
//! or its `ownStamps` — and the row is then at that op or a later write.

#![cfg(feature = "simulation")]

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use topgun_core::messages::base::{
    ChangeEventType, ClientOp, PredicateNode, PredicateOp, Query, SortDirection, SortField,
};
use topgun_core::messages::query::{QuerySubMessage, QuerySubPayload};
use topgun_core::messages::sync::ClientOpMessage;
use topgun_core::messages::Message;
use topgun_core::{LWWRecord, Timestamp, Value};
use topgun_server::network::delta_stage::STAGE_MAX_ENTRIES;
use topgun_server::network::{ConnectionConfig, ConnectionId, ConnectionKind, OutboundMessage};
use topgun_server::service::domain::CrdtService;
use topgun_server::service::operation::{
    service_names, Operation, OperationContext, OperationResponse,
};
use topgun_server::sim::cluster::SimCluster;
use topgun_server::storage::record::RecordValue;
use tower::Service;

const ITERATIONS: usize = 6;
const KEYS: usize = 8;
const ROUNDS: usize = 3;
/// The query no write of the run matches: an equality conjunct on `t`, which
/// every write sets to another constant, so it is placed in a field index and
/// is no candidate of any write (TG-LIVE-005).
const MISS: &str = "miss";
/// A sorted, limited query: its window displaces and promotes keys.
const LIMITED: &str = "limited";

fn stamp(node_id: &str) -> Timestamp {
    Timestamp {
        millis: 0,
        counter: 0,
        node_id: node_id.to_string(),
    }
}

fn miss_query() -> Query {
    Query {
        r#where: Some(HashMap::from([(
            "t".to_string(),
            rmpv::Value::from("never"),
        )])),
        ..Query::default()
    }
}

fn limited_query() -> Query {
    Query {
        sort: Some(vec![SortField {
            field: "v".to_string(),
            direction: SortDirection::Asc,
        }]),
        limit: Some(3),
        ..Query::default()
    }
}

fn subscribe_op(
    node_id: &str,
    map: &str,
    connection: ConnectionId,
    query_id: &str,
    query: Query,
) -> Operation {
    let mut ctx = OperationContext::new(0, service_names::QUERY, stamp(node_id), 5000);
    ctx.connection_id = Some(connection);
    Operation::QuerySubscribe {
        ctx,
        payload: QuerySubMessage {
            payload: QuerySubPayload {
                query_id: query_id.to_string(),
                map_name: map.to_string(),
                query,
                fields: None,
                snapshot_only: false,
            },
        },
    }
}

/// A client op with id `id` from `connection`: `Some(n)` puts
/// `{t: "w", v: n, id}`, `None` removes the key. Returns the ack stamp.
async fn client_write(
    crdt: Arc<CrdtService>,
    map: String,
    connection: ConnectionId,
    id: String,
    key: String,
    n: Option<i64>,
) -> Option<Timestamp> {
    let mut ctx = OperationContext::new(0, service_names::CRDT, stamp(""), 5000);
    ctx.partition_id = Some(topgun_core::hash_to_partition(&key));
    ctx.connection_id = Some(connection);
    let op = ClientOp {
        id: Some(id.clone()),
        map_name: map,
        key,
        record: Some(n.map(|n| LWWRecord {
            value: Some(rmpv::Value::Map(vec![
                (rmpv::Value::from("t"), rmpv::Value::from("w")),
                (rmpv::Value::from("v"), rmpv::Value::from(n)),
                (rmpv::Value::from("id"), rmpv::Value::from(id.as_str())),
            ])),
            timestamp: stamp("client"),
            ttl_ms: None,
        })),
        ..ClientOp::default()
    };
    let mut svc = crdt;
    let response = Service::call(
        &mut svc,
        Operation::ClientOp {
            ctx,
            payload: ClientOpMessage { payload: op },
        },
    )
    .await
    .expect("write");
    match response {
        OperationResponse::Message(msg) => match *msg {
            Message::OpAck(ack) => {
                ack.payload
                    .stamps
                    .and_then(|mut stamps| stamps.pop())
                    .map(|s| Timestamp {
                        millis: s.millis,
                        counter: s.counter,
                        node_id: s.node_id,
                    })
            }
            other => panic!("expected OP_ACK, got {other:?}"),
        },
        other => panic!("expected OP_ACK, got {other:?}"),
    }
}

/// Every frame already waiting on `rx`, decoded.
fn drain(rx: &mut mpsc::Receiver<OutboundMessage>, frames: &mut Vec<Message>) {
    while let Ok(frame) = rx.try_recv() {
        let Some(bytes) = frame.payload() else {
            continue;
        };
        frames.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
    }
}

/// Waits until `rx` has delivered the snapshot of every query in `ids`.
async fn snapshots(rx: &mut mpsc::Receiver<OutboundMessage>, ids: &[&str]) -> Vec<Message> {
    let mut frames = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while ids.iter().any(|id| {
            !frames
                .iter()
                .any(|f| matches!(f, Message::QueryResp(r) if r.payload.query_id == *id))
        }) {
            let frame = rx.recv().await.expect("the channel stays open");
            let Some(bytes) = frame.payload() else {
                continue;
            };
            frames.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
        }
    })
    .await
    .expect("the snapshots within 5 s");
    frames
}

/// On node 0, with nodes 1 and 2 partitioned, a writer `w` holds two live
/// queries of a map, one that no write matches and one sorted and limited.
/// With the fan-out lanes parked, `w` and a second writer write and remove the
/// same keys at once, every op with an id; the lanes are then released and
/// fenced. For each own op of key `k` with ack stamp `c`, each of `w`'s
/// queries has received a frame of `k` stamped at least `c` — not
/// necessarily its last frame of `k`: a later promotion of `k`, caused by
/// another key's write, carries no stamp. The burst stays far below the stage
/// bounds, and no query of `w` is re-snapshotted after its first snapshot, so
/// no frame is replaced by a re-snapshot (that case is TG-LIVE-004's).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sim_each_live_query_of_a_writer_receives_its_own_writes_stamp_under_a_partition() {
    let mut cluster = SimCluster::new(3, 23);
    cluster.start().expect("cluster starts");
    let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
    let registry = Arc::clone(crdt.query_registry());
    let connections = Arc::clone(&cluster.nodes[0].connection_registry);
    let node_id = cluster.nodes[0].node_id.clone();

    for iteration in 0..ITERATIONS {
        let map = format!("own-confirm-{iteration}");
        let keys: Vec<String> = (0..KEYS).map(|i| format!("k{i}")).collect();
        let (w, mut w_rx) =
            connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let (x, _x_rx) = connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        for (id, query) in [(MISS, miss_query()), (LIMITED, limited_query())] {
            let response = Service::call(
                &mut cluster.nodes[0].operation_router,
                subscribe_op(&node_id, &map, w.id, id, query),
            )
            .await
            .expect("subscribe");
            assert!(matches!(response, OperationResponse::Empty), "{response:?}");
        }
        let mut frames = snapshots(&mut w_rx, &[MISS, LIMITED]).await;

        cluster.inject_partition(&[1], &[2]);
        let mut own: Vec<(String, Timestamp)> = Vec::new();
        for round in 0..ROUNDS {
            registry.park_fanout_lanes();
            let mut writes = Vec::new();
            for (i, key) in keys.iter().enumerate() {
                // Distinct sort values each round, so the limited window
                // displaces and promotes keys other than the one written; some
                // ops remove, so own removes are confirmed too.
                let value = |offset: usize| {
                    (!(i + round + offset).is_multiple_of(4))
                        .then(|| i64::try_from((i * 5 + round * 3 + offset) % 32).expect("small"))
                };
                for (writer, tag, offset) in [(w.id, "w", 0), (x.id, "x", 1)] {
                    let task = tokio::spawn(client_write(
                        Arc::clone(&crdt),
                        map.clone(),
                        writer,
                        format!("{tag}-{iteration}-{round}-{i}"),
                        key.clone(),
                        value(offset),
                    ));
                    writes.push((tag, key.clone(), task));
                }
            }
            for (tag, key, task) in writes {
                let acked = task.await.expect("the write task");
                if tag == "w" {
                    own.push((key, acked.expect("an own op with an id has an ack stamp")));
                }
            }
            registry.release_fanout_lanes();
            registry.fence_lanes().await;
            drain(&mut w_rx, &mut frames);
        }
        cluster.heal_partition();
        registry.fence_lanes().await;
        drain(&mut w_rx, &mut frames);

        for id in [MISS, LIMITED] {
            let snapshots = frames
                .iter()
                .filter(|f| matches!(f, Message::QueryResp(r) if r.payload.query_id == id))
                .count();
            assert_eq!(
                snapshots, 1,
                "iteration {iteration}: {id} is not re-snapshotted"
            );
            for (key, c) in &own {
                assert!(
                    frames.iter().any(|f| matches!(
                        f,
                        Message::QueryUpdate { payload }
                            if payload.query_id == id
                                && payload.key == *key
                                && payload.stamp.as_ref().is_some_and(|s| s >= c)
                    )),
                    "iteration {iteration}: {id} received no frame of {key} stamped at least {c:?}"
                );
            }
        }
        // The query no write matches receives confirms only.
        assert!(
            frames.iter().all(|f| !matches!(
                f,
                Message::QueryUpdate { payload }
                    if payload.query_id == MISS
                        && (payload.change_type != ChangeEventType::LEAVE
                            || !payload.value.is_nil())
            )),
            "iteration {iteration}: the query no write matches got a row"
        );
        let _ = connections.remove(w.id);
        let _ = connections.remove(x.id);
    }
}

/// The unfiltered live query of the end-rule arms.
const LIVE: &str = "live";
/// The marked arm writes a stage's worth of keys per round, so it runs fewer.
const MARKED_ITERATIONS: usize = 2;
const MARKED_ROUNDS: usize = 2;
/// The marked arm's query matches the writes with `v` below this.
const MARKED_ROWS: usize = 10_000;

/// A live query of the writes with `v` below `bound`.
fn rows_below(bound: usize) -> Query {
    Query {
        predicate: Some(PredicateNode {
            op: PredicateOp::Lt,
            attribute: Some("v".to_string()),
            value: Some(rmpv::Value::from(u64::try_from(bound).expect("small"))),
            ..PredicateNode::default()
        }),
        ..Query::default()
    }
}

/// An own op: its key, its id and its ack stamp.
type Own = (String, String, Timestamp);

/// The op id a row's value names.
fn row_id(value: &rmpv::Value) -> Option<String> {
    value
        .as_map()?
        .iter()
        .find(|(k, _)| k.as_str() == Some("id"))
        .and_then(|(_, v)| v.as_str())
        .map(str::to_string)
}

/// Every frame already waiting on `rx`, read as the connection's writer reads
/// it: the delta stage is pumped behind each frame, and a re-snapshot taken
/// off counts as written, which ends it (TG-LIVE-004).
fn drain_pumped(
    handle: &topgun_server::network::ConnectionHandle,
    rx: &mut mpsc::Receiver<OutboundMessage>,
    frames: &mut Vec<Message>,
) {
    loop {
        handle.pump();
        let Ok(frame) = rx.try_recv() else {
            return;
        };
        if let OutboundMessage::Resnapshot { registration, .. } = &frame {
            handle.stage.release(*registration);
        }
        if let Some(bytes) = frame.payload() {
            frames.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
        }
    }
}

/// Applies the client end rule of TG-LIVE-008 to `query_id`'s frames: for
/// each own op `(key, c)`, the first frame that ends its overlay is a
/// `QUERY_UPDATE` of `key` stamped at least `c` (1) or a code-less
/// `QUERY_RESP` with `watermark > c` or `ownStamps[key] >= c` (2). Asserts
/// that one exists and that the row it leaves is the write of an op stamped
/// at least `c` (`stamps`: every op's ack stamp by op id), so ending there
/// shows no older row — or no row, when the op's write is not a row of the
/// query (`is_row`; every write of a key in these arms is a row, or none is).
/// Returns how many ops a `QUERY_RESP` after the first ended — a
/// re-snapshot's.
fn assert_end_rule(
    frames: &[Message],
    query_id: &str,
    own: &[Own],
    stamps: &HashMap<String, Timestamp>,
    is_row: &dyn Fn(&str) -> bool,
    context: &str,
) -> usize {
    let ends_on_row = |view: &HashMap<String, String>, (key, id, c): &Own| {
        let Some(row) = view.get(key) else {
            assert!(
                !is_row(id),
                "{context}: the own op {id} of {key} stamped {c:?} ends with no row"
            );
            return;
        };
        assert!(
            stamps[row] >= *c,
            "{context}: the own op {id} of {key} stamped {c:?} ends on the older row {row} \
             stamped {:?}",
            stamps[row]
        );
    };
    let mut open: Vec<&Own> = own.iter().collect();
    let mut view: HashMap<String, String> = HashMap::new();
    let mut snapshots = 0;
    let mut by_resnapshot = 0;
    for frame in frames {
        match frame {
            Message::QueryResp(r) if r.payload.query_id == query_id => {
                let r = &r.payload;
                assert_eq!(r.code, None, "{context}: a coded answer {r:?}");
                snapshots += 1;
                view = r
                    .results
                    .iter()
                    .filter_map(|e| Some((e.key.clone(), row_id(&e.value)?)))
                    .collect();
                let own_stamps: HashMap<&str, Timestamp> = r
                    .own_stamps
                    .iter()
                    .flatten()
                    .map(|s| {
                        let stamp = Timestamp {
                            millis: s.millis,
                            counter: s.counter,
                            node_id: s.node_id.clone(),
                        };
                        (s.key.as_str(), stamp)
                    })
                    .collect();
                open.retain(|op| {
                    let (key, _, c) = op;
                    let ends = r.watermark.as_ref().is_some_and(|wm| wm > c)
                        || own_stamps.get(key.as_str()).is_some_and(|s| s >= c);
                    if ends {
                        ends_on_row(&view, op);
                        by_resnapshot += usize::from(snapshots > 1);
                    }
                    !ends
                });
            }
            Message::QueryUpdate { payload } if payload.query_id == query_id => {
                match row_id(&payload.value) {
                    Some(id) if payload.change_type != ChangeEventType::LEAVE => {
                        view.insert(payload.key.clone(), id);
                    }
                    _ => {
                        view.remove(&payload.key);
                    }
                }
                open.retain(|op| {
                    let (key, _, c) = op;
                    let ends =
                        payload.key == *key && payload.stamp.as_ref().is_some_and(|s| s >= c);
                    if ends {
                        ends_on_row(&view, op);
                    }
                    !ends
                });
            }
            _ => {}
        }
    }
    if let Some((key, id, c)) = open.first() {
        panic!(
            "{context}: no frame of {query_id} ends the own op {id} of {key} stamped {c:?} \
             ({} ops not ended)",
            open.len()
        );
    }
    by_resnapshot
}

/// Writes `Some(n)` to every key from each of `writers`, every op with
/// an id, and records the ack stamps: the writer's in `own`, all in `stamps`.
fn spawn_writes(
    crdt: &Arc<CrdtService>,
    map: &str,
    keys: &[String],
    writers: &[(ConnectionId, &str)],
    tag: &str,
) -> Vec<(
    String,
    String,
    String,
    tokio::task::JoinHandle<Option<Timestamp>>,
)> {
    let mut tasks = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        for (n, (writer, who)) in writers.iter().enumerate() {
            let id = format!("{who}-{tag}-{i}");
            let task = tokio::spawn(client_write(
                Arc::clone(crdt),
                map.to_string(),
                *writer,
                id.clone(),
                key.clone(),
                Some(i64::try_from(i * 2 + n).expect("small")),
            ));
            tasks.push(((*who).to_string(), id, key.clone(), task));
        }
    }
    tasks
}

async fn acks(
    tasks: Vec<(
        String,
        String,
        String,
        tokio::task::JoinHandle<Option<Timestamp>>,
    )>,
    own: &mut Vec<Own>,
    stamps: &mut HashMap<String, Timestamp>,
) {
    for (who, id, key, task) in tasks {
        let c = task
            .await
            .expect("the write task")
            .expect("an op with an id has an ack stamp");
        if who == "w" {
            own.push((key, id.clone(), c.clone()));
        }
        stamps.insert(id, c);
    }
}

/// On node 0, with nodes 1 and 2 partitioned and the fan-out lanes parked,
/// writer `w` subscribes an unfiltered live query while its own writes and a
/// second writer's are in flight: writes applied before the subscribe's scan,
/// writes made once its lane fence has begun (above its watermark, delivered
/// while its buffer captures or after its close), and writes made once the
/// lanes are released, racing the close. Every own op ends by rule (1) or (2)
/// of the client end rule, on a row at least as new as the op (TG-LIVE-008).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sim_a_writer_subscribing_during_its_own_writes_ends_each_by_a_frame_or_its_snapshot() {
    let mut cluster = SimCluster::new(3, 29);
    cluster.start().expect("cluster starts");
    let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
    let registry = Arc::clone(crdt.query_registry());
    let connections = Arc::clone(&cluster.nodes[0].connection_registry);
    let node_id = cluster.nodes[0].node_id.clone();
    cluster.inject_partition(&[1], &[2]);

    for iteration in 0..ITERATIONS {
        let context = format!("iteration {iteration}");
        let map = format!("own-snapshot-{iteration}");
        let keys: Vec<String> = (0..KEYS).map(|i| format!("k{i}")).collect();
        let (w, mut w_rx) =
            connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let (x, _x_rx) = connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        // x's subscription makes the map's writes take fan-out tickets, which
        // the subscribe's fence then waits for.
        let response = Service::call(
            &mut cluster.nodes[0].operation_router,
            subscribe_op(&node_id, &map, x.id, MISS, miss_query()),
        )
        .await
        .expect("subscribe");
        assert!(matches!(response, OperationResponse::Empty), "{response:?}");
        let writers = [(w.id, "w"), (x.id, "x")];
        let mut own = Vec::new();
        let mut stamps = HashMap::new();

        registry.park_fanout_lanes();
        let applied = spawn_writes(&crdt, &map, &keys, &writers, &format!("{iteration}-a"));
        acks(applied, &mut own, &mut stamps).await;
        let begun = registry.fanout_fences_begun();
        let subscribe = Service::call(
            &mut cluster.nodes[0].operation_router,
            subscribe_op(&node_id, &map, w.id, LIVE, Query::default()),
        );
        let during = async {
            registry.wait_fanout_fences_begun(begun + 1).await;
            let after_fence = spawn_writes(&crdt, &map, &keys, &writers, &format!("{iteration}-b"));
            acks(after_fence, &mut own, &mut stamps).await;
            registry.release_fanout_lanes();
            spawn_writes(&crdt, &map, &keys, &writers, &format!("{iteration}-c"))
        };
        let (response, racing) = tokio::join!(subscribe, during);
        let response = response.expect("subscribe");
        assert!(matches!(response, OperationResponse::Empty), "{response:?}");
        acks(racing, &mut own, &mut stamps).await;
        // The subscribe's answer is sent once its tail closes, which may be
        // after the call returned.
        let mut frames = snapshots(&mut w_rx, &[LIVE]).await;
        registry.fence_lanes().await;
        drain(&mut w_rx, &mut frames);

        let snapshots = frames
            .iter()
            .filter(|f| matches!(f, Message::QueryResp(r) if r.payload.query_id == LIVE))
            .count();
        assert_eq!(snapshots, 1, "{context}: one snapshot, no re-snapshot");
        assert_end_rule(&frames, LIVE, &own, &stamps, &|_| true, &context);
        let _ = connections.remove(w.id);
        let _ = connections.remove(x.id);
    }
    cluster.heal_partition();
}

/// On node 0, with nodes 1 and 2 partitioned, writer `w` holds an unfiltered
/// live query of a quarter of its keys on a four-slot channel. With the lanes parked,
/// `w` writes more
/// distinct keys than a stage holds entries; once released, its own
/// deliveries overflow its stage, which marks its stream: the staged pushes
/// are discarded and the later ones dropped (TG-LIVE-004). The re-snapshot
/// covers those ops by its watermark, so every own op still ends by rule (1)
/// or (2), on a row at least as new as the op, and some by the re-snapshot
/// (TG-LIVE-008).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sim_a_marked_writer_stream_ends_each_own_op_by_a_frame_or_its_resnapshot() {
    let mut cluster = SimCluster::new(3, 31);
    cluster.start().expect("cluster starts");
    let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
    let registry = Arc::clone(crdt.query_registry());
    let connections = Arc::clone(&cluster.nodes[0].connection_registry);
    let node_id = cluster.nodes[0].node_id.clone();
    cluster.inject_partition(&[1], &[2]);

    // More distinct keys than a stage holds entries: each own write stages
    // the query an entry, a row or a confirm, so the deliveries of one round
    // overflow it, and the deliveries after the mark are dropped. The query
    // matches fewer keys than a snapshot holds rows (`max_query_records`), so
    // the re-snapshot is the query's whole answer.
    let marked_keys = usize::try_from(STAGE_MAX_ENTRIES).expect("small") + 64;
    // `w` writes `v = 2 i` to key `k{i}`.
    let is_row = |id: &str| {
        let i: usize = id
            .rsplit('-')
            .next()
            .and_then(|i| i.parse().ok())
            .expect("an op id");
        i * 2 < MARKED_ROWS
    };
    let mut by_resnapshot = 0;
    for iteration in 0..MARKED_ITERATIONS {
        let context = format!("iteration {iteration}");
        let map = format!("own-marked-{iteration}");
        let keys: Vec<String> = (0..marked_keys).map(|i| format!("k{i}")).collect();
        let config = ConnectionConfig {
            outbound_channel_capacity: 4,
            ..ConnectionConfig::default()
        };
        let (w, mut w_rx) = connections.register(ConnectionKind::Client, &config);
        let handle = connections.get(w.id).expect("w");
        let response = Service::call(
            &mut cluster.nodes[0].operation_router,
            subscribe_op(&node_id, &map, w.id, LIVE, rows_below(MARKED_ROWS)),
        )
        .await
        .expect("subscribe");
        assert!(matches!(response, OperationResponse::Empty), "{response:?}");
        let mut frames = snapshots(&mut w_rx, &[LIVE]).await;
        let sub = registry
            .get_subscription(&map, w.id, LIVE)
            .expect("the registration");
        let mut own = Vec::new();
        let mut stamps = HashMap::new();

        for round in 0..MARKED_ROUNDS {
            registry.park_fanout_lanes();
            let writes = spawn_writes(
                &crdt,
                &map,
                &keys,
                &[(w.id, "w")],
                &format!("{iteration}-{round}"),
            );
            acks(writes, &mut own, &mut stamps).await;
            registry.release_fanout_lanes();
            registry.fence_lanes().await;
            // Read until no re-snapshot is owed: a stream seen marked waits
            // for its next QUERY_RESP.
            let mut owed = false;
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    owed |= handle.stage.is_marked(&sub);
                    let before = frames.len();
                    drain_pumped(&handle, &mut w_rx, &mut frames);
                    if frames[before..]
                        .iter()
                        .any(|f| matches!(f, Message::QueryResp(r) if r.payload.query_id == LIVE))
                    {
                        owed = false;
                    }
                    if !owed && !handle.stage.is_marked(&sub) && handle.stage.entries() == 0 {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{context}: the re-snapshot within 10 s"));
        }

        let snapshots = frames
            .iter()
            .filter(|f| matches!(f, Message::QueryResp(r) if r.payload.query_id == LIVE))
            .count();
        assert!(snapshots > 1, "{context}: the stream is re-snapshotted");
        by_resnapshot += assert_end_rule(&frames, LIVE, &own, &stamps, &is_row, &context);
        let _ = connections.remove(w.id);
    }
    assert!(
        by_resnapshot > 0,
        "some own op is ended by a re-snapshot alone"
    );
    cluster.heal_partition();
}

/// The replay arm's principal: a replay is recognised within one principal's
/// scope (TG-SYNC-005), so both of its connections act for it.
fn replayer() -> topgun_core::Principal {
    topgun_core::Principal {
        id: "replayer".to_string(),
        roles: vec!["user".to_string()],
        tenant: None,
        kind: topgun_core::types::PrincipalKind::User,
    }
}

/// An LWW put of `key` = `{t: "w", v: n, id}` with op id `id` from origin
/// `REPLAY_ORIGIN`, sent by `replayer()` over `connection`. Returns its
/// `OP_ACK`'s `stamps` and `replayStamps` entries of `id`.
async fn replayable_write(
    crdt: Arc<CrdtService>,
    map: String,
    connection: ConnectionId,
    id: String,
    key: String,
    n: i64,
) -> (Option<Timestamp>, Option<Timestamp>) {
    let mut ctx = OperationContext::new(0, service_names::CRDT, stamp(""), 5000);
    ctx.partition_id = Some(topgun_core::hash_to_partition(&key));
    ctx.connection_id = Some(connection);
    ctx.principal = Some(replayer());
    let op = ClientOp {
        id: Some(id.clone()),
        map_name: map,
        key,
        op_origin: Some(
            topgun_core::messages::base::OpOrigin::from_hex(REPLAY_ORIGIN).expect("an origin"),
        ),
        record: Some(Some(LWWRecord {
            value: Some(rmpv::Value::Map(vec![
                (rmpv::Value::from("t"), rmpv::Value::from("w")),
                (rmpv::Value::from("v"), rmpv::Value::from(n)),
                (rmpv::Value::from("id"), rmpv::Value::from(id.as_str())),
            ])),
            timestamp: stamp("client"),
            ttl_ms: None,
        })),
        ..ClientOp::default()
    };
    let mut svc = crdt;
    let response = Service::call(
        &mut svc,
        Operation::ClientOp {
            ctx,
            payload: ClientOpMessage { payload: op },
        },
    )
    .await
    .expect("write");
    let OperationResponse::Message(msg) = response else {
        panic!("expected OP_ACK, got {response:?}");
    };
    let Message::OpAck(ack) = *msg else {
        panic!("expected OP_ACK, got {msg:?}");
    };
    let of = |list: Option<Vec<topgun_core::messages::sync::OpStamp>>| {
        list.into_iter()
            .flatten()
            .find(|s| s.op_id == id)
            .map(|s| Timestamp {
                millis: s.millis,
                counter: s.counter,
                node_id: s.node_id,
            })
    };
    (of(ack.payload.stamps), of(ack.payload.replay_stamps))
}

/// Spawns one [`replayable_write`] of each key over `connection`; a second
/// call with the same `iteration` re-sends the same ops.
fn spawn_replayable_writes(
    crdt: &Arc<CrdtService>,
    map: &str,
    connection: ConnectionId,
    keys: &[String],
    iteration: usize,
) -> Vec<tokio::task::JoinHandle<(Option<Timestamp>, Option<Timestamp>)>> {
    keys.iter()
        .enumerate()
        .map(|(i, key)| {
            tokio::spawn(replayable_write(
                Arc::clone(crdt),
                map.to_string(),
                connection,
                format!("{}", iteration * 100 + i + 1),
                key.clone(),
                i64::try_from(i).expect("small"),
            ))
        })
        .collect()
}

/// The fields of a row, by name: the frame of a live write and one built from
/// the stored record order them differently.
fn fields(row: &rmpv::Value) -> Vec<(String, String)> {
    let mut fields: Vec<_> = row
        .as_map()
        .expect("a row is a map")
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    fields.sort();
    fields
}

/// The row node 0 stores for `key`.
async fn stored_row(cluster: &SimCluster, map: &str, key: &str) -> rmpv::Value {
    let stored = cluster.read(0, map, key).await.expect("a read");
    let Some(RecordValue::Lww {
        value: Value::Map(row),
        ..
    }) = stored
    else {
        panic!("{key} holds a row: {stored:?}");
    };
    rmpv::Value::Map(
        row.into_iter()
            .map(|(name, value)| {
                let value = match value {
                    Value::Int(n) => rmpv::Value::from(n),
                    Value::String(s) => rmpv::Value::from(s),
                    other => panic!("no row of this run has {other:?}"),
                };
                (rmpv::Value::from(name), value)
            })
            .collect(),
    )
}

/// The rows node 0 stores for `keys`, in their order.
async fn stored_rows(cluster: &SimCluster, map: &str, keys: &[String]) -> Vec<rmpv::Value> {
    let mut rows = Vec::new();
    for key in keys {
        rows.push(stored_row(cluster, map, key).await);
    }
    rows
}

/// One replayed op after its replay: its key, its cover stamp `r` and the row
/// stored for the key before the replays.
struct Covered {
    key: String,
    r: Timestamp,
    row: rmpv::Value,
}

/// Rule (1) of the client end rule at each replay's cover stamp `r`, on both
/// queries of the replaying connection: a `QUERY_UPDATE` of the key stamped
/// at least `r`. Exactly one frame is stamped `r` itself, and it says what the
/// map holds: on the query that shows every row an `UPDATE` with the stored
/// row, on the one no row matches a `LEAVE`.
fn assert_confirmed_at_cover(frames: &[Message], covered: &[Covered], iteration: usize) {
    for id in [LIVE, MISS] {
        for Covered { key, r, row } in covered {
            let stamped: Vec<_> = frames
                .iter()
                .filter_map(|f| match f {
                    Message::QueryUpdate { payload }
                        if payload.query_id == id && payload.key == *key =>
                    {
                        payload.stamp.as_ref().map(|s| (s, payload))
                    }
                    _ => None,
                })
                .collect();
            assert!(
                stamped.iter().any(|(s, _)| *s >= r),
                "iteration {iteration}: {id} has no frame of {key} stamped at least {r:?}"
            );
            let at_r: Vec<_> = stamped
                .iter()
                .filter(|(s, _)| *s == r)
                .map(|(_, payload)| payload)
                .collect();
            let [frame] = at_r[..] else {
                panic!("iteration {iteration}: {id}, one frame of {key} at {r:?}: {at_r:?}");
            };
            if id == LIVE {
                assert_eq!(
                    (&frame.change_type, fields(&frame.value)),
                    (&ChangeEventType::UPDATE, fields(row)),
                    "iteration {iteration}: {id} is told the stored row of {key}"
                );
            } else {
                assert_eq!(
                    (&frame.change_type, &frame.value),
                    (&ChangeEventType::LEAVE, &rmpv::Value::Nil),
                    "iteration {iteration}: {id} does not show {key}"
                );
            }
        }
    }
}

const REPLAY_ORIGIN: &str = "0123456789abcdef0123456789abcdef";

/// On node 0, with nodes 1 and 2 partitioned, a writer `w` and a second writer
/// `x` write the same keys, the odd ones at once and the even ones `x` after
/// `w`, so some replays are always of an overtaken write; then `w`'s connection
/// drops and its client, on a new connection `h` holding an unfiltered live
/// query and the query no write matches, replays every op of `w` with the lanes
/// parked. Each replay is acknowledged with a cover stamp `r` and no record
/// stamp, and ends confirmed at `r` by rule (1) of the client end rule — a
/// `QUERY_UPDATE` of `h`'s subscription for the key stamped at least `r` — on
/// each query; each also receives one frame of the key stamped exactly `r`,
/// which carries the row the map held before the replays, `x`'s where `x` wrote
/// last; the replays change no row. No write of a replayed key follows its
/// replay, so only its own frame can meet the rule (TG-LIVE-008 (c)).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sim_a_replayed_op_is_confirmed_at_its_cover_stamp_under_a_partition() {
    let mut cluster = SimCluster::new(3, 31);
    cluster.start().expect("cluster starts");
    let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
    let registry = Arc::clone(crdt.query_registry());
    let connections = Arc::clone(&cluster.nodes[0].connection_registry);
    let node_id = cluster.nodes[0].node_id.clone();
    cluster.inject_partition(&[1], &[2]);

    for iteration in 0..ITERATIONS {
        let map = format!("own-replay-{iteration}");
        let keys: Vec<String> = (0..KEYS).map(|i| format!("k{i}")).collect();
        let (w, _w_rx) = connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let (x, _x_rx) = connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let response = Service::call(
            &mut cluster.nodes[0].operation_router,
            subscribe_op(&node_id, &map, x.id, MISS, miss_query()),
        )
        .await
        .expect("subscribe");
        assert!(matches!(response, OperationResponse::Empty), "{response:?}");

        registry.park_fanout_lanes();
        let own = spawn_replayable_writes(&crdt, &map, w.id, &keys, iteration);
        let spawn_other = |parity: usize| -> Vec<_> {
            (parity..KEYS)
                .step_by(2)
                .map(|i| {
                    tokio::spawn(client_write(
                        Arc::clone(&crdt),
                        map.clone(),
                        x.id,
                        format!("x-{iteration}-{i}"),
                        keys[i].clone(),
                        Some(i64::try_from(i).expect("small") + 100),
                    ))
                })
                .collect()
        };
        let mut other = spawn_other(1);
        for task in own {
            let (stamped, _) = task.await.expect("the write task");
            assert!(
                stamped.is_some(),
                "iteration {iteration}: the first copy is stamped"
            );
        }
        other.extend(spawn_other(0));
        for task in other {
            let _ = task.await.expect("the write task");
        }
        registry.release_fanout_lanes();
        registry.fence_lanes().await;
        let _ = connections.remove(w.id);

        let (h, mut h_rx) =
            connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        for (id, query) in [(LIVE, Query::default()), (MISS, miss_query())] {
            let response = Service::call(
                &mut cluster.nodes[0].operation_router,
                subscribe_op(&node_id, &map, h.id, id, query),
            )
            .await
            .expect("subscribe");
            assert!(matches!(response, OperationResponse::Empty), "{response:?}");
        }
        let mut frames = snapshots(&mut h_rx, &[LIVE, MISS]).await;

        let rows = stored_rows(&cluster, &map, &keys).await;
        for i in (0..KEYS).step_by(2) {
            assert_eq!(
                row_id(&rows[i]),
                Some(format!("x-{iteration}-{i}")),
                "x wrote k{i} last"
            );
        }
        registry.park_fanout_lanes();
        let replays = spawn_replayable_writes(&crdt, &map, h.id, &keys, iteration);
        let mut covered = Vec::new();
        for ((key, row), task) in keys.iter().zip(&rows).zip(replays) {
            let (stamped, cover) = task.await.expect("the replay task");
            assert_eq!(
                stamped, None,
                "iteration {iteration}: a replay has no record stamp"
            );
            covered.push(Covered {
                key: key.clone(),
                r: cover.expect("a replay over a connection has a cover stamp"),
                row: row.clone(),
            });
        }
        registry.release_fanout_lanes();
        registry.fence_lanes().await;
        drain(&mut h_rx, &mut frames);

        assert_confirmed_at_cover(&frames, &covered, iteration);
        assert_eq!(
            stored_rows(&cluster, &map, &keys).await,
            rows,
            "iteration {iteration}: the replays changed no row"
        );
        let _ = connections.remove(h.id);
        let _ = connections.remove(x.id);
    }
    cluster.heal_partition();
}
