//! A connection's own LWW writes are confirmed on each of its live queries of
//! the map (TG-LIVE-008), under a partition of the other nodes and with the
//! fan-out lanes parked while two writers write at once: for every own op of a
//! key, each of the writer's queries has received a frame of that key stamped
//! with at least the op's ack stamp — also the query no write of the run
//! matches, which no frame of a written key reaches but a confirm.

#![cfg(feature = "simulation")]

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use topgun_core::messages::base::{ChangeEventType, ClientOp, Query, SortDirection, SortField};
use topgun_core::messages::query::{QuerySubMessage, QuerySubPayload};
use topgun_core::messages::sync::ClientOpMessage;
use topgun_core::messages::Message;
use topgun_core::{LWWRecord, Timestamp};
use topgun_server::network::{ConnectionConfig, ConnectionId, ConnectionKind, OutboundMessage};
use topgun_server::service::domain::CrdtService;
use topgun_server::service::operation::{
    service_names, Operation, OperationContext, OperationResponse,
};
use topgun_server::sim::cluster::SimCluster;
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
/// `{t: "w", v: n}`, `None` removes the key. Returns the ack stamp.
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
        id: Some(id),
        map_name: map,
        key,
        record: Some(n.map(|n| LWWRecord {
            value: Some(rmpv::Value::Map(vec![
                (rmpv::Value::from("t"), rmpv::Value::from("w")),
                (rmpv::Value::from("v"), rmpv::Value::from(n)),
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
