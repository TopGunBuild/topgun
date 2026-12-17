//! A live subscribe whose map has writes still queued on the fan-out lane,
//! under a partition and heal of the other nodes, gets those writes in its
//! snapshot, the subscriber's own newer write included, and its own writes
//! after the snapshot live, each stamped with the write's timestamp, under a
//! partition again (TG-LIVE-001, TG-FAN-001). A limited window's subscriber,
//! under concurrent writes and a partition, ends holding its window.

#![cfg(feature = "simulation")]

use std::collections::BTreeMap;
use std::sync::Arc;

use tokio::sync::mpsc;
use topgun_core::messages::base::{ChangeEventType, ClientOp, Query};
use topgun_core::messages::query::{QuerySubMessage, QuerySubPayload};
use topgun_core::messages::sync::ClientOpMessage;
use topgun_core::messages::Message;
use topgun_core::types::Value;
use topgun_core::{LWWRecord, Timestamp};
use topgun_server::network::{ConnectionConfig, ConnectionId, ConnectionKind, OutboundMessage};
use topgun_server::service::domain::CrdtService;
use topgun_server::service::operation::{
    service_names, Operation, OperationContext, OperationResponse,
};
use topgun_server::sim::cluster::SimCluster;
use topgun_server::storage::record::RecordValue;
use tower::Service;

const QUERY_ID: &str = "live";
const ITERATIONS: usize = 8;

fn stamp(node_id: &str) -> Timestamp {
    Timestamp {
        millis: 0,
        counter: 0,
        node_id: node_id.to_string(),
    }
}

/// A client write of `key` = `n` from `connection` (stamped by the server;
/// `connection` is left out of its `SERVER_EVENT` only).
async fn client_put(
    crdt: &Arc<CrdtService>,
    map: &str,
    connection: ConnectionId,
    key: &str,
    n: i64,
) {
    let mut ctx = OperationContext::new(0, service_names::CRDT, stamp(""), 5000);
    ctx.partition_id = Some(topgun_core::hash_to_partition(key));
    ctx.connection_id = Some(connection);
    let op = ClientOp {
        map_name: map.to_string(),
        key: key.to_string(),
        record: Some(Some(LWWRecord {
            value: Some(rmpv::Value::from(n)),
            timestamp: stamp("client"),
            ttl_ms: None,
        })),
        ..ClientOp::default()
    };
    let mut svc = Arc::clone(crdt);
    Service::call(
        &mut svc,
        Operation::ClientOp {
            ctx,
            payload: ClientOpMessage { payload: op },
        },
    )
    .await
    .expect("write");
}

fn subscribe_op(node_id: &str, map: &str, connection: ConnectionId) -> Operation {
    let mut ctx = OperationContext::new(0, service_names::QUERY, stamp(node_id), 5000);
    ctx.connection_id = Some(connection);
    Operation::QuerySubscribe {
        ctx,
        payload: QuerySubMessage {
            payload: QuerySubPayload {
                query_id: QUERY_ID.to_string(),
                map_name: map.to_string(),
                query: Query::default(),
                fields: None,
                snapshot_only: false,
            },
        },
    }
}

/// The frames on `rx` up to the subscription's `QUERY_RESP`, waited for (the
/// subscribe's task sends it after the call returned), then every frame
/// already queued after it.
async fn frames_through_snapshot(rx: &mut mpsc::Receiver<OutboundMessage>) -> Vec<Message> {
    let mut frames = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(frame) = rx.recv().await {
            let Some(bytes) = frame.payload() else { break };
            let msg = rmp_serde::from_slice::<Message>(bytes).expect("decodes");
            let snapshot =
                matches!(&msg, Message::QueryResp(resp) if resp.payload.query_id == QUERY_ID);
            frames.push(msg);
            if snapshot {
                return;
            }
        }
    })
    .await
    .expect("the snapshot within 5 s");
    while let Ok(frame) = rx.try_recv() {
        let Some(bytes) = frame.payload() else { break };
        frames.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
    }
    frames
}

/// The subscriber's view: its frames applied as the client applies them.
/// Asserts that no `QUERY_UPDATE` precedes the one `QUERY_RESP`.
fn view(frames: Vec<Message>) -> BTreeMap<String, i64> {
    let mut rows = BTreeMap::new();
    let mut snapshot = false;
    for frame in frames {
        match frame {
            Message::QueryResp(resp) if resp.payload.query_id == QUERY_ID => {
                assert!(!snapshot, "one snapshot per subscribe");
                assert_eq!(resp.payload.code, None, "a delivered snapshot");
                snapshot = true;
                rows = resp
                    .payload
                    .results
                    .iter()
                    .map(|e| (e.key.clone(), e.value.as_i64().expect("an integer")))
                    .collect();
            }
            Message::QueryUpdate { payload } if payload.query_id == QUERY_ID => {
                assert!(
                    snapshot,
                    "an update of {} precedes the snapshot",
                    payload.key
                );
                match payload.change_type {
                    ChangeEventType::ENTER | ChangeEventType::UPDATE => {
                        rows.insert(payload.key, payload.value.as_i64().expect("an integer"));
                    }
                    ChangeEventType::LEAVE => {
                        rows.remove(&payload.key);
                    }
                }
            }
            _ => {}
        }
    }
    assert!(snapshot, "the snapshot was sent");
    rows
}

async fn stored(cluster: &SimCluster, map: &str, keys: &[String]) -> BTreeMap<String, i64> {
    let mut rows = BTreeMap::new();
    for key in keys {
        if let Some(RecordValue::Lww {
            value: Value::Int(n),
            ..
        }) = cluster.read(0, map, key).await.expect("read")
        {
            rows.insert(key.clone(), n);
        }
    }
    rows
}

/// On node 0, with the fan-out lanes parked, another connection's older write
/// and the subscriber's own newer write of each key are applied and queued
/// while nodes 1 and 2 are partitioned. A live subscribe then scans the newer
/// values; the lanes are released while it waits on the fence. The view must
/// equal the stored rows: without the fence the older write would arrive live
/// after the snapshot, over the own newer one. With nodes 1 and 2 partitioned
/// again, the subscriber then writes each key once more: each own write
/// reaches it live, stamped with the stored record's timestamp, and its view
/// stays the stored rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sim_a_subscribe_gets_writes_still_queued_on_the_lane_under_a_partition() {
    let mut cluster = SimCluster::new(3, 7);
    cluster.start().expect("cluster starts");
    let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
    let registry = Arc::clone(crdt.query_registry());

    for iteration in 0..ITERATIONS {
        let connections = Arc::clone(&cluster.nodes[0].connection_registry);
        let (subscriber, mut rx) =
            connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let (other, mut other_rx) =
            connections.register(ConnectionKind::Client, &ConnectionConfig::default());
        let map = format!("fanout-{iteration}");
        let keys: Vec<String> = (0..4).map(|i| format!("k{i}")).collect();

        // Another connection's live query of the map, so its writes are queued
        // on the lanes before the subscriber subscribes.
        let node_id = cluster.nodes[0].node_id.clone();
        let watched = Service::call(
            &mut cluster.nodes[0].operation_router,
            subscribe_op(&node_id, &map, other.id),
        )
        .await
        .expect("watch");
        assert!(matches!(watched, OperationResponse::Empty), "{watched:?}");
        // Registered, and past its own fence, once its snapshot is sent.
        let _ = frames_through_snapshot(&mut other_rx).await;

        cluster.inject_partition(&[1], &[2]);
        registry.park_fanout_lanes();
        for (i, key) in keys.iter().enumerate() {
            let n = i64::try_from(i).expect("small") * 10;
            client_put(&crdt, &map, other.id, key, n).await;
            client_put(&crdt, &map, subscriber.id, key, n + 1).await;
        }

        let begun = registry.fanout_fences_begun();
        let response = Service::call(
            &mut cluster.nodes[0].operation_router,
            subscribe_op(&node_id, &map, subscriber.id),
        )
        .await
        .expect("subscribe");
        assert!(matches!(response, OperationResponse::Empty), "{response:?}");
        // The subscribe's task fences with the writes still queued.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            registry.wait_fanout_fences_begun(begun + 1),
        )
        .await
        .expect("the subscribe fences");
        registry.release_fanout_lanes();
        let mut frames = frames_through_snapshot(&mut rx).await;
        cluster.heal_partition();
        registry.fence_lanes().await;
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else { break };
            frames.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
        }

        assert_eq!(
            view(frames.clone()),
            stored(&cluster, &map, &keys).await,
            "iteration {iteration}: the view is the stored rows"
        );

        cluster.inject_partition(&[1], &[2]);
        let snapshot_frames = frames.len();
        for (i, key) in keys.iter().enumerate() {
            let n = i64::try_from(i).expect("small") * 10 + 2;
            client_put(&crdt, &map, subscriber.id, key, n).await;
        }
        registry.fence_lanes().await;
        while let Ok(frame) = rx.try_recv() {
            let Some(bytes) = frame.payload() else { break };
            frames.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
        }
        cluster.heal_partition();
        for (i, key) in keys.iter().enumerate() {
            let n = i64::try_from(i).expect("small") * 10 + 2;
            // The own write is the key's last, so its stamp is the stored one.
            let Some(RecordValue::Lww { timestamp, .. }) =
                cluster.read(0, &map, key).await.expect("read")
            else {
                panic!("iteration {iteration}: {key} is stored");
            };
            assert!(
                frames[snapshot_frames..].iter().any(|frame| matches!(
                    frame,
                    Message::QueryUpdate { payload }
                        if payload.query_id == QUERY_ID
                            && payload.key == *key
                            && payload.value.as_i64() == Some(n)
                            && payload.stamp.as_ref() == Some(&timestamp)
                )),
                "iteration {iteration}: the own write of {key} is delivered live, stamped"
            );
        }
        assert_eq!(
            view(frames),
            stored(&cluster, &map, &keys).await,
            "iteration {iteration}: after its own writes, the view is the stored rows"
        );
        let _ = connections.remove(subscriber.id);
        let _ = connections.remove(other.id);
    }
}

const LIMITED_KEYS: usize = 8;
const LIMIT: u32 = 3;
const FRESH_ID: &str = "fresh";

/// A sorted (`v` ascending), limited query: its live window displaces and
/// promotes keys other than the one written.
fn limited_query() -> Query {
    use topgun_core::messages::base::{SortDirection, SortField};
    Query {
        sort: Some(vec![SortField {
            field: "v".to_string(),
            direction: SortDirection::Asc,
        }]),
        limit: Some(LIMIT),
        ..Query::default()
    }
}

fn limited_subscribe_op(
    node_id: &str,
    map: &str,
    connection: ConnectionId,
    query_id: &str,
    snapshot_only: bool,
) -> Operation {
    let mut ctx = OperationContext::new(0, service_names::QUERY, stamp(node_id), 5000);
    ctx.connection_id = Some(connection);
    Operation::QuerySubscribe {
        ctx,
        payload: QuerySubMessage {
            payload: QuerySubPayload {
                query_id: query_id.to_string(),
                map_name: map.to_string(),
                query: limited_query(),
                fields: None,
                snapshot_only,
            },
        },
    }
}

/// A client write from `connection`: `Some(n)` puts `{v: n}`, `None` removes
/// the key.
async fn client_write(
    crdt: Arc<CrdtService>,
    map: String,
    connection: ConnectionId,
    key: String,
    n: Option<i64>,
) {
    let mut ctx = OperationContext::new(0, service_names::CRDT, stamp(""), 5000);
    ctx.partition_id = Some(topgun_core::hash_to_partition(&key));
    ctx.connection_id = Some(connection);
    let op = ClientOp {
        map_name: map,
        key,
        record: Some(n.map(|n| LWWRecord {
            value: Some(rmpv::Value::Map(vec![(
                rmpv::Value::from("v"),
                rmpv::Value::from(n),
            )])),
            timestamp: stamp("client"),
            ttl_ms: None,
        })),
        ..ClientOp::default()
    };
    let mut svc = crdt;
    Service::call(
        &mut svc,
        Operation::ClientOp {
            ctx,
            payload: ClientOpMessage { payload: op },
        },
    )
    .await
    .expect("write");
}

/// Every frame already waiting on `rx`, decoded.
fn drain(rx: &mut mpsc::Receiver<OutboundMessage>, frames: &mut Vec<Message>) {
    while let Ok(frame) = rx.try_recv() {
        let Some(bytes) = frame.payload() else { break };
        frames.push(rmp_serde::from_slice::<Message>(bytes).expect("decodes"));
    }
}

/// The rows of `query_id`'s frames, applied as the client applies them: the
/// `QUERY_RESP` replaces them, each later `QUERY_UPDATE` edits them.
fn rows_of(frames: &[Message], query_id: &str) -> BTreeMap<String, rmpv::Value> {
    let mut rows = BTreeMap::new();
    let mut snapshot = false;
    for frame in frames {
        match frame {
            Message::QueryResp(resp) if resp.payload.query_id == query_id => {
                assert!(!snapshot, "one snapshot per subscribe");
                assert_eq!(resp.payload.code, None, "a delivered snapshot");
                snapshot = true;
                rows = resp
                    .payload
                    .results
                    .iter()
                    .map(|e| (e.key.clone(), e.value.clone()))
                    .collect();
            }
            Message::QueryUpdate { payload } if payload.query_id == query_id => {
                assert!(
                    snapshot,
                    "an update of {} precedes the snapshot",
                    payload.key
                );
                match payload.change_type {
                    ChangeEventType::ENTER | ChangeEventType::UPDATE => {
                        rows.insert(payload.key.clone(), payload.value.clone());
                    }
                    ChangeEventType::LEAVE => {
                        rows.remove(&payload.key);
                    }
                }
            }
            _ => {}
        }
    }
    assert!(snapshot, "the snapshot of {query_id} was sent");
    rows
}

/// Fault-scenario smoke, not an enforcer of the push order (TG-LIVE-001(b)):
/// nothing here parks a delivery between its window apply and its push, so a
/// reordering is only met if the lanes happen to interleave. A sorted live
/// query limited to 3 rows is subscribed on node 0; then, 8 times, with nodes
/// 1 and 2 partitioned, a second connection writes or removes every one of 8
/// keys at once (distinct sort values each round, so the window displaces and
/// promotes keys other than the one written), and the partition is healed.
/// After a fence of the lanes, the subscriber's frames, replayed as the client
/// applies them, hold the rows a fresh query of the same window returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sim_a_limited_windows_client_view_equals_its_window_under_a_partition() {
    let mut cluster = SimCluster::new(3, 11);
    cluster.start().expect("cluster starts");
    let crdt = Arc::clone(&cluster.nodes[0].crdt_service);
    let registry = Arc::clone(crdt.query_registry());
    let connections = Arc::clone(&cluster.nodes[0].connection_registry);
    let node_id = cluster.nodes[0].node_id.clone();
    let map = "limited".to_string();
    let keys: Vec<String> = (0..LIMITED_KEYS).map(|i| format!("k{i}")).collect();

    let (subscriber, mut rx) =
        connections.register(ConnectionKind::Client, &ConnectionConfig::default());
    let (writer, _writer_rx) =
        connections.register(ConnectionKind::Client, &ConnectionConfig::default());
    let response = Service::call(
        &mut cluster.nodes[0].operation_router,
        limited_subscribe_op(&node_id, &map, subscriber.id, QUERY_ID, false),
    )
    .await
    .expect("subscribe");
    assert!(matches!(response, OperationResponse::Empty), "{response:?}");
    let mut frames = frames_through_snapshot(&mut rx).await;

    for iteration in 0..ITERATIONS {
        cluster.inject_partition(&[1], &[2]);
        let writes: Vec<_> = keys
            .iter()
            .enumerate()
            .map(|(i, key)| {
                // `i * 3 + iteration` mod 8 is a permutation of the keys, so no
                // two present rows share a sort value; at most 3 of the 8 keys
                // are removed, so the window stays full.
                let n = if (i + iteration) % 3 == 0 {
                    None
                } else {
                    Some(i64::try_from((i * 3 + iteration) % LIMITED_KEYS).expect("small"))
                };
                tokio::spawn(client_write(
                    Arc::clone(&crdt),
                    map.clone(),
                    writer.id,
                    key.clone(),
                    n,
                ))
            })
            .collect();
        for write in writes {
            write.await.expect("the write task");
        }
        cluster.heal_partition();
        // Drained every round so the outbound channel never fills.
        drain(&mut rx, &mut frames);
    }

    registry.fence_lanes().await;
    drain(&mut rx, &mut frames);
    // The rounds change which keys hold the window, so keys left it live.
    assert!(
        frames.iter().any(|frame| matches!(
            frame,
            Message::QueryUpdate { payload }
                if payload.query_id == QUERY_ID && payload.change_type == ChangeEventType::LEAVE
        )),
        "the window moved"
    );
    let view = rows_of(&frames, QUERY_ID);

    let (fresh, mut fresh_rx) =
        connections.register(ConnectionKind::Client, &ConnectionConfig::default());
    let response = Service::call(
        &mut cluster.nodes[0].operation_router,
        limited_subscribe_op(&node_id, &map, fresh.id, FRESH_ID, true),
    )
    .await
    .expect("fresh query");
    assert!(matches!(response, OperationResponse::Empty), "{response:?}");
    let mut fresh_frames = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(frame) = fresh_rx.recv().await {
            let Some(bytes) = frame.payload() else { break };
            let msg = rmp_serde::from_slice::<Message>(bytes).expect("decodes");
            let done = matches!(&msg, Message::QueryResp(r) if r.payload.query_id == FRESH_ID);
            fresh_frames.push(msg);
            if done {
                return;
            }
        }
    })
    .await
    .expect("the fresh query's answer within 5 s");
    let expected = rows_of(&fresh_frames, FRESH_ID);

    assert_eq!(expected.len(), LIMIT as usize, "the window is full");
    assert_eq!(view, expected, "the client's view is its window");
    let _ = connections.remove(subscriber.id);
    let _ = connections.remove(writer.id);
    let _ = connections.remove(fresh.id);
}
